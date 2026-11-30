//! MCP tool definitions and handlers.
//!
//! Tools use stable lower_snake_case names. Each returns a [`ToolResult`]
//! with a short human `summary` and a machine `data` body; the server turns
//! that into MCP `content` + `structuredContent`. Failures are a
//! [`McpError`], which the server renders as an `isError` result with a
//! normalized error envelope.
//!
//! Authorization is declarative: every tool carries a `min_role` and a
//! `write` flag. The server filters `tools/list` by the caller's role and
//! audits writes. Confirmation rules live in the handlers (closest to the
//! dangerous action) and are master-switched by the `[mcp]` config.
//!
//! The handlers read free-form JSON the way the Python ones did (see
//! [`crate::py`]): a field that is missing prints as `None`, `x or default`
//! falls back on anything falsy, and a response of the wrong shape is an
//! internal error rather than a guess.

use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tailcam_fleet::cluster::key_for;

use crate::errors::{self, McpError, ToolError};
use crate::py::{self, NULL};
use crate::toolctx::{Role, ToolContext};
use crate::BoxFuture;

pub type Args = Map<String, Value>;
type Fields = Map<String, Value>;
type Outcome = Result<ToolResult, ToolError>;
type Handler = for<'a> fn(&'a ToolContext, &'a Args) -> BoxFuture<'a, Outcome>;

#[derive(Debug, Clone, PartialEq)]
pub struct ToolResult {
    pub summary: String,
    pub data: Value,
}

pub struct Tool {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    pub min_role: Role,
    pub write: bool,
    handler: Handler,
}

impl Tool {
    fn new(
        name: &'static str,
        title: &'static str,
        description: &'static str,
        input_schema: Value,
        handler: Handler,
    ) -> Self {
        Self {
            name,
            title,
            description,
            input_schema,
            min_role: Role::Viewer,
            write: false,
            handler,
        }
    }

    fn role(mut self, role: Role) -> Self {
        self.min_role = role;
        self
    }

    fn write(mut self) -> Self {
        self.write = true;
        self
    }

    /// Run the tool. Authorization is the server's job, not this method's.
    pub async fn call(&self, ctx: &ToolContext, args: &Args) -> Outcome {
        (self.handler)(ctx, args).await
    }
}

// --------------------------------------------------------------------------
// small helpers
// --------------------------------------------------------------------------
const MIB: f64 = 1024.0 * 1024.0;

fn done(summary: impl Into<String>, data: Value) -> Outcome {
    Ok(ToolResult { summary: summary.into(), data })
}

fn invalid(message: impl Into<String>) -> ToolError {
    McpError::new(errors::INVALID_REQUEST, message).into()
}

/// A node response the handler reads fields from.
fn dict(value: &Value) -> Result<&Fields, ToolError> {
    value
        .as_object()
        .ok_or_else(|| ToolError::internal("unexpected response from TailCam: expected an object"))
}

/// A node response the handler walks.
fn list(value: &Value) -> Result<&Vec<Value>, ToolError> {
    value
        .as_array()
        .ok_or_else(|| ToolError::internal("unexpected response from TailCam: expected a list"))
}

fn number(value: &Value) -> Result<f64, ToolError> {
    py::number(value)
        .ok_or_else(|| ToolError::internal("unexpected response from TailCam: expected a number"))
}

fn length(value: &Value) -> Result<usize, ToolError> {
    py::len_of(value)
        .ok_or_else(|| ToolError::internal("unexpected response from TailCam: expected a list"))
}

/// `fields.get(key)` printed: `None` when absent.
fn text(fields: &Fields, key: &str) -> String {
    py::str_of(py::get(fields, key))
}

/// `fields.get(key) or fallback` printed.
fn text_or(fields: &Fields, key: &str, fallback: &str) -> String {
    let value = py::get(fields, key);
    if py::truthy(value) {
        py::str_of(value)
    } else {
        fallback.to_string()
    }
}

/// `fields.get(key, default)` printed: the default only when the key is absent.
fn text_default(fields: &Fields, key: &str, default: &str) -> String {
    fields.get(key).map_or_else(|| default.to_string(), py::str_of)
}

fn flag(fields: &Fields, key: &str) -> bool {
    py::truthy(py::get(fields, key))
}

/// `args.get(key)`.
fn arg<'a>(args: &'a Args, key: &str) -> &'a Value {
    py::get(args, key)
}

/// `args.get("scope", "all")`.
fn scope_arg(args: &Args) -> Value {
    args.get("scope").cloned().unwrap_or_else(|| json!("all"))
}

fn event_thumbnail_url(prefix: &str, ident: &Value) -> String {
    format!("{prefix}/events/{}/thumbnail", py::str_of(ident))
}

fn media_url(prefix: &str, ident: &Value, thumb: bool) -> String {
    let leaf = if thumb { "thumbnail" } else { "file" };
    format!("{prefix}/media/{}/{leaf}", py::str_of(ident))
}

fn event_recording_url(event: &Fields) -> Option<String> {
    let recording_id = py::get(event, "recording_id");
    if recording_id.is_null() {
        return None;
    }
    let prefix = match py::get(event, "recording_proxy_prefix") {
        Value::Null => {
            if flag(event, "recording_host") {
                return None; // known owner cannot currently be resolved
            }
            // Legacy nodes do not send the additive clip route.
            text_default(event, "proxy_prefix", "")
        }
        prefix => py::str_of(prefix),
    };
    Some(media_url(&prefix, recording_id, false))
}

fn require_confirm(args: &Args, enabled: bool) -> Result<(), ToolError> {
    if enabled && arg(args, "confirm") != &Value::Bool(true) {
        return Err(McpError::new(
            errors::CONFIRMATION_REQUIRED,
            "This action changes state; resend with confirm=true.",
        )
        .into());
    }
    Ok(())
}

fn require_scope(args: &Args, expected: &str, enabled: bool) -> Result<(), ToolError> {
    if !enabled {
        return Ok(());
    }
    let got = match arg(args, "confirm_scope") {
        Value::String(scope) => scope.trim(),
        other if !py::truthy(other) => "",
        _ => return Err(ToolError::internal("confirm_scope must be a string")),
    };
    if got != expected {
        return Err(McpError::new(
            errors::CONFIRMATION_REQUIRED,
            format!("This action requires confirm_scope=\"{expected}\"."),
        )
        .into());
    }
    Ok(())
}

fn camera_line(camera: &Fields) -> String {
    let mut flags = Vec::new();
    if flag(camera, "recording") {
        flags.push("rec");
    }
    if flag(camera, "motion_enabled") {
        flags.push("motion");
    }
    let suffix = if flags.is_empty() { String::new() } else { format!(" [{}]", flags.join(",")) };
    format!(
        "- {} ({}) on {}: {}{suffix}",
        text(camera, "id"),
        text(camera, "name"),
        text_or(camera, "host", "local"),
        text(camera, "status"),
    )
}

/// The arguments among `keys` that were given and are not null, in that order.
fn present(args: &Args, keys: &[&str]) -> Fields {
    let mut body = Fields::new();
    for key in keys {
        if let Some(value) = args.get(*key).filter(|value| !value.is_null()) {
            body.insert(key.to_string(), value.clone());
        }
    }
    body
}

fn sorted_keys(fields: &Fields) -> Vec<&str> {
    let mut keys: Vec<&str> = fields.keys().map(String::as_str).collect();
    keys.sort_unstable();
    keys
}

/// An audit detail: `None` stays absent, anything else is recorded as text.
fn optional_text(value: &Value) -> Option<String> {
    (!value.is_null()).then(|| py::str_of(value))
}

// --------------------------------------------------------------------------
// read tools
// --------------------------------------------------------------------------
async fn get_system_status(ctx: &ToolContext, _args: &Args) -> Outcome {
    let system = ctx.client.system().await?;
    let info = dict(&system)?;
    let ts = if flag(info, "tailscale_running") { "running" } else { "stopped" };
    let mb = number(info.get("media_bytes").unwrap_or(&json!(0)))? / MIB;
    let summary = format!(
        "{} v{} · tailscale {ts} · {} MB media · access {}",
        text_default(info, "host", "node"),
        text(info, "version"),
        py::fixed(mb, 0),
        text_or(info, "access_url", "n/a"),
    );
    done(summary, json!({"ok": true, "system": system}))
}

async fn list_fleet_nodes(ctx: &ToolContext, _args: &Args) -> Outcome {
    let hosts = ctx.client.hosts().await?;
    let mut lines = Vec::new();
    for host in list(&hosts)? {
        let host = dict(host)?;
        lines.push(format!(
            "- {}: {} v{} ({}, {} cams)",
            text(host, "node_key"),
            text(host, "host"),
            text_or(host, "version", "?"),
            if flag(host, "online") { "online" } else { "offline" },
            text_default(host, "camera_count", "0"),
        ));
    }
    let summary = format!("{} node(s):\n{}", lines.len(), lines.join("\n"));
    done(summary, json!({"ok": true, "nodes": hosts}))
}

