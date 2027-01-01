//! The local-AI setup in one view: `GET /api/v2/ai`, `POST /api/v2/ai/check`.
//!
//! New in 2.0. In 1.x the answer to "what is looking at my cameras, and why
//! is it not labelling anything?" was spread over the detection settings,
//! the AI settings, the model registry and the node's roles. This puts it in
//! one document: where boxes come from, where event labels come from, the
//! state of each possible source, and for anything that is not working, the
//! next step in plain words.

use std::time::Instant;

use serde_json::{json, Value};
use tailcam_ai::{DetectOptions, Detection};
use tailcam_capture::ONE_SHOT_TIMEOUT;

use crate::ai::analysis_pixels;
use crate::api::{json as reply, ApiError, HandlerResult, Req};
use crate::context::AppContext;
use crate::routes::v2::detection_settings;
use crate::validate::{text, Fields, Problems};

fn source_name(ctx: &AppContext, source: &str) -> &'static str {
    match source {
        "model" => "your own model",
        "ollama" if ctx.ai.analyzer.openai().is_some() => "the OpenAI-compatible vision endpoint",
        "ollama" if ctx.ai.analyzer.plugin_provider().is_some() => "a plugin's vision analyzer",
        "ollama" => "the Ollama vision model",
        "node" => "the detection node",
        "builtin" => "the built-in detector",
        _ => "nothing",
    }
}

/// Where boxes and labels come from right now: `(boxes, labels)`, each one
/// of `model`, `node`, `builtin`, `ollama` or `none`.
fn sources(ctx: &AppContext) -> (&'static str, &'static str) {
    let pipeline = ctx.ai.inference.describe();
    let labels = match pipeline.mode {
        "local" => "model",
        "ollama" => "ollama",
        "remote" => "node",
        "builtin" => "builtin",
        _ => "none",
    };
    let boxes = if pipeline.mode == "local" && pipeline.task == "detection" {
        "model"
    } else if ctx.remote_detector().is_some() {
        "node"
    } else if ctx.ai.detector.enabled() {
        "builtin"
    } else {
        "none"
    };
    (boxes, labels)
}

fn builtin(ctx: &AppContext) -> Value {
    let status = ctx.ai.detector.status();
    let (confidence, classes, node) = {
        let config = ctx.config.read();
        let detection = &config.detection;
        (detection.confidence, detection.classes.clone(), detection.node.trim().to_string())
    };
    let analysis = ctx.has_role("analysis");
    let (state, next_step) = if !analysis && node.is_empty() {
        (
            "unavailable",
            Some(
                "This node does not run analysis. Give it the analysis role, or set a detection \
                 node that has it."
                    .to_string(),
            ),
        )
    } else {
        match status.status.as_str() {
            "remote" => ("routed", None),
            "off" => (
                "off",
                Some(
                    "Turn on object detection. Boxes and event labels then work with no \
                     further setup."
                        .to_string(),
                ),
            ),
            "idle" => (
                "idle",
                Some(
                    "Nothing to do: the model is fetched the first time it is needed.".to_string(),
                ),
            ),
            "downloading" => ("downloading", None),
            "error" => (
                "error",
                Some(format!(
                    "{}. It tries again by itself every minute; check that this node can reach \
                     the internet.",
                    status.error
                )),
            ),
            _ => ("ready", None),
        }
    };
    json!({
        "state": state,
        "enabled": status.enabled,
        "engine": status.engine,
        "model": status.model,
        "progress": status.percent,
        "detail": status.detail,
        "error": status.error,
        "confidence": confidence,
        "classes": classes,
        "next_step": next_step,
    })
}

fn node(ctx: &AppContext) -> Value {
    let configured = ctx.config.read().detection.node.trim().to_string();
    let Some(remote) = ctx.remote_detector() else {
        return json!({
            "state": "off",
            "configured": configured,
            "base_url": "",
            "error": "",
            "next_step": if configured.is_empty() {
                Value::Null
            } else {
                json!("Object detection is switched off, so the detection node is not used.")
            },
        });
    };
    let status = remote.status();
    let next_step = if status.reachable {
        None
    } else if status.base_url.is_empty() {
        Some(format!(
            "No node called \"{configured}\" is on the tailnet. Check the name, and that TailCam \
             is running there."
        ))
    } else {
        Some(format!("{configured} is not answering. Detection resumes when it is back."))
    };
    json!({
        "state": if status.reachable { "reachable" } else { "unreachable" },
        "configured": configured,
        "base_url": status.base_url,
        "error": status.error,
        "next_step": next_step,
    })
}

