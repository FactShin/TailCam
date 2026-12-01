//! One settings document per camera: `/api/v2/...`.
//!
//! New in 2.0. In 1.x a camera's behaviour was spread over three places: its
//! own row, the node-wide `[stream]`, `[motion]` and `[detection]` sections,
//! and whatever the device happened to be set to. Here every camera has one
//! document that says what it does, edited from any node in the fleet:
//!
//! - every value in it is concrete: what this camera does right now;
//! - `following_defaults` lists the values that were never set for this
//!   camera and so follow its node's defaults;
//! - a PATCH changes only what it names, and `null` puts a value back to
//!   following the default (or, for a device control, to the device's own).
//!
//! The document lives on the node that owns the camera, because that node's
//! capture thread is what applies it. Any node answers for any camera and
//! passes the request on, so a client never has to know which node that is.

use std::sync::Arc;
use std::time::Duration;

use http::StatusCode;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::{json, Map, Value};
use tailcam_capture::{CameraSnapshot, DeviceCapabilities};
use tailcam_core::config::MotionConfig;
use tailcam_fleet::cluster::Peer;

use crate::api::{json as reply, json_status, ApiError, HandlerResult, Req};
use crate::context::AppContext;
use crate::principal::{self, Role};
use crate::routes::fleet::forwardable;
use crate::validate::{float, int, text, Fields, Loc, Problem, Problems};

/// `urllib.parse.quote(value, safe="/")`: a device path keeps its shape.
const PATH: &AsciiSet =
    &NON_ALPHANUMERIC.remove(b'/').remove(b'-').remove(b'_').remove(b'.').remove(b'~');

fn href(node: &str, camera_id: &str) -> String {
    format!("/api/v2/nodes/{node}/cameras/{}", utf8_percent_encode(camera_id, PATH))
}

// -- what a camera does right now -----------------------------------------------

/// The motion settings a camera runs with: its own where set, the node's
/// otherwise.
pub fn motion_settings(ctx: &AppContext, camera: &CameraSnapshot) -> MotionConfig {
    let defaults = ctx.config.read().motion.clone();
    let own = &camera.motion;
    MotionConfig {
        sensitivity: own.sensitivity.unwrap_or(defaults.sensitivity),
        min_area: own.min_area.unwrap_or(defaults.min_area),
        sample_fps: own.sample_fps.unwrap_or(defaults.sample_fps),
        cooldown_seconds: own.cooldown_seconds.unwrap_or(defaults.cooldown_seconds),
        auto_record: own.auto_record.unwrap_or(defaults.auto_record),
        record_tail_seconds: own.record_tail_seconds.unwrap_or(defaults.record_tail_seconds),
        ..defaults
    }
}

/// The detection settings a camera runs with.
pub struct DetectionSettings {
    pub enabled: bool,
    pub confidence: f64,
    pub classes: Vec<String>,
}

pub fn detection_settings(ctx: &AppContext, camera: &CameraSnapshot) -> DetectionSettings {
    let config = ctx.config.read();
    let defaults = &config.detection;
    DetectionSettings {
        enabled: camera.detection_enabled.unwrap_or(defaults.enabled),
        confidence: camera.detection.confidence.unwrap_or(defaults.confidence),
        classes: camera.detection.classes.clone().unwrap_or_else(|| defaults.classes.clone()),
    }
}

/// The smart-alert settings a camera runs with.
pub struct WatchSettings {
    pub enabled: bool,
    pub classes: Vec<String>,
}

/// A camera's own smart-alert settings, or the node's where it has none.
pub fn watch_settings(ctx: &AppContext, camera: &CameraSnapshot) -> WatchSettings {
    let config = ctx.config.read();
    let defaults = &config.watch;
    WatchSettings {
        enabled: camera.watch.enabled.unwrap_or(defaults.enabled),
        classes: camera.watch.classes.clone().unwrap_or_else(|| defaults.classes.clone()),
    }
}