async fn get_node_health(ctx: &ToolContext, args: &Args) -> Outcome {
    let node_key = str_arg(args, "node_key")?;
    let health = ctx.client.node_health(node_key).await?;
    let info = dict(&health)?;
    let issues = info.get("issues").map(length).transpose()?.unwrap_or(0);
    let summary = format!(
        "{} v{}: {}/{} cameras online, {issues} issue(s)",
        text(info, "host"),
        text(info, "version"),
        text(info, "camera_online"),
        text(info, "camera_total"),
    );
    done(summary, json!({"ok": true, "health": health}))
}

async fn list_cameras(ctx: &ToolContext, args: &Args) -> Outcome {
    let mut cameras = ctx.client.cameras(&scope_arg(args)).await?;
    let node_key = arg(args, "node_key");
    if py::truthy(node_key) {
        let wanted = py::str_of(node_key);
        let mut kept = Vec::new();
        for camera in list(&cameras)? {
            let host = match py::get(dict(camera)?, "host") {
                Value::String(host) => host.as_str(),
                other if !py::truthy(other) => "",
                _ => return Err(ToolError::internal("camera host is not a string")),
            };
            if host.starts_with(&wanted) {
                kept.push(camera.clone());
            }
        }
        cameras = Value::Array(kept);
    }
    let mut lines = Vec::new();
    for camera in list(&cameras)? {
        lines.push(camera_line(dict(camera)?));
    }
    let summary = format!("{} camera(s):\n{}", lines.len(), lines.join("\n"));
    done(summary, json!({"ok": true, "cameras": cameras}))
}

/// Resolve a camera *fleet-wide*: (camera, proxy_prefix to reach its node).
///
/// list_cameras returns peer cameras with a `proxy_prefix`; acting on them
/// must go through the owning node's proxy or every call 404s locally. When
/// the same id exists on several nodes (index ids like "0"), the local one
/// wins. Unknown ids fall through to a direct local fetch so the standard
/// camera_unknown error shape is raised.
async fn find_camera(ctx: &ToolContext, camera_id: &str) -> Result<(Value, String), ToolError> {
    let cameras = ctx.client.cameras(&json!("all")).await.unwrap_or_else(|_| json!([]));
    let prefix_of = |camera: &Fields| text_or(camera, "proxy_prefix", "");
    let mut matches = Vec::new();
    for camera in list(&cameras)? {
        let camera = dict(camera)?;
        if text(camera, "id") == camera_id {
            matches.push(camera);
        }
    }
    // A stable sort: local ("") first.
    matches.sort_by_key(|camera| prefix_of(camera));
    if let Some(camera) = matches.first() {
        return Ok((Value::Object((*camera).clone()), prefix_of(camera)));
    }
    let camera = ctx.client.camera(camera_id, "").await?;
    let prefix = prefix_of(dict(&camera)?);
    Ok((camera, prefix))
}

async fn inspect_camera(ctx: &ToolContext, args: &Args) -> Outcome {
    let camera_id = str_arg(args, "camera_id")?;
    let (camera, prefix) = find_camera(ctx, camera_id).await?;
    let info = dict(&camera)?;
    let hints = json!({
        "snapshot_url": format!("{prefix}/stream/{camera_id}/snapshot.jpg"),
        "mjpeg_url": format!("{prefix}/stream/{camera_id}.mjpg"),
    });
    let err = if flag(info, "last_error") {
        format!(" · error: {}", text(info, "last_error"))
    } else {
        String::new()
    };
    let summary = format!(
        "{} ({}): {} {}x{}@{}fps{err}",
        text(info, "id"),
        text(info, "name"),
        text(info, "status"),
        text(info, "width"),
        text(info, "height"),
        text(info, "fps"),
    );
    done(summary, json!({"ok": true, "camera": camera, "stream_hints": hints}))
}

async fn list_recent_events(ctx: &ToolContext, args: &Args) -> Outcome {
    let limit = clamp(args.get("limit").unwrap_or(&json!(25)), 1, ctx.config.max_events);
    let mut events =
        ctx.client.events(limit, arg(args, "camera_id"), &scope_arg(args)).await?;
    let mut lines = Vec::new();
    let items = events
        .as_array_mut()
        .ok_or_else(|| ToolError::internal("unexpected response from TailCam: expected a list"))?;
    for event in items.iter_mut() {
        let event = event.as_object_mut().ok_or_else(|| {
            ToolError::internal("unexpected response from TailCam: expected an object")
        })?;
        if flag(event, "has_thumb") {
            let url =
                event_thumbnail_url(&text_default(event, "proxy_prefix", ""), py::get(event, "id"));
            event.insert("thumbnail_url".to_string(), json!(url));
        }
        if let Some(url) = event_recording_url(event) {
            event.insert("recording_url".to_string(), json!(url));
        }
        if lines.len() < 10 {
            lines.push(format!(
                "- #{} {}: {} ({})",
                text(event, "id"),
                text(event, "camera_id"),
                text_or(event, "label", "motion"),
                py::str_of(py::or(py::get(event, "confidence"), py::get(event, "peak_score"))),
            ));
        }
    }
    let summary = format!("{} event(s):\n{}", items.len(), lines.join("\n"));
    done(summary, json!({"ok": true, "events": events}))
}

async fn list_recent_media(ctx: &ToolContext, args: &Args) -> Outcome {
    let limit = clamp(args.get("limit").unwrap_or(&json!(25)), 1, ctx.config.max_media);
    let mut media = ctx
        .client
        .media(limit, arg(args, "camera_id"), arg(args, "media_type"), &scope_arg(args))
        .await?;
    let items = media
        .as_array_mut()
        .ok_or_else(|| ToolError::internal("unexpected response from TailCam: expected a list"))?;
    let mut total_bytes = 0.0;
    for item in items.iter_mut() {
        let item = item.as_object_mut().ok_or_else(|| {
            ToolError::internal("unexpected response from TailCam: expected an object")
        })?;
        let prefix = text_default(item, "proxy_prefix", "");
        let id = py::get(item, "id").clone();
        item.insert("file_url".to_string(), json!(media_url(&prefix, &id, false)));
        if flag(item, "has_thumbnail") {
            item.insert("thumbnail_url".to_string(), json!(media_url(&prefix, &id, true)));
        }
        total_bytes += number(item.get("size_bytes").unwrap_or(&json!(0)))?;
    }
    let summary =
        format!("{} item(s), {} MB total.", items.len(), py::fixed(total_bytes / MIB, 1));
    done(summary, json!({"ok": true, "media": media}))
}

async fn get_audit_log(ctx: &ToolContext, args: &Args) -> Outcome {
    let node_key = match args.get("node_key") {
        None => "local",
        Some(Value::String(key)) => key.as_str(),
        Some(_) => return Err(ToolError::internal("node_key must be a string")),
    };
    let limit = clamp(args.get("limit").unwrap_or(&json!(50)), 1, 500);
    let offset = clamp(args.get("offset").unwrap_or(&json!(0)), 0, 1_000_000);
    let records = ctx.client.node_audit(node_key, limit, offset).await?;
    let entries = list(&records)?;
    let mut lines = Vec::new();
    for record in entries.iter().take(15) {
        let record = dict(record)?;
        lines.push(format!(
            "- {} by {} -> {} ({})",
            text(record, "action"),
            text(record, "actor"),
            text(record, "result"),
            text(record, "target"),
        ));
    }
    let summary = format!("{} audit record(s):\n{}", entries.len(), lines.join("\n"));
    done(summary, json!({"ok": true, "audit": records}))
}

async fn get_ai_status(ctx: &ToolContext, _args: &Args) -> Outcome {
    let ai = ctx.client.ai().await?;
    let training = ctx.client.training().await?;
    let (ai_info, training_info) = (dict(&ai)?, dict(&training)?);
    let summary = format!(
        "AI {} ({}), model {} {}; training engine {}",
        if flag(ai_info, "enabled") { "enabled" } else { "disabled" },
        if flag(ai_info, "reachable") { "reachable" } else { "unreachable" },
        text(ai_info, "model"),
        if flag(ai_info, "model_present") { "present" } else { "missing" },
        if flag(training_info, "engine_available") { "available" } else { "unavailable" },
    );
    done(summary, json!({"ok": true, "ai": ai, "training": training}))
}

