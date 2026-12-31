//! Analysis settings and work: `/api/ai...`, `/api/detection`,
//! `/api/detect-image`, and the per-camera detection overlay.
//!
//! Ported from `src/tailcam/web/routes_api.py`. Every handler here runs on a
//! blocking thread: they talk to Ollama, a detection node, or run a model.

use std::time::Duration;

use http::StatusCode;
use serde_json::{json, Value};
use tailcam_ai::{DetectOptions, Detection, Pipeline, PullState};
use tailcam_capture::ONE_SHOT_TIMEOUT;
use tailcam_imaging::{jpeg, RgbImage};

use crate::ai::analysis_pixels;
use crate::api::{json as reply, ApiError, HandlerResult, Req};
use crate::context::AppContext;
use crate::routes::v2::detection_settings;
use crate::validate::{float, text, Fields, Problems};

/// How long one camera's boxes are reused, so several open viewers cost one
/// inference.
const DETECT_CACHE: Duration = Duration::from_secs(1);

/// The largest image a peer may post for analysis.
const MAX_IMAGE_BYTES: usize = 12 * 1024 * 1024;

fn boxes(detections: &[Detection]) -> Value {
    Value::Array(
        detections
            .iter()
            .map(|d| {
                json!({
                    "label": d.label,
                    "cx": d.cx.clamp(0.0, 1.0),
                    "cy": d.cy.clamp(0.0, 1.0),
                    "w": d.w.clamp(f64::MIN_POSITIVE, 1.0),
                    "h": d.h.clamp(f64::MIN_POSITIVE, 1.0),
                    "confidence": d.confidence.clamp(0.0, 1.0),
                })
            })
            .collect(),
    )
}

fn pipeline(pipeline: &Pipeline) -> Value {
    json!({
        "mode": pipeline.mode,
        "model_name": pipeline.model_name,
        "task": pipeline.task,
        "error": pipeline.error,
    })
}

/// Whether the model list, pull and load endpoints apply: they are Ollama's.
fn is_ollama(ctx: &AppContext) -> bool {
    ctx.has_role("analysis") && ctx.config.read().ai.provider == "ollama"
}

// -- the per-camera overlay --------------------------------------------------

/// Bounding boxes for the camera's latest frame. Polled about every 1.5 s by
/// each open viewer, so "detection is off" must be a cheap 200. Results are
/// kept for a second per camera.
pub fn camera_detect(ctx: &AppContext, req: &Req) -> HandlerResult {
    ctx.require_role("capture")?;
    let camera_id = req.param("camera_id");
    let inactive = || {
        Ok(reply(&json!({
            "camera_id": camera_id,
            "detector_active": false,
            "model_name": null,
            "boxes": [],
            "note": "",
        })))
    };
    let Some(camera) = ctx.manager.get(camera_id) else { return inactive() };
    if !detection_settings(ctx, &camera).enabled || !ctx.ai.inference.detection_active() {
        return inactive();
    }
    if let Some(cached) = ctx.ai.cached_detection(camera_id, DETECT_CACHE) {
        return Ok(reply(&cached));
    }
    let buffer =
        ctx.manager.get_buffer(camera_id).ok_or_else(|| ApiError::not_found("camera not found"))?;

    let lock = ctx.ai.detect_lock(camera_id);
    let _one_per_camera = lock.lock();
    if let Some(cached) = ctx.ai.cached_detection(camera_id, DETECT_CACHE) {
        return Ok(reply(&cached));
    }
    let image = buffer
        .await_fresh(ONE_SHOT_TIMEOUT)
        .and_then(|frame| analysis_pixels(&frame))
        .ok_or_else(|| ApiError::unavailable("no frame available"))?;
    // The camera's own confidence and class filter, where it has them.
    let options = DetectOptions {
        confidence: camera.detection.confidence,
        classes: camera.detection.classes.as_deref(),
    };
    let found = ctx.ai.inference.detect_with(&image, &options).unwrap_or_default();
    let result = json!({
        "camera_id": camera_id,
        "detector_active": true,
        "model_name": ctx.detection_model_name(),
        "boxes": boxes(&found),
        "note": ctx.ai.inference.detection_note(),
    });
    ctx.ai.store_detection(camera_id, &result);
    Ok(reply(&result))
}

// -- detection for peers -------------------------------------------------------

/// Any image format a peer may send. 1.x decoded whatever OpenCV could read;
/// TailCam nodes only ever send JPEG.
fn decode_image(body: &[u8]) -> Option<RgbImage> {
    jpeg::decode(body).ok()
}

