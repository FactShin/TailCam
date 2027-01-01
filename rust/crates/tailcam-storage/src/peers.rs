//! Storage identities resolved only through TailCam's configured peer registry.
//!
//! Ported from `src/tailcam/web/storage_peers.py`. Storage addresses content
//! by node id, a UUID, while the fleet layer knows peers by address. This
//! directory connects the two, and it is where the trust decisions are made:
//!
//! * only addresses the fleet layer already approved are ever asked;
//! * a node id is believed only from the node's own answer, never from a
//!   display name;
//! * the first address seen for a node id is remembered, and a different
//!   address later claiming the same id is refused until an administrator
//!   resets the binding. Otherwise any peer could claim to be the node that
//!   holds the recordings.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;

use crate::error::{Error, Result};
use crate::http::{self, collect_body, Method, PeerRequest};
use crate::lax;
use crate::models::{location_items, StorageLocation, Validate};
use crate::service::StorageService;
use crate::transfers::sha256_hex;

/// How long an answer about the peers is reused.
const REFRESH_INTERVAL: Duration = Duration::from_secs(15);

/// A peer address the fleet layer vouches for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedPeer {
    pub key: String,
    pub host: String,
    pub base_url: String,
}

/// What this directory needs to know about the rest of the node.
pub trait PeerRegistry: Send + Sync {
    /// Peers discovery has found, as last known. Must not probe.
    fn cached_peers(&self) -> Vec<ApprovedPeer>;
    /// Every base URL the node is configured or allowed to probe for peers.
    fn candidate_urls(&self) -> Vec<String>;
    /// The name this node shows for itself.
    fn local_name(&self) -> String;
}

fn is_false(flag: &bool) -> bool {
    !*flag
}

/// One node as a storage destination.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PeerNode {
    /// `None` for a node too old to have an identity.
    pub node_id: Option<String>,
    pub node_key: String,
    pub node_name: String,
    pub online: bool,
    /// Whether the node speaks the storage protocol to this caller.
    pub supported: bool,
    /// Where it is reached. Never shown.
    #[serde(skip)]
    pub base: String,
    pub locations: Vec<StorageLocation>,
    /// Its id is bound to a different address.
    #[serde(skip_serializing_if = "is_false")]
    pub identity_conflict: bool,
}

#[derive(Default)]
struct State {
    /// By node id, or by key for nodes without one; in first-seen order.
    nodes: Vec<(String, PeerNode)>,
    refreshed: Option<Instant>,
}

enum FetchError {
    /// The peer answered with a status that is not a success.
    Status(u16),
    Other,
}

pub struct StoragePeerDirectory {
    service: Arc<StorageService>,
    registry: Arc<dyn PeerRegistry>,
    state: Mutex<State>,
    catalog_lock: Mutex<()>,
}

/// Run `work` over `items` on up to `workers` threads; results in item order.
fn map_parallel<T: Sync, R: Send>(
    items: &[T],
    workers: usize,
    work: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let results: Vec<Mutex<Option<R>>> = items.iter().map(|_| Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..workers.min(items.len()) {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(index) else { break };
                *results[index].lock() = Some(work(item));
            });
        }
    });
    results.into_iter().filter_map(Mutex::into_inner).collect()
}

/// `str(value)[:128]` of a peer's advertised name, or `None` if it is unset.
fn display_name(value: Option<&Value>) -> Option<String> {
    let text = match value? {
        Value::Null | Value::Bool(false) => return None,
        Value::String(text) if text.is_empty() => return None,
        Value::String(text) => text.clone(),
        Value::Bool(true) => "True".to_string(),
        Value::Number(number) if number.as_f64() == Some(0.0) => return None,
        Value::Array(items) if items.is_empty() => return None,
        Value::Object(map) if map.is_empty() => return None,
        other => other.to_string(),
    };
    Some(text.chars().take(128).collect())
}

impl StoragePeerDirectory {
    pub fn new(service: Arc<StorageService>, registry: Arc<dyn PeerRegistry>) -> Self {
        Self {
            service,
            registry,
            state: Mutex::new(State::default()),
            catalog_lock: Mutex::new(()),
        }
    }

