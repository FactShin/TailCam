//! Thin, timeout-guarded wrapper around the `tailscale` CLI.
//!
//! Ported from `src/tailcam/tailscale/client.py`. Every method degrades
//! gracefully when Tailscale is missing or not running, so the app stays
//! fully usable on a LAN.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tailcam_core::proc;

const TIMEOUT: Duration = Duration::from_secs(5);
/// Several pollers (dashboard system info, cluster refresh, integrations) ask
/// for status independently; a short cache means one `tailscale status`
/// process per window instead of one per caller.
const STATUS_TTL: Duration = Duration::from_secs(2);
pub const TAILCAM_APP_CAPABILITY: &str = "factshin.github.io/cap/tailcam";

/// Background services (launchd, systemd) run with a minimal `PATH` that
/// often excludes Homebrew and the Tailscale.app bundle, so a `PATH` lookup
/// fails there even when the CLI is installed. Check these too.
const KNOWN_BINARIES: &[&str] = &[
    "/opt/homebrew/bin/tailscale",
    "/usr/local/bin/tailscale",
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    "/usr/bin/tailscale",
    "/usr/sbin/tailscale",
    r"C:\Program Files\Tailscale\tailscale.exe",
    r"C:\Program Files (x86)\Tailscale\tailscale.exe",
];

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TailscaleStatus {
    pub installed: bool,
    pub running: bool,
    pub ipv4: Option<String>,
    /// For example `host.tailnet-name.ts.net`.
    pub magic_dns: Option<String>,
    pub app_capabilities_supported: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TailscalePeer {
    pub dns_name: String,
    pub ipv4: Option<String>,
    pub online: bool,
}

pub struct TailscaleClient {
    binary: Option<PathBuf>,
    app_capabilities: Mutex<Option<bool>>,
    status: Mutex<Option<(Instant, TailscaleStatus)>>,
}

impl Default for TailscaleClient {
    fn default() -> Self {
        Self::new()
    }
}

fn first_ipv4(node: &serde_json::Value) -> Option<String> {
    node.get("TailscaleIPs")?
        .as_array()?
        .iter()
        .filter_map(|ip| ip.as_str())
        .find(|ip| !ip.contains(':'))
        .map(str::to_string)
}

fn dns_name(node: &serde_json::Value) -> Option<String> {
    let name = node.get("DNSName")?.as_str()?.trim_end_matches('.');
    (!name.is_empty()).then(|| name.to_string())
}

/// What `tailscale status --json` says about this node.
pub fn parse_status(json: &str) -> Option<(bool, Option<String>, Option<String>)> {
    let data: serde_json::Value = serde_json::from_str(json).ok()?;
    let running = data.get("BackendState").and_then(|s| s.as_str()) == Some("Running");
    let this = data.get("Self").cloned().unwrap_or(serde_json::Value::Null);
    Some((running, first_ipv4(&this), dns_name(&this)))
}

/// The other devices in `tailscale status --json`.
pub fn parse_peers(json: &str) -> Vec<TailscalePeer> {
    let Ok(data) = serde_json::from_str::<serde_json::Value>(json) else { return Vec::new() };
    let Some(peers) = data.get("Peer").and_then(|p| p.as_object()) else { return Vec::new() };
    peers
        .values()
        .filter_map(|node| {
            Some(TailscalePeer {
                dns_name: dns_name(node)?,
                ipv4: first_ipv4(node),
                online: node.get("Online").and_then(|v| v.as_bool()).unwrap_or(false),
            })
        })
        .collect()
}

impl TailscaleClient {
    pub fn new() -> Self {
        let binary = proc::which("tailscale").or_else(|| {
            KNOWN_BINARIES.iter().map(PathBuf::from).find(|path| proc::is_executable(path))
        });
        Self { binary, app_capabilities: Mutex::new(None), status: Mutex::new(None) }
    }

    /// A client that behaves as if Tailscale is not installed.
    pub fn absent() -> Self {
        Self { binary: None, app_capabilities: Mutex::new(None), status: Mutex::new(None) }
    }

    /// A client for the CLI at `binary`, whatever `PATH` holds.
    pub fn at(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: Some(binary.into()),
            app_capabilities: Mutex::new(None),
            status: Mutex::new(None),
        }
    }

    fn run(&self, args: &[&str]) -> Option<proc::Output> {
        let binary = self.binary.as_ref()?;
        let out = proc::run(binary, args, TIMEOUT);
        if out.is_none() {
            tracing::debug!("tailscale {} failed or timed out", args.join(" "));
        }
        out
    }

    pub fn is_installed(&self) -> bool {
        self.binary.is_some()
    }

    pub fn status(&self) -> TailscaleStatus {
        if let Some((at, cached)) = self.status.lock().as_ref() {
            if at.elapsed() < STATUS_TTL {
                return cached.clone();
            }
        }
        let fresh = self.status_uncached();
        *self.status.lock() = Some((Instant::now(), fresh.clone()));
        fresh
    }

    fn status_uncached(&self) -> TailscaleStatus {
        if !self.is_installed() {
            return TailscaleStatus::default();
        }
        let stopped = TailscaleStatus { installed: true, ..Default::default() };
        let Some(out) = self.run(&["status", "--json"]) else { return stopped };
        if !out.success() || out.stdout.is_empty() {
            return stopped;
        }
        let Some((running, ipv4, magic_dns)) = parse_status(&out.stdout) else { return stopped };
        TailscaleStatus {
            installed: true,
            running,
            ipv4,
            magic_dns,
            app_capabilities_supported: self.app_capabilities_supported(),
        }
    }

    pub fn app_capabilities_supported(&self) -> bool {
        if let Some(known) = *self.app_capabilities.lock() {
            return known;
        }
        let supported = self
            .run(&["serve", "--help"])
            .map(|out| format!("{}\n{}", out.stdout, out.stderr).contains("--accept-app-caps"))
            .unwrap_or(false);
        *self.app_capabilities.lock() = Some(supported);
        supported
    }

    /// Online and offline tailnet peers (other devices), for discovery.
    pub fn peers(&self) -> Vec<TailscalePeer> {
        match self.run(&["status", "--json"]) {
            Some(out) if out.success() && !out.stdout.is_empty() => parse_peers(&out.stdout),
            _ => Vec::new(),
        }
    }

    /// Expose a local port over HTTPS within the tailnet (background).
    ///
    /// `https_port` is the tailnet-facing port. A non-443 port keeps TailCam
    /// off the root URL so it does not clobber another app served there.
    pub fn serve(&self, local_port: u16, https_port: u16) -> bool {
        let mut args = vec!["serve".to_string(), "--bg".to_string()];
        if self.app_capabilities_supported() {
            args.push(format!("--accept-app-caps={TAILCAM_APP_CAPABILITY}"));
        }
        args.push(format!("--https={https_port}"));
        args.push(format!("localhost:{local_port}"));
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        match self.run(&refs) {
            Some(out) if out.success() => true,
            Some(out) => {
                tracing::warn!("tailscale serve failed: {}", out.stderr.trim());
                false
            }
            None => false,
        }
    }

    /// Remove only TailCam's handler on `https_port`, leaving others intact.
    pub fn serve_off(&self, https_port: u16) -> bool {
        let port = https_port.to_string();
        self.run(&["serve", "--https", &port, "off"]).is_some_and(|out| out.success())
    }

    pub fn serve_reset(&self) -> bool {
        self.run(&["serve", "reset"]).is_some_and(|out| out.success())
    }

    pub fn access_url(&self, local_port: u16, served: bool, https_port: u16) -> String {
        let status = self.status();
        match (&status.magic_dns, &status.ipv4) {
            (Some(name), _) if served && https_port == 443 => format!("https://{name}/"),
            (Some(name), _) if served => format!("https://{name}:{https_port}/"),
            (_, Some(ip)) => format!("http://{ip}:{local_port}/"),
            _ => format!("http://localhost:{local_port}/"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS: &str = r#"{
        "BackendState": "Running",
        "Self": {"DNSName": "cam.tail1234.ts.net.", "TailscaleIPs": ["fd7a::1", "100.64.0.5"]},
        "Peer": {
            "a": {"DNSName": "pi.tail1234.ts.net.", "TailscaleIPs": ["100.64.0.9"], "Online": true},
            "b": {"DNSName": "", "Online": true},
            "c": {"DNSName": "nas.tail1234.ts.net.", "Online": false}
        }
    }"#;

    #[test]
    fn status_picks_the_ipv4_address_and_trims_the_dns_name() {
        let (running, ipv4, dns) = parse_status(STATUS).unwrap();
        assert!(running);
        assert_eq!(ipv4.as_deref(), Some("100.64.0.5"));
        assert_eq!(dns.as_deref(), Some("cam.tail1234.ts.net"));
        assert!(parse_status("not json").is_none());
        assert_eq!(parse_status("{}").unwrap(), (false, None, None));
    }

    #[test]
    fn peers_without_a_dns_name_are_skipped() {
        let peers = parse_peers(STATUS);
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0].dns_name, "pi.tail1234.ts.net");
        assert!(peers[0].online && !peers[1].online);
        assert_eq!(peers[1].ipv4, None);
    }

    #[test]
    fn without_tailscale_the_access_url_is_local() {
        let client = TailscaleClient::absent();
        assert_eq!(client.status(), TailscaleStatus::default());
        assert_eq!(client.access_url(8088, true, 8443), "http://localhost:8088/");
        assert!(!client.serve(8088, 8443));
        assert!(client.peers().is_empty());
    }
}
