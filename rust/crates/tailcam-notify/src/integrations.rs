//! Shared helpers for the home-automation integrations.
//!
//! Home Assistant (and HomeKit, which stays in the Python sidecar) reuse
//! TailCam's existing, unauthenticated streaming endpoints; Tailscale is the
//! security boundary:
//!
//! - live MJPEG : `GET /stream/<camera_id>.mjpg`
//! - snapshot   : `GET /stream/<camera_id>/snapshot.jpg`
//!
//! Ported from `src/tailcam/integrations/base.py`.

use std::collections::HashSet;
use std::net::UdpSocket;

/// One camera as the camera manager lists it: what an integration needs to
/// know about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraSummary {
    pub id: String,
    /// The display name; empty when the camera has none.
    pub name: String,
    /// Whether the camera's status is `online` right now.
    pub online: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraRef {
    pub id: String,
    pub name: String,
    /// Safe id for MQTT topics and object ids.
    pub slug: String,
}

/// A topic- and object-id-safe slug (lowercase, `a-z0-9_`).
pub fn slugify(value: &str) -> String {
    let mut slug = String::new();
    for c in value.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('_') {
            // A run of anything else becomes one underscore; none leads.
            slug.push('_');
        }
    }
    let slug = slug.trim_end_matches('_');
    if slug.is_empty() {
        "cam".to_string()
    } else {
        slug.to_string()
    }
}

/// Best-guess primary LAN IPv4 of this host (no packets are sent).
pub fn local_ip() -> String {
    let probe = || -> std::io::Result<String> {
        let socket = UdpSocket::bind(("0.0.0.0", 0))?;
        socket.connect(("8.8.8.8", 80))?;
        Ok(socket.local_addr()?.ip().to_string())
    };
    probe().unwrap_or_else(|_| "127.0.0.1".to_string())
}

/// Resolve the configured camera ids (empty = all) to [`CameraRef`]s,
/// preserving discovery order and de-duplicating slugs.
pub fn selected_cameras(cameras: &[CameraSummary], ids: &[String]) -> Vec<CameraRef> {
    let mut out = Vec::new();
    let mut used: HashSet<String> = HashSet::new();
    for camera in cameras {
        if !ids.is_empty() && !ids.contains(&camera.id) {
            continue;
        }
        let base = slugify(&camera.id);
        let mut slug = base.clone();
        let mut i = 2;
        while used.contains(&slug) {
            slug = format!("{base}_{i}");
            i += 1;
        }
        used.insert(slug.clone());
        let name = if camera.name.is_empty() { &camera.id } else { &camera.name };
        out.push(CameraRef { id: camera.id.clone(), name: name.clone(), slug });
    }
    out
}