/// Detect objects in (`mode=detect`) or label (`mode=analyze`) one uploaded
/// image with this node's pipeline. Peers whose `[detection] node` points
/// here send their frames to this endpoint, so a Pi can stream while a bigger
/// box runs the models.
pub fn detect_image(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let mode = Fields::query(req, &problems).str_or(
        "mode",
        "detect",
        text().pattern("^(detect|analyze)$"),
    );
    problems.finish()?;
    ctx.require_role("analysis")?;
    if req.body.is_empty() || req.body.len() > MAX_IMAGE_BYTES {
        return Err(ApiError::bad_request("image body required (max 12 MB)"));
    }
    let image =
        decode_image(&req.body).ok_or_else(|| ApiError::bad_request("could not decode image"))?;
    let inference = &ctx.ai.inference;
    if mode == "analyze" {
        let analysis = inference.analyze(&image);
        return Ok(reply(&json!({
            "detector_active": inference.enabled(),
            "model_name": ctx.detection_model_name(),
            "boxes": [],
            "label": analysis.as_ref().map(|a| &a.label),
            "description": analysis.as_ref().map(|a| &a.description),
            "confidence": analysis.as_ref().map(|a| a.confidence),
        })));
    }
    if !inference.detection_active() {
        return Ok(reply(&json!({
            "detector_active": false,
            "model_name": null,
            "boxes": [],
            "label": null,
            "description": null,
            "confidence": null,
        })));
    }
    let found = inference.detect(&image).unwrap_or_default();
    Ok(reply(&json!({
        "detector_active": true,
        "model_name": ctx.detection_model_name(),
        "boxes": boxes(&found),
        "label": null,
        "description": null,
        "confidence": null,
    })))
}

// -- built-in detection settings ---------------------------------------------

fn detection_status(ctx: &AppContext) -> Value {
    let status = ctx.ai.detector.status();
    let remote = ctx.remote_detector().map(|remote| remote.status());
    let config = ctx.config.read();
    let detection = &config.detection;
    json!({
        "enabled": if remote.is_some() { detection.enabled } else { status.enabled },
        "engine": status.engine,
        "model": status.model,
        "status": if remote.is_some() { "remote" } else { status.status.as_str() },
        "percent": status.percent,
        "detail": status.detail,
        "error": status.error,
        "confidence": detection.confidence,
        "classes": detection.classes,
        "overlay_default": detection.overlay_default,
        "node": detection.node,
        "node_reachable": remote.as_ref().is_none_or(|remote| remote.reachable),
        "node_error": remote.map(|remote| remote.error).unwrap_or_default(),
        "low_power_host": tailcam_core::hostinfo::profile().low_power,
    })
}

/// Built-in object detection: engine, model, download progress.
pub fn detection_info(ctx: &AppContext, _req: &Req) -> HandlerResult {
    Ok(reply(&detection_status(ctx)))
}

/// Change built-in detection settings. Saved, and in effect at once.
pub fn update_detection(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    let enabled = body.opt_bool("enabled");
    let confidence = body.opt_float("confidence", float().ge(0.0).le(1.0));
    let classes = body.str_list("classes", true);
    let overlay_default = body.opt_bool("overlay_default");
    let node = body.opt_str("node", text().max(300));
    problems.finish()?;

    let local = {
        let mut config = ctx.config.write();
        let detection = &mut config.detection;
        if let Some(node) = &node {
            detection.node = node.trim().to_string();
        }
        if let Some(enabled) = enabled {
            detection.enabled = enabled;
        }
        if let Some(confidence) = confidence {
            detection.confidence = confidence.clamp(0.05, 0.95);
        }
        if let Some(classes) = classes {
            detection.classes =
                classes.iter().map(|c| c.trim().to_string()).filter(|c| !c.is_empty()).collect();
        }
        if let Some(overlay_default) = overlay_default {
            detection.overlay_default = overlay_default;
        }
        config.save().map_err(ApiError::internal)?;
        config.detection.enabled && config.detection.node.is_empty()
    };
    if node.is_some() {
        // Drop per-camera results so the new source takes over at once.
        ctx.ai.clear_detections();
    }
    if !local {
        ctx.ai.detector.release();
    } else if enabled == Some(true) {
        ctx.ai.detector.ensure_ready();
    }
    Ok(reply(&detection_status(ctx)))
}

// -- the analyzer ---------------------------------------------------------------

fn ai_status(ctx: &AppContext) -> Value {
    let (reachable, present) =
        if is_ollama(ctx) { ctx.ai.analyzer.health() } else { (false, None) };
    let described = ctx.ai.inference.describe();
    let config = ctx.config.read();
    json!({
        "enabled": config.ai.enabled && ctx.has_role("analysis"),
        "reachable": reachable,
        "model": config.ai.model,
        "model_present": present.is_some(),
        "base_url": config.ai.base_url,
        "provider": config.ai.provider,
        "pipeline": pipeline(&described),
    })
}

/// Analyzer status for the dashboard: is Ollama reachable, is the model there.
pub fn info(ctx: &AppContext, _req: &Req) -> HandlerResult {
    Ok(reply(&ai_status(ctx)))
}

