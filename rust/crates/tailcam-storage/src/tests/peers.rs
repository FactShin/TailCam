//! Identity resolution and cached catalog trust without real fleet services.
//! Ported from `tests/test_storage_peers.py`.

use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{json, Value};
use uuid::Uuid;

use super::Node;
use crate::error::Result;
use crate::http::{PeerHead, PeerRequest, PeerTransport};
use crate::models::{Artifact, Validate};
use crate::peers::{ApprovedPeer, PeerNode, PeerRegistry, StoragePeerDirectory};

#[derive(Default)]
struct Registry {
    cached: Mutex<Vec<ApprovedPeer>>,
    candidates: Mutex<Vec<String>>,
}

impl PeerRegistry for Registry {
    fn cached_peers(&self) -> Vec<ApprovedPeer> {
        self.cached.lock().clone()
    }

    fn candidate_urls(&self) -> Vec<String> {
        self.candidates.lock().clone()
    }

    fn local_name(&self) -> String {
        "this node".to_string()
    }
}

type Answer = (u16, Vec<(&'static str, &'static str)>, Vec<u8>);

/// Answers every request through one function of the URL.
struct Scripted<F: Fn(&str) -> Answer + Send + Sync> {
    answer: F,
    requests: Mutex<Vec<String>>,
}

impl<F: Fn(&str) -> Answer + Send + Sync> PeerTransport for Scripted<F> {
    fn send(
        &self,
        request: PeerRequest<'_>,
        on_head: &mut dyn FnMut(&PeerHead) -> Result<()>,
        on_body: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        assert!(request.headers.contains(&("Accept-Encoding", "identity".to_string())));
        let query: Vec<String> = request.query.iter().map(|(k, v)| format!("{k}={v}")).collect();
        self.requests.lock().push(format!("{}?{}", request.url, query.join("&")));
        let (status, headers, body) = (self.answer)(&request.url);
        let mut head = PeerHead::new(status);
        for (name, value) in headers {
            head = head.with_header(name, value);
        }
        on_head(&head)?;
        for part in body.chunks(65536) {
            on_body(part)?;
        }
        Ok(())
    }
}

fn ok(body: Value) -> Answer {
    (200, Vec::new(), body.to_string().into_bytes())
}

struct Fixture {
    node: Node,
    registry: Arc<Registry>,
    directory: StoragePeerDirectory,
}

fn fixture(bases: &[&str], answer: impl Fn(&str) -> Answer + Send + Sync + 'static) -> Fixture {
    let node = Node::new("peers");
    let registry = Arc::new(Registry::default());
    *registry.candidates.lock() = bases.iter().map(|base| base.to_string()).collect();
    node.service.set_transport(Arc::new(Scripted { answer, requests: Mutex::new(Vec::new()) }));
    let directory = StoragePeerDirectory::new(node.service.clone(), registry.clone());
    Fixture { node, registry, directory }
}

/// A peer that reports `node_id` and has no locations.
fn identity(node_id: String) -> impl Fn(&str) -> Answer + Send + Sync + Clone {
    move |url| {
        if url.ends_with("/config") {
            ok(json!({"node_id": node_id}))
        } else {
            ok(json!({"items": []}))
        }
    }
}

#[test]
fn explicit_peer_resolves_without_dashboard_discovery() {
    let peer_id = Uuid::new_v4().to_string();
    let fixture = fixture(&["http://owner.test/"], identity(peer_id.clone()));
    assert!(fixture.registry.cached_peers().is_empty());
    assert_eq!(fixture.directory.resolve(&peer_id).unwrap().as_deref(), Some("http://owner.test"));
    // An upper-case spelling of the id is the same node.
    assert!(fixture.directory.resolve(&peer_id.to_uppercase()).unwrap().is_some());
    assert_eq!(
        fixture.directory.identity_for_base("http://owner.test/").unwrap(),
        Some(peer_id.clone())
    );
    // Removed from the configuration: access ends at once, cache or no cache.
    fixture.registry.candidates.lock().clear();
    assert_eq!(fixture.directory.resolve(&peer_id).unwrap(), None);
    assert_eq!(fixture.directory.resolve("not-a-uuid").unwrap(), None);
}

#[test]
fn conflicting_identity_claims_are_unavailable() {
    let peer_id = Uuid::new_v4().to_string();
    let fixture = fixture(&["http://one.test", "http://two.test"], identity(peer_id.clone()));
    assert_eq!(fixture.directory.resolve(&peer_id).unwrap(), None);
    let nodes = fixture.directory.refresh(false).unwrap();
    assert!(!nodes[0].supported && !nodes[0].online);
}

