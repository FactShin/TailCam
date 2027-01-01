//! `tailcam doctor`: diagnostic checks (build, ffmpeg, cameras, Tailscale,
//! fleet).
//!
//! The 1.x command checked its Python runtime and its OpenCV import. A native
//! build has neither; in their place it reports the build itself and ffmpeg,
//! the one external program recording, clips and timelapse depend on. The
//! rest of the list, its order and its wording are unchanged.

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use tailcam_core::config::AppConfig;
use tailcam_core::paths::Paths;
use tailcam_core::{disk, hostinfo};
use tailcam_fleet::{TailscaleClient, TailscaleStatus};
use tailcam_media::ffmpeg;

use crate::fleet::{self, Fleet};
use crate::term::{bad, note, ok, py_float, say, Paint, Style};
use crate::{home_cmd, netsetup, probe, status};

fn host_line(style: Style, profile: &hostinfo::HostProfile) -> String {
    let model = if profile.model.is_empty() { "generic" } else { profile.model.as_str() };
    let kind = if profile.low_power { "low-power profile" } else { "standard profile" };
    let detail = format!(
        "{model} · {} GB RAM · {} CPU · {kind}",
        py_float(profile.total_ram_gb()),
        profile.cpu_count
    );
    ok(style, "Host", &detail)
}

/// Whether uvcvideo runs with its bandwidth fix, where that can be asked.
#[cfg(target_os = "linux")]
fn uvc_bandwidth_quirk_active() -> bool {
    tailcam_capture::v4l2::uvc_bandwidth_quirk_active()
}

#[cfg(not(target_os = "linux"))]
fn uvc_bandwidth_quirk_active() -> bool {
    false
}

fn ffmpeg_line(style: Style) -> String {
    match ffmpeg::path() {
        Some(path) => {
            let version = ffmpeg::version().unwrap_or_else(|| "unknown version".to_string());
            ok(style, "ffmpeg", &format!("{version} ({}) {}", ffmpeg::source(), path.display()))
        }
        None => bad(
            style,
            "ffmpeg",
            "not found — recording, motion clips and timelapse need it. Install ffmpeg, or \
             point TAILCAM_FFMPEG at one",
        ),
    }
}

/// What answered on the configured port, as `Some(HTTP status)`.
fn server_line(style: Style, port: u16, answer: Option<u16>) -> String {
    match answer {
        Some(200) => ok(style, "Server running", &format!("serving on http://localhost:{port}/")),
        Some(code) => bad(style, "Server running", &format!("port {port} returned HTTP {code}")),
        None => bad(
            style,
            "Server running",
            &format!("nothing on :{port} (start it: `tailcam install-service`)"),
        ),
    }
}

/// Whether the home network can reach this computer, and what the running
/// service says about HomeKit and Home Assistant.
fn home_lines(style: Style, config: &AppConfig, paths: &Paths, captures: bool) -> Vec<String> {
    let mut lines = Vec::new();
    let network = netsetup::check(config, paths);
    if !network.closed.is_empty() {
        lines.push(bad(style, "Home network access", &netsetup::closed_sentence(&network)));
    } else if !netsetup::needed_ports(config, paths).is_empty() {
        let detail =
            if network.firewall.is_empty() { "no firewall in the way" } else { &network.firewall };
        lines.push(ok(style, "Home network access", detail));
    }
    lines.extend(network.notes.iter().map(|text| note(style, text, "")));
    // HomeKit and Home Assistant: only the running service knows. When
    // nothing is running, that was said above.
    if let Some((homekit, link)) = home_cmd::integrations().filter(|_| captures) {
        lines.extend(integration_lines(style, &homekit, &link));
    }
    lines
}

