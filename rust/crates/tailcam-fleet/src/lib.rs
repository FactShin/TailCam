//! Fleet membership: this node's place on the tailnet and its peers.
//!
//! Ported from `src/tailcam/tailscale/` and `src/tailcam/cluster/`.

pub mod cluster;
pub mod tailscale;

pub use cluster::{ClusterService, Peer};
pub use tailscale::{TailscaleClient, TailscalePeer, TailscaleStatus, TAILCAM_APP_CAPABILITY};

/// This node's identity: the `TAILCAM_HOST` override, else its MagicDNS name,
/// else the machine hostname. Peers find each other by this value.
pub fn resolve_local_host(tailscale: &TailscaleClient) -> String {
    if let Some(name) = std::env::var("TAILCAM_HOST").ok().filter(|v| !v.is_empty()) {
        return name;
    }
    if let Some(name) = tailscale.status().magic_dns {
        return name;
    }
    hostname()
}

/// What this machine calls itself.
#[cfg(unix)]
pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|name| name.trim().to_string())
        .ok()
        .filter(|name| !name.is_empty())
        .or_else(|| {
            tailcam_core::proc::run("hostname", &[], std::time::Duration::from_secs(2))
                .map(|out| out.stdout.trim().to_string())
                .filter(|name| !name.is_empty())
        })
        .unwrap_or_else(|| "localhost".to_string())
}

/// What this machine calls itself.
#[cfg(not(unix))]
pub fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "localhost".to_string())
}
