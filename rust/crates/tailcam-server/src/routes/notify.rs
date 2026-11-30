//! Notification and home-automation settings: `/api/notifications...` and
//! `/api/integrations...`.
//!
//! Ported from `src/tailcam/web/routes_api.py`.

use std::sync::Arc;

use http::StatusCode;
use serde_json::{json, Value};
use tailcam_core::config::HomeKitConfig;
use tailcam_notify::{
    camera_entries, camera_yaml, public_base_url, selected_cameras, MqttPublisher,
};

use crate::alerts::camera_summaries;
use crate::api::{json as reply, ApiError, HandlerResult, Req};
use crate::context::AppContext;
use crate::validate::{float, int, text, Fields, Problems};

// -- notifications ---------------------------------------------------------

fn notifications_status(ctx: &AppContext) -> Value {
    let config = ctx.config.read().notifications.clone();
    json!({
        "enabled": config.enabled,
        "discord_webhook": config.discord_webhook,
        "telegram_token": config.telegram_token,
        "telegram_chat_id": config.telegram_chat_id,
        "webhook_url": config.webhook_url,
        "notify_motion": config.notify_motion,
        "notify_camera_offline": config.notify_camera_offline,
        "notify_training": config.notify_training,
        "min_confidence": config.min_confidence,
        "labels": config.labels,
        "cooldown_seconds": config.cooldown_seconds,
        "channels": ctx.alerts.notifications.channels_configured(),
    })
}

/// Notification settings, and which channels are configured.
pub fn notifications(ctx: &AppContext, _req: &Req) -> HandlerResult {
    Ok(reply(&notifications_status(ctx)))
}

/// Change notification channels, triggers and filters. Only what is sent
/// changes; it is saved and in effect at once.
pub fn update_notifications(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    let enabled = body.opt_bool("enabled");
    let discord_webhook = body.opt_str("discord_webhook", text());
    let telegram_token = body.opt_str("telegram_token", text());
    let telegram_chat_id = body.opt_str("telegram_chat_id", text());
    let webhook_url = body.opt_str("webhook_url", text());
    let notify_motion = body.opt_bool("notify_motion");
    let notify_camera_offline = body.opt_bool("notify_camera_offline");
    let notify_training = body.opt_bool("notify_training");
    let min_confidence = body.opt_float("min_confidence", float());
    let labels = body.str_list("labels", true);
    let cooldown_seconds = body.opt_float("cooldown_seconds", float());
    problems.finish()?;
    {
        let mut config = ctx.config.write();
        let n = &mut config.notifications;
        // An explicit null is treated as "not sent". 1.x stored the null,
        // which then could not be written to the settings file.
        macro_rules! set {
            ($($field:ident),*) => {$(
                if let Some(value) = $field {
                    n.$field = value;
                }
            )*};
        }
        set!(
            enabled,
            discord_webhook,
            telegram_token,
            telegram_chat_id,
            webhook_url,
            notify_motion,
            notify_camera_offline,
            notify_training,
            min_confidence,
            labels,
            cooldown_seconds
        );
        config.save().map_err(ApiError::internal)?;
    }
    Ok(reply(&notifications_status(ctx)))
}

/// Send a test notification to every configured channel.
pub async fn test_notification(ctx: Arc<AppContext>, _req: Req) -> HandlerResult {
    let service = ctx.alerts.notifications.clone();
    let channels = service.channels_configured();
    if channels.is_empty() {
        return Err(ApiError::bad_request(
            "No channels configured — add Discord, Telegram, or a webhook.",
        ));
    }
    let failed = service.send_test().await.failed();
    if !failed.is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            format!("Test failed for: {}", failed.join(", ")),
        ));
    }
    Ok(reply(&json!({ "ok": true, "detail": format!("Test sent to {}", channels.join(", ")) })))
}

// -- Apple HomeKit ---------------------------------------------------------

/// Setup codes HomeKit refuses as too easy to guess.
const PIN_BLOCKLIST: [&str; 12] = [
    "12345678", "87654321", "00000000", "11111111", "22222222", "33333333", "44444444", "55555555",
    "66666666", "77777777", "88888888", "99999999",
];

/// A well-formed, non-trivial HomeKit setup code (`XXX-XX-XXX`).
fn valid_pin(pin: &str) -> bool {
    let bytes = pin.as_bytes();
    let shaped = bytes.len() == 10
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            3 | 6 => *byte == b'-',
            _ => byte.is_ascii_digit(),
        });
    shaped && !PIN_BLOCKLIST.contains(&pin.replace('-', "").as_str())
}

fn generate_pin() -> String {
    loop {
        let digits = format!("{:08}", rand::random::<u32>() % 100_000_000);
        let pin = format!("{}-{}-{}", &digits[0..3], &digits[3..5], &digits[5..8]);
        if valid_pin(&pin) {
            return pin;
        }
    }
}

fn homekit_status(ctx: &AppContext) -> Value {
    let config: HomeKitConfig = ctx.config.read().homekit.clone();
    let configured = config.ffmpeg.trim();
    let ffmpeg = if configured.is_empty() { "ffmpeg" } else { configured };
    let cameras: Vec<Value> = selected_cameras(&camera_summaries(&ctx.manager), &[])
        .into_iter()
        .map(|camera| json!({ "id": camera.id, "name": camera.name }))
        .collect();
    json!({
        "enabled": config.enabled,
        // The bridge itself is not part of this build yet; the settings are
        // kept so nothing is lost when it is.
        "available": false,
        "ffmpeg_present": tailcam_core::proc::which(ffmpeg).is_some()
            || tailcam_media::ffmpeg::available(),
        "running": false,
        "paired": false,
        "pin": if valid_pin(&config.pin) { config.pin.as_str() } else { "" },
        "setup_uri": null,
        "setup_qr": null,
        "bridge_name": config.bridge_name,
        "port": config.port,
        "error": if config.enabled { "The HomeKit bridge is not available in this build yet" } else { "" },
        "selected": config.cameras,
        "cameras": cameras,
    })
}