// --------------------------------------------------------------------------
// camera action tools
// --------------------------------------------------------------------------
async fn capture_snapshot(ctx: &ToolContext, args: &Args) -> Outcome {
    let camera_id = str_arg(args, "camera_id")?;
    let (_camera, prefix) = find_camera(ctx, camera_id).await?;
    let result = ctx.client.snapshot(camera_id, &prefix).await?;
    let media_id = py::get(dict(&result)?, "media_id").clone();
    let file_url = if py::truthy(&media_id) {
        json!(media_url(&prefix, &media_id, false))
    } else {
        Value::Null
    };
    let data = json!({
        "ok": true,
        "media_id": media_id,
        "file_url": file_url,
        "camera_id": camera_id,
    });
    let shown = py::str_of(&media_id);
    ctx.record_action(
        "capture_snapshot",
        camera_id,
        "success",
        Some(&format!("snapshot media #{shown}")),
        None,
    )
    .await;
    done(format!("Captured snapshot media #{shown} from {camera_id}."), data)
}

async fn start_recording(ctx: &ToolContext, args: &Args) -> Outcome {
    let camera_id = str_arg(args, "camera_id")?;
    let (_camera, prefix) = find_camera(ctx, camera_id).await?;
    ctx.client.start_recording(camera_id, &prefix).await?;
    ctx.record_action("start_recording", camera_id, "success", None, None).await;
    done(
        format!("Recording started on {camera_id}."),
        json!({"ok": true, "camera_id": camera_id}),
    )
}

async fn stop_recording(ctx: &ToolContext, args: &Args) -> Outcome {
    let camera_id = str_arg(args, "camera_id")?;
    let (_camera, prefix) = find_camera(ctx, camera_id).await?;
    let result = ctx.client.stop_recording(camera_id, &prefix).await?;
    let media_id = py::get(dict(&result)?, "media_id").clone();
    let shown = py::str_of(&media_id);
    ctx.record_action(
        "stop_recording",
        camera_id,
        "success",
        Some(&format!("recording media #{shown}")),
        None,
    )
    .await;
    done(
        format!("Recording stopped on {camera_id} (media #{shown})."),
        json!({"ok": true, "camera_id": camera_id, "media_id": media_id}),
    )
}

async fn set_motion_detection(ctx: &ToolContext, args: &Args) -> Outcome {
    let camera_id = str_arg(args, "camera_id")?;
    let enabled = bool_arg(args, "enabled")?;
    let (_camera, prefix) = find_camera(ctx, camera_id).await?;
    let camera =
        ctx.client.update_camera(camera_id, &json!({"motion_enabled": enabled}), &prefix).await?;
    ctx.record_action(
        "set_motion_detection",
        camera_id,
        "success",
        None,
        Some(json!({"enabled": enabled})),
    )
    .await;
    let state = if enabled { "enabled" } else { "disabled" };
    done(
        format!("Motion detection {state} on {camera_id}."),
        json!({"ok": true, "camera": camera}),
    )
}

async fn update_camera_settings(ctx: &ToolContext, args: &Args) -> Outcome {
    let camera_id = str_arg(args, "camera_id")?;
    let body = present(args, &["name", "properties", "transform"]);
    if body.is_empty() {
        return Err(invalid("Provide at least one of name, properties, transform."));
    }
    let (_camera, prefix) = find_camera(ctx, camera_id).await?;
    let fields = sorted_keys(&body);
    let camera =
        ctx.client.update_camera(camera_id, &Value::Object(body.clone()), &prefix).await?;
    ctx.record_action(
        "update_camera_settings",
        camera_id,
        "success",
        None,
        Some(json!({"fields": fields})),
    )
    .await;
    done(
        format!("Updated {} on {camera_id}.", py::repr_strs(&fields)),
        json!({"ok": true, "camera": camera}),
    )
}

async fn restart_camera(ctx: &ToolContext, args: &Args) -> Outcome {
    let camera_id = str_arg(args, "camera_id")?;
    require_confirm(args, ctx.config.require_confirm_for_writes)?;
    let (_camera, prefix) = find_camera(ctx, camera_id).await?;
    ctx.client.restart_camera(camera_id, &prefix).await?;
    ctx.record_action("restart_camera", camera_id, "success", None, None).await;
    done(format!("Restarted camera {camera_id}."), json!({"ok": true, "camera_id": camera_id}))
}

// --------------------------------------------------------------------------
// node / fleet action tools
// --------------------------------------------------------------------------
async fn reload_node(ctx: &ToolContext, args: &Args) -> Outcome {
    let node_key = str_arg(args, "node_key")?;
    require_scope(
        args,
        &format!("reload:{node_key}"),
        ctx.config.require_confirm_for_fleet_writes,
    )?;
    let result = ctx.client.reload_node(node_key).await?;
    let fields = dict(&result)?;
    let detail = py::get(fields, "detail");
    ctx.record_action(
        "reload_node",
        node_key,
        &text_default(fields, "result", "success"),
        optional_text(detail).as_deref(),
        None,
    )
    .await;
    // `{"ok": True, **result}`: the node's own keys follow, and win.
    let mut data = Fields::new();
    data.insert("ok".to_string(), json!(true));
    data.extend(fields.iter().map(|(key, value)| (key.clone(), value.clone())));
    done(format!("Reloaded node {node_key}: {}", py::str_of(detail)), Value::Object(data))
}

async fn reload_fleet_nodes(ctx: &ToolContext, args: &Args) -> Outcome {
    let node_keys = match args.get("node_keys") {
        Some(Value::Array(keys)) if !keys.is_empty() => keys,
        _ => return Err(invalid("node_keys must be a non-empty list.")),
    };
    require_scope(
        args,
        &format!("reload:fleet:{}", node_keys.len()),
        ctx.config.require_confirm_for_fleet_writes,
    )?;
    let continue_on_error = py::truthy(arg(args, "continue_on_error"));
    let mut results = Vec::new();
    let mut succeeded = 0;
    for node_key in node_keys {
        let target = py::str_of(node_key);
        match ctx.client.reload_node(&target).await {
            Ok(response) => {
                let detail = py::get(dict(&response)?, "detail").clone();
                results.push(json!({"node_key": node_key, "result": "success", "detail": detail}));
                ctx.record_action("reload_node", &target, "success", None, None).await;
                succeeded += 1;
            }
            Err(error) => {
                results.push(json!({
                    "node_key": node_key,
                    "result": "failure",
                    "error": error.to_payload(),
                }));
                ctx.record_action("reload_node", &target, "failure", Some(&error.message), None)
                    .await;
                if !continue_on_error {
                    break;
                }
            }
        }
    }
    done(
        format!("Reloaded {succeeded}/{} node(s).", node_keys.len()),
        json!({"ok": succeeded == node_keys.len(), "results": results}),
    )
}

/// Numeric-aware ordering ("0.10.0" > "0.9.0"); non-numeric parts sort low.
fn version_key(version: &str) -> Vec<i128> {
    version
        .split(['.', '+', '-'])
        .map(|part| {
            if !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()) {
                part.parse().unwrap_or(i128::MAX)
            } else {
                -1
            }
        })
        .collect()
}

async fn check_fleet_version_drift(ctx: &ToolContext, _args: &Args) -> Outcome {
    let hosts = ctx.client.hosts().await?;
    let update = ctx.client.update_info().await.unwrap_or_else(|_| json!({}));
    let hosts = list(&hosts)?;
    let mut versions: Vec<String> = Vec::new();
    for host in hosts {
        let version = py::get(dict(host)?, "version");
        if py::truthy(version) && !versions.contains(&py::str_of(version)) {
            versions.push(py::str_of(version));
        }
    }
    versions.sort_by_cached_key(|version| version_key(version));
    let newest = versions.last().map_or(Value::Null, |version| json!(version));
    let update = dict(&update)?;
    let latest = py::or(py::get(update, "latest"), &newest).clone();
    let mut drift = Vec::new();
    for host in hosts {
        let host = dict(host)?;
        let version = py::get(host, "version");
        if py::truthy(version) && !py::eq(version, &latest) {
            drift.push(json!({
                "node_key": py::get(host, "node_key"),
                "host": py::get(host, "host"),
                "version": version,
            }));
        }
    }
    let shown = if py::truthy(&latest) { py::str_of(&latest) } else { "?".to_string() };
    let summary = if drift.is_empty() {
        format!("All {} node(s) on {shown}.", hosts.len())
    } else {
        format!("{} of {} node(s) behind {shown}.", drift.len(), hosts.len())
    };
    done(
        summary,
        json!({
            "ok": true,
            "latest": latest,
            "update_available": update.get("available").unwrap_or(&json!(false)),
            "drift": drift,
            "versions": versions,
        }),
    )
}

