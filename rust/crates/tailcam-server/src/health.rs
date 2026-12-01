//! Node health snapshots for the management API.
//!
//! Ported from `src/tailcam/management/health.py`.

use serde::Serialize;
use tailcam_core::hostinfo;

use crate::api::ApiError;
use crate::context::AppContext;

#[derive(Debug, Clone, Serialize)]
pub struct NodeIssue {
    pub code: &'static str,
    /// `info`, `warning` or `error`.
    pub severity: &'static str,
    pub summary: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NodeHealth {
    pub host: String,
    pub version: &'static str,
    pub platform: String,
    /// Kept for clients of 1.x, which ran on Python. Always empty.
    pub python_version: &'static str,
    pub uptime_seconds: f64,
    pub tailscale_installed: bool,
    pub tailscale_running: bool,
    pub tailscale_served: bool,
    pub access_url: String,
    pub local_url: String,
    pub camera_total: usize,
    pub camera_online: usize,
    pub camera_offline: usize,
    pub camera_degraded: usize,
    pub camera_recording: usize,
    pub media_bytes: i64,
    pub timelapse_bytes: i64,
    pub update_current: &'static str,
    pub update_latest: Option<String>,
    pub update_available: bool,
    pub ai_enabled: bool,
    pub ai_reachable: bool,
    pub ai_model: String,
    pub ai_model_present: bool,
    pub issues: Vec<NodeIssue>,
}

fn issue(code: &'static str, severity: &'static str, summary: impl Into<String>) -> NodeIssue {
    NodeIssue { code, severity, summary: summary.into(), detail: None }
}

pub fn snapshot(ctx: &AppContext) -> Result<NodeHealth, ApiError> {
    let mut issues = Vec::new();
    let tailscale = ctx.tailscale.status();
    let (port, ai_configured, ai_model) = {
        let config = ctx.config.read();
        (config.server.port, config.ai.enabled, config.ai.model.clone())
    };
    let cameras = crate::routes::cameras::counts(ctx);

    if cameras.offline > 0 {
        issues.push(issue(
            "camera.offline",
            "warning",
            format!("{} camera(s) offline", cameras.offline),
        ));
    }
    if cameras.degraded > 0 {
        issues.push(issue(
            "camera.degraded",
            "warning",
            format!("{} camera(s) degraded", cameras.degraded),
        ));
    }
    if tailscale.installed && !tailscale.running {
        issues.push(issue(
            "tailscale.stopped",
            "warning",
            "Tailscale is installed but not running",
        ));
    } else if !tailscale.installed {
        issues.push(issue("tailscale.missing", "info", "Tailscale is not installed"));
    } else if !tailscale.app_capabilities_supported {
        issues.push(NodeIssue {
            detail: Some(
                "Upgrade Tailscale to 1.92+ for tagged-node TailCam administration.".to_string(),
            ),
            ..issue(
                "tailscale.app_caps_unavailable",
                "warning",
                "Tailscale Serve application capabilities are unavailable",
            )
        });
    }

    let ai_enabled = ctx.has_role("analysis") && ai_configured;
    let (ai_reachable, ai_model_present) = (false, false);
    if ai_enabled && !ai_reachable {
        issues.push(NodeIssue {
            detail: Some("Check the configured analyzer endpoint on the Models page.".to_string()),
            ..issue("ai.unreachable", "warning", "Configured Ollama endpoint is not reachable")
        });
    } else if ai_enabled && !ai_model_present {
        issues.push(issue(
            "ai.model_missing",
            "warning",
            format!("Configured Ollama model is not available: {ai_model}"),
        ));
    }

    Ok(NodeHealth {
        host: ctx.local_host.clone(),
        version: tailcam_core::VERSION,
        platform: hostinfo::platform(),
        python_version: "",
        uptime_seconds: ctx.started.elapsed().as_secs_f64(),
        tailscale_installed: tailscale.installed,
        tailscale_running: tailscale.running,
        tailscale_served: ctx.served(),
        access_url: ctx.access_url(),
        local_url: format!("http://localhost:{port}/"),
        camera_total: cameras.total,
        camera_online: cameras.online,
        camera_offline: cameras.offline,
        camera_degraded: cameras.degraded,
        camera_recording: cameras.recording,
        media_bytes: ctx.store.total_media_bytes()?,
        timelapse_bytes: ctx.store.total_timelapse_bytes()?,
        update_current: tailcam_core::VERSION,
        update_latest: None,
        update_available: false,
        ai_enabled,
        ai_reachable,
        ai_model,
        ai_model_present,
        issues,
    })
}
