//! A one-shot fleet snapshot for `status` and `doctor`.
//!
//! Ported from `src/tailcam/cluster/fleet.py`. Runs the same peer discovery
//! the server runs, once, so the commands can show every tailnet node,
//! whether each is reachable, its version and its camera count.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;
use tailcam_core::config::AppConfig;
use tailcam_fleet::{cluster, ClusterService, TailscaleClient};

use crate::probe;

#[derive(Debug, Clone, PartialEq)]
pub struct FleetNode {
    pub host: String,
    /// `local` or `peer`.
    pub role: &'static str,
    pub reachable: bool,
    pub version: Option<String>,
    pub camera_count: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Fleet {
    pub local_host: String,
    /// This node first, then its peers.
    pub nodes: Vec<FleetNode>,
    /// `/api/cameras` items from peers, each tagged with its `host`.
    pub remote_cameras: Vec<Value>,
}

/// The URLs worth probing: the configured list, `TAILCAM_PEERS`, and every
/// online device on the tailnet.
fn candidates(config: &AppConfig, tailscale: Arc<TailscaleClient>) -> cluster::Candidates {
    let mut urls = config.peers.static_peers.clone();
    urls.extend(cluster::env_static_peers());
    let (auto_discover, serve_port) = (config.peers.auto_discover, config.tailscale.serve_port);
    Arc::new(move || {
        let mut urls = urls.clone();
        if auto_discover {
            for peer in tailscale.peers().into_iter().filter(|peer| peer.online) {
                urls.push(format!("https://{}:{serve_port}", peer.dns_name));
            }
        }
        urls
    })
}

/// Combine what discovery found into the rows the commands print.
fn assemble(
    local_host: String,
    local_camera_count: usize,
    peers: Vec<cluster::Peer>,
    remote_cameras: Vec<Value>,
) -> Fleet {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for camera in &remote_cameras {
        *counts.entry(camera.get("host").and_then(Value::as_str).unwrap_or("?")).or_default() += 1;
    }
    let mut nodes = vec![FleetNode {
        host: local_host.clone(),
        role: "local",
        reachable: true,
        version: Some(tailcam_core::VERSION.to_string()),
        camera_count: local_camera_count,
    }];
    nodes.extend(peers.into_iter().map(|peer| FleetNode {
        camera_count: counts.get(peer.host.as_str()).copied().unwrap_or(0),
        host: peer.host,
        role: "peer",
        reachable: peer.online,
        version: peer.version,
    }));
    Fleet { local_host, nodes, remote_cameras }
}

/// Discover peers and ask each for its cameras. Anything that goes wrong
/// leaves a fleet of one: this node.
pub fn gather(
    config: &AppConfig,
    tailscale: Arc<TailscaleClient>,
    local_camera_count: usize,
) -> Fleet {
    let local_host = tailcam_fleet::resolve_local_host(&tailscale);
    let service = ClusterService::new(local_host.clone(), candidates(config, tailscale));
    let (peers, remote_cameras) = probe::block_on(async {
        service.peers().await;
        let cameras = service.remote_items("/api/cameras", &[]).await;
        // Read the peers after the camera fetch: a peer that answered the
        // probe but not the list has been marked unreachable by then.
        (service.cached_peers(), cameras)
    })
    .unwrap_or_default();
    assemble(local_host, local_camera_count, peers, remote_cameras)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn peer(host: &str, online: bool) -> cluster::Peer {
        cluster::Peer {
            key: cluster::key_for(host),
            host: host.to_string(),
            base_url: format!("https://{host}:8443"),
            online,
            version: online.then(|| "1.10.0".to_string()),
            camera_count: 0,
            node_id: None,
            node_name: None,
            node_roles: None,
        }
    }

    #[test]
    fn this_node_comes_first_and_cameras_are_counted_per_host() {
        let cameras = vec![
            json!({"id": "/dev/video0", "host": "cam.tail1.ts.net"}),
            json!({"id": "/dev/video2", "host": "cam.tail1.ts.net"}),
            json!({"id": "x"}),
        ];
        let fleet = assemble(
            "hub".to_string(),
            1,
            vec![peer("cam.tail1.ts.net", true), peer("nas.tail1.ts.net", false)],
            cameras,
        );
        let rows: Vec<_> = fleet
            .nodes
            .iter()
            .map(|node| (node.host.as_str(), node.role, node.reachable, node.camera_count))
            .collect();
        assert_eq!(
            rows,
            [
                ("hub", "local", true, 1),
                ("cam.tail1.ts.net", "peer", true, 2),
                ("nas.tail1.ts.net", "peer", false, 0),
            ]
        );
        assert_eq!(fleet.nodes[0].version.as_deref(), Some(tailcam_core::VERSION));
        assert_eq!(fleet.nodes[2].version, None);
        assert_eq!(fleet.remote_cameras.len(), 3);
    }

    #[test]
    fn with_no_peers_configured_the_fleet_is_this_node() {
        let mut config = AppConfig::defaults("unused.toml");
        config.peers.auto_discover = false;
        let fleet = gather(&config, Arc::new(TailscaleClient::absent()), 2);
        assert_eq!(fleet.nodes.len(), 1);
        assert_eq!((fleet.nodes[0].role, fleet.nodes[0].camera_count), ("local", 2));
        assert!(fleet.remote_cameras.is_empty());
    }
}