async fn prepare_fleet_admin_plan(ctx: &ToolContext, args: &Args) -> Outcome {
    let goal = str_arg(args, "goal")?;
    let hosts = ctx.client.hosts().await?;
    let node_filter = arg(args, "node_filter");
    let mut keys = Vec::new();
    for host in list(&hosts)? {
        let host = dict(host)?;
        let node_key = py::get(host, "node_key");
        if !py::truthy(node_filter)
            || py::eq(node_filter, node_key)
            || py::eq(node_filter, py::get(host, "host"))
        {
            keys.push(node_key.clone());
        }
    }
    let steps: Vec<Value> = keys
        .iter()
        .map(|key| {
            json!({
                "tool": "reload_node",
                "node_key": key,
                "confirm_scope": format!("reload:{}", py::str_of(key)),
                "audited": true,
            })
        })
        .collect();
    let fleet_step = json!({
        "tool": "reload_fleet_nodes",
        "node_keys": keys,
        "confirm_scope": format!("reload:fleet:{}", keys.len()),
        "audited": true,
    });
    let summary = format!(
        "Plan for goal '{goal}': {} target node(s). \
         No changes made — supply the listed confirm strings to execute.",
        keys.len()
    );
    done(
        summary,
        json!({
            "ok": true,
            "goal": goal,
            "targets": keys,
            "per_node_steps": steps,
            "fleet_step": fleet_step,
        }),
    )
}

// --------------------------------------------------------------------------
// ai / training tools
// --------------------------------------------------------------------------
async fn set_ai_config(ctx: &ToolContext, args: &Args) -> Outcome {
    require_confirm(args, ctx.config.require_confirm_for_writes)?;
    let body = present(args, &["enabled", "model", "base_url"]);
    if body.is_empty() {
        return Err(invalid("Provide enabled, model, or base_url."));
    }
    let fields = sorted_keys(&body);
    let ai = ctx.client.update_ai(&Value::Object(body.clone())).await?;
    ctx.record_action("set_ai_config", "ai", "success", None, Some(json!({"fields": fields})))
        .await;
    done(
        format!("AI config updated ({}).", py::repr_strs(&fields)),
        json!({"ok": true, "ai": ai}),
    )
}

async fn test_ai_connection(ctx: &ToolContext, _args: &Args) -> Outcome {
    let ai = ctx.client.ai().await?;
    let info = dict(&ai)?;
    let summary = format!(
        "AI {} at {}; model {} {}.",
        if flag(info, "reachable") { "reachable" } else { "unreachable" },
        text(info, "base_url"),
        text(info, "model"),
        if flag(info, "model_present") { "present" } else { "missing" },
    );
    done(summary, json!({"ok": true, "ai": ai}))
}

async fn set_training_collection(ctx: &ToolContext, args: &Args) -> Outcome {
    let body =
        present(args, &["enabled", "interval_seconds", "auto_label", "active_dataset_id"]);
    if body.is_empty() {
        return Err(invalid("Provide at least one collection field."));
    }
    let fields = sorted_keys(&body);
    let training = ctx.client.update_collection(&Value::Object(body.clone())).await?;
    ctx.record_action(
        "set_training_collection",
        "training",
        "success",
        None,
        Some(json!({"fields": fields})),
    )
    .await;
    done("Training collection updated.", json!({"ok": true, "training": training}))
}

async fn list_training_datasets(ctx: &ToolContext, _args: &Args) -> Outcome {
    let datasets = ctx.client.datasets().await?;
    let mut lines = Vec::new();
    for dataset in list(&datasets)? {
        let dataset = dict(dataset)?;
        lines.push(format!(
            "- #{} {} ({}): {} samples",
            text(dataset, "id"),
            text(dataset, "name"),
            text(dataset, "task"),
            text(dataset, "sample_count"),
        ));
    }
    let summary = format!("{} dataset(s):\n{}", lines.len(), lines.join("\n"));
    done(summary, json!({"ok": true, "datasets": datasets}))
}

async fn import_events_to_dataset(ctx: &ToolContext, args: &Args) -> Outcome {
    require_confirm(args, ctx.config.require_confirm_for_writes)?;
    let dataset_id = int_arg(args, "dataset_id")?;
    let dataset = ctx.client.import_events(dataset_id).await?;
    let info = dict(&dataset)?;
    ctx.record_action(
        "import_events_to_dataset",
        &format!("dataset:{dataset_id}"),
        "success",
        None,
        Some(json!({"sample_count": py::get(info, "sample_count")})),
    )
    .await;
    done(
        format!(
            "Imported events into dataset #{dataset_id} (now {} samples).",
            text(info, "sample_count")
        ),
        json!({"ok": true, "dataset": dataset}),
    )
}

// --------------------------------------------------------------------------
// ollama model management
// --------------------------------------------------------------------------
async fn list_ollama_models(ctx: &ToolContext, _args: &Args) -> Outcome {
    let info = ctx.client.ollama_models().await?;
    let fields = dict(&info)?;
    let installed = fields.get("installed").map(length).transpose()?.unwrap_or(0);
    let summary = format!(
        "Ollama {} at {}: {installed} model(s) installed; active analyzer model is {}.",
        if flag(fields, "reachable") { "reachable" } else { "unreachable" },
        text(fields, "base_url"),
        text(fields, "active_model"),
    );
    done(summary, json!({"ok": true, "ollama": info}))
}

async fn pull_ollama_model(ctx: &ToolContext, args: &Args) -> Outcome {
    require_confirm(args, ctx.config.require_confirm_for_writes)?;
    let model = str_arg(args, "model")?;
    let status = ctx.client.pull_ollama_model(model).await?;
    ctx.record_action("pull_ollama_model", model, "success", None, None).await;
    done(
        format!(
            "Started downloading '{model}' into Ollama (runs in the background; \
             check list_ollama_models or get_ai_status to confirm it's installed)."
        ),
        json!({"ok": true, "pull": status}),
    )
}

async fn load_ollama_model(ctx: &ToolContext, args: &Args) -> Outcome {
    let model = str_arg(args, "model")?;
    let ai = ctx.client.load_ollama_model(model).await?;
    ctx.record_action("load_ollama_model", model, "success", None, None).await;
    done(format!("Started (warmed) Ollama model '{model}'."), json!({"ok": true, "ai": ai}))
}

// --------------------------------------------------------------------------
// dataset / sample management
// --------------------------------------------------------------------------
async fn create_dataset(ctx: &ToolContext, args: &Args) -> Outcome {
    let name = str_arg(args, "name")?;
    let task = args.get("task").cloned().unwrap_or_else(|| json!("classification"));
    let body = json!({
        "name": name,
        "note": args.get("note").unwrap_or(&json!("")),
        "task": task,
    });
    let dataset = ctx.client.create_dataset(&body).await?;
    let info = dict(&dataset)?;
    ctx.record_action(
        "create_dataset",
        &format!("dataset:{}", text(info, "id")),
        "success",
        None,
        Some(json!({"task": task})),
    )
    .await;
    done(
        format!(
            "Created dataset #{} '{}' ({}).",
            text(info, "id"),
            text(info, "name"),
            text(info, "task")
        ),
        json!({"ok": true, "dataset": dataset}),
    )
}

async fn delete_dataset(ctx: &ToolContext, args: &Args) -> Outcome {
    require_confirm(args, ctx.config.require_confirm_for_writes)?;
    let dataset_id = int_arg(args, "dataset_id")?;
    ctx.client.delete_dataset(dataset_id).await?;
    ctx.record_action("delete_dataset", &format!("dataset:{dataset_id}"), "success", None, None)
        .await;
    done(
        format!("Deleted dataset #{dataset_id}."),
        json!({"ok": true, "dataset_id": dataset_id}),
    )
}

async fn get_dataset(ctx: &ToolContext, args: &Args) -> Outcome {
    let dataset_id = int_arg(args, "dataset_id")?;
    let dataset = ctx.client.dataset(dataset_id).await?;
    let info = dict(&dataset)?;
    let summary = format!(
        "Dataset #{} '{}' ({}): {} samples, labels {}.",
        text(info, "id"),
        text(info, "name"),
        text(info, "task"),
        text(info, "sample_count"),
        text(info, "label_counts"),
    );
    done(summary, json!({"ok": true, "dataset": dataset}))
}

async fn list_dataset_samples(ctx: &ToolContext, args: &Args) -> Outcome {
    let dataset_id = int_arg(args, "dataset_id")?;
    let limit = clamp(args.get("limit").unwrap_or(&json!(50)), 1, 500);
    let offset = clamp(args.get("offset").unwrap_or(&json!(0)), 0, 1_000_000);
    let samples =
        ctx.client.dataset_samples(dataset_id, arg(args, "label"), limit, offset).await?;
    done(
        format!("{} sample(s) in dataset #{dataset_id}.", length(&samples)?),
        json!({"ok": true, "samples": samples}),
    )
}