/// The settings document of one of this node's cameras.
pub fn document(ctx: &AppContext, camera: &CameraSnapshot) -> Value {
    let id = &camera.descriptor.id;
    let stream = camera.stream.resolve(ctx.stream_defaults());
    let motion = motion_settings(ctx, camera);
    let detection = detection_settings(ctx, camera);
    let watch = watch_settings(ctx, camera);

    let mut following: Vec<&str> = Vec::new();
    let mut follows = |unset: bool, path: &'static str| {
        if unset {
            following.push(path);
        }
    };
    // A stored 0 for these two means "not set", as in 1.x.
    follows(camera.stream.fps.is_none_or(|fps| fps == 0), "stream.fps");
    follows(camera.stream.quality.is_none_or(|quality| quality == 0), "stream.quality");
    follows(camera.stream.max_width.is_none(), "stream.max_width");
    follows(camera.motion.sensitivity.is_none(), "motion.sensitivity");
    follows(camera.motion.min_area.is_none(), "motion.min_area");
    follows(camera.motion.sample_fps.is_none(), "motion.sample_fps");
    follows(camera.motion.cooldown_seconds.is_none(), "motion.cooldown_seconds");
    follows(camera.motion.auto_record.is_none(), "motion.auto_record");
    follows(camera.motion.record_tail_seconds.is_none(), "motion.record_tail_seconds");
    follows(camera.detection_enabled.is_none(), "detection.enabled");
    follows(camera.detection.confidence.is_none(), "detection.confidence");
    follows(camera.detection.classes.is_none(), "detection.classes");
    follows(camera.watch.enabled.is_none(), "watch.enabled");
    follows(camera.watch.classes.is_none(), "watch.classes");

    json!({
        "api": 2,
        "id": id,
        "href": href("local", id),
        "node": {
            "key": "local",
            "host": ctx.local_host,
            "name": ctx.config.read().node.name,
        },
        "name": camera.name,
        "backend": camera.descriptor.backend,
        "status": {
            "state": camera.status.as_str(),
            "fps": camera.fps,
            "error": camera.last_error,
            "recording": ctx.capture.is_recording(ctx, id),
        },
        "capture": {
            "width": camera.properties.width,
            "height": camera.properties.height,
            "fps": camera.properties.fps,
            "format": camera.capture_format.as_str(),
            "delivering": camera.delivering,
        },
        "orientation": {
            "rotation": camera.transform.rotation,
            "flip_h": camera.transform.flip_h,
            "flip_v": camera.transform.flip_v,
        },
        "controls": camera.controls,
        "stream": {
            "fps": stream.fps,
            "quality": stream.quality,
            "max_width": stream.max_width,
        },
        "motion": {
            "enabled": ctx.motion_enabled(id),
            "sensitivity": motion.sensitivity,
            "min_area": motion.min_area,
            "sample_fps": motion.sample_fps,
            "cooldown_seconds": motion.cooldown_seconds,
            "auto_record": motion.auto_record,
            "record_tail_seconds": motion.record_tail_seconds,
        },
        "detection": {
            "enabled": detection.enabled,
            "confidence": detection.confidence,
            "classes": detection.classes,
        },
        // Smart alerts for this camera: whether its motion is confirmed
        // before it alerts, and what counts as worth an alert.
        "watch": {
            "enabled": watch.enabled,
            "classes": watch.classes,
        },
        "following_defaults": following,
    })
}

/// What a 1.x node says about a camera, as much of a document as it gives.
fn document_from_v1(item: &Value) -> Option<Value> {
    let id = item.get("id")?.as_str()?;
    let field = |name: &str| item.get(name).cloned().unwrap_or(Value::Null);
    Some(json!({
        "api": 1,
        "id": id,
        "name": field("name"),
        "backend": field("backend"),
        "status": {
            "state": field("status"),
            "fps": field("fps"),
            "error": field("last_error"),
            "recording": field("recording"),
        },
        "capture": {
            "width": field("width"),
            "height": field("height"),
            "fps": item.pointer("/properties/fps").cloned().unwrap_or(Value::Null),
        },
        "orientation": field("transform"),
        "stream": field("stream"),
        "motion": { "enabled": field("motion_enabled") },
        "detection": { "enabled": field("detection_enabled") },
    }))
}

/// Re-address a document that came from a peer: from here, that node is not
/// "local".
fn readdress(mut document: Value, peer: &Peer) -> Value {
    let id = document.get("id").and_then(Value::as_str).unwrap_or("").to_string();
    if let Some(map) = document.as_object_mut() {
        if map.get("api") == Some(&json!(2)) {
            map.insert("href".to_string(), json!(href(&peer.key, &id)));
        }
        map.insert(
            "node".to_string(),
            json!({ "key": peer.key, "host": peer.host, "name": peer.node_name }),
        );
    }
    document
}

// -- reaching the node that owns a camera ---------------------------------------

