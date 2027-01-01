//! Peer discovery and aggregation.
//!
//! Ported from `src/tailcam/cluster/service.py`. A node discovers the other
//! TailCam nodes on its tailnet (Tailscale peers plus a configured list),
//! asks each for its local-only lists, and merges them, so a browser only
//! ever talks to the node it opened.
//!
//! Peers are always asked with `scope=local`: without that, two nodes
//! aggregating each other would recurse.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use tailcam_core::node::{validate_node_name, validate_roles};

const PROBE_TIMEOUT: Duration = Duration::from_millis(2500);
const FETCH_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a discovery result is reused before peers are probed again.
const TTL: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq)]
pub struct Peer {
    /// URL-safe id used in `/proxy/{key}/...`: the first label of the host.
    pub key: String,
    /// The name the peer advertises (its MagicDNS name, usually).
    pub host: String,
    /// No trailing slash.
    pub base_url: String,
    pub online: bool,
    pub version: Option<String>,
    pub camera_count: usize,
    /// `None` for a peer from before node identity, or one whose advertised
    /// values are invalid. Roles are never inferred.
    pub node_id: Option<String>,
    pub node_name: Option<String>,
    pub node_roles: Option<Vec<String>>,
}

/// The proxy key for a host: its first DNS label, made URL-safe.
pub fn key_for(host: &str) -> String {
    let label = host.split('.').next().unwrap_or("").to_lowercase();
    let key: String = label
        .chars()
        .map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' { c } else { '-' })
        .collect();
    if key.is_empty() {
        "peer".to_string()
    } else {
        key
    }
}

