//! `/api/system`, the API schema, and the browser redirect on `/mcp`.

use std::sync::OnceLock;

use http::StatusCode;
use serde::Serialize;
use tailcam_core::hostinfo;

use crate::context::AppContext;
use crate::api::{bytes, json, redirect, ApiError, HandlerResult, Req};

#[derive(Serialize)]
pub struct SystemInfo {
    pub version: &'static str,
    pub host: String,
    pub tailscale_installed: bool,
    pub tailscale_running: bool,
    pub access_url: String,
    pub local_url: String,
    pub media_bytes: i64,
    pub hidden_count: usize,
    pub host_model: String,
    pub ram_gb: f64,
    pub cpu_count: usize,
    pub low_power: bool,
    pub node_id: String,
    pub node_name: String,
    /// Alphabetical here; `/api/v1/node/config` keeps the canonical order.
    pub node_roles: Vec<String>,
}

/// What a peer probes to discover this node, and what the dashboard polls.
pub fn info(ctx: &AppContext, _req: &Req) -> HandlerResult {
    let host = hostinfo::profile();
    let status = ctx.tailscale.status();
    let (port, hidden_count, node_name) = {
        let config = ctx.config.read();
        (config.server.port, config.cameras.hidden.len(), config.node.name.clone())
    };
    let mut node_roles = ctx.active_roles();
    node_roles.sort();
    Ok(json(&SystemInfo {
        version: tailcam_core::VERSION,
        host: ctx.local_host.clone(),
        tailscale_installed: status.installed,
        tailscale_running: status.running,
        access_url: ctx.access_url(),
        local_url: format!("http://localhost:{port}/"),
        media_bytes: ctx.store.total_media_bytes()? + ctx.store.total_timelapse_bytes()?,
        hidden_count,
        host_model: host.model.clone(),
        ram_gb: host.total_ram_gb(),
        cpu_count: host.cpu_count,
        low_power: host.low_power,
        node_id: ctx.node_id.clone(),
        node_name,
        node_roles,
    }))
}

/// The OpenAPI document this build is checked against, with its own version.
pub fn openapi(_ctx: &AppContext, _req: &Req) -> HandlerResult {
    static DOCUMENT: OnceLock<Vec<u8>> = OnceLock::new();
    let document = DOCUMENT.get_or_init(|| {
        let raw = include_str!("../../../../../contract/openapi.json");
        let mut value: serde_json::Value = serde_json::from_str(raw).unwrap_or_default();
        if let Some(info) = value.get_mut("info").and_then(|info| info.as_object_mut()) {
            info.insert("version".to_string(), tailcam_core::VERSION.into());
        }
        serde_json::to_vec(&value).unwrap_or_default()
    });
    Ok(bytes(StatusCode::OK, "application/json", document.clone()))
}

/// `/mcp` is the protocol endpoint; a person who types it into a browser
/// wants the page that documents it, which lives at `/agents`.
pub fn mcp_get(_ctx: &AppContext, req: &Req) -> HandlerResult {
    if req.header("accept").unwrap_or_default().contains("text/html") {
        return Ok(redirect(StatusCode::FOUND, "/agents"));
    }
    Err(ApiError::not_implemented("Agent access"))
}