fn is_local(req: &Req) -> bool {
    req.param("node_key") == "local"
}

async fn peer(ctx: &AppContext, key: &str) -> Result<Peer, ApiError> {
    if let Some(peer) = ctx.cluster.peer(key) {
        return Ok(peer);
    }
    ctx.cluster.peers().await;
    ctx.cluster.peer(key).ok_or_else(|| ApiError::not_found("unknown node"))
}

/// Pass a request for a camera on to the node that owns it.
async fn forward(ctx: &AppContext, req: &Req, suffix: &str) -> HandlerResult {
    let peer = peer(ctx, req.param("node_key")).await?;
    if peer.version.as_deref().is_some_and(|version| version.starts_with("1.")) {
        return Err(ApiError::with_code(
            StatusCode::NOT_IMPLEMENTED,
            format!(
                "{} runs TailCam {}, which has no per-camera settings document. Update that node \
                 to use this.",
                peer.host,
                peer.version.as_deref().unwrap_or("1.x"),
            ),
            "peer_v1",
        ));
    }
    let path = format!("{}{}{suffix}", peer.base_url, href("local", req.param("camera_id")),);
    let unreachable = || ApiError::new(StatusCode::BAD_GATEWAY, "peer unreachable");
    let response = ctx
        .cluster
        .client()
        .request(req.method.clone(), path)
        .headers(forwardable(&req.headers, &["host", "content-length"]))
        .body(req.body.clone())
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|_| unreachable())?;
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let body: Value = response
        .json()
        .await
        .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "peer returned invalid JSON"))?;
    if status.is_success() {
        let body = if body.get("api").is_some() { readdress(body, &peer) } else { body };
        return Ok(json_status(status, &body));
    }
    // What a v2 peer says about the caller's own input (a missing camera, a
    // value out of range) is worth passing back. Anything else could be a
    // proxy's page or carry details of the peer: keep the status only.
    if matches!(status.as_u16(), 400 | 403 | 404 | 409 | 422) && body.get("detail").is_some() {
        return Ok(json_status(status, &body));
    }
    Err(ApiError::new(status, "peer rejected the request"))
}

async fn locally(
    ctx: Arc<AppContext>,
    req: Req,
    handler: fn(&AppContext, &Req) -> HandlerResult,
) -> HandlerResult {
    tokio::task::spawn_blocking(move || handler(&ctx, &req)).await.map_err(ApiError::internal)?
}

fn find(ctx: &AppContext, req: &Req) -> Result<CameraSnapshot, ApiError> {
    ctx.manager.get(req.param("camera_id")).ok_or_else(|| ApiError::not_found("camera not found"))
}

// -- reading ----------------------------------------------------------------------

/// `GET /api/v2/cameras`: every camera in the fleet with its document.
/// `?scope=local` limits it to this node's own.
pub async fn list(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let problems = Problems::new();
    let scope = Fields::query(&req, &problems).literal_or("scope", "fleet", &["fleet", "local"]);
    problems.finish()?;
    let mut all: Vec<Value> = {
        let ctx = ctx.clone();
        tokio::task::spawn_blocking(move || {
            ctx.manager.list().iter().map(|camera| document(&ctx, camera)).collect()
        })
        .await
        .map_err(ApiError::internal)?
    };
    if scope == "fleet" {
        for peer in ctx.cluster.peers().await.into_iter().filter(|peer| peer.online) {
            all.extend(peer_documents(&ctx, &peer).await);
        }
    }
    Ok(reply(&all))
}

/// A peer's cameras: its own documents if it speaks v2, otherwise what its
/// 1.x camera list says.
async fn peer_documents(ctx: &AppContext, peer: &Peer) -> Vec<Value> {
    let get = |path: &'static str| async move {
        let request = ctx
            .cluster
            .client()
            .get(format!("{}{path}", peer.base_url))
            .query(&[("scope", "local")])
            .timeout(Duration::from_secs(5));
        let response = request.send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        response.json::<Vec<Value>>().await.ok()
    };
    let speaks_v2 = !peer.version.as_deref().is_some_and(|version| version.starts_with("1."));
    let documents = if speaks_v2 { get("/api/v2/cameras").await } else { None };
    let documents = match documents {
        Some(documents) => documents,
        None => get("/api/cameras")
            .await
            .unwrap_or_default()
            .iter()
            .filter_map(document_from_v1)
            .collect(),
    };
    documents.into_iter().map(|document| readdress(document, peer)).collect()
}

