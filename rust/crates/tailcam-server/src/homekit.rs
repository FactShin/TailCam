//! The Apple HomeKit bridge: what it should be, and keeping it that way.
//!
//! Ported from the `HomeKitBridge` class in
//! `src/tailcam/integrations/homekit.py`. The bridge itself runs in the
//! Python add-on (`tailcam_addon::HomeKit`); this is the server's side:
//! turning the settings and the camera list into a plan for it, starting
//! and stopping it as the settings change, and reporting on it.

use std::sync::Arc;

use serde_json::{json, Value};
use tailcam_addon::homekit::{stream_command, BridgeCamera, BridgePlan};
use tailcam_addon::HomeKit;
use tailcam_core::config::HomeKitConfig;
use tailcam_core::hostinfo;
use tailcam_notify::{local_ip, mjpeg_url, selected_cameras, snapshot_url};

use crate::alerts::camera_summaries;
use crate::context::AppContext;

/// Setup codes HomeKit refuses as too easy to guess.
const PIN_BLOCKLIST: [&str; 12] = [
    "12345678", "87654321", "00000000", "11111111", "22222222", "33333333", "44444444", "55555555",
    "66666666", "77777777", "88888888", "99999999",
];

/// A well-formed, non-trivial HomeKit setup code (`XXX-XX-XXX`).
pub fn valid_pin(pin: &str) -> bool {
    let bytes = pin.as_bytes();
    let shaped = bytes.len() == 10
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            3 | 6 => *byte == b'-',
            _ => byte.is_ascii_digit(),
        });
    shaped && !PIN_BLOCKLIST.contains(&pin.replace('-', "").as_str())
}

pub fn generate_pin() -> String {
    loop {
        let digits = format!("{:08}", rand::random::<u32>() % 100_000_000);
        let pin = format!("{}-{}-{}", &digits[0..3], &digits[3..5], &digits[5..8]);
        if valid_pin(&pin) {
            return pin;
        }
    }
}

/// The bridge's handle. Making it starts nothing.
fn bridge(ctx: &AppContext) -> Arc<HomeKit> {
    let made = ctx.alerts.homekit.get_or_init(|| {
        HomeKit::new(tailcam_addon::launcher(ctx.paths.clone(), true), ctx.paths.data_dir())
    });
    made.clone()
}

/// The configured ffmpeg if it can be found, else the one recordings and
/// timelapses use: a service rarely has a package manager's folder on its
/// path.
fn ffmpeg(config: &HomeKitConfig) -> String {
    let configured = match config.ffmpeg.trim() {
        "" => "ffmpeg",
        name => name,
    };
    if let Some(found) = tailcam_core::proc::which(configured) {
        return found.to_string_lossy().into_owned();
    }
    if configured != "ffmpeg" && std::path::Path::new(configured).is_file() {
        return configured.to_string();
    }
    match tailcam_media::ffmpeg::path() {
        Some(path) => path.to_string_lossy().into_owned(),
        None => configured.to_string(),
    }
}

fn ffmpeg_present(config: &HomeKitConfig) -> bool {
    let configured = match config.ffmpeg.trim() {
        "" => "ffmpeg",
        name => name,
    };
    tailcam_core::proc::which(configured).is_some() || tailcam_media::ffmpeg::available()
}

/// What the bridge should be right now. Makes and saves a setup code first
/// if there is no valid one.
fn plan(ctx: &AppContext) -> Result<BridgePlan, String> {
    let (config, port) = {
        let mut config = ctx.config.write();
        if !valid_pin(&config.homekit.pin) {
            config.homekit.pin = generate_pin();
            config.save().map_err(|err| err.to_string())?;
        }
        (config.homekit.clone(), config.server.port)
    };
    // The bridge reads this server's own streams over loopback.
    let base = format!("http://127.0.0.1:{port}");
    // A Home tile needs neither full rate nor full size; fewer, smaller
    // JPEGs keep the source and the transcode cheap. The camera's own
    // stream settings still cap both.
    let (fps, width) = if hostinfo::is_low_power() { (10, 960) } else { (15, 1280) };
    let ffmpeg = ffmpeg(&config);
    let cameras = selected_cameras(&camera_summaries(&ctx.manager), &config.cameras)
        .into_iter()
        .map(|camera| {
            let source = format!("{}?fps={fps}&w={width}", mjpeg_url(&base, &camera.id));
            BridgeCamera {
                name: camera.name,
                snapshot: snapshot_url(&base, &camera.id),
                stream_cmd: stream_command(
                    &source,
                    &ffmpeg,
                    hostinfo::x264_preset(),
                    hostinfo::encode_threads(),
                ),
            }
        })
        .collect();
    Ok(BridgePlan {
        port: config.port,
        pin: config.pin,
        bridge_name: config.bridge_name,
        persist_file: ctx.paths.config_dir().join("homekit.state"),
        address: local_ip(),
        cameras,
    })
}

