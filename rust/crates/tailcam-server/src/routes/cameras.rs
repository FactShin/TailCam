//! Camera listing, settings and control: `/api/cameras/...`.
//!
//! Ported from `src/tailcam/web/routes_api.py`.

use std::sync::Arc;

use serde::Serialize;
use serde_json::{json, Map, Value};
use tailcam_capture::{CameraSnapshot, CameraStatus, StreamSettings};

use crate::api::{json as reply, ApiError, HandlerResult, Req};
use crate::context::AppContext;
use crate::contract::conform_all;
use crate::validate::{float, int, text, Fields, Problems};

#[derive(Serialize)]
struct Transform {
    rotation: i32,
    flip_h: bool,
    flip_v: bool,
}

#[derive(Serialize)]
struct Stream {
    fps: i64,
    quality: i64,
    max_width: i64,
}

#[derive(Serialize)]
struct Overrides {
    fps: Option<i64>,
    quality: Option<i64>,
    max_width: Option<i64>,
}

/// One camera as every API client sees it.
#[derive(Serialize)]
pub struct CameraInfo {
    id: String,
    name: String,
    backend: String,
    status: &'static str,
    fps: f64,
    width: u32,
    height: u32,
    recording: bool,
    motion_enabled: bool,
    properties: Value,
    transform: Transform,
    /// Effective stream settings, and which of them are this camera's own.
    stream: Stream,
    stream_overrides: Overrides,
    /// Object detection for this camera (effective), and its override if any.
    detection_enabled: bool,
    detection_override: Option<bool>,
    /// Why the camera is offline or degraded, if known.
    last_error: Option<String>,
    /// Which node owns this camera, and the prefix that reaches it through
    /// this node ("" is local, "/proxy/<key>" is a peer).
    host: String,
    proxy_prefix: &'static str,
}

pub fn stream_settings(ctx: &AppContext, camera: &CameraSnapshot) -> StreamSettings {
    camera.stream.resolve(ctx.stream_defaults())
}

pub fn info(ctx: &AppContext, camera: &CameraSnapshot) -> CameraInfo {
    let stream = stream_settings(ctx, camera);
    CameraInfo {
        id: camera.descriptor.id.clone(),
        name: camera.name.clone(),
        backend: camera.descriptor.backend.clone(),
        status: camera.status.as_str(),
        fps: camera.fps,
        width: camera.properties.width,
        height: camera.properties.height,
        recording: ctx.capture.is_recording(ctx, &camera.descriptor.id),
        motion_enabled: ctx.motion_enabled(&camera.descriptor.id),
        properties: serde_json::to_value(&camera.properties).unwrap_or(Value::Null),
        transform: Transform {
            rotation: camera.transform.rotation,
            flip_h: camera.transform.flip_h,
            flip_v: camera.transform.flip_v,
        },
        stream: Stream { fps: stream.fps, quality: stream.quality, max_width: stream.max_width },
        stream_overrides: Overrides {
            fps: camera.stream.fps,
            quality: camera.stream.quality,
            max_width: camera.stream.max_width,
        },
        detection_enabled: camera
            .detection_enabled
            .unwrap_or_else(|| ctx.config.read().detection.enabled),
        detection_override: camera.detection_enabled,
        last_error: camera.last_error.clone(),
        host: ctx.local_host.clone(),
        proxy_prefix: "",
    }
}

fn local(ctx: &AppContext) -> Vec<CameraInfo> {
    ctx.manager.list().iter().map(|camera| info(ctx, camera)).collect()
}

#[derive(Debug, Default, Clone, Copy)]
pub struct CameraCounts {
    pub total: usize,
    pub online: usize,
    pub offline: usize,
    pub degraded: usize,
    pub recording: usize,
}

pub fn counts(ctx: &AppContext) -> CameraCounts {
    let cameras = ctx.manager.list();
    let count = |status| cameras.iter().filter(|camera| camera.status == status).count();
    CameraCounts {
        total: cameras.len(),
        online: count(CameraStatus::Online),
        offline: count(CameraStatus::Offline),
        degraded: count(CameraStatus::Degraded),
        recording: cameras
            .iter()
            .filter(|camera| ctx.capture.is_recording(ctx, &camera.descriptor.id))
            .count(),
    }
}

pub fn online_count(ctx: &AppContext) -> usize {
    counts(ctx).online
}

/// Restart every capture worker and re-scan for cameras.
pub fn reload(ctx: &AppContext) -> Result<(), ApiError> {
    if ctx.has_role("capture") {
        for id in ctx.manager.ids() {
            ctx.manager.restart(&id);
        }
        ctx.rescan_cameras();
    }
    Ok(())
}

fn scope(req: &Req) -> Result<String, ApiError> {
    let problems = Problems::new();
    let scope =
        Fields::query(req, &problems).str_or("scope", "all", text().pattern("^(all|local)$"));
    problems.finish()?;
    Ok(scope)
}