/// Switch on or configure the Apple HomeKit bridge.
pub fn update_homekit(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    let enabled = body.opt_bool("enabled");
    let bridge_name = body.opt_str("bridge_name", text());
    let port = body.opt_int("port", int().ge(1).le(65535));
    let cameras = body.str_list("cameras", true);
    let regenerate_pin = body.opt_bool("regenerate_pin");
    problems.finish()?;
    {
        let mut config = ctx.config.write();
        let homekit = &mut config.homekit;
        if regenerate_pin == Some(true) {
            homekit.pin = generate_pin();
        }
        if let Some(name) = bridge_name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
            homekit.bridge_name = name.to_string();
        }
        if let Some(port) = port {
            homekit.port = port as u16;
        }
        if let Some(cameras) = cameras {
            homekit.cameras = cameras;
        }
        if let Some(enabled) = enabled {
            homekit.enabled = enabled;
        }
        config.save().map_err(ApiError::internal)?;
    }
    Ok(reply(&homekit_status(ctx)))
}

/// Forget every paired controller so HomeKit can be paired from scratch.
pub fn reset_homekit(ctx: &AppContext, _req: &Req) -> HandlerResult {
    if let Err(error) = std::fs::remove_file(ctx.paths.config_dir().join("homekit.state")) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::debug!("HomeKit state unlink: {error}");
        }
    }
    Ok(reply(&homekit_status(ctx)))
}

// -- Home Assistant ----------------------------------------------------------

fn homeassistant_status(ctx: &AppContext) -> Value {
    let (config, port, serve_port) = {
        let config = ctx.config.read();
        (config.homeassistant.clone(), config.server.port, config.tailscale.serve_port)
    };
    let served = ctx.served().then(|| ctx.tailscale.access_url(port, true, serve_port));
    let base = public_base_url(served.as_deref(), &ctx.local_host, port);
    let cameras = selected_cameras(&camera_summaries(&ctx.manager), &[]);
    let entries = camera_entries(&base, &cameras);
    json!({
        "enabled": config.enabled,
        "mqtt_available": MqttPublisher::available(),
        "mqtt_configured": !config.mqtt_host.trim().is_empty(),
        "mqtt_connected": ctx.alerts.mqtt_connected(),
        "mqtt_host": config.mqtt_host,
        "mqtt_port": config.mqtt_port,
        "mqtt_username": config.mqtt_username,
        "mqtt_tls": config.mqtt_tls,
        "discovery_prefix": config.discovery_prefix,
        "node_id": config.node_id,
        "publish_motion": config.publish_motion,
        "publish_status": config.publish_status,
        "base_url": base,
        "yaml": camera_yaml(&entries),
        "cameras": entries,
    })
}

/// HomeKit and Home Assistant status, pairing details, and the camera
/// configuration ready to paste into Home Assistant.
pub fn integrations(ctx: &AppContext, _req: &Req) -> HandlerResult {
    Ok(reply(&json!({
        "homekit": homekit_status(ctx),
        "homeassistant": homeassistant_status(ctx),
    })))
}

/// Configure the Home Assistant integration and reconnect its MQTT publisher.
pub fn update_homeassistant(ctx: &AppContext, req: &Req) -> HandlerResult {
    // These become MQTT topic segments. Anything that is not a plain token is
    // refused, so a stray '/', '+' or '#' cannot quietly break discovery.
    const TOKEN: &str = "^[a-zA-Z0-9_-]+$";
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    let enabled = body.opt_bool("enabled");
    let mqtt_host = body.opt_str("mqtt_host", text());
    let mqtt_port = body.opt_int("mqtt_port", int().ge(1).le(65535));
    let mqtt_username = body.opt_str("mqtt_username", text());
    let mqtt_password = body.opt_str("mqtt_password", text());
    let mqtt_tls = body.opt_bool("mqtt_tls");
    let discovery_prefix = body.opt_str("discovery_prefix", text().pattern(TOKEN));
    let node_id = body.opt_str("node_id", text().pattern(TOKEN));
    let publish_motion = body.opt_bool("publish_motion");
    let publish_status = body.opt_bool("publish_status");
    problems.finish()?;
    {
        let mut config = ctx.config.write();
        let ha = &mut config.homeassistant;
        for (field, value) in [
            (&mut ha.mqtt_host, mqtt_host),
            (&mut ha.mqtt_username, mqtt_username),
            (&mut ha.mqtt_password, mqtt_password),
            (&mut ha.discovery_prefix, discovery_prefix),
            (&mut ha.node_id, node_id),
        ] {
            if let Some(value) = value {
                *field = value.trim().to_string();
            }
        }
        if let Some(port) = mqtt_port {
            ha.mqtt_port = port as u16;
        }
        if let Some(tls) = mqtt_tls {
            ha.mqtt_tls = tls;
        }
        if let Some(publish) = publish_motion {
            ha.publish_motion = publish;
        }
        if let Some(publish) = publish_status {
            ha.publish_status = publish;
        }
        if let Some(enabled) = enabled {
            ha.enabled = enabled;
        }
        config.save().map_err(ApiError::internal)?;
    }
    ctx.alerts.apply_homeassistant_config();
    Ok(reply(&homeassistant_status(ctx)))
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