/// `urllib.parse.quote(value, safe="/")`: slashes stay, so a Linux device
/// path keeps its shape in the URL.
fn quote(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-' | b'~' | b'/') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Base URL another machine (e.g. Home Assistant) should use to reach
/// TailCam: the Tailscale host, https when Tailscale Serve is active.
///
/// `served_access_url` is the URL the dashboard shows under "Access"
/// (`TailscaleClient::access_url(port, true, serve_port)`) while Tailscale
/// Serve is publishing this node, and `None` otherwise. Passing that same
/// URL keeps one source of truth for the served/HTTPS/port-443 rules.
pub fn public_base_url(served_access_url: Option<&str>, local_host: &str, port: u16) -> String {
    if let Some(url) = served_access_url {
        return url.trim_end_matches('/').to_string();
    }
    let host = if local_host.is_empty() { local_ip() } else { local_host.to_string() };
    format!("http://{host}:{port}")
}

pub fn mjpeg_url(base: &str, camera_id: &str) -> String {
    format!("{base}/stream/{}.mjpg", quote(camera_id))
}

pub fn snapshot_url(base: &str, camera_id: &str) -> String {
    format!("{base}/stream/{}/snapshot.jpg", quote(camera_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn camera(id: &str, name: &str) -> CameraSummary {
        CameraSummary { id: id.to_string(), name: name.to_string(), online: true }
    }

    #[test]
    fn slugify_matches_python() {
        assert_eq!(slugify("video0"), "video0");
        assert_eq!(slugify("/dev/video0"), "dev_video0");
        assert_eq!(slugify("Cam #1!"), "cam_1");
        // The rest are the Python function's answers for the same inputs.
        assert_eq!(slugify(""), "cam");
        assert_eq!(slugify("___"), "cam");
        assert_eq!(slugify("Café Été"), "caf_t");
        assert_eq!(slugify("A--B__c"), "a_b_c");
        assert_eq!(slugify("ÀÉ"), "cam");
        assert_eq!(slugify("synthetic-0"), "synthetic_0");
    }

    #[test]
    fn selected_cameras_keep_order_and_never_share_a_slug() {
        let cameras = [
            camera("/dev/video0", "Front Door"),
            camera("dev video0", ""),
            camera("dev-video0", "Third"),
            camera("synthetic-0", "Synthetic Camera"),
        ];
        let all = selected_cameras(&cameras, &[]);
        let listed: Vec<(&str, &str, &str)> =
            all.iter().map(|c| (c.id.as_str(), c.name.as_str(), c.slug.as_str())).collect();
        assert_eq!(
            listed,
            [
                ("/dev/video0", "Front Door", "dev_video0"),
                ("dev video0", "dev video0", "dev_video0_2"),
                ("dev-video0", "Third", "dev_video0_3"),
                ("synthetic-0", "Synthetic Camera", "synthetic_0"),
            ]
        );
        // A selection keeps discovery order, not the order it was asked in,
        // and numbers slugs among the selected cameras only.
        let some =
            selected_cameras(&cameras, &["synthetic-0".to_string(), "dev video0".to_string()]);
        let listed: Vec<(&str, &str)> =
            some.iter().map(|c| (c.id.as_str(), c.slug.as_str())).collect();
        assert_eq!(listed, [("dev video0", "dev_video0"), ("synthetic-0", "synthetic_0")]);
    }

    #[test]
    fn stream_urls_quote_everything_but_slashes() {
        // Paths as `urllib.parse.quote(camera_id, safe="/")` builds them.
        assert_eq!(
            mjpeg_url("http://h:8088", "/dev/video0"),
            "http://h:8088/stream//dev/video0.mjpg"
        );
        assert_eq!(
            snapshot_url("http://h:8088", "/dev/video0"),
            "http://h:8088/stream//dev/video0/snapshot.jpg"
        );
        assert_eq!(mjpeg_url("", "cam 0"), "/stream/cam%200.mjpg");
        assert_eq!(mjpeg_url("", "Café#1?"), "/stream/Caf%C3%A9%231%3F.mjpg");
        assert_eq!(mjpeg_url("", "a~b_c-d.e"), "/stream/a~b_c-d.e.mjpg");
        assert_eq!(mjpeg_url("", "x%y&z=1+2"), "/stream/x%25y%26z%3D1%2B2.mjpg");
    }

    #[test]
    fn public_base_url_prefers_the_served_address() {
        assert_eq!(
            public_base_url(Some("https://cam.tail1.ts.net:8443/"), "cam.tail1.ts.net", 8088),
            "https://cam.tail1.ts.net:8443"
        );
        assert_eq!(public_base_url(None, "cam.tail1.ts.net", 8088), "http://cam.tail1.ts.net:8088");
        // No name for this host: fall back to its LAN address.
        let guessed = public_base_url(None, "", 8088);
        let host = guessed.strip_prefix("http://").and_then(|rest| rest.strip_suffix(":8088"));
        assert!(host.is_some_and(|host| host.parse::<std::net::Ipv4Addr>().is_ok()), "{guessed}");
        assert!(local_ip().parse::<std::net::Ipv4Addr>().is_ok());
    }
}