/// This node's cameras, then (unless `scope` is `local`) every peer's.
async fn aggregate(ctx: &AppContext, scope: &str) -> Vec<Value> {
    let mut cameras: Vec<Value> =
        local(ctx).iter().filter_map(|camera| serde_json::to_value(camera).ok()).collect();
    if scope != "local" {
        // Peer cameras arrive already tagged with their host and the prefix
        // that reaches them through this node.
        cameras
            .extend(conform_all("CameraInfo", ctx.cluster.remote_items("/api/cameras", &[]).await));
    }
    cameras
}

async fn blocking<T: Send + 'static>(
    ctx: &Arc<AppContext>,
    work: impl FnOnce(&AppContext) -> T + Send + 'static,
) -> Result<T, ApiError> {
    let ctx = ctx.clone();
    tokio::task::spawn_blocking(move || work(&ctx)).await.map_err(ApiError::internal)
}

/// `scope=local` lists only this node's cameras (peers ask this way, to
/// avoid aggregating recursively); `all`, the default, includes peers.
pub async fn list(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let scope = scope(&req)?;
    Ok(reply(&aggregate(&ctx, &scope).await))
}

pub async fn refresh(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let scope = scope(&req)?;
    // Discovery opens devices, which can take seconds.
    blocking(&ctx, AppContext::rescan_cameras).await?;
    if scope != "local" {
        ctx.cluster.refresh(true).await;
    }
    Ok(reply(&aggregate(&ctx, &scope).await))
}

/// Un-hide every removed camera and scan again.
pub async fn restore_hidden(ctx: Arc<AppContext>, _req: Req) -> HandlerResult {
    blocking(&ctx, |ctx| {
        {
            let mut config = ctx.config.write();
            if !config.cameras.hidden.is_empty() {
                config.cameras.hidden.clear();
                config.save().map_err(ApiError::internal)?;
            }
        }
        ctx.rescan_cameras();
        Ok::<(), ApiError>(())
    })
    .await??;
    Ok(reply(&aggregate(&ctx, "all").await))
}

/// Re-scan devices and restart every local capture worker.
pub async fn system_reload(ctx: Arc<AppContext>, _req: Req) -> HandlerResult {
    // Each restart joins a capture thread, for up to five seconds.
    blocking(&ctx, reload).await??;
    ctx.cluster.refresh(true).await;
    Ok(reply(&aggregate(&ctx, "all").await))
}

fn find(ctx: &AppContext, req: &Req) -> Result<CameraSnapshot, ApiError> {
    ctx.manager.get(req.param("camera_id")).ok_or_else(|| ApiError::not_found("camera not found"))
}

pub fn get(ctx: &AppContext, req: &Req) -> HandlerResult {
    Ok(reply(&info(ctx, &find(ctx, req)?)))
}

/// Change a camera's name or any part of its settings. Only what is sent
/// changes. Inside `stream`, a field left out keeps its value and an explicit
/// null clears the camera's override back to the node default.
pub fn update(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    let name = body.opt_str("name", text());
    let mut settings = Map::new();

    if let Some(properties) = body.opt_object("properties") {
        // Only the values that were given; the rest return to their defaults,
        // as a partial update did in 1.x.
        let mut given = Map::new();
        for key in ["width", "height", "fps"] {
            if let Some(value) = properties.opt_int(key, int()) {
                given.insert(key.to_string(), json!(value));
            }
        }
        for key in ["brightness", "contrast", "saturation"] {
            if let Some(value) = properties.opt_float(key, float()) {
                given.insert(key.to_string(), json!(value));
            }
        }
        settings.insert("properties".to_string(), Value::Object(given));
    }
    if let Some(transform) = body.opt_object("transform") {
        let rotation = transform.int_or("rotation", 0, int());
        if rotation.rem_euclid(90) != 0 {
            // 1.x accepted any angle and then lost the camera: its capture
            // thread died on the first frame it tried to rotate.
            transform.reject("rotation", "rotation must be a multiple of 90");
        }
        settings.insert(
            "transform".to_string(),
            json!({
                "rotation": rotation,
                "flip_h": transform.bool_or("flip_h", false),
                "flip_v": transform.bool_or("flip_v", false),
            }),
        );
    }
    if let Some(stream) = body.opt_object("stream") {
        let mut sent = Map::new();
        for (key, rule) in [
            ("fps", int().ge(1).le(60)),
            ("quality", int().ge(1).le(100)),
            ("max_width", int().ge(0).le(3840)),
        ] {
            if stream.has(key) {
                sent.insert(key.to_string(), json!(stream.opt_int(key, rule)));
            }
        }
        settings.insert("stream".to_string(), Value::Object(sent));
    }
    let detection = body.opt_bool("detection_enabled");
    if body.bool_or("clear_detection_override", false) {
        settings.insert("detection_enabled".to_string(), Value::Null);
    } else if let Some(enabled) = detection {
        settings.insert("detection_enabled".to_string(), json!(enabled));
    }
    let motion = body.opt_bool("motion_enabled");
    problems.finish()?;

    let camera_id = req.param("camera_id");
    find(ctx, req)?;
    if let Some(name) = name {
        ctx.manager.rename(camera_id, &name);
    }
    if !settings.is_empty() {
        ctx.manager.update_settings(camera_id, &Value::Object(settings));
    }
    match motion {
        Some(true) => {
            ctx.enable_motion(camera_id, true)?;
        }
        Some(false) => ctx.disable_motion(camera_id, true),
        None => {}
    }
    Ok(reply(&info(ctx, &find(ctx, req)?)))
}