/// The vision model behind event labels in plain words. Normally Ollama;
/// an OpenAI-compatible endpoint while that provider is installed and
/// chosen, which `provider` says.
fn ollama(ctx: &AppContext) -> Value {
    let (enabled, provider, base_url, model) = {
        let config = ctx.config.read();
        let ai = &config.ai;
        (ai.enabled, ai.provider.clone(), ai.base_url.clone(), ai.model.clone())
    };
    if let (true, Some(endpoint)) = (ctx.has_role("analysis"), ctx.ai.analyzer.openai()) {
        // The endpoint may be a paid one, so it is not called just to see
        // whether it answers. "Run a check" does that on request.
        let next_step = (!enabled).then(|| {
            "The OpenAI-compatible endpoint is set up. Turn on AI labelling to use it.".to_string()
        });
        return json!({
            "state": if enabled { "ready" } else { "off" },
            "provider": "openai",
            "enabled": enabled,
            "base_url": endpoint.base_url,
            "model": endpoint.model,
            "model_present": true,
            "installed": [],
            "next_step": next_step,
        });
    }
    if let (true, Some(plugin)) = (ctx.has_role("analysis"), ctx.ai.analyzer.plugin_provider()) {
        // A Python plugin does the labelling. What it talks to is its own
        // business; all that is known here is that it is loaded.
        let next_step = (!enabled).then(|| {
            format!("The {plugin} analyzer plugin is loaded. Turn on AI labelling to use it.")
        });
        return json!({
            "state": if enabled { "ready" } else { "off" },
            "provider": plugin,
            "enabled": enabled,
            "base_url": "",
            "model": model,
            "model_present": true,
            "installed": [],
            "next_step": next_step,
        });
    }
    // Any other provider that is named but not installed falls back to
    // Ollama, as in 1.x.
    let _ = provider;
    let usable = ctx.has_role("analysis");
    let (reachable, installed) =
        if usable { ctx.ai.analyzer.installed_models() } else { (false, Vec::new()) };
    let prefix = format!("{model}:");
    let present = installed.iter().any(|name| *name == model || name.starts_with(&prefix));
    let (state, next_step) = if !ctx.has_role("analysis") {
        ("unavailable", Some("This node does not run analysis.".to_string()))
    } else if !reachable && !enabled {
        (
            "off",
            Some(
                "Optional. For event descriptions in plain words, install Ollama on this node \
                 (ollama.com), then pull a vision model such as moondream."
                    .to_string(),
            ),
        )
    } else if !reachable {
        (
            "unreachable",
            Some(format!(
                "Ollama is not answering at {base_url}. Start it, or correct the address."
            )),
        )
    } else if !present {
        (
            "model_missing",
            Some(format!("Ollama is running but does not have \"{model}\". Pull it, or choose one that is installed.")),
        )
    } else if !enabled {
        (
            "off",
            Some("Ollama and the model are ready. Turn on AI labelling to use them.".to_string()),
        )
    } else {
        ("ready", None)
    };
    json!({
        "state": state,
        "provider": "ollama",
        "enabled": enabled && ctx.has_role("analysis"),
        "base_url": base_url,
        "model": model,
        "model_present": present,
        "installed": installed,
        "next_step": next_step,
    })
}

fn own_model(ctx: &AppContext) -> Value {
    let pipeline = ctx.ai.inference.describe();
    let selected = ctx.config.read().training.active_model_id;
    let (state, next_step) = if pipeline.mode == "local" {
        ("loaded", None)
    } else if selected != 0 {
        ("error", Some(pipeline.error.clone()).filter(|error| !error.is_empty()))
    } else {
        ("none", None)
    };
    json!({
        "state": state,
        "selected_id": if selected == 0 { Value::Null } else { json!(selected) },
        "name": if pipeline.mode == "local" { pipeline.model_name.as_str() } else { "" },
        "task": if pipeline.mode == "local" { pipeline.task } else { "" },
        "next_step": next_step,
    })
}

fn cameras(ctx: &AppContext, boxes: &str, labels: &str) -> Vec<Value> {
    ctx.manager
        .list()
        .iter()
        .map(|camera| {
            let id = &camera.descriptor.id;
            let detection = detection_settings(ctx, camera);
            let motion = ctx.motion_enabled(id);
            let note = if !motion && labels != "none" {
                Some("Motion detection is off for this camera, so no events are recorded or labelled.")
            } else if !detection.enabled && boxes != "none" {
                Some("Object boxes are switched off for this camera.")
            } else {
                None
            };
            json!({
                "id": id,
                "name": camera.name,
                "boxes": detection.enabled && boxes != "none",
                "labels": motion && labels != "none",
                "motion": motion,
                "confidence": detection.confidence,
                "classes": detection.classes,
                "note": note,
            })
        })
        .collect()
}