fn get_local(ctx: &AppContext, req: &Req) -> HandlerResult {
    Ok(reply(&document(ctx, &find(ctx, req)?)))
}

/// `GET /api/v2/nodes/{node}/cameras/{id}`
pub async fn get(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    if is_local(&req) {
        return locally(ctx, req, get_local).await;
    }
    forward(&ctx, &req, "").await
}

fn capabilities_local(ctx: &AppContext, req: &Req) -> HandlerResult {
    let camera = find(ctx, req)?;
    let offered = ctx.manager.capabilities(&camera.descriptor.id);
    let available = offered.is_some();
    let DeviceCapabilities { formats, controls } = offered.unwrap_or_default();
    Ok(reply(&json!({
        "available": available,
        // Why there is nothing to show, when there is not.
        "reason": if available {
            Value::Null
        } else if camera.descriptor.backend == "v4l2" {
            json!("The camera did not answer. It may be unplugged, or in use by another program.")
        } else {
            json!("This kind of camera does not report its formats and controls yet.")
        },
        "formats": formats,
        "controls": controls,
    })))
}

/// `GET /api/v2/nodes/{node}/cameras/{id}/capabilities`: what the device
/// offers: its formats and sizes, and its controls with their ranges.
pub async fn capabilities(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    if is_local(&req) {
        return locally(ctx, req, capabilities_local).await;
    }
    forward(&ctx, &req, "/capabilities").await
}

// -- changing ---------------------------------------------------------------------

/// What a PATCH says about one value.
enum Change<T> {
    Keep,
    /// Sent as null: back to the default.
    Reset,
    Set(T),
}

fn change<T>(fields: &Fields<'_>, name: &str, value: Option<T>) -> Change<T> {
    match value {
        Some(value) => Change::Set(value),
        None if fields.raw(name).is_some_and(Value::is_null) => Change::Reset,
        None => Change::Keep,
    }
}

/// Put a change into a settings patch: a value, or null to clear it.
fn patch<T: serde::Serialize>(section: &mut Map<String, Value>, name: &str, change: Change<T>) {
    match change {
        Change::Keep => {}
        Change::Reset => {
            section.insert(name.to_string(), Value::Null);
        }
        Change::Set(value) => {
            section.insert(name.to_string(), json!(value));
        }
    }
}

fn problem(problems: &Problems, loc: &[&str], kind: &str, message: String, input: &Value) {
    problems.push(Problem {
        kind: kind.to_string(),
        loc: loc.iter().map(|part| Loc::from(*part)).collect(),
        msg: message,
        input: input.clone(),
        ctx: None,
    });
}