async fn relabel_sample(ctx: &ToolContext, args: &Args) -> Outcome {
    let sample_id = int_arg(args, "sample_id")?;
    let label = arg(args, "label");
    let sample = ctx.client.relabel_sample(sample_id, label).await?;
    ctx.record_action(
        "relabel_sample",
        &format!("sample:{sample_id}"),
        "success",
        None,
        Some(json!({"label": label})),
    )
    .await;
    done(
        format!("Relabeled sample #{sample_id} to {}.", py::repr_of(label)),
        json!({"ok": true, "sample": sample}),
    )
}

async fn delete_sample(ctx: &ToolContext, args: &Args) -> Outcome {
    let sample_id = int_arg(args, "sample_id")?;
    ctx.client.delete_sample(sample_id).await?;
    ctx.record_action("delete_sample", &format!("sample:{sample_id}"), "success", None, None)
        .await;
    done(format!("Deleted sample #{sample_id}."), json!({"ok": true, "sample_id": sample_id}))
}

// --------------------------------------------------------------------------
// model lifecycle
// --------------------------------------------------------------------------
async fn list_models(ctx: &ToolContext, _args: &Args) -> Outcome {
    let models = ctx.client.models().await?;
    let mut lines = Vec::new();
    for model in list(&models)? {
        let model = dict(model)?;
        lines.push(format!(
            "- #{} {} ({}/{}){}",
            text(model, "id"),
            text(model, "name"),
            text(model, "kind"),
            text(model, "task"),
            if flag(model, "active") { " [active]" } else { "" },
        ));
    }
    let summary = format!("{} model(s):\n{}", lines.len(), lines.join("\n"));
    done(summary, json!({"ok": true, "models": models}))
}

async fn register_model(ctx: &ToolContext, args: &Args) -> Outcome {
    let body = json!({
        "name": str_arg(args, "name")?,
        "path": str_arg(args, "path")?,
        "task": args.get("task").unwrap_or(&json!("classification")),
    });
    let model = ctx.client.register_model(&body).await?;
    let info = dict(&model)?;
    ctx.record_action(
        "register_model",
        &format!("model:{}", text(info, "id")),
        "success",
        None,
        None,
    )
    .await;
    done(
        format!("Registered model #{} '{}'.", text(info, "id"), text(info, "name")),
        json!({"ok": true, "model": model}),
    )
}

async fn activate_model(ctx: &ToolContext, args: &Args) -> Outcome {
    let model_id = int_arg(args, "model_id")?;
    let model = ctx.client.activate_model(model_id).await?;
    ctx.record_action("activate_model", &format!("model:{model_id}"), "success", None, None)
        .await;
    done(
        format!("Activated model #{model_id} for motion analysis."),
        json!({"ok": true, "model": model}),
    )
}

async fn deactivate_model(ctx: &ToolContext, _args: &Args) -> Outcome {
    ctx.client.deactivate_model().await?;
    ctx.record_action("deactivate_model", "model", "success", None, None).await;
    done("Deactivated trained model; using the default analyzer (Ollama).", json!({"ok": true}))
}

async fn delete_model(ctx: &ToolContext, args: &Args) -> Outcome {
    require_confirm(args, ctx.config.require_confirm_for_writes)?;
    let model_id = int_arg(args, "model_id")?;
    ctx.client.delete_model(model_id).await?;
    ctx.record_action("delete_model", &format!("model:{model_id}"), "success", None, None).await;
    done(format!("Deleted model #{model_id}."), json!({"ok": true, "model_id": model_id}))
}

// --------------------------------------------------------------------------
// training runs
// --------------------------------------------------------------------------
async fn start_training_run(ctx: &ToolContext, args: &Args) -> Outcome {
    require_confirm(args, ctx.config.require_confirm_for_writes)?;
    let dataset_id = int_arg(args, "dataset_id")?;
    let mut body = Fields::new();
    body.insert("dataset_id".to_string(), json!(dataset_id));
    body.extend(present(args, &["base_model", "epochs", "image_size"]));
    let run = ctx.client.start_run(&Value::Object(body)).await?;
    let info = dict(&run)?;
    ctx.record_action(
        "start_training_run",
        &format!("dataset:{dataset_id}"),
        "success",
        None,
        Some(json!({
            "run_id": py::get(info, "id"),
            "base_model": py::get(info, "base_model"),
            "epochs": py::get(info, "epochs"),
        })),
    )
    .await;
    done(
        format!(
            "Started training run #{} on dataset #{dataset_id} ({}, {} epochs).",
            text(info, "id"),
            text(info, "base_model"),
            text(info, "epochs"),
        ),
        json!({"ok": true, "run": run}),
    )
}

async fn list_training_runs(ctx: &ToolContext, _args: &Args) -> Outcome {
    let runs = ctx.client.runs().await?;
    let entries = list(&runs)?;
    let mut lines = Vec::new();
    for run in entries.iter().take(15) {
        let run = dict(run)?;
        lines.push(format!(
            "- run #{} dataset #{}: {} (epoch {}/{})",
            text(run, "id"),
            text(run, "dataset_id"),
            text(run, "status"),
            text(run, "epoch"),
            text(run, "epochs"),
        ));
    }
    let summary = format!("{} training run(s):\n{}", entries.len(), lines.join("\n"));
    done(summary, json!({"ok": true, "runs": runs}))
}

async fn get_training_run(ctx: &ToolContext, args: &Args) -> Outcome {
    let run_id = int_arg(args, "run_id")?;
    let run = ctx.client.run(run_id).await?;
    let info = dict(&run)?;
    let summary = format!(
        "Run #{}: {} (epoch {}/{}), metrics {}.",
        text(info, "id"),
        text(info, "status"),
        text(info, "epoch"),
        text(info, "epochs"),
        text(info, "metrics"),
    );
    done(summary, json!({"ok": true, "run": run}))
}

async fn stop_training_run(ctx: &ToolContext, args: &Args) -> Outcome {
    let run_id = int_arg(args, "run_id")?;
    let run = ctx.client.stop_run(run_id).await?;
    ctx.record_action("stop_training_run", &format!("run:{run_id}"), "success", None, None).await;
    done(format!("Stopped training run #{run_id}."), json!({"ok": true, "run": run}))
}

// --------------------------------------------------------------------------
// incident / workflow tools
// --------------------------------------------------------------------------
async fn summarize_fleet_health(ctx: &ToolContext, _args: &Args) -> Outcome {
    let hosts = ctx.client.hosts().await?;
    let hosts = list(&hosts)?;
    let mut node_reports = Vec::new();
    let mut all_issues: Vec<Fields> = Vec::new();
    let issue = |pairs: Value| pairs.as_object().cloned().unwrap_or_default();
    for host in hosts {
        let host = dict(host)?;
        let key = py::get(host, "node_key");
        if !flag(host, "online") && !py::eq(key, &json!("local")) {
            node_reports.push(json!({"node_key": key, "reachable": false}));
            all_issues.push(issue(
                json!({"node_key": key, "severity": "error", "summary": "node offline"}),
            ));
            continue;
        }
        let health = match ctx.client.node_health(&py::str_of(key)).await {
            Ok(health) => health,
            Err(error) => {
                node_reports.push(json!({
                    "node_key": key,
                    "reachable": false,
                    "error": error.to_payload(),
                }));
                continue;
            }
        };
        let health = dict(&health)?;
        let none = json!([]);
        let issues = health.get("issues").unwrap_or(&none);
        for found in list(issues)? {
            // `{"node_key": key, **issue}`: the issue's own keys follow, and win.
            let mut entry = issue(json!({"node_key": key}));
            entry.extend(dict(found)?.iter().map(|(k, v)| (k.clone(), v.clone())));
            all_issues.push(entry);
        }
        node_reports.push(json!({
            "node_key": key,
            "reachable": true,
            "version": py::get(health, "version"),
            "cameras_online": py::get(health, "camera_online"),
            "cameras_total": py::get(health, "camera_total"),
            "issues": issues,
        }));
    }
    let count = |severity: &str| {
        all_issues
            .iter()
            .filter(|found| py::eq(py::get(found, "severity"), &json!(severity)))
            .count()
    };
    let (errors_n, warns_n) = (count("error"), count("warning"));
    let top: Vec<String> = all_issues
        .iter()
        .take(5)
        .map(|found| format!("{}: {}", text(found, "node_key"), text(found, "summary")))
        .collect();
    let top = if top.is_empty() { "all healthy.".to_string() } else { top.join("; ") };
    let summary =
        format!("{} node(s): {errors_n} error(s), {warns_n} warning(s). {top}", hosts.len());
    done(
        summary,
        json!({
            "ok": true,
            "nodes": node_reports,
            "issues": all_issues,
            "error_count": errors_n,
            "warning_count": warns_n,
        }),
    )
}

