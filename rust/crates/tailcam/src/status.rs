//! `tailcam cameras` and `tailcam status`.

use std::io::Write;
use std::sync::Arc;

use serde_json::Value;
use tailcam_capture::enumerate;
use tailcam_capture::CameraDescriptor;
use tailcam_core::config::AppConfig;
use tailcam_core::paths::Paths;
use tailcam_fleet::TailscaleClient;

use crate::fleet::{self, Fleet};
use crate::term::{say, Cell, Paint, Style, Table};

pub const DISCOVERY_DISABLED: &str = "Local camera discovery disabled by node roles.";

pub fn captures(config: &AppConfig) -> bool {
    config.node.roles.iter().any(|role| role == "capture")
}

/// The cameras this node would capture: none unless it has the capture role.
pub fn local_cameras(config: &AppConfig) -> Vec<CameraDescriptor> {
    if captures(config) {
        enumerate::discover()
    } else {
        Vec::new()
    }
}

fn list_cameras(config: &AppConfig, out: &mut dyn Write) {
    if !captures(config) {
        say!(out, "{DISCOVERY_DISABLED}");
        return;
    }
    for camera in enumerate::discover() {
        say!(out, "{}\t{}\t{}", camera.id, camera.backend, camera.name);
    }
}

/// A field of a peer's camera as text; `?` when the peer did not send it.
fn field(camera: &Value, key: &str) -> String {
    match camera.get(key) {
        None => "?".to_string(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

/// The cameras table and, for a fleet of more than one, the nodes table.
pub fn fleet_tables(fleet: &Fleet, local: &[CameraDescriptor], style: Style) -> String {
    let mut sections = Vec::new();
    let mut cameras = Table::new("Cameras", &["Host", "Name", "Backend", "Status"]);
    for camera in local {
        cameras.row(vec![
            fleet.local_host.as_str().into(),
            camera.name.as_str().into(),
            camera.backend.as_str().into(),
            Cell::painted("local", Paint::Dim),
        ]);
    }
    for camera in &fleet.remote_cameras {
        let paint = match camera.get("status").and_then(Value::as_str) {
            Some("online") => Paint::Green,
            Some("degraded") => Paint::Yellow,
            _ => Paint::Red,
        };
        cameras.row(vec![
            field(camera, "host").into(),
            field(camera, "name").into(),
            field(camera, "backend").into(),
            Cell::painted(field(camera, "status"), paint),
        ]);
    }
    if cameras.is_empty() {
        sections.push(style.paint(Paint::Yellow, "No cameras detected."));
    } else {
        sections.push(cameras.render(style));
    }

    if fleet.nodes.len() > 1 {
        let mut nodes =
            Table::new("Tailnet nodes", &["Host", "Role", "Reachable", "Version", "Cameras"])
                .right_align(4);
        for node in &fleet.nodes {
            nodes.row(vec![
                node.host.as_str().into(),
                node.role.into(),
                if node.reachable {
                    Cell::painted("yes", Paint::Green)
                } else {
                    Cell::painted("no", Paint::Red)
                },
                match &node.version {
                    Some(version) => version.as_str().into(),
                    None => Cell::painted("?", Paint::Dim),
                },
                node.camera_count.to_string().into(),
            ]);
        }
        sections.push(nodes.render(style));
    }
    sections.join("\n")
}

/// `tailcam cameras`
pub fn cameras_command() -> Result<u8, String> {
    let config = AppConfig::load(Paths::from_env().config_file()).map_err(|err| err.to_string())?;
    list_cameras(&config, &mut std::io::stdout());
    Ok(0)
}

/// `tailcam status`
pub fn command() -> Result<u8, String> {
    let paths = Paths::from_env();
    paths.ensure_dirs().map_err(|err| format!("Could not create TailCam's directories: {err}"))?;
    let config = AppConfig::load(paths.config_file()).map_err(|err| err.to_string())?;
    let style = Style::for_stdout();
    let mut out = std::io::stdout();

    say!(out, "{}", style.paint(Paint::Bold, &format!("TailCam {}", tailcam_core::VERSION)));
    let local = local_cameras(&config);
    if !captures(&config) {
        say!(out, "{DISCOVERY_DISABLED}");
    }
    let tailscale = Arc::new(TailscaleClient::new());
    let fleet = fleet::gather(&config, tailscale.clone(), local.len());
    say!(out, "{}", fleet_tables(&fleet, &local, style));

    let status = tailscale.status();
    let state = if status.running {
        style.paint(Paint::Green, "running")
    } else if status.installed {
        style.paint(Paint::Yellow, "installed, stopped")
    } else {
        style.paint(Paint::Red, "not installed")
    };
    let port = config.server.port;
    let access = tailscale.access_url(port, status.running, config.tailscale.serve_port);
    say!(out, "\nTailscale: {state}");
    say!(out, "Local URL:  {}", style.paint(Paint::Cyan, &format!("http://localhost:{port}/")));
    say!(out, "Access URL: {}", style.paint(Paint::Cyan, &access));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::fleet::FleetNode;

    fn synthetic() -> CameraDescriptor {
        CameraDescriptor {
            id: "synthetic-0".to_string(),
            name: "Synthetic Camera".to_string(),
            backend: "synthetic".to_string(),
        }
    }

    fn node(host: &str, role: &'static str, reachable: bool, cameras: usize) -> FleetNode {
        FleetNode {
            host: host.to_string(),
            role,
            reachable,
            version: reachable.then(|| "1.10.0".to_string()),
            camera_count: cameras,
        }
    }

    #[test]
    fn a_single_node_shows_only_its_cameras() {
        let fleet = Fleet {
            local_host: "pyhost".to_string(),
            nodes: vec![node("pyhost", "local", true, 1)],
            remote_cameras: Vec::new(),
        };
        // What 1.10 prints for the same node.
        let expected = "\
\x20                    Cameras                      \n\
┏━━━━━━━━┳━━━━━━━━━━━━━━━━━━┳━━━━━━━━━━━┳━━━━━━━━┓\n\
┃ Host   ┃ Name             ┃ Backend   ┃ Status ┃\n\
┡━━━━━━━━╇━━━━━━━━━━━━━━━━━━╇━━━━━━━━━━━╇━━━━━━━━┩\n\
│ pyhost │ Synthetic Camera │ synthetic │ local  │\n\
└────────┴──────────────────┴───────────┴────────┘";
        assert_eq!(fleet_tables(&fleet, &[synthetic()], Style::PLAIN), expected);
    }

    #[test]
    fn a_fleet_lists_peer_cameras_and_every_node() {
        let fleet = Fleet {
            local_host: "hub".to_string(),
            nodes: vec![
                node("hub", "local", true, 0),
                node("cam.tail1.ts.net", "peer", true, 2),
                node("nas.tail1.ts.net", "peer", false, 0),
            ],
            remote_cameras: vec![
                json!({"host": "cam.tail1.ts.net", "name": "Porch", "backend": "v4l2", "status": "online"}),
                json!({"host": "cam.tail1.ts.net", "name": "Shed"}),
            ],
        };
        let text = fleet_tables(&fleet, &[], Style::PLAIN);
        assert!(text.contains("│ cam.tail1.ts.net │ Porch │ v4l2    │ online │"), "{text}");
        // A field the peer did not send is a question mark, never a guess.
        assert!(text.contains("│ cam.tail1.ts.net │ Shed  │ ?       │ ?      │"), "{text}");
        assert!(text.contains("Tailnet nodes"), "{text}");
        assert!(
            text.contains("│ hub              │ local │ yes       │ 1.10.0  │       0 │"),
            "{text}"
        );
        assert!(
            text.contains("│ nas.tail1.ts.net │ peer  │ no        │ ?       │       0 │"),
            "{text}"
        );
    }

    #[test]
    fn no_cameras_anywhere_is_said_in_words() {
        let fleet = Fleet {
            local_host: "hub".to_string(),
            nodes: vec![node("hub", "local", true, 0)],
            remote_cameras: Vec::new(),
        };
        assert_eq!(fleet_tables(&fleet, &[], Style::PLAIN), "No cameras detected.");
    }

    #[test]
    fn a_node_without_the_capture_role_lists_no_cameras() {
        let mut config = AppConfig::defaults("unused.toml");
        config.node.roles = vec!["storage".to_string()];
        let mut out = Vec::new();
        list_cameras(&config, &mut out);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Local camera discovery disabled by node roles.\n"
        );
        assert!(local_cameras(&config).is_empty());
    }
}