#[test]
fn offline_identity_cannot_be_rebound_even_after_restart() {
    let peer_id = Uuid::new_v4().to_string();
    let fixture = fixture(&["http://original.test"], identity(peer_id.clone()));
    assert_eq!(
        fixture.directory.resolve(&peer_id).unwrap().as_deref(),
        Some("http://original.test")
    );
    // The binding is in the database: a new directory over it still holds.
    *fixture.registry.candidates.lock() = vec!["http://replacement.test".to_string()];
    let restarted =
        StoragePeerDirectory::new(fixture.node.service.clone(), fixture.registry.clone());
    assert_eq!(restarted.resolve(&peer_id).unwrap(), None);
    let conflicted = &restarted.refresh(false).unwrap()[0];
    assert!(conflicted.identity_conflict && !conflicted.online);
    assert_eq!(restarted.identity_for_base("http://replacement.test").unwrap(), None);
    restarted.reset_identity(&peer_id).unwrap();
    assert_eq!(restarted.resolve(&peer_id).unwrap().as_deref(), Some("http://replacement.test"));
}

#[test]
fn compressed_or_oversized_peer_json_is_rejected() {
    let peer_id = Uuid::new_v4().to_string();
    let id = peer_id.clone();
    let compressed = fixture(&["http://owner.test"], move |_| {
        (200, vec![("Content-Encoding", "gzip")], json!({"node_id": id}).to_string().into_bytes())
    });
    assert!(compressed.directory.refresh(false).unwrap().is_empty());
    let id = peer_id.clone();
    let oversized = fixture(&["http://owner.test"], move |_| {
        let padded = format!("{}{}", " ".repeat(65536), json!({"node_id": id}));
        (200, Vec::new(), padded.into_bytes())
    });
    assert!(oversized.directory.refresh(false).unwrap().is_empty());
    // A peer whose locations claim another node is not believed at all.
    let id = peer_id.clone();
    let lying = fixture(&["http://owner.test"], move |url| {
        if url.ends_with("/config") {
            return ok(json!({"node_id": id}));
        }
        ok(json!({"items": [{
            "location_id": Uuid::new_v4().to_string(), "node_id": Uuid::new_v4().to_string(),
            "path": "/x", "marker": Uuid::new_v4().to_string(), "device": 1, "inode": 2,
            "created_at": 1,
        }]}))
    });
    assert!(lying.directory.refresh(false).unwrap().is_empty());
}

#[test]
fn legacy_peer_is_visible_without_becoming_a_destination() {
    let fixture = fixture(&["http://old.test"], |_| (404, Vec::new(), Vec::new()));
    let items = fixture.directory.destinations().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].node_key, "local");
    assert_eq!(items[0].node_id.as_deref(), Some(fixture.node.service.node_id.as_str()));
    assert_eq!(items[0].locations.len(), 1);
    assert!(items[1].node_id.is_none() && !items[1].supported && items[1].online);
    assert!(items[1].node_key.starts_with("configured-"));
    // The address a node is reached at is never part of what is shown.
    let shown = serde_json::to_value(&items).unwrap();
    assert!(shown[1].get("base").is_none() && shown[1].get("identity_conflict").is_none());
    assert_eq!(
        shown[1].as_object().unwrap().keys().map(String::as_str).collect::<Vec<_>>(),
        ["node_id", "node_key", "node_name", "online", "supported", "locations"]
    );
    assert_eq!(shown[0]["node_name"], "this node");
}

#[test]
fn a_peer_that_refuses_storage_is_online_but_unsupported() {
    let peer_id = Uuid::new_v4().to_string();
    let id = peer_id.clone();
    let fixture = fixture(&["http://hub.test"], move |url| {
        if url.ends_with("/config") {
            ok(json!({"node_id": id, "name": "Hub"}))
        } else {
            (503, Vec::new(), b"{}".to_vec())
        }
    });
    let nodes = fixture.directory.refresh(false).unwrap();
    assert_eq!(nodes.len(), 1);
    assert!(nodes[0].online && !nodes[0].supported);
    assert_eq!(nodes[0].node_name, "Hub");
    // This node reached through one of its own addresses is not a peer.
    let own = Arc::new(Mutex::new(String::new()));
    let answered = own.clone();
    let looped =
        self::fixture(&["http://self.test"], move |url| identity(answered.lock().clone())(url));
    *own.lock() = looped.node.service.node_id.clone();
    assert!(looped.directory.refresh(false).unwrap().is_empty());
}

fn cached_artifact(owner: &str) -> Artifact {
    Artifact::validate(&json!({
        "artifact_id": Uuid::new_v4().to_string(), "owner_node_id": owner,
        "origin_node_id": Uuid::new_v4().to_string(), "kind": "snapshot", "size_bytes": 1,
        "sha256": "a".repeat(64), "created_at": 1, "updated_at": 1,
        "requested_destination": {"node_id": owner}, "policy_revision": 1,
    }))
    .unwrap()
}

fn online_node(peer_id: &str) -> PeerNode {
    PeerNode {
        node_id: Some(peer_id.to_string()),
        node_key: "owner".to_string(),
        node_name: "owner".to_string(),
        online: true,
        supported: true,
        base: "http://owner.test".to_string(),
        locations: Vec::new(),
        identity_conflict: false,
    }
}