async fn find_offline_cameras(ctx: &ToolContext, _args: &Args) -> Outcome {
    let cameras = ctx.client.cameras(&json!("all")).await?;
    let cameras = list(&cameras)?;
    let mut by_node = Fields::new();
    let mut bad = 0;
    for camera in cameras {
        let camera = dict(camera)?;
        let status = py::get(camera, "status");
        if !(py::eq(status, &json!("offline")) || py::eq(status, &json!("degraded"))) {
            continue;
        }
        bad += 1;
        let entry = json!({
            "id": py::get(camera, "id"),
            "name": py::get(camera, "name"),
            "status": status,
            "likely_cause": py::or(
                py::get(camera, "last_error"),
                &json!("no recent frames; check device/USB"),
            ),
        });
        let node = by_node.entry(text_or(camera, "host", "local")).or_insert_with(|| json!([]));
        if let Value::Array(entries) = node {
            entries.push(entry);
        }
    }
    let summary = if bad > 0 {
        format!("{bad} camera(s) offline/degraded across {} node(s).", by_node.len())
    } else {
        format!("All {} cameras online.", cameras.len())
    };
    done(summary, json!({"ok": true, "offline_by_node": by_node, "count": bad}))
}

async fn investigate_motion_event(ctx: &ToolContext, args: &Args) -> Outcome {
    let event_id = int_arg(args, "event_id")?;
    let wanted = json!(event_id);
    let recent = ctx.client.events(ctx.config.max_events, &NULL, &scope_arg(args)).await?;
    let mut recent_events = Vec::new();
    for event in list(&recent)? {
        recent_events.push(dict(event)?);
    }
    let mut matches: Vec<&Fields> = recent_events
        .iter()
        .copied()
        .filter(|event| py::eq(py::get(event, "id"), &wanted))
        .collect();
    let node_key = arg(args, "node_key");
    if py::truthy(node_key) {
        let mut owned = Vec::new();
        for event in matches {
            if py::eq(node_key, &json!("local")) && !flag(event, "proxy_prefix") {
                owned.push(event);
                continue;
            }
            let host = py::get(event, "host");
            let host_name = match host {
                Value::String(name) => name.as_str(),
                other if !py::truthy(other) => "",
                _ => return Err(ToolError::internal("event host is not a string")),
            };
            if py::eq(node_key, host) || py::eq(node_key, &json!(key_for(host_name))) {
                owned.push(event);
            }
        }
        matches = owned;
    }
    if matches.len() > 1 {
        return Err(McpError::new(
            errors::INVALID_REQUEST,
            format!("Event #{event_id} exists on multiple nodes; specify its node_key."),
        )
        .status(409)
        .into());
    }
    let Some(event) = matches.first().copied() else {
        return Err(McpError::new(
            errors::INVALID_REQUEST,
            format!("Event #{event_id} not in recent window."),
        )
        .status(404)
        .into());
    };
    let camera_id = py::get(event, "camera_id");
    let nearby: Vec<&Fields> = recent_events
        .iter()
        .copied()
        .filter(|other| {
            py::eq(py::get(other, "camera_id"), camera_id)
                && py::eq(py::get(other, "host"), py::get(event, "host"))
                && !py::eq(py::get(other, "id"), &wanted)
        })
        .take(5)
        .collect();
    let mut links = Fields::new();
    if flag(event, "has_thumb") {
        let url = event_thumbnail_url(&text_default(event, "proxy_prefix", ""), &wanted);
        links.insert("thumbnail_url".to_string(), json!(url));
    }
    if let Some(url) = event_recording_url(event) {
        links.insert("recording_url".to_string(), json!(url));
    }
    let prefix = match event.get("proxy_prefix") {
        Some(Value::String(prefix)) => prefix.as_str(),
        Some(other) if py::truthy(other) => {
            return Err(ToolError::internal("event proxy_prefix is not a string"))
        }
        _ => "",
    };
    let camera = ctx
        .client
        .camera(&py::str_of(camera_id), prefix)
        .await
        .unwrap_or_else(|_| json!({}));
    let follow_up = "Review the thumbnail/recording, confirm the AI label, and capture a fresh \
                     snapshot if the camera is still active.";
    let summary = format!(
        "Event #{event_id} on {}: {} (conf {}). {} nearby event(s).",
        py::str_of(camera_id),
        text_or(event, "label", "motion"),
        text(event, "confidence"),
        nearby.len(),
    );
    done(
        summary,
        json!({
            "ok": true,
            "event": event,
            "nearby_events": nearby,
            "camera": camera,
            "links": links,
            "suggested_follow_up": follow_up,
        }),
    )
}

async fn prepare_incident_report(ctx: &ToolContext, args: &Args) -> Outcome {
    let window_hours = match args.get("window_hours") {
        None => 24.0,
        Some(value) => py::float_of(value).ok_or_else(|| {
            ToolError::internal(format!(
                "could not convert window_hours to a number: {}",
                py::repr_of(value)
            ))
        })?,
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    let since = now - window_hours * 3600.0;
    let events = ctx.client.events(ctx.config.max_events, &NULL, &scope_arg(args)).await?;
    let camera_id = arg(args, "camera_id");
    let mut windowed = Vec::new();
    for event in list(&events)? {
        let event = dict(event)?;
        if py::truthy(camera_id) && !py::eq(py::get(event, "camera_id"), camera_id) {
            continue;
        }
        if number(event.get("start_ts").unwrap_or(&json!(0)))? >= since {
            windowed.push(event);
        }
    }
    let mut by_label = Fields::new();
    for event in &windowed {
        let count = by_label.entry(text_or(event, "label", "motion")).or_insert_with(|| json!(0));
        *count = json!(count.as_i64().unwrap_or(0) + 1);
    }
    let hours = py::fixed(window_hours, 0);
    let mut lines = vec![format!("# TailCam incident report (last {hours}h)"), String::new()];
    lines.push(format!("- Events: {}", windowed.len()));
    // Most frequent first; labels seen equally often keep their first-seen order.
    let mut ranked: Vec<(&String, i64)> =
        by_label.iter().map(|(label, count)| (label, count.as_i64().unwrap_or(0))).collect();
    ranked.sort_by_key(|(_, count)| -count);
    for (label, count) in ranked {
        lines.push(format!("  - {label}: {count}"));
    }
    lines.push(String::new());
    lines.push("## Notable events".to_string());
    fn score(event: &Fields) -> &Value {
        py::or(py::get(event, "confidence"), py::get(event, "peak_score"))
    }
    let mut notable = Vec::new();
    for event in &windowed {
        notable.push((-number(py::or(score(event), &json!(0)))?, *event));
    }
    notable.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    for (_, event) in notable.iter().take(10) {
        lines.push(format!(
            "- #{} {} — {} (conf {})",
            text(event, "id"),
            text(event, "camera_id"),
            text_or(event, "label", "motion"),
            py::str_of(score(event)),
        ));
    }
    let markdown = lines.join("\n");
    done(
        format!("Incident report covering {} event(s) over {hours}h.", windowed.len()),
        json!({
            "ok": true,
            "markdown": markdown,
            "event_count": windowed.len(),
            "by_label": by_label,
        }),
    )
}

async fn suggest_retention_cleanup(ctx: &ToolContext, args: &Args) -> Outcome {
    let system = ctx.client.system().await?;
    let media = ctx.client.media(ctx.config.max_media, &NULL, &NULL, &scope_arg(args)).await?;
    let total_mb = number(dict(&system)?.get("media_bytes").unwrap_or(&json!(0)))? / MIB;
    // (size in bytes, creation time, item); both sorts are stable.
    let mut items = Vec::new();
    for item in list(&media)? {
        let item = dict(item)?;
        let size = number(item.get("size_bytes").unwrap_or(&json!(0)))?;
        let created = number(item.get("created_ts").unwrap_or(&json!(0)))?;
        items.push((size, created, item));
    }
    let by = |a: f64, b: f64| a.partial_cmp(&b).unwrap_or(std::cmp::Ordering::Equal);
    let mut largest = items.clone();
    largest.sort_by(|a, b| by(-a.0, -b.0));
    let mut oldest = items;
    oldest.sort_by(|a, b| by(a.1, b.1));
    let candidates: Vec<Value> = largest
        .iter()
        .take(10)
        .map(|(size, _, item)| {
            json!({
                "id": py::get(item, "id"),
                "camera_id": py::get(item, "camera_id"),
                "size_mb": py::round1(size / MIB),
                "media_type": py::get(item, "media_type"),
                "created_ts": py::get(item, "created_ts"),
            })
        })
        .collect();
    let largest_mb = candidates.first().map_or_else(|| "0".to_string(), |c| py::str_of(&c["size_mb"]));
    let summary = format!(
        "{} MB media on disk. Largest item {largest_mb} MB. \
         This is analysis only — delete via list_recent_media + the web UI.",
        py::fixed(total_mb, 0),
    );
    let oldest: Vec<Value> = oldest
        .iter()
        .take(10)
        .map(|(_, _, item)| {
            json!({"id": py::get(item, "id"), "created_ts": py::get(item, "created_ts")})
        })
        .collect();
    done(
        summary,
        json!({
            "ok": true,
            "total_media_mb": py::round1(total_mb),
            "largest": candidates,
            "oldest": oldest,
        }),
    )
}

/// Number of registered MCP tools (`GET /api/mcp` reports it).
pub fn tool_count() -> usize {
    registry().len()
}

// --------------------------------------------------------------------------
// arg helpers
// --------------------------------------------------------------------------
fn str_arg<'a>(args: &'a Args, key: &str) -> Result<&'a str, ToolError> {
    match args.get(key) {
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(value),
        _ => Err(invalid(format!("'{key}' is required."))),
    }
}