/// `GET /api/v2/ai`: what analyzes this node's cameras, and what to do about
/// anything that does not.
pub fn status(ctx: &AppContext, _req: &Req) -> HandlerResult {
    let (boxes, labels) = sources(ctx);
    let summary = match (boxes, labels) {
        ("none", "none") => "Nothing is analyzing this node's cameras.".to_string(),
        (boxes, labels) if boxes == labels => {
            format!("Object boxes and event labels come from {}.", source_name(ctx, boxes))
        }
        ("none", labels) => {
            format!("Event labels come from {}. No object boxes.", source_name(ctx, labels))
        }
        (boxes, "none") => {
            format!("Object boxes come from {}. Events are not labelled.", source_name(ctx, boxes))
        }
        (boxes, labels) => format!(
            "Object boxes come from {}; event labels come from {}.",
            source_name(ctx, boxes),
            source_name(ctx, labels)
        ),
    };
    Ok(reply(&json!({
        "summary": summary,
        "analysis_role": ctx.has_role("analysis"),
        "boxes": { "source": boxes, "note": ctx.ai.inference.detection_note() },
        "labels": { "source": labels },
        "sources": {
            "builtin": builtin(ctx),
            "node": node(ctx),
            "ollama": ollama(ctx),
            "model": own_model(ctx),
        },
        "cameras": cameras(ctx, boxes, labels),
    })))
}

fn found(detections: &[Detection]) -> Vec<Value> {
    detections
        .iter()
        .map(|d| {
            json!({
                "label": d.label, "confidence": d.confidence,
                "cx": d.cx, "cy": d.cy, "w": d.w, "h": d.h,
            })
        })
        .collect()
}

fn milliseconds(started: Instant) -> f64 {
    (started.elapsed().as_secs_f64() * 10_000.0).round() / 10.0
}

/// `POST /api/v2/ai/check`: run this node's analysis on one live frame from a
/// camera and say what each stage saw and how long it took. The same path
/// the overlay and motion events use, so a setup can be proven without
/// waiting for something to walk past.
pub fn check(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    let camera_id = body.req_str("camera_id", text().min(1));
    problems.finish()?;
    ctx.require_role("capture")?;
    let not_found = || ApiError::not_found("camera not found");
    let camera = ctx.manager.get(&camera_id).ok_or_else(not_found)?;
    let buffer = ctx.manager.get_buffer(&camera_id).ok_or_else(not_found)?;

    let (boxes_source, labels_source) = sources(ctx);
    let image = buffer.await_fresh(ONE_SHOT_TIMEOUT).and_then(|frame| analysis_pixels(&frame));
    let Some(image) = image else {
        return Ok(reply(&json!({
            "camera_id": camera_id,
            "ok": false,
            "error": "No frame arrived from this camera. Check that it is online.",
            "frame": null,
            "boxes": null,
            "label": null,
        })));
    };

    let settings = detection_settings(ctx, &camera);
    let inference = &ctx.ai.inference;
    let boxes = if inference.detection_active() {
        let started = Instant::now();
        let options = DetectOptions {
            confidence: camera.detection.confidence,
            classes: camera.detection.classes.as_deref(),
        };
        let detections = inference.detect_with(&image, &options).unwrap_or_default();
        json!({
            "ran": true,
            "source": boxes_source,
            "took_ms": milliseconds(started),
            "confidence": settings.confidence,
            "found": found(&detections),
            "note": inference.detection_note(),
        })
    } else {
        json!({
            "ran": false, "source": "none", "took_ms": null,
            "confidence": settings.confidence, "found": [],
            "note": "Nothing on this node produces object boxes.",
        })
    };
    let label = if inference.enabled() {
        let started = Instant::now();
        let analysis = inference.analyze(&image);
        json!({
            "ran": true,
            "source": labels_source,
            "took_ms": milliseconds(started),
            "label": analysis.as_ref().map(|a| &a.label),
            "description": analysis.as_ref().map(|a| &a.description),
            "confidence": analysis.as_ref().map(|a| a.confidence),
            "note": if analysis.is_some() {
                ""
            } else {
                "The analyzer returned nothing. Is its model loaded and reachable?"
            },
        })
    } else {
        json!({
            "ran": false, "source": "none", "took_ms": null, "label": null,
            "description": null, "confidence": null,
            "note": "Nothing on this node labels frames.",
        })
    };
    Ok(reply(&json!({
        "camera_id": camera_id,
        "ok": true,
        "error": "",
        "frame": { "width": image.width, "height": image.height },
        "boxes": boxes,
        "label": label,
    })))
}