fn done(detail: &str) -> HandlerResult {
    Ok(reply(&json!({ "ok": true, "detail": detail })))
}

/// Recover a stuck feed by restarting its capture worker.
pub fn restart(ctx: &AppContext, req: &Req) -> HandlerResult {
    ctx.require_role("capture")?;
    if !ctx.manager.restart(req.param("camera_id")) {
        return Err(ApiError::not_found("camera not found"));
    }
    done("camera restarting")
}

/// Forget a camera: stop it, drop its record, and hide it from discovery so
/// phantom devices stay gone. "Restore hidden" brings it back.
pub fn delete(ctx: &AppContext, req: &Req) -> HandlerResult {
    let camera_id = req.param("camera_id");
    ctx.disable_motion(camera_id, true);
    if !ctx.manager.remove(camera_id) {
        return Err(ApiError::not_found("camera not found"));
    }
    let mut config = ctx.config.write();
    if !config.cameras.hidden.iter().any(|hidden| hidden == camera_id) {
        config.cameras.hidden.push(camera_id.to_string());
        config.save().map_err(ApiError::internal)?;
    }
    done("camera removed")
}

/// `POST /api/cameras/{id}/snapshot`: save the camera's current frame.
pub fn snapshot(ctx: &AppContext, req: &Req) -> HandlerResult {
    ctx.require_role("capture")?;
    ctx.require_role("storage")?;
    let record = ctx
        .snapshots
        .capture(req.param("camera_id"), "manual")?
        .ok_or_else(|| ApiError::unavailable("could not capture snapshot"))?;
    Ok(reply(&json!({ "ok": true, "media_id": record.id })))
}

/// `POST /api/cameras/{id}/recording/start`: record this camera, here or on
/// the configured storage node.
pub fn start_recording(ctx: &AppContext, req: &Req) -> HandlerResult {
    ctx.require_role("capture")?;
    if !ctx.capture.start_recording(ctx, req.param("camera_id"), "manual")? {
        return Err(ApiError::conflict("already recording or camera unavailable"));
    }
    let place = match ctx.capture.target(ctx) {
        Some(_) => ctx.capture.configured_node(ctx),
        None => "this device".to_string(),
    };
    done(&format!("recording started on {place}"))
}

/// `POST /api/cameras/{id}/recording/stop`
pub fn stop_recording(ctx: &AppContext, req: &Req) -> HandlerResult {
    let stopped = ctx
        .capture
        .stop_recording(ctx, req.param("camera_id"))?
        .ok_or_else(|| ApiError::conflict("not recording"))?;
    Ok(reply(&json!({ "ok": true, "media_id": stopped.media_id })))
}

/// Bounding boxes for the camera's latest frame. Polled about every 1.5 s by
/// each open viewer, so "detection is off" must be a cheap 200.
pub fn detect(ctx: &AppContext, req: &Req) -> HandlerResult {
    ctx.require_role("capture")?;
    Ok(reply(&json!({
        "camera_id": req.param("camera_id"),
        "detector_active": false,
        "model_name": null,
        "boxes": [],
        "note": "",
    })))
}

#[derive(Serialize)]
struct StreamingDefaults {
    fps: i64,
    quality: i64,
    max_width: i64,
}

fn streaming_defaults(ctx: &AppContext) -> StreamingDefaults {
    let defaults = ctx.stream_defaults();
    StreamingDefaults {
        fps: defaults.fps,
        quality: defaults.quality,
        max_width: defaults.max_width,
    }
}

/// The node-wide stream defaults every camera inherits.
pub fn streaming(ctx: &AppContext, _req: &Req) -> HandlerResult {
    Ok(reply(&streaming_defaults(ctx)))
}

pub fn update_streaming(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    let fps = body.opt_int("fps", int().ge(1).le(60));
    let quality = body.opt_int("quality", int().ge(1).le(100));
    let max_width = body.opt_int("max_width", int().ge(0).le(3840));
    problems.finish()?;
    {
        let mut config = ctx.config.write();
        if let Some(fps) = fps {
            config.stream.default_fps = fps;
        }
        if let Some(quality) = quality {
            config.stream.jpeg_quality = quality;
        }
        if let Some(max_width) = max_width {
            config.stream.max_width = max_width;
        }
        config.save().map_err(ApiError::internal)?;
    }
    Ok(reply(&streaming_defaults(ctx)))
}