fn integration_lines(
    style: Style,
    homekit: &serde_json::Value,
    link: &serde_json::Value,
) -> Vec<String> {
    let mut lines = Vec::new();
    let hinted = |hint: &str| style.paint(Paint::Dim, &format!("  {hint}"));
    let (good, line, hint) = home_cmd::homekit_summary(homekit);
    lines.push(if good { ok } else { bad }(style, "HomeKit", &line));
    if !hint.is_empty() {
        lines.push(hinted(&hint));
    }
    let (good, line, hint) = home_cmd::home_assistant_summary(link);
    let state = link.get("state").and_then(serde_json::Value::as_str).unwrap_or("");
    if good || !matches!(state, "found" | "not_found") {
        lines.push(if good { ok } else { bad }(style, "Home Assistant", &line));
    } else {
        // Nobody has to have one.
        lines.push(note(style, "Home Assistant", &line));
    }
    if !hint.is_empty() {
        lines.push(hinted(&hint));
    }
    lines
}

fn tailscale_line(style: Style, status: &TailscaleStatus) -> String {
    if status.running {
        let name = status.magic_dns.as_deref().or(status.ipv4.as_deref()).unwrap_or("");
        ok(style, "Tailscale running", name)
    } else if status.installed {
        bad(style, "Tailscale", "installed but not running (run `tailscale up`)")
    } else {
        bad(style, "Tailscale", "not installed")
    }
}

fn peers_line(style: Style, fleet: &Fleet) -> String {
    let peers: Vec<_> = fleet.nodes.iter().filter(|node| node.role == "peer").collect();
    if peers.is_empty() {
        return note(style, "No peer nodes discovered (single-host).", "");
    }
    let reachable = peers.iter().filter(|node| node.reachable).count();
    ok(style, "Tailnet peers", &format!("{reachable}/{} reachable", peers.len()))
}