/// Required integer argument -> tool-level error (not a -32603 internal
/// error) when missing or non-numeric.
fn int_arg(args: &Args, key: &str) -> Result<i64, ToolError> {
    py::int_of(arg(args, key)).ok_or_else(|| invalid(format!("'{key}' must be an integer.")))
}

fn bool_arg(args: &Args, key: &str) -> Result<bool, ToolError> {
    match args.get(key) {
        Some(Value::Bool(value)) => Ok(*value),
        _ => Err(invalid(format!("'{key}' must be true or false."))),
    }
}

/// `value` as an integer within `low..=high`; `low` when it is not a number.
fn clamp(value: &Value, low: i64, high: i64) -> i64 {
    match py::int_of(value) {
        // Not `i64::clamp`: a configured maximum below `low` must not panic.
        Some(n) => n.min(high).max(low),
        None => low,
    }
}

// --------------------------------------------------------------------------
// registry
// --------------------------------------------------------------------------
fn obj(properties: Value, required: &[&str]) -> Value {
    let mut schema = json!({
        "type": "object",
        "properties": properties,
        "additionalProperties": false,
    });
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    schema
}

macro_rules! handler {
    ($function:ident) => {{
        fn boxed<'a>(ctx: &'a ToolContext, args: &'a Args) -> BoxFuture<'a, Outcome> {
            Box::pin($function(ctx, args))
        }
        boxed as Handler
    }};
}