/// Start, restart or stop the bridge to match the settings. Called at
/// startup and whenever the settings change. Blocks while the bridge starts.
pub fn apply(ctx: &AppContext) {
    let enabled = ctx.config.read().homekit.enabled && ctx.has_role("capture");
    if !enabled {
        if let Some(bridge) = ctx.alerts.homekit.get() {
            bridge.stop();
        }
        return;
    }
    let bridge = bridge(ctx);
    bridge.recheck();
    if !bridge.available() {
        // Nothing to run it with. The status says so, and what to do.
        bridge.stop();
        return;
    }
    match plan(ctx) {
        Ok(plan) => {
            let cameras = plan.cameras.len();
            let name = plan.bridge_name.clone();
            if bridge.start(plan).running {
                tracing::info!("HomeKit bridge '{name}' started with {cameras} camera(s)");
            }
        }
        Err(error) => tracing::warn!("HomeKit bridge not started: {error}"),
    }
}

/// Forget every paired controller, then run the bridge again if it is on.
pub fn reset_pairing(ctx: &AppContext) {
    if let Some(bridge) = ctx.alerts.homekit.get() {
        bridge.stop();
    }
    if let Err(error) = std::fs::remove_file(ctx.paths.config_dir().join("homekit.state")) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::debug!("HomeKit state unlink: {error}");
        }
    }
    apply(ctx);
}

/// Bring the bridge back if its process died. From the housekeeping loop.
pub fn keep_running(ctx: &AppContext) {
    if let Some(bridge) = ctx.alerts.homekit.get() {
        bridge.keep_running();
    }
}

pub fn shutdown(ctx: &AppContext) {
    if let Some(bridge) = ctx.alerts.homekit.get() {
        bridge.stop();
    }
}

/// The bridge as the Integrations page shows it.
pub fn status(ctx: &AppContext) -> Value {
    let config: HomeKitConfig = ctx.config.read().homekit.clone();
    let cameras: Vec<Value> = selected_cameras(&camera_summaries(&ctx.manager), &[])
        .into_iter()
        .map(|camera| json!({ "id": camera.id, "name": camera.name }))
        .collect();
    // Whether the library is there is asked even while HomeKit is off: the
    // dashboard only offers the switch when it is. The answer is remembered
    // for half a minute, and asking starts no bridge.
    let bridge = bridge(ctx);
    let available = bridge.available();
    if config.enabled && ctx.has_role("capture") && available && !bridge.wanted() {
        // The library has been installed since the bridge was last looked
        // at: start it now rather than at the next restart.
        apply(ctx);
    }
    let (running, error) = (bridge.status(), bridge.error());
    json!({
        "enabled": config.enabled,
        "available": available,
        "ffmpeg_present": ffmpeg_present(&config),
        "running": running.running,
        "paired": running.paired,
        "pin": if valid_pin(&config.pin) { config.pin.as_str() } else { "" },
        "setup_uri": running.setup_uri,
        "setup_qr": running.setup_qr,
        "bridge_name": config.bridge_name,
        "port": config.port,
        "error": error,
        "selected": config.cameras,
        "cameras": cameras,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_codes_must_be_well_formed_and_not_trivial() {
        assert!(valid_pin("031-45-154"));
        for bad in ["", "03145154", "031-45-15", "031-4a-154", "123-45-678", "000-00-000"] {
            assert!(!valid_pin(bad), "{bad}");
        }
        for _ in 0..50 {
            assert!(valid_pin(&generate_pin()));
        }
    }
}