    /// The addresses worth asking, at most 32.
    pub fn approved_peers(&self) -> Vec<ApprovedPeer> {
        let mut peers: Vec<ApprovedPeer> = Vec::new();
        for mut peer in self.registry.cached_peers() {
            peer.base_url = peer.base_url.trim_end_matches('/').to_string();
            match peers.iter_mut().find(|known| known.base_url == peer.base_url) {
                Some(known) => *known = peer,
                None => peers.push(peer),
            }
        }
        // Explicitly configured peers are useful before the first dashboard
        // poll and after restart. Automatic candidates retain the existing
        // opt-in discovery setting; selecting a storage owner still needs UUID.
        for raw in self.registry.candidate_urls() {
            let base = raw.trim_end_matches('/');
            if base.is_empty() || !http::is_peer_base(base) {
                continue;
            }
            if peers.iter().any(|known| known.base_url == base) {
                continue;
            }
            let host = reqwest::Url::parse(base)
                .ok()
                .and_then(|url| {
                    url.host_str().map(|host| host.trim_matches(['[', ']']).to_string())
                })
                .unwrap_or_default();
            peers.push(ApprovedPeer {
                key: format!("configured-{}", &sha256_hex(base.as_bytes())[..12]),
                host,
                base_url: base.to_string(),
            });
        }
        peers.truncate(32);
        peers
    }