fn update_local(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Operator)?;
    let camera = find(ctx, req)?;
    let id = camera.descriptor.id.clone();

    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    body.forbid_extra(&[
        "name",
        "capture",
        "orientation",
        "controls",
        "stream",
        "motion",
        "detection",
        "watch",
    ]);
    let name = body.opt_str("name", text().min(1).max(100));
    let mut settings = Map::new();

    if let Some(capture) = body.opt_object("capture") {
        capture.forbid_extra(&["width", "height", "fps", "format"]);
        let mut properties = camera.properties.clone();
        let defaults = tailcam_capture::CameraProperties::default();
        let width = change(&capture, "width", capture.opt_int("width", int().ge(16).le(7680)));
        let height = change(&capture, "height", capture.opt_int("height", int().ge(16).le(4320)));
        let fps = change(&capture, "fps", capture.opt_int("fps", int().ge(1).le(240)));
        for (slot, wanted, default) in [
            (&mut properties.width, width, defaults.width),
            (&mut properties.height, height, defaults.height),
            (&mut properties.fps, fps, defaults.fps),
        ] {
            match wanted {
                Change::Keep => {}
                Change::Reset => *slot = default,
                Change::Set(value) => *slot = value as u32,
            }
        }
        if properties != camera.properties {
            settings.insert("properties".to_string(), json!(properties));
        }
        match change(&capture, "format", capture.opt_literal("format", &["auto", "raw"])) {
            Change::Keep => {}
            Change::Reset => {
                settings.insert("capture_format".to_string(), json!("auto"));
            }
            Change::Set(format) => {
                settings.insert("capture_format".to_string(), json!(format));
            }
        }
    }

    if let Some(orientation) = body.opt_object("orientation") {
        orientation.forbid_extra(&["rotation", "flip_h", "flip_v"]);
        let rotation = orientation.opt_int("rotation", int());
        if rotation.is_some_and(|angle| ![0, 90, 180, 270].contains(&angle)) {
            orientation.reject("rotation", "rotation must be 0, 90, 180 or 270");
        }
        settings.insert(
            "transform".to_string(),
            json!({
                "rotation": rotation.unwrap_or(i64::from(camera.transform.rotation)),
                "flip_h": orientation.opt_bool("flip_h").unwrap_or(camera.transform.flip_h),
                "flip_v": orientation.opt_bool("flip_v").unwrap_or(camera.transform.flip_v),
            }),
        );
    }

    if let Some(stream) = body.opt_object("stream") {
        stream.forbid_extra(&["fps", "quality", "max_width"]);
        let mut section = Map::new();
        for (key, rule) in [
            ("fps", int().ge(1).le(60)),
            ("quality", int().ge(1).le(100)),
            ("max_width", int().ge(0).le(3840)),
        ] {
            patch(&mut section, key, change(&stream, key, stream.opt_int(key, rule)));
        }
        settings.insert("stream".to_string(), Value::Object(section));
    }

    let mut motion_switch = None;
    let mut motion_changed = false;
    if let Some(motion) = body.opt_object("motion") {
        motion.forbid_extra(&[
            "enabled",
            "sensitivity",
            "min_area",
            "sample_fps",
            "cooldown_seconds",
            "auto_record",
            "record_tail_seconds",
        ]);
        motion_switch = motion.opt_bool("enabled");
        let mut section = Map::new();
        for (key, rule) in [
            ("sensitivity", int().ge(1).le(100)),
            ("min_area", int().ge(1).le(1_000_000)),
            ("sample_fps", int().ge(1).le(30)),
        ] {
            patch(&mut section, key, change(&motion, key, motion.opt_int(key, rule)));
        }
        for (key, rule) in [
            ("cooldown_seconds", float().ge(0.0).le(3600.0)),
            ("record_tail_seconds", float().ge(0.0).le(600.0)),
        ] {
            patch(&mut section, key, change(&motion, key, motion.opt_float(key, rule)));
        }
        patch(
            &mut section,
            "auto_record",
            change(&motion, "auto_record", motion.opt_bool("auto_record")),
        );
        motion_changed = !section.is_empty();
        settings.insert("motion".to_string(), Value::Object(section));
    }

    let mut detection_changed = false;
    if let Some(detection) = body.opt_object("detection") {
        detection.forbid_extra(&["enabled", "confidence", "classes"]);
        match change(&detection, "enabled", detection.opt_bool("enabled")) {
            Change::Keep => {}
            Change::Reset => {
                settings.insert("detection_enabled".to_string(), Value::Null);
            }
            Change::Set(enabled) => {
                settings.insert("detection_enabled".to_string(), json!(enabled));
            }
        }
        let mut section = Map::new();
        let confidence = detection.opt_float("confidence", float().ge(0.05).le(0.95));
        patch(&mut section, "confidence", change(&detection, "confidence", confidence));
        let classes = detection.str_list("classes", true).map(|classes| {
            classes
                .iter()
                .map(|class| class.trim().to_lowercase())
                .filter(|class| !class.is_empty())
                .collect::<Vec<_>>()
        });
        patch(&mut section, "classes", change(&detection, "classes", classes));
        settings.insert("detection".to_string(), Value::Object(section));
        detection_changed = true;
    }

    if let Some(watch) = body.opt_object("watch") {
        watch.forbid_extra(&["enabled", "classes"]);
        let mut section = Map::new();
        patch(&mut section, "enabled", change(&watch, "enabled", watch.opt_bool("enabled")));
        let classes = watch.str_list("classes", true).map(|classes| {
            let mut cleaned: Vec<String> = Vec::new();
            for class in classes {
                let class = class.trim().to_lowercase();
                if !class.is_empty() && !cleaned.contains(&class) {
                    cleaned.push(class);
                }
            }
            cleaned
        });
        patch(&mut section, "classes", change(&watch, "classes", classes));
        settings.insert("watch".to_string(), Value::Object(section));
    }

    // Device controls are checked against what the device itself reports,
    // so a value it would refuse is a 422 here and not a silent no-op there.
    let mut set_controls = Map::new();
    let mut reset_controls: Vec<(String, Option<i64>)> = Vec::new();
    let wanted = match body.raw("controls") {
        None | Some(Value::Null) => None,
        Some(Value::Object(wanted)) => Some(wanted),
        Some(other) => {
            let message = "Input should be an object of control name to value".to_string();
            problem(&problems, &["body", "controls"], "dict_type", message, other);
            None
        }
    };
    if let Some(wanted) = wanted.filter(|wanted| !wanted.is_empty()) {
        let Some(offered) = ctx.manager.capabilities(&id) else {
            return Err(ApiError::conflict(
                "This camera cannot be asked about its controls right now. Check that it is \
                 connected, then try again.",
            ));
        };
        for (control_name, value) in wanted {
            let loc = ["body", "controls", control_name.as_str()];
            let Some(control) = offered.controls.iter().find(|c| &c.name == control_name) else {
                let message = "This camera has no control with that name".to_string();
                problem(&problems, &loc, "value_error", message, value);
                continue;
            };
            let number = match value {
                Value::Null => {
                    reset_controls.push((control_name.clone(), Some(control.default)));
                    continue;
                }
                Value::Bool(flag) => Some(i64::from(*flag)),
                Value::Number(number) => number.as_i64(),
                _ => None,
            };
            let Some(number) = number else {
                let message = "Input should be a whole number".to_string();
                problem(&problems, &loc, "int_type", message, value);
                continue;
            };
            match control.refuses(number) {
                Some(why) => {
                    problem(&problems, &loc, "value_error", format!("Value error, {why}"), value)
                }
                None => {
                    set_controls.insert(control_name.clone(), json!(number));
                }
            }
        }
    }
    problems.finish()?;

    if let Some(name) = name {
        ctx.manager.rename(&id, name.trim());
    }
    if !set_controls.is_empty() {
        settings.insert("controls".to_string(), Value::Object(set_controls));
    }
    if !settings.is_empty() {
        ctx.manager.update_settings(&id, &Value::Object(settings));
    }
    for (control_name, default) in reset_controls {
        ctx.manager.reset_control(&id, &control_name, default.unwrap_or(0));
    }
    match motion_switch {
        Some(true) => {
            // Start again so new settings sent in the same request apply.
            ctx.disable_motion(&id, false);
            ctx.enable_motion(&id, true)?;
        }
        Some(false) => ctx.disable_motion(&id, true),
        None if motion_changed && ctx.motion_enabled(&id) => {
            ctx.disable_motion(&id, false);
            ctx.enable_motion(&id, false)?;
        }
        None => {}
    }
    if detection_changed {
        // The overlay should show the new settings on its next poll.
        ctx.ai.clear_detections();
    }
    Ok(reply(&document(ctx, &find(ctx, req)?)))
}