/// Switch motion analysis on or off and set the model and Ollama address.
/// The analyzer reads the configuration live, so no restart is needed.
pub fn update(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    let enabled = body.opt_bool("enabled");
    let model = body.opt_str("model", text());
    let base_url = body.opt_str("base_url", text());
    let provider = body.opt_str("provider", text());
    problems.finish()?;
    {
        let mut config = ctx.config.write();
        let ai = &mut config.ai;
        if let Some(enabled) = enabled {
            ai.enabled = enabled;
        }
        if let Some(model) = model.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
            ai.model = model.to_string();
        }
        if let Some(base_url) = base_url.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
            ai.base_url = base_url.trim_end_matches('/').to_string();
        }
        if let Some(provider) = provider.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            ai.provider = provider.to_string();
        }
        config.save().map_err(ApiError::internal)?;
    }
    Ok(reply(&ai_status(ctx)))
}

/// Analyze one live frame through the same pipeline motion events use, so a
/// setup can be checked without waiting for something to move.
pub fn test(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    let camera_id = body.req_str("camera_id", text());
    problems.finish()?;
    ctx.require_role("analysis")?;
    let buffer = ctx
        .manager
        .get_buffer(&camera_id)
        .ok_or_else(|| ApiError::not_found("camera not found"))?;

    let result = |ok: bool, engine: &str, error: &str| {
        json!({
            "ok": ok, "engine": engine, "label": null, "confidence": null,
            "description": null, "error": error,
        })
    };
    let image = buffer.await_fresh(ONE_SHOT_TIMEOUT).and_then(|frame| analysis_pixels(&frame));
    let Some(image) = image else {
        return Ok(reply(&result(false, "", "no frame available from this camera")));
    };
    let described = ctx.ai.inference.describe();
    if described.mode == "off" {
        let why = if described.error.is_empty() {
            "AI analysis is off — enable it or activate a model"
        } else {
            &described.error
        };
        return Ok(reply(&result(false, "", why)));
    }
    let Some(analysis) = ctx.ai.inference.analyze(&image) else {
        return Ok(reply(&result(
            false,
            described.mode,
            "analysis returned nothing (is the model reachable and pulled?)",
        )));
    };
    Ok(reply(&json!({
        "ok": true,
        "engine": described.mode,
        "label": analysis.label,
        "confidence": analysis.confidence,
        "description": analysis.description,
        "error": "",
    })))
}

/// The models installed in the configured Ollama.
pub fn models(ctx: &AppContext, _req: &Req) -> HandlerResult {
    let (reachable, installed) =
        if is_ollama(ctx) { ctx.ai.analyzer.installed_models() } else { (false, Vec::new()) };
    let config = ctx.config.read();
    Ok(reply(&json!({
        "reachable": reachable,
        "base_url": config.ai.base_url,
        "active_model": config.ai.model,
        "installed": installed,
    })))
}

fn pull_state(state: &PullState) -> Value {
    json!({
        "model": state.model,
        "active": state.active,
        "status": state.status,
        "completed": state.completed,
        "total": state.total,
        "percent": state.percent(),
        "detail": state.detail,
        "error": state.error,
    })
}

fn model_request(req: &Req) -> Result<String, ApiError> {
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    let model = body.req_str("model", text().min(1).max(200));
    problems.finish()?;
    Ok(model)
}

fn require_ollama(ctx: &AppContext) -> Result<(), ApiError> {
    ctx.require_role("analysis")?;
    if !is_ollama(ctx) {
        return Err(ApiError::bad_request("Active AI provider is not Ollama"));
    }
    Ok(())
}

/// Start downloading a model into Ollama. Runs in the background; poll
/// `GET /api/ai/pull` for progress.
pub fn pull(ctx: &AppContext, req: &Req) -> HandlerResult {
    let model = model_request(req)?;
    require_ollama(ctx)?;
    if !ctx.ai.analyzer.installed_models().0 {
        return Err(ApiError::new(StatusCode::BAD_GATEWAY, "Ollama is not reachable"));
    }
    Ok(reply(&pull_state(&ctx.ai.pulls.start(&model))))
}

/// Progress of the model download, for the dashboard's progress bar.
pub fn pull_status(ctx: &AppContext, _req: &Req) -> HandlerResult {
    Ok(reply(&pull_state(&ctx.ai.pulls.status())))
}

/// Warm a model into Ollama's memory so the first analysis is fast.
pub fn load(ctx: &AppContext, req: &Req) -> HandlerResult {
    let model = model_request(req)?;
    require_ollama(ctx)?;
    if !ctx.ai.analyzer.load(&model) {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "ollama load failed (model present and reachable?)",
        ));
    }
    Ok(reply(&ai_status(ctx)))
}