fn build_tools() -> Vec<Tool> {
    let no_input = || obj(json!({}), &[]);
    let string = || json!({"type": "string"});
    let boolean = || json!({"type": "boolean"});
    let integer = || json!({"type": "integer"});
    let cam_id = || json!({"type": "string", "description": "Camera id."});
    let node_key =
        || json!({"type": "string", "description": "Node key ('local' or a peer key)."});
    let scope = || json!({"type": "string", "enum": ["all", "local"], "default": "all"});
    let task = || json!({"type": "string", "enum": ["classification", "detection"]});
    let camera_only = || obj(json!({"camera_id": cam_id()}), &["camera_id"]);
    vec![
        // read
        Tool::new(
            "get_system_status",
            "System status",
            "Local node version, host, Tailscale state, access URL, and media usage.",
            no_input(),
            handler!(get_system_status),
        ),
        Tool::new(
            "list_fleet_nodes",
            "List fleet nodes",
            "Every known TailCam node with key, host, version, reachability, camera count.",
            no_input(),
            handler!(list_fleet_nodes),
        ),
        Tool::new(
            "get_node_health",
            "Node health",
            "Full v1 health snapshot and issue list for one node.",
            obj(json!({"node_key": node_key()}), &["node_key"]),
            handler!(get_node_health),
        ),
        Tool::new(
            "list_cameras",
            "List cameras",
            "Cameras across the fleet (or one node), with status and recording/motion flags.",
            obj(json!({"scope": scope(), "node_key": node_key()}), &[]),
            handler!(list_cameras),
        ),
        Tool::new(
            "inspect_camera",
            "Inspect camera",
            "One camera's state, geometry, transform, errors, and stream URLs.",
            camera_only(),
            handler!(inspect_camera),
        ),
        Tool::new(
            "list_recent_events",
            "Recent motion events",
            "Recent motion events with AI labels, confidence, and thumbnail URLs.",
            obj(
                json!({
                    "limit": {"type": "integer", "minimum": 1},
                    "camera_id": string(),
                    "scope": scope(),
                }),
                &[],
            ),
            handler!(list_recent_events),
        ),
        Tool::new(
            "list_recent_media",
            "Recent media",
            "Recent snapshots/recordings with size, type, and file/thumbnail URLs.",
            obj(
                json!({
                    "limit": {"type": "integer", "minimum": 1},
                    "camera_id": string(),
                    "media_type": {"type": "string", "enum": ["snapshot", "recording"]},
                    "scope": scope(),
                }),
                &[],
            ),
            handler!(list_recent_media),
        ),
        Tool::new(
            "get_audit_log",
            "Audit log",
            "Recent management audit events for a node. Admin only.",
            obj(
                json!({
                    "limit": {"type": "integer", "minimum": 1, "maximum": 500},
                    "offset": {"type": "integer", "minimum": 0},
                    "node_key": {"type": "string", "default": "local"},
                }),
                &[],
            ),
            handler!(get_audit_log),
        )
        .role(Role::Admin),
        Tool::new(
            "get_ai_status",
            "AI status",
            "Ollama/model reachability and training engine/collection state.",
            no_input(),
            handler!(get_ai_status),
        ),
        // camera actions
        Tool::new(
            "capture_snapshot",
            "Capture snapshot",
            "Capture a still from a camera. Returns media id and file URL.",
            camera_only(),
            handler!(capture_snapshot),
        )
        .role(Role::Operator)
        .write(),
        Tool::new(
            "start_recording",
            "Start recording",
            "Start recording a camera.",
            camera_only(),
            handler!(start_recording),
        )
        .role(Role::Operator)
        .write(),
        Tool::new(
            "stop_recording",
            "Stop recording",
            "Stop recording a camera and save the clip.",
            camera_only(),
            handler!(stop_recording),
        )
        .role(Role::Operator)
        .write(),
        Tool::new(
            "set_motion_detection",
            "Set motion detection",
            "Enable or disable motion detection for a camera.",
            obj(json!({"camera_id": cam_id(), "enabled": boolean()}), &["camera_id", "enabled"]),
            handler!(set_motion_detection),
        )
        .role(Role::Operator)
        .write(),
        Tool::new(
            "update_camera_settings",
            "Update camera settings",
            "Update a camera's display name, capture properties, or transform.",
            obj(
                json!({
                    "camera_id": cam_id(),
                    "name": string(),
                    "properties": {"type": "object"},
                    "transform": {"type": "object"},
                }),
                &["camera_id"],
            ),
            handler!(update_camera_settings),
        )
        .role(Role::Operator)
        .write(),
        Tool::new(
            "restart_camera",
            "Restart camera",
            "Restart a stuck camera feed. Requires confirm=true.",
            obj(json!({"camera_id": cam_id(), "confirm": boolean()}), &["camera_id"]),
            handler!(restart_camera),
        )
        .role(Role::Operator)
        .write(),
        // node / fleet
        Tool::new(
            "reload_node",
            "Reload node",
            "Reload a node (restart workers, rediscover). Needs confirm_scope \"reload:<key>\".",
            obj(json!({"node_key": node_key(), "confirm_scope": string()}), &["node_key"]),
            handler!(reload_node),
        )
        .role(Role::Admin)
        .write(),
        Tool::new(
            "reload_fleet_nodes",
            "Reload fleet nodes",
            "Reload several nodes. Requires confirm_scope=\"reload:fleet:<count>\".",
            obj(
                json!({
                    "node_keys": {"type": "array", "items": {"type": "string"}},
                    "confirm_scope": string(),
                    "continue_on_error": {"type": "boolean", "default": false},
                }),
                &["node_keys"],
            ),
            handler!(reload_fleet_nodes),
        )
        .role(Role::Admin)
        .write(),
        Tool::new(
            "check_fleet_version_drift",
            "Fleet version drift",
            "Nodes whose version lags the newest/available release.",
            no_input(),
            handler!(check_fleet_version_drift),
        ),
        Tool::new(
            "prepare_fleet_admin_plan",
            "Prepare fleet admin plan",
            "Non-mutating plan with the exact confirm strings needed for a fleet goal.",
            obj(json!({"goal": string(), "node_filter": string()}), &["goal"]),
            handler!(prepare_fleet_admin_plan),
        ),
        // ai / training
        Tool::new(
            "set_ai_config",
            "Set AI config",
            "Enable/disable AI analysis or set the model/base_url. Requires confirm=true.",
            obj(
                json!({
                    "enabled": boolean(),
                    "model": string(),
                    "base_url": string(),
                    "confirm": boolean(),
                }),
                &[],
            ),
            handler!(set_ai_config),
        )
        .role(Role::Admin)
        .write(),
        Tool::new(
            "test_ai_connection",
            "Test AI connection",
            "Check AI endpoint reachability and model presence.",
            no_input(),
            handler!(test_ai_connection),
        ),
        Tool::new(
            "set_training_collection",
            "Set training collection",
            "Configure automatic dataset collection from cameras.",
            obj(
                json!({
                    "enabled": boolean(),
                    "interval_seconds": {"type": "number"},
                    "auto_label": boolean(),
                    "active_dataset_id": integer(),
                }),
                &[],
            ),
            handler!(set_training_collection),
        )
        .role(Role::Admin)
        .write(),
        Tool::new(
            "list_training_datasets",
            "List datasets",
            "Training datasets with sample counts and task type.",
            no_input(),
            handler!(list_training_datasets),
        ),
        Tool::new(
            "import_events_to_dataset",
            "Import events to dataset",
            "Add recent motion-event snapshots to a dataset. Requires confirm=true.",
            obj(json!({"dataset_id": integer(), "confirm": boolean()}), &["dataset_id"]),
            handler!(import_events_to_dataset),
        )
        .role(Role::Admin)
        .write(),
        // ollama model management
        Tool::new(
            "list_ollama_models",
            "List Ollama models",
            "Models installed in the configured Ollama backend, plus reachability.",
            no_input(),
            handler!(list_ollama_models),
        ),
        Tool::new(
            "pull_ollama_model",
            "Pull Ollama model",
            "Download a model into Ollama (can take minutes). Requires confirm=true.",
            obj(json!({"model": string(), "confirm": boolean()}), &["model"]),
            handler!(pull_ollama_model),
        )
        .role(Role::Admin)
        .write(),
        Tool::new(
            "load_ollama_model",
            "Start Ollama model",
            "Warm a model into Ollama's memory ('start' it) for fast first inference.",
            obj(json!({"model": string()}), &["model"]),
            handler!(load_ollama_model),
        )
        .role(Role::Admin)
        .write(),
        // dataset / sample management
        Tool::new(
            "create_dataset",
            "Create dataset",
            "Create a training dataset (classification or detection).",
            obj(json!({"name": string(), "note": string(), "task": task()}), &["name"]),
            handler!(create_dataset),
        )
        .role(Role::Admin)
        .write(),
        Tool::new(
            "delete_dataset",
            "Delete dataset",
            "Delete a dataset and its samples. Requires confirm=true.",
            obj(json!({"dataset_id": integer(), "confirm": boolean()}), &["dataset_id"]),
            handler!(delete_dataset),
        )
        .role(Role::Admin)
        .write(),
        Tool::new(
            "get_dataset",
            "Get dataset",
            "One dataset's labels, counts, and task type.",
            obj(json!({"dataset_id": integer()}), &["dataset_id"]),
            handler!(get_dataset),
        ),
        Tool::new(
            "list_dataset_samples",
            "List dataset samples",
            "Samples in a dataset, optionally filtered by label.",
            obj(
                json!({
                    "dataset_id": integer(),
                    "label": string(),
                    "limit": {"type": "integer", "minimum": 1, "maximum": 500},
                    "offset": {"type": "integer", "minimum": 0},
                }),
                &["dataset_id"],
            ),
            handler!(list_dataset_samples),
        ),
        Tool::new(
            "relabel_sample",
            "Relabel sample",
            "Set or clear a sample's label (pass label=null to clear).",
            // Written out, not built by `obj`: its keys are in another order.
            json!({
                "type": "object",
                "properties": {
                    "sample_id": {"type": "integer"},
                    "label": {"type": ["string", "null"]},
                },
                "required": ["sample_id"],
                "additionalProperties": false,
            }),
            handler!(relabel_sample),
        )
        .role(Role::Admin)
        .write(),
        Tool::new(
            "delete_sample",
            "Delete sample",
            "Delete one sample from its dataset.",
            obj(json!({"sample_id": integer()}), &["sample_id"]),
            handler!(delete_sample),
        )
        .role(Role::Admin)
        .write(),
        // model lifecycle
        Tool::new(
            "list_models",
            "List models",
            "Trained, base, and bring-your-own models with active state.",
            no_input(),
            handler!(list_models),
        ),
        Tool::new(
            "register_model",
            "Register model",
            "Register a bring-your-own model file (.pt) by path.",
            obj(json!({"name": string(), "path": string(), "task": task()}), &["name", "path"]),
            handler!(register_model),
        )
        .role(Role::Admin)
        .write(),
        Tool::new(
            "activate_model",
            "Activate model",
            "Use a trained/BYO model for motion analysis instead of Ollama.",
            obj(json!({"model_id": integer()}), &["model_id"]),
            handler!(activate_model),
        )
        .role(Role::Admin)
        .write(),
        Tool::new(
            "deactivate_model",
            "Deactivate model",
            "Fall back to the default analyzer (Ollama).",
            no_input(),
            handler!(deactivate_model),
        )
        .role(Role::Admin)
        .write(),
        Tool::new(
            "delete_model",
            "Delete model",
            "Delete a trained/BYO model. Requires confirm=true.",
            obj(json!({"model_id": integer(), "confirm": boolean()}), &["model_id"]),
            handler!(delete_model),
        )
        .role(Role::Admin)
        .write(),
        // training runs
        Tool::new(
            "start_training_run",
            "Start training run",
            "Fine-tune a model on a dataset (needs the training engine). confirm=true.",
            obj(
                json!({
                    "dataset_id": integer(),
                    "base_model": string(),
                    "epochs": {"type": "integer", "minimum": 1},
                    "image_size": {"type": "integer", "minimum": 32},
                    "confirm": boolean(),
                }),
                &["dataset_id"],
            ),
            handler!(start_training_run),
        )
        .role(Role::Admin)
        .write(),
        Tool::new(
            "list_training_runs",
            "List training runs",
            "All training runs with status and progress.",
            no_input(),
            handler!(list_training_runs),
        ),
        Tool::new(
            "get_training_run",
            "Get training run",
            "One training run's status, progress, metrics, and log.",
            obj(json!({"run_id": integer()}), &["run_id"]),
            handler!(get_training_run),
        ),
        Tool::new(
            "stop_training_run",
            "Stop training run",
            "Stop a running or queued training run.",
            obj(json!({"run_id": integer()}), &["run_id"]),
            handler!(stop_training_run),
        )
        .role(Role::Admin)
        .write(),
        // incident / workflow
        Tool::new(
            "summarize_fleet_health",
            "Summarize fleet health",
            "Prioritized cross-fleet summary of node health, cameras, and issues.",
            no_input(),
            handler!(summarize_fleet_health),
        ),
        Tool::new(
            "find_offline_cameras",
            "Find offline cameras",
            "Offline/degraded cameras grouped by node with likely causes.",
            no_input(),
            handler!(find_offline_cameras),
        ),
        Tool::new(
            "investigate_motion_event",
            "Investigate motion event",
            "Event detail, nearby events, camera state, media links, and follow-up.",
            obj(
                json!({
                    "event_id": integer(),
                    "node_key": {
                        "type": "string",
                        "description":
                            "Event owner's node key or hostname; required for duplicate ids.",
                    },
                    "scope": scope(),
                }),
                &["event_id"],
            ),
            handler!(investigate_motion_event),
        ),
        Tool::new(
            "prepare_incident_report",
            "Prepare incident report",
            "Markdown incident summary over a time window for a note, issue, or handoff.",
            obj(
                json!({
                    "window_hours": {"type": "number", "default": 24},
                    "camera_id": string(),
                    "scope": scope(),
                }),
                &[],
            ),
            handler!(prepare_incident_report),
        ),
        Tool::new(
            "suggest_retention_cleanup",
            "Suggest retention cleanup",
            "Non-mutating analysis of media usage and cleanup candidates.",
            obj(json!({"scope": scope()}), &[]),
            handler!(suggest_retention_cleanup),
        ),
    ]
}

/// The tool registry, built once per process.
///
/// Tools are static definitions, and a stateless server serves every exchange
/// from scratch: rebuilding ~50 schemas per request would be pure waste.
pub fn registry() -> &'static [Tool] {
    static TOOLS: OnceLock<Vec<Tool>> = OnceLock::new();
    TOOLS.get_or_init(build_tools)
}

pub fn find(name: &str) -> Option<&'static Tool> {
    registry().iter().find(|tool| tool.name == name)
}