/// `PATCH /api/v2/nodes/{node}/cameras/{id}`: change part of the document.
pub async fn update(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    if is_local(&req) {
        return locally(ctx, req, update_local).await;
    }
    // The node the request came through is the gate; the peer then decides
    // whether it trusts this node.
    principal::require(&req, Role::Operator)?;
    forward(&ctx, &req, "").await
}

/// `GET` / `PATCH /api/v2/defaults`: what a camera does until it has a value
/// of its own. These are this node's `[stream]`, `[motion]` and `[detection]`
/// settings.
pub fn defaults(ctx: &AppContext, _req: &Req) -> HandlerResult {
    let config = ctx.config.read();
    Ok(reply(&json!({
        "stream": {
            "fps": config.stream.default_fps,
            "quality": config.stream.jpeg_quality,
            "max_width": config.stream.max_width,
        },
        "motion": {
            "sensitivity": config.motion.sensitivity,
            "min_area": config.motion.min_area,
            "sample_fps": config.motion.sample_fps,
            "cooldown_seconds": config.motion.cooldown_seconds,
            "auto_record": config.motion.auto_record,
            "record_tail_seconds": config.motion.record_tail_seconds,
        },
        "detection": {
            "enabled": config.detection.enabled,
            "confidence": config.detection.confidence,
            "classes": config.detection.classes,
        },
    })))
}