/// Peers named in `TAILCAM_PEERS`, comma separated.
pub fn env_static_peers() -> Vec<String> {
    std::env::var("TAILCAM_PEERS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|peer| !peer.is_empty())
        .map(str::to_string)
        .collect()
}

/// Turn a `/api/system` answer into a peer, or `None` if it is not one.
///
/// Auto-discovery probes port 8443 of every host on the tailnet, so the
/// answer may come from any web app: only a TailCam-shaped object counts,
/// and nothing in it is trusted beyond its shape.
pub fn peer_from_system(base_url: &str, data: &Value, local_host: &str) -> Option<Peer> {
    let data = data.as_object()?;
    let version = data.get("version")?.as_str().filter(|version| version.len() <= 64)?;
    let host = match data.get("host") {
        None | Some(Value::Null) => None,
        Some(Value::String(host)) if !host.is_empty() => Some(host.clone()),
        Some(Value::String(_)) => None,
        Some(_) => return None,
    };
    let host = match host {
        Some(host) => host,
        None => {
            reqwest::Url::parse(base_url).ok().and_then(|url| url.host_str().map(str::to_string))?
        }
    };
    if host.is_empty()
        || host.chars().count() > 253
        || host.chars().any(|c| (c as u32) < 32 || c as u32 == 127)
    {
        return None;
    }
    if host == local_host {
        return None; // that is this node
    }
    let node_id = data
        .get("node_id")
        .and_then(Value::as_str)
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .map(|id| id.to_string());
    let node_name = data
        .get("node_name")
        .and_then(Value::as_str)
        .and_then(|name| validate_node_name(name).ok());
    let node_roles = data.get("node_roles").and_then(Value::as_array).and_then(|roles| {
        let names: Option<Vec<&str>> = roles.iter().map(Value::as_str).collect();
        validate_roles(&names?).ok()
    });
    Some(Peer {
        key: key_for(&host),
        host,
        base_url: base_url.to_string(),
        online: true,
        version: Some(version.to_string()),
        camera_count: 0,
        node_id,
        node_name,
        node_roles,
    })
}

#[derive(Default)]
struct State {
    /// In discovery order.
    peers: Vec<Peer>,
    fetched_at: Option<Instant>,
}

pub type Candidates = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

pub struct ClusterService {
    pub local_host: String,
    client: reqwest::Client,
    /// Produces the base URLs worth probing. May block (it asks Tailscale).
    candidates: Candidates,
    state: Mutex<State>,
    refreshing: tokio::sync::Mutex<()>,
}

impl ClusterService {
    pub fn new(local_host: String, candidates: Candidates) -> Self {
        // No read timeout: proxied MJPEG streams are open-ended. Redirects
        // are never followed, so a peer cannot steer a request made on its
        // behalf to another host. Proxy settings from the environment are
        // ignored: peers are on the tailnet, not behind a web proxy.
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap_or_default();
        Self {
            local_host,
            client,
            candidates,
            state: Mutex::new(State::default()),
            refreshing: Default::default(),
        }
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    async fn candidate_urls(&self) -> Vec<String> {
        let candidates = self.candidates.clone();
        let urls = tokio::task::spawn_blocking(move || candidates()).await.unwrap_or_default();
        let mut seen = Vec::new();
        for url in urls {
            let url = url.trim_end_matches('/').to_string();
            if !url.is_empty() && !seen.contains(&url) {
                seen.push(url);
            }
        }
        seen
    }

    async fn probe(&self, base_url: String) -> Option<Peer> {
        let response = self
            .client
            .get(format!("{base_url}/api/system"))
            .timeout(PROBE_TIMEOUT)
            .send()
            .await
            .ok()?;
        if response.status() != reqwest::StatusCode::OK {
            return None;
        }
        let data: Value = response.json().await.ok()?;
        peer_from_system(&base_url, &data, &self.local_host)
    }

    /// The current peers, probing again if the last result is stale.
    pub async fn refresh(&self, force: bool) -> Vec<Peer> {
        let fresh = |state: &State| state.fetched_at.is_some_and(|at| at.elapsed() < TTL);
        if !force && fresh(&self.state.lock()) {
            return self.cached_peers();
        }
        let _guard = self.refreshing.lock().await;
        if !force && fresh(&self.state.lock()) {
            return self.cached_peers();
        }
        let probed =
            join_all(self.candidate_urls().await.into_iter().map(|url| self.probe(url))).await;
        let mut peers: Vec<Peer> = Vec::new();
        for peer in probed.into_iter().flatten() {
            // Two URLs for one node: the later answer replaces the earlier.
            match peers.iter_mut().find(|known| known.key == peer.key) {
                Some(known) => *known = peer,
                None => peers.push(peer),
            }
        }
        let mut state = self.state.lock();
        // Camera counts come from the list fetches, not the probe: keep them.
        for peer in &mut peers {
            if let Some(known) = state.peers.iter().find(|known| known.key == peer.key) {
                peer.camera_count = known.camera_count;
            }
        }
        state.peers = peers.clone();
        state.fetched_at = Some(Instant::now());
        peers
    }

    pub async fn peers(&self) -> Vec<Peer> {
        self.refresh(false).await
    }

    /// Last-known peers without probing. Kept fresh by normal API traffic.
    pub fn cached_peers(&self) -> Vec<Peer> {
        self.state.lock().peers.clone()
    }

    pub fn peer(&self, key: &str) -> Option<Peer> {
        self.state.lock().peers.iter().find(|peer| peer.key == key).cloned()
    }

    pub fn peer_base(&self, key: &str) -> Option<String> {
        self.peer(key).map(|peer| peer.base_url)
    }

    /// Resolve a media owner to a host and a route prefix relative to this
    /// node: `Some("")` is this node, `Some("/proxy/<key>")` a known peer.
    ///
    /// `None` means the owner cannot be resolved right now. A missing peer
    /// must never make a remote id point at the local catalog, or at a
    /// different peer with the same shortened name.
    pub fn media_owner_reference(&self, host: &str) -> (String, Option<String>) {
        if host.is_empty() || host == self.local_host || host == key_for(&self.local_host) {
            return (self.local_host.clone(), Some(String::new()));
        }
        for peer in &self.state.lock().peers {
            if host == peer.host || host == peer.key {
                return (peer.host.clone(), Some(format!("/proxy/{}", peer.key)));
            }
        }
        (host.to_string(), None)
    }

    fn update(&self, key: &str, change: impl FnOnce(&mut Peer)) {
        if let Some(peer) = self.state.lock().peers.iter_mut().find(|peer| peer.key == key) {
            change(peer);
        }
    }

    async fn fetch_list(
        &self,
        peer: &Peer,
        path: &str,
        query: &[(String, String)],
    ) -> Option<Vec<Value>> {
        let response = self
            .client
            .get(format!("{}{path}", peer.base_url))
            .query(query)
            .timeout(FETCH_TIMEOUT)
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        response.json::<Value>().await.ok().map(|items| match items {
            Value::Array(items) => items,
            _ => Vec::new(),
        })
    }

    /// Fetch a list endpoint from every peer and tag each item with the
    /// peer's host and proxy prefix. A peer that fails is marked offline and
    /// contributes nothing.
    pub async fn remote_items(&self, path: &str, params: &[(&str, String)]) -> Vec<Value> {
        let peers = self.peers().await;
        let mut query: Vec<(String, String)> = params
            .iter()
            .filter(|(key, _)| *key != "scope")
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect();
        query.push(("scope".to_string(), "local".to_string()));
        let fetched = join_all(peers.iter().map(|peer| self.fetch_list(peer, path, &query))).await;
        let mut all = Vec::new();
        for (peer, items) in peers.iter().zip(fetched) {
            let Some(items) = items else {
                self.update(&peer.key, |peer| peer.online = false);
                continue;
            };
            let prefix = format!("/proxy/{}", peer.key);
            let mut count = 0;
            for item in items {
                let Value::Object(mut item) = item else { continue };
                item.insert("host".to_string(), peer.host.clone().into());
                item.insert("proxy_prefix".to_string(), prefix.clone().into());
                if path == "/api/events" && item.get("recording_id").is_some_and(|id| !id.is_null())
                {
                    // An event and its clip may live on different nodes.
                    // Point the clip route at its owner as seen from here,
                    // including when this node is that owner. Peers from
                    // before `recording_host` kept clips beside their events.
                    let owner = item
                        .get("recording_host")
                        .and_then(Value::as_str)
                        .filter(|owner| !owner.is_empty())
                        .unwrap_or(&peer.host)
                        .to_string();
                    let (host, route) = self.media_owner_reference(&owner);
                    item.insert("recording_host".to_string(), host.into());
                    item.insert(
                        "recording_proxy_prefix".to_string(),
                        route.map_or(Value::Null, Value::from),
                    );
                }
                count += 1;
                all.push(Value::Object(item));
            }
            if path == "/api/cameras" {
                self.update(&peer.key, |peer| peer.camera_count = count);
            }
        }
        all
    }

    /// Fetch one JSON object from every peer, keyed by peer key. Peers that
    /// fail are simply absent.
    pub async fn remote_json(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> HashMap<String, Map<String, Value>> {
        let peers = self.peers().await;
        let mut query: Vec<(String, String)> = params
            .iter()
            .filter(|(key, _)| *key != "scope")
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect();
        query.push(("scope".to_string(), "local".to_string()));
        let fetch = |peer: &Peer| {
            let request = self
                .client
                .get(format!("{}{path}", peer.base_url))
                .query(&query)
                .timeout(FETCH_TIMEOUT);
            let key = peer.key.clone();
            async move {
                let response = request.send().await.ok()?.error_for_status().ok()?;
                match response.json::<Value>().await.ok()? {
                    Value::Object(data) => Some((key, data)),
                    _ => None,
                }
            }
        };
        join_all(peers.iter().map(fetch)).await.into_iter().flatten().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keys_are_the_first_label_made_url_safe() {
        assert_eq!(key_for("Cam-Pi.tail1234.ts.net"), "cam-pi");
        assert_eq!(key_for("garage cam"), "garage-cam");
        assert_eq!(key_for("127.0.0.1"), "127");
        assert_eq!(key_for(""), "peer");
    }

    #[test]
    fn only_tailcam_shaped_answers_are_peers() {
        let node_id = "0f7c1b9e-52a4-4d1b-9c3e-7a6f2e8d4b10";
        let system = json!({"version": "1.10.0", "host": "cam", "node_id": node_id,
                            "node_name": " Shed ", "node_roles": ["storage", "capture"]});
        let peer = peer_from_system("http://10.0.0.5:8088", &system, "hub").unwrap();
        assert_eq!((peer.key.as_str(), peer.host.as_str()), ("cam", "cam"));
        assert_eq!(peer.node_id.as_deref(), Some(node_id));
        assert_eq!(peer.node_name.as_deref(), Some("Shed"));
        assert_eq!(
            peer.node_roles.as_deref(),
            Some(&["capture".to_string(), "storage".to_string()][..])
        );
        // This node probing itself.
        assert!(peer_from_system("http://10.0.0.5:8088", &system, "cam").is_none());
        // Some other web app on port 8443.
        for other in [
            json!([1, 2]),
            json!({"status": "ok"}),
            json!({"version": 3}),
            json!({"version": "1", "host": 7}),
        ] {
            assert!(peer_from_system("http://10.0.0.5:8088", &other, "hub").is_none(), "{other}");
        }
        assert!(peer_from_system(
            "http://x",
            &json!({"version": "1", "host": "bad\u{7}name"}),
            "hub"
        )
        .is_none());
        assert!(peer_from_system("http://x", &json!({"version": "v".repeat(65)}), "hub").is_none());
    }

    #[test]
    fn a_peer_from_before_node_identity_has_none() {
        let peer =
            peer_from_system("http://10.0.0.5:8088/", &json!({"version": "1.4.0"}), "hub").unwrap();
        assert_eq!(peer.host, "10.0.0.5", "falls back to the URL's host");
        assert_eq!((peer.node_id, peer.node_name, peer.node_roles), (None, None, None));
        // Invalid advertised values are dropped, never guessed.
        let odd = json!({"version": "1.10.0", "host": "x", "node_id": "nope", "node_roles": ["capture", "root"]});
        let peer = peer_from_system("http://x", &odd, "hub").unwrap();
        assert_eq!((peer.node_id, peer.node_roles), (None, None));
    }

    async fn serve(app: axum::Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }

    fn cluster(urls: Vec<String>) -> ClusterService {
        ClusterService::new("hub".to_string(), Arc::new(move || urls.clone()))
    }

    #[tokio::test]
    async fn discovery_aggregation_and_owner_lookup() {
        use axum::routing::get;
        let cam = axum::Router::new()
            .route(
                "/api/system",
                get(|| async {
                    axum::Json(json!({"version": "1.10.0", "host": "cam.tail1.ts.net"}))
                }),
            )
            .route(
                "/api/cameras",
                get(|query: axum::extract::RawQuery| async move {
                    assert_eq!(query.0.as_deref(), Some("scope=local"));
                    axum::Json(json!([{"id": "/dev/video0", "host": "wrong"}, "junk"]))
                }),
            )
            .route(
                "/api/events",
                get(|| async {
                    axum::Json(json!([
                        {"id": 1, "recording_id": 5, "recording_host": "hub"},
                        {"id": 2, "recording_id": 6},
                        {"id": 3, "recording_id": null},
                        {"id": 4, "recording_id": 7, "recording_host": "elsewhere"},
                    ]))
                }),
            )
            .route("/api/storage", get(|| async { axum::Json(json!({"storage_enabled": false})) }));
        let cam_url = serve(cam).await;
        // One candidate answers, one refuses connections, one is listed twice.
        let cluster =
            cluster(vec![format!("{cam_url}/"), "http://127.0.0.1:9".to_string(), cam_url.clone()]);
        let peers = cluster.peers().await;
        assert_eq!(peers.len(), 1);
        assert_eq!((peers[0].key.as_str(), peers[0].base_url.as_str()), ("cam", cam_url.as_str()));
        assert_eq!(cluster.peer_base("cam").as_deref(), Some(cam_url.as_str()));
        assert_eq!(cluster.peer_base("ghost"), None);

        let cameras = cluster.remote_items("/api/cameras", &[]).await;
        assert_eq!(
            cameras,
            vec![
                json!({"id": "/dev/video0", "host": "cam.tail1.ts.net", "proxy_prefix": "/proxy/cam"})
            ]
        );
        assert_eq!(cluster.cached_peers()[0].camera_count, 1);

        let events = cluster.remote_items("/api/events", &[("limit", "5".to_string())]).await;
        // A clip this node holds for the peer: local route.
        assert_eq!(
            (&events[0]["recording_host"], &events[0]["recording_proxy_prefix"]),
            (&json!("hub"), &json!(""))
        );
        // An older peer keeps clips beside their events.
        assert_eq!(events[1]["recording_proxy_prefix"], json!("/proxy/cam"));
        assert!(events[2].get("recording_proxy_prefix").is_none());
        // An owner this node cannot resolve is never pointed somewhere else.
        assert_eq!(
            (&events[3]["recording_host"], &events[3]["recording_proxy_prefix"]),
            (&json!("elsewhere"), &Value::Null)
        );

        let storage = cluster.remote_json("/api/storage", &[]).await;
        assert_eq!(storage["cam"]["storage_enabled"], json!(false));
        // A list endpoint the peer does not have marks it offline.
        assert!(cluster.remote_items("/api/media", &[]).await.is_empty());
        assert!(!cluster.cached_peers()[0].online);

        assert_eq!(cluster.media_owner_reference(""), ("hub".to_string(), Some(String::new())));
        assert_eq!(
            cluster.media_owner_reference("cam"),
            ("cam.tail1.ts.net".to_string(), Some("/proxy/cam".to_string()))
        );
        assert_eq!(cluster.media_owner_reference("ghost"), ("ghost".to_string(), None));
    }

    #[tokio::test]
    async fn an_unreachable_peer_is_simply_absent() {
        let cluster = cluster(vec!["http://127.0.0.1:9".to_string()]);
        assert!(cluster.peers().await.is_empty());
        assert!(cluster.remote_items("/api/cameras", &[]).await.is_empty());
        assert!(cluster.remote_json("/api/storage", &[]).await.is_empty());
    }
}