/// `tailcam doctor`
pub fn command() -> Result<u8, String> {
    let paths = Paths::from_env();
    paths.ensure_dirs().map_err(|err| format!("Could not create TailCam's directories: {err}"))?;
    let config = AppConfig::load(paths.config_file()).map_err(|err| err.to_string())?;
    let style = Style::for_stdout();
    let mut out = std::io::stdout();
    let captures = status::captures(&config);

    let build = format!("{} · {}", tailcam_core::VERSION, hostinfo::platform());
    say!(out, "{}", ok(style, "TailCam", &build));
    let profile = hostinfo::profile();
    say!(out, "{}", host_line(style, profile));
    if profile.is_raspberry_pi && captures {
        if uvc_bandwidth_quirk_active() {
            say!(out, "{}", ok(style, "USB webcam bandwidth fix", "uvcvideo quirks=0x80 active"));
        } else {
            let fix = "not set — a second USB camera may refuse to stream. Run: \
                       echo 'options uvcvideo quirks=0x80' | sudo tee \
                       /etc/modprobe.d/tailcam-uvcvideo.conf && sudo reboot";
            say!(out, "{}", bad(style, "USB webcam bandwidth fix", fix));
        }
    }
    if !config.storage.node.is_empty() {
        let detail = format!("recordings/timelapses go to {}", config.storage.node);
        say!(out, "{}", ok(style, "Storage node", &detail));
    }
    if !config.detection.node.is_empty() {
        let detail = format!("object detection runs on {}", config.detection.node);
        say!(out, "{}", ok(style, "Detection node", &detail));
    }
    say!(out, "{}", ffmpeg_line(style));

    let cameras = status::local_cameras(&config);
    let real = cameras.iter().filter(|camera| camera.backend != "synthetic").count();
    if !captures {
        say!(out, "{}", ok(style, "Camera discovery skipped", "capture role disabled"));
    } else if real > 0 {
        say!(out, "{}", ok(style, "Cameras detected", &format!("{real} device(s)")));
    } else {
        say!(out, "{}", bad(style, "Cameras detected", "none (synthetic only)"));
        if cfg!(target_os = "macos") {
            let hint = "  macOS: if you see 'not authorized to capture video' above, grant \
                        camera access in\n  System Settings › Privacy & Security › Camera \
                        (enable Terminal, or the TailCam entry), then re-run.";
            say!(out, "{}", style.paint(Paint::Dim, hint));
        }
    }

    let data_dir = paths.data_dir().display().to_string();
    let writable = if disk::writable(paths.data_dir()) { ok } else { bad };
    say!(out, "{}", writable(style, "Data dir writable", &data_dir));
    say!(out, "{}", ok(style, "Config file", &paths.config_file().display().to_string()));

    // Is a server (the background service) actually serving on the configured port?
    let port = config.server.port;
    let answer = probe::block_on(probe::system_status(port, Duration::from_secs(2))).flatten();
    say!(out, "{}", server_line(style, port, answer));

    for line in home_lines(style, &config, &paths, captures) {
        say!(out, "{line}");
    }

    let tailscale = Arc::new(TailscaleClient::new());
    say!(out, "{}", tailscale_line(style, &tailscale.status()));
    let fleet = fleet::gather(&config, tailscale, cameras.len());
    say!(out, "{}", peers_line(style, &fleet));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::FleetNode;

    const PLAIN: Style = Style::PLAIN;

    #[test]
    fn the_host_line_reads_as_one_x_wrote_it() {
        let mut profile = hostinfo::HostProfile {
            total_ram_bytes: 16_868_675_584,
            cpu_count: 4,
            model: String::new(),
            is_raspberry_pi: false,
            low_power: false,
        };
        assert_eq!(
            host_line(PLAIN, &profile),
            "✓ Host  generic · 15.71 GB RAM · 4 CPU · standard profile"
        );
        profile.total_ram_bytes = 1024 * 1024 * 1024;
        profile.model = "Raspberry Pi 4 Model B Rev 1.5".to_string();
        profile.low_power = true;
        assert_eq!(
            host_line(PLAIN, &profile),
            "✓ Host  Raspberry Pi 4 Model B Rev 1.5 · 1.0 GB RAM · 4 CPU · low-power profile"
        );
    }

    #[test]
    fn the_server_check_tells_running_from_wrong_from_absent() {
        assert_eq!(
            server_line(PLAIN, 8088, Some(200)),
            "✓ Server running  serving on http://localhost:8088/"
        );
        assert_eq!(
            server_line(PLAIN, 8088, Some(404)),
            "✗ Server running  port 8088 returned HTTP 404"
        );
        assert_eq!(
            server_line(PLAIN, 8088, None),
            "✗ Server running  nothing on :8088 (start it: `tailcam install-service`)"
        );
    }

    #[test]
    fn tailscale_is_running_stopped_or_absent() {
        let mut status = TailscaleStatus::default();
        assert_eq!(tailscale_line(PLAIN, &status), "✗ Tailscale  not installed");
        status.installed = true;
        assert_eq!(
            tailscale_line(PLAIN, &status),
            "✗ Tailscale  installed but not running (run `tailscale up`)"
        );
        status.running = true;
        status.ipv4 = Some("100.64.0.5".to_string());
        assert_eq!(tailscale_line(PLAIN, &status), "✓ Tailscale running  100.64.0.5");
        status.magic_dns = Some("cam.tail1.ts.net".to_string());
        assert_eq!(tailscale_line(PLAIN, &status), "✓ Tailscale running  cam.tail1.ts.net");
    }

    #[test]
    fn peers_are_counted_by_reachability() {
        let node = |role, reachable| FleetNode {
            host: "x".to_string(),
            role,
            reachable,
            version: None,
            camera_count: 0,
        };
        let mut fleet = Fleet {
            local_host: "hub".to_string(),
            nodes: vec![node("local", true)],
            remote_cameras: Vec::new(),
        };
        assert_eq!(peers_line(PLAIN, &fleet), "· No peer nodes discovered (single-host).");
        fleet.nodes.extend([node("peer", true), node("peer", false)]);
        assert_eq!(peers_line(PLAIN, &fleet), "✓ Tailnet peers  1/2 reachable");
    }
}