#[test]
fn invalid_peer_catalog_keeps_old_entry_and_cursor() {
    let peer_id = Uuid::new_v4().to_string();
    let artifact = cached_artifact(&peer_id);
    // The peer now claims the artifact has another owner and other bytes.
    let mut forged = serde_json::to_value(&artifact).unwrap();
    forged["owner_node_id"] = json!(Uuid::new_v4().to_string());
    forged["sha256"] = json!("b".repeat(64));
    let fixture =
        fixture(&["http://owner.test"], move |_| ok(json!({"artifacts": [forged], "cursor": 4})));
    let catalog = &fixture.node.service.catalog;
    catalog.import_artifacts(&peer_id, std::slice::from_ref(&artifact)).unwrap();
    let key = format!("peer_catalog_cursor:{peer_id}");
    catalog.set_setting(&key, "3").unwrap();
    fixture.directory.refresh_owner(&online_node(&peer_id)).unwrap();
    assert_eq!(catalog.setting(&key).unwrap().as_deref(), Some("3"));
    let cached = catalog.get(&artifact.artifact_id).unwrap().unwrap();
    assert_eq!(cached.owner_node_id, peer_id);
    assert_eq!(cached.owner_online, Some(false));
}

#[test]
fn peer_paths_and_credentials_are_not_accepted() {
    let fixture = fixture(
        &[
            "file:///tmp/media",
            "http://user:password@owner.test",
            "http://owner.test?token=private",
        ],
        |_| (500, Vec::new(), Vec::new()),
    );
    assert!(fixture.directory.approved_peers().is_empty());
    *fixture.registry.cached.lock() = vec![ApprovedPeer {
        key: "existing".to_string(),
        host: "existing.test".to_string(),
        base_url: "http://existing.test/".to_string(),
    }];
    let approved = fixture.directory.approved_peers();
    assert_eq!(approved.len(), 1);
    assert_eq!(approved[0].base_url, "http://existing.test");
    // A configured address that discovery already knows is listed once.
    fixture.registry.candidates.lock().push("http://existing.test".to_string());
    fixture.registry.candidates.lock().push("http://another.test".to_string());
    let approved = fixture.directory.approved_peers();
    assert_eq!(approved.len(), 2);
    assert_eq!(approved[0].key, "existing");
    // "configured-" + sha256("http://another.test")[:12], as in Python.
    assert_eq!(approved[1].key, "configured-d8d93d9b6419");
}

#[test]
fn empty_change_page_marks_cached_owner_recovered() {
    let peer_id = Uuid::new_v4().to_string();
    let artifact = cached_artifact(&peer_id);
    let fixture = fixture(&["http://owner.test"], |_| ok(json!({"artifacts": [], "cursor": 3})));
    let catalog = &fixture.node.service.catalog;
    catalog.import_artifacts(&peer_id, std::slice::from_ref(&artifact)).unwrap();
    catalog.mark_owner_offline(&peer_id).unwrap();
    let changes_before = catalog.changes(0, 100).unwrap().cursor;
    fixture.directory.refresh_owner(&online_node(&peer_id)).unwrap();
    assert_eq!(catalog.get(&artifact.artifact_id).unwrap().unwrap().owner_online, Some(true));
    assert_eq!(catalog.changes(0, 100).unwrap().cursor, changes_before);
    assert_eq!(
        catalog.setting(&format!("peer_catalog_cursor:{peer_id}")).unwrap().as_deref(),
        Some("3")
    );
    // A cursor that goes backwards is not a page this node can follow.
    let backwards =
        self::fixture(&["http://owner.test"], |_| ok(json!({"artifacts": [], "cursor": 1})));
    let catalog = &backwards.node.service.catalog;
    catalog.set_setting(&format!("peer_catalog_cursor:{peer_id}"), "3").unwrap();
    catalog.import_artifacts(&peer_id, std::slice::from_ref(&artifact)).unwrap();
    backwards.directory.refresh_owner(&online_node(&peer_id)).unwrap();
    assert_eq!(catalog.get(&artifact.artifact_id).unwrap().unwrap().owner_online, Some(false));
}

#[test]
fn the_fleet_catalog_follows_each_owner_from_its_cursor() {
    let peer_id = Uuid::new_v4().to_string();
    let artifact = cached_artifact(&peer_id);
    let (id, page) = (peer_id.clone(), serde_json::to_value(&artifact).unwrap());
    let fixture = fixture(&["http://owner.test"], move |url| {
        if url.ends_with("/config") {
            ok(json!({"node_id": id}))
        } else if url.ends_with("/changes") {
            ok(json!({"artifacts": [page], "cursor": 7}))
        } else {
            ok(json!({"items": []}))
        }
    });
    fixture.directory.refresh_catalog().unwrap();
    let catalog = &fixture.node.service.catalog;
    let mirrored = catalog.get(&artifact.artifact_id).unwrap().unwrap();
    assert_eq!(mirrored.owner_online, Some(true));
    assert!(mirrored.last_seen.is_some());
    assert_eq!(
        catalog.setting(&format!("peer_catalog_cursor:{peer_id}")).unwrap().as_deref(),
        Some("7")
    );
    // Mirrored records are never republished as this node's own.
    assert!(catalog.changes(0, 100).unwrap().artifacts.is_empty());
}