    /// Bound response bytes before decoding, including chunked peer responses.
    fn fetch(
        &self,
        url: String,
        maximum: usize,
        timeout: Duration,
        query: &[(&'static str, String)],
    ) -> std::result::Result<Value, FetchError> {
        let mut request =
            PeerRequest::new(Method::Get, url, timeout).header("Accept-Encoding", "identity");
        request.query.extend(query.iter().cloned());
        let mut status = 0u16;
        let mut body = Vec::new();
        let outcome = self.service.transport().send(
            request,
            &mut |head| {
                status = head.status;
                if !(200..300).contains(&head.status) {
                    return Err(Error::value("peer answered with an error status"));
                }
                if head.content_encoding() != "identity" {
                    return Err(Error::value("Compressed peer response is not accepted"));
                }
                Ok(())
            },
            &mut collect_body(&mut body, maximum, || {
                Error::value("Peer response exceeds protocol limit")
            }),
        );
        match outcome {
            Ok(()) => serde_json::from_slice(&body).map_err(|_| FetchError::Other),
            Err(_) if status != 0 && !(200..300).contains(&status) => {
                Err(FetchError::Status(status))
            }
            Err(_) => Err(FetchError::Other),
        }
    }

    /// Ask one address who it is and what it can store. `None` means the
    /// answer cannot be used, and says nothing about the node.
    fn inspect(&self, peer: &ApprovedPeer) -> Option<PeerNode> {
        let base = peer.base_url.trim_end_matches('/').to_string();
        let timeout = Duration::from_secs(3);
        let config = match self.fetch(format!("{base}/api/v1/node/config"), 65536, timeout, &[]) {
            Ok(config) => config,
            // A node from before node identity: visible, but not a destination.
            Err(FetchError::Status(404)) => {
                return Some(PeerNode {
                    node_id: None,
                    node_key: peer.key.clone(),
                    node_name: peer.key.clone(),
                    online: true,
                    supported: false,
                    base,
                    locations: Vec::new(),
                    identity_conflict: false,
                })
            }
            Err(_) => return None,
        };
        let config = config.as_object()?;
        let node_id = lax::py_uuid(config.get("node_id")?.as_str()?)?;
        // The page is read as text so each location keeps its exact identity.
        let mut locations = Vec::new();
        let supported = match self.fetch_locations(&base, timeout) {
            Ok(items) => {
                locations = items?;
                true
            }
            // The peer is there but does not offer storage to this node.
            Err(FetchError::Status(403 | 404 | 503)) => false,
            Err(_) => return None,
        };
        if locations.iter().any(|location| location.node_id != node_id) {
            return None;
        }
        Some(PeerNode {
            node_id: Some(node_id),
            node_key: peer.key.clone(),
            node_name: display_name(config.get("name"))
                .unwrap_or_else(|| peer.key.chars().take(128).collect()),
            online: true,
            supported,
            base,
            locations,
            identity_conflict: false,
        })
    }

    /// A peer's locations: `Ok(None)` if the page is not a valid page.
    fn fetch_locations(
        &self,
        base: &str,
        timeout: Duration,
    ) -> std::result::Result<Option<Vec<StorageLocation>>, FetchError> {
        let request =
            PeerRequest::new(Method::Get, format!("{base}/api/v1/storage/locations"), timeout)
                .header("Accept-Encoding", "identity");
        let mut status = 0u16;
        let mut body = Vec::new();
        let outcome = self.service.transport().send(
            request,
            &mut |head| {
                status = head.status;
                if !(200..300).contains(&head.status) || head.content_encoding() != "identity" {
                    return Err(Error::value("peer did not answer with plain content"));
                }
                Ok(())
            },
            &mut collect_body(&mut body, 1024 * 1024, || {
                Error::value("Peer response exceeds protocol limit")
            }),
        );
        if outcome.is_err() {
            return Err(if status != 0 && !(200..300).contains(&status) {
                FetchError::Status(status)
            } else {
                FetchError::Other
            });
        }
        if serde_json::from_slice::<Value>(&body).is_err() {
            return Err(FetchError::Other);
        }
        Ok(location_items(&body, false).filter(|items| items.len() <= 100).and_then(|items| {
            items.iter().map(|item| StorageLocation::from_json(item.get()).ok()).collect()
        }))
    }

    /// Every approved peer as a storage destination, asking them again if
    /// the last answers are older than 15 seconds.
    pub fn refresh(&self, force: bool) -> Result<Vec<PeerNode>> {
        let mut state = self.state.lock();
        if !force && state.refreshed.is_some_and(|at| at.elapsed() < REFRESH_INTERVAL) {
            return Ok(state.nodes.iter().map(|(_, node)| node.clone()).collect());
        }
        let peers = self.approved_peers();
        // A peer that is no longer approved is forgotten; one that is keeps
        // its last known details, marked offline until it answers.
        let mut previous: Vec<(String, PeerNode)> = state
            .nodes
            .iter()
            .filter(|(_, node)| peers.iter().any(|peer| peer.base_url == node.base))
            .map(|(key, node)| (key.clone(), PeerNode { online: false, ..node.clone() }))
            .collect();
        let inspected = map_parallel(&peers, 4, |peer| self.inspect(peer));
        let catalog = &self.service.catalog;
        let mut identities: Vec<(String, String)> = Vec::new();
        for mut result in inspected.into_iter().flatten() {
            if result.node_id.as_deref() == Some(self.service.node_id.as_str()) {
                continue; // this node, reached through one of its own addresses
            }
            if let Some(identity) = &result.node_id {
                let claimed = identities.iter().find(|(id, _)| id == identity);
                if claimed.is_some_and(|(_, base)| *base != result.base) {
                    // Two addresses claim one identity in the same pass:
                    // neither can be trusted with it.
                    if let Some((_, node)) = previous.iter_mut().find(|(key, _)| key == identity) {
                        node.online = false;
                        node.supported = false;
                    }
                    continue;
                }
                let binding_key = format!("storage_peer_identity:{identity}");
                let bound = catalog.setting(&binding_key)?.filter(|bound| !bound.is_empty());
                match bound {
                    Some(bound) if bound != result.base => {
                        result.online = false;
                        result.supported = false;
                        result.identity_conflict = true;
                    }
                    Some(_) => {}
                    None => catalog.set_setting(&binding_key, &result.base)?,
                }
                match identities.iter_mut().find(|(id, _)| id == identity) {
                    Some(entry) => entry.1 = result.base.clone(),
                    None => identities.push((identity.clone(), result.base.clone())),
                }
            }
            let key = result.node_id.clone().unwrap_or_else(|| result.node_key.clone());
            match previous.iter_mut().find(|(known, _)| *known == key) {
                Some(entry) => entry.1 = result,
                None => previous.push((key, result)),
            }
        }
        state.nodes = previous;
        state.refreshed = Some(Instant::now());
        Ok(state.nodes.iter().map(|(_, node)| node.clone()).collect())
    }

    /// The address of the node with this id, if it is approved, online and
    /// its identity is not in doubt.
    pub fn resolve(&self, node_id: &str) -> Result<Option<String>> {
        let Some(node_id) = lax::py_uuid(node_id) else { return Ok(None) };
        // The registered base is checked again so removed peers lose access
        // immediately, even when identity information remains cached.
        let allowed = self.approved_peers();
        Ok(self
            .refresh(false)?
            .into_iter()
            .find(|node| {
                node.node_id.as_deref() == Some(node_id.as_str())
                    && node.online
                    && allowed.iter().any(|peer| peer.base_url == node.base)
            })
            .map(|node| node.base))
    }

    /// A source UUID must come from the approved peer response, never its display name.
    pub fn identity_for_base(&self, base: &str) -> Result<Option<String>> {
        let base = base.trim_end_matches('/');
        Ok(self
            .refresh(false)?
            .into_iter()
            .find(|node| node.base == base && node.online && !node.identity_conflict)
            .and_then(|node| node.node_id))
    }

    /// Explicit administrator action after updating an approved peer address.
    pub fn reset_identity(&self, node_id: &str) -> Result<()> {
        let identity =
            lax::py_uuid(node_id).ok_or_else(|| Error::value("node id is not a UUID"))?;
        let mut state = self.state.lock();
        self.service.catalog.set_setting(&format!("storage_peer_identity:{identity}"), "")?;
        state.nodes.retain(|(key, _)| *key != identity);
        state.refreshed = None;
        Ok(())
    }

    /// This node, then every peer, as places content could be sent.
    pub fn destinations(&self) -> Result<Vec<PeerNode>> {
        let mut items = vec![PeerNode {
            node_id: Some(self.service.node_id.clone()),
            node_key: "local".to_string(),
            node_name: self.registry.local_name(),
            online: true,
            supported: true,
            base: String::new(),
            locations: self.service.list_locations()?,
            identity_conflict: false,
        }];
        items.extend(self.refresh(false)?);
        Ok(items)
    }

    /// Bring the cached catalogs of every peer up to date.
    pub fn refresh_catalog(&self) -> Result<()> {
        // Concurrent dashboard polls must not race durable peer cursors.
        let Some(_running) = self.catalog_lock.try_lock() else { return Ok(()) };
        let peers = self.refresh(false)?;
        map_parallel(&peers, 4, |peer| self.refresh_owner(peer)).into_iter().collect()
    }

    /// Follow one owner's change feed from where this node last stopped.
    pub(crate) fn refresh_owner(&self, node: &PeerNode) -> Result<()> {
        let Some(node_id) = node.node_id.as_deref() else { return Ok(()) };
        let catalog = &self.service.catalog;
        if !node.online || !node.supported {
            return catalog.mark_owner_offline(node_id);
        }
        let key = format!("peer_catalog_cursor:{node_id}");
        let cursor: i64 = match catalog.setting(&key)?.filter(|saved| !saved.is_empty()) {
            Some(saved) => saved
                .trim()
                .parse()
                .map_err(|_| Error::value("stored catalog cursor is not a number"))?,
            None => 0,
        };
        let page = self.fetch(
            format!("{}/api/v1/artifacts/changes", node.base),
            8 * 1024 * 1024,
            Duration::from_secs(5),
            &[("after", cursor.to_string()), ("limit", "100".to_string())],
        );
        let applied = (|| -> Result<bool> {
            let Ok(page) = page else { return Ok(false) };
            let (Some(rows), Some(next_cursor)) = (
                page.get("artifacts").and_then(Value::as_array),
                page.get("cursor").and_then(|cursor| lax::int(cursor).ok()),
            ) else {
                return Ok(false);
            };
            if rows.len() > 100 || next_cursor < i128::from(cursor) {
                return Ok(false);
            }
            // Core checks immutable identity and verified ownership handoffs;
            // an unavailable or invalid peer never clears the cached catalog.
            match catalog.import_index(node_id, rows) {
                Ok(_) => {}
                Err(Error::Storage(_) | Error::Value(_) | Error::Io(_)) => return Ok(false),
                Err(other) => return Err(other),
            }
            catalog.mark_owner_online(node_id)?;
            catalog.set_setting(&key, &next_cursor.to_string())?;
            Ok(true)
        })()?;
        if !applied {
            catalog.mark_owner_offline(node_id)?;
        }
        Ok(())
    }
}