pub fn update_defaults(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Admin)?;
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    body.forbid_extra(&["stream", "motion", "detection"]);
    let stream = body.opt_object("stream");
    let motion = body.opt_object("motion");
    let detection = body.opt_object("detection");

    let (mut fps, mut quality, mut max_width) = (None, None, None);
    if let Some(stream) = &stream {
        stream.forbid_extra(&["fps", "quality", "max_width"]);
        fps = stream.opt_int("fps", int().ge(1).le(60));
        quality = stream.opt_int("quality", int().ge(1).le(100));
        max_width = stream.opt_int("max_width", int().ge(0).le(3840));
    }
    let (mut sensitivity, mut min_area, mut sample_fps) = (None, None, None);
    let (mut cooldown, mut tail, mut auto_record) = (None, None, None);
    if let Some(motion) = &motion {
        motion.forbid_extra(&[
            "sensitivity",
            "min_area",
            "sample_fps",
            "cooldown_seconds",
            "auto_record",
            "record_tail_seconds",
        ]);
        sensitivity = motion.opt_int("sensitivity", int().ge(1).le(100));
        min_area = motion.opt_int("min_area", int().ge(1).le(1_000_000));
        sample_fps = motion.opt_int("sample_fps", int().ge(1).le(30));
        cooldown = motion.opt_float("cooldown_seconds", float().ge(0.0).le(3600.0));
        tail = motion.opt_float("record_tail_seconds", float().ge(0.0).le(600.0));
        auto_record = motion.opt_bool("auto_record");
    }
    let (mut enabled, mut confidence, mut classes) = (None, None, None);
    if let Some(detection) = &detection {
        detection.forbid_extra(&["enabled", "confidence", "classes"]);
        enabled = detection.opt_bool("enabled");
        confidence = detection.opt_float("confidence", float().ge(0.05).le(0.95));
        classes = detection.str_list("classes", true);
    }
    problems.finish()?;

    let local_detection = {
        let mut config = ctx.config.write();
        macro_rules! set {
            ($($target:expr => $value:expr),* $(,)?) => {$(
                if let Some(value) = $value {
                    $target = value;
                }
            )*};
        }
        set!(
            config.stream.default_fps => fps,
            config.stream.jpeg_quality => quality,
            config.stream.max_width => max_width,
            config.motion.sensitivity => sensitivity,
            config.motion.min_area => min_area,
            config.motion.sample_fps => sample_fps,
            config.motion.cooldown_seconds => cooldown,
            config.motion.record_tail_seconds => tail,
            config.motion.auto_record => auto_record,
            config.detection.enabled => enabled,
            config.detection.confidence => confidence,
        );
        if let Some(classes) = classes {
            config.detection.classes = classes
                .iter()
                .map(|class| class.trim().to_lowercase())
                .filter(|class| !class.is_empty())
                .collect();
        }
        config.save().map_err(ApiError::internal)?;
        config.detection.enabled && config.detection.node.trim().is_empty()
    };
    if detection.is_some() {
        ctx.ai.clear_detections();
        if local_detection {
            ctx.ai.detector.ensure_ready();
        } else {
            ctx.ai.detector.release();
        }
    }
    if motion.is_some() {
        // Cameras that follow the defaults pick the new ones up now.
        for id in ctx.manager.motion_enabled_ids() {
            if ctx.motion_enabled(&id) {
                ctx.disable_motion(&id, false);
                ctx.enable_motion(&id, false)?;
            }
        }
    }
    defaults(ctx, req)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_keep_a_device_path_readable() {
        assert_eq!(href("local", "/dev/video0"), "/api/v2/nodes/local/cameras//dev/video0");
        assert_eq!(
            href("porch", "USB Camera #2"),
            "/api/v2/nodes/porch/cameras/USB%20Camera%20%232"
        );
    }

    #[test]
    fn a_1x_camera_becomes_a_partial_document() {
        let item = json!({
            "id": "/dev/video0", "name": "Door", "backend": "v4l2", "status": "online",
            "fps": 29.5, "width": 1280, "height": 720, "recording": false,
            "motion_enabled": true, "detection_enabled": false, "last_error": null,
            "properties": {"width": 1280, "height": 720, "fps": 30},
            "transform": {"rotation": 90, "flip_h": false, "flip_v": false},
            "stream": {"fps": 15, "quality": 80, "max_width": 1280},
        });
        let document = document_from_v1(&item).unwrap();
        assert_eq!(document["api"], 1);
        assert_eq!(document["capture"], json!({"width": 1280, "height": 720, "fps": 30}));
        assert_eq!(document["orientation"]["rotation"], 90);
        assert_eq!(document["motion"]["enabled"], true);
        assert!(document_from_v1(&json!({"name": "no id"})).is_none());
    }
}
