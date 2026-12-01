//! The active-learning pipeline: `/api/active-learning...`.
//!
//! Ported from `src/tailcam/web/routes_active.py`.

use serde_json::{json, Value};
use tailcam_ai::addon::{BackendInfo, FinetuneInfo};
use tailcam_studio::active::label_studio_settings;
use tailcam_studio::backends::{list_finetune_backends, list_labeling_backends, platform_summary};
use tailcam_studio::StudioError;

use crate::api::{json as reply, ApiError, HandlerResult, Req};
use crate::context::AppContext;
use crate::routes::training::{failed, id_param, run_info};
use crate::validate::{float, int, text, Fields, Problems};

const FINETUNE_TARGETS: [&str; 3] = ["yolo", "florence2", "qwen2.5-vl"];

fn status(ctx: &AppContext) -> Result<Value, ApiError> {
    let config = ctx.config.read().active_learning.clone();
    let stats = ctx.active_learning.stats();
    let reviews = ctx.store.review_counts()?;
    let review_count = |status: &str| reviews.get(status).copied().unwrap_or(0);
    // A session in progress knows which dataset it writes to; otherwise it
    // is the configured one.
    let dataset_id = if stats.dataset_id != 0 { stats.dataset_id } else { config.dataset_id };
    let (mut annotated, mut version) = (0, 1);
    if dataset_id != 0 {
        if let Some(dataset) = ctx.store.get_dataset(dataset_id)? {
            annotated = ctx.store.annotation_counts(dataset_id)?.len();
            version = dataset.version;
        }
    }
    let platform = if ctx.has_role("training") {
        platform_summary(ctx.training.engine().as_ref())
    } else {
        json!({ "device": "disabled", "cuda": false, "mps": false })
    };
    Ok(json!({
        "running": stats.running,
        "started_ts": stats.started_ts,
        "frames_processed": stats.frames_processed,
        "auto_labeled": stats.auto_labeled,
        "sent_for_review": stats.sent_for_review,
        "skipped": stats.skipped,
        "errors": stats.errors,
        "last_error": stats.last_error,
        // The review queue, across sessions.
        "review_pending": review_count("pending"),
        "review_completed": review_count("completed"),
        // The settings. The token itself never leaves the server.
        "label_studio_url": config.label_studio_url,
        "token_set": !config.label_studio_token.trim().is_empty(),
        "project_id": config.project_id,
        "project_name": config.project_name,
        "labeling_model": config.labeling_model,
        "finetune_model": config.finetune_model,
        "source": config.source,
        "interval_seconds": config.interval_seconds,
        "confidence_threshold": config.confidence_threshold,
        "review_empty_frames": config.review_empty_frames,
        "dataset_id": dataset_id,
        "max_review_per_session": config.max_review_per_session,
        "platform": platform,
        "annotated_samples": annotated,
        "dataset_version": version,
        "training_ready": annotated >= 1,
    }))
}

/// `GET /api/active-learning`: the pipeline's state and settings.
pub fn info(ctx: &AppContext, _req: &Req) -> HandlerResult {
    Ok(reply(&status(ctx)?))
}

/// `POST /api/active-learning/settings`: change any of the settings. Only
/// what is sent changes.
pub fn update_settings(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    let label_studio_url = body.opt_str("label_studio_url", text());
    let label_studio_token = body.opt_str("label_studio_token", text());
    let project_id = body.opt_int("project_id", int());
    let project_name = body.opt_str("project_name", text());
    let labeling_model = body.opt_str("labeling_model", text());
    let finetune_model = body.opt_str("finetune_model", text());
    let source = body.opt_str("source", text());
    let interval_seconds = body.opt_float("interval_seconds", float());
    let confidence_threshold = body.opt_float("confidence_threshold", float().ge(0.0).le(1.0));
    let review_empty_frames = body.opt_bool("review_empty_frames");
    let dataset_id = body.opt_int("dataset_id", int());
    let max_review_per_session = body.opt_int("max_review_per_session", int());
    problems.finish()?;
    {
        let mut config = ctx.config.write();
        let settings = &mut config.active_learning;
        if let Some(url) = label_studio_url {
            let url = url.trim().trim_end_matches('/').to_string();
            if settings.label_studio_url != url {
                settings.project_id = 0; // another server has other projects
            }
            settings.label_studio_url = url;
        }
        if let Some(token) = label_studio_token {
            settings.label_studio_token = token.trim().to_string();
        }
        if let Some(project_id) = project_id {
            settings.project_id = project_id.max(0);
        }
        if let Some(name) = project_name.as_deref().map(str::trim).filter(|name| !name.is_empty()) {
            settings.project_name = name.to_string();
        }
        if let Some(model) = labeling_model {
            settings.labeling_model = model;
        }
        if let Some(target) = finetune_model {
            if !FINETUNE_TARGETS.contains(&target.as_str()) {
                // As in 1.x, what was applied before this point stays
                // applied, unsaved, until the next successful change.
                return Err(ApiError::bad_request("unknown fine-tune model"));
            }
            settings.finetune_model = target;
        }
        if let Some(source) = source {
            settings.source = source;
        }
        if let Some(seconds) = interval_seconds {
            settings.interval_seconds = 1f64.max(seconds);
        }
        if let Some(threshold) = confidence_threshold {
            settings.confidence_threshold = threshold;
        }
        if let Some(review_empty) = review_empty_frames {
            settings.review_empty_frames = review_empty;
        }
        if let Some(dataset_id) = dataset_id {
            settings.dataset_id = dataset_id.max(0);
        }
        if let Some(cap) = max_review_per_session {
            settings.max_review_per_session = cap.max(0);
        }
        config.save().map_err(ApiError::internal)?;
    }
    Ok(reply(&status(ctx)?))
}

/// `POST /api/active-learning/start`: start the watch, label and review loop
/// with the saved settings.
pub fn start(ctx: &AppContext, _req: &Req) -> HandlerResult {
    ctx.require_role("training")?;
    ctx.require_role("analysis")?;
    ctx.active_learning.start().map_err(|error| match error {
        StudioError::Invalid(message) | StudioError::Unavailable(message) => {
            ApiError::bad_request(message)
        }
        other => failed(other),
    })?;
    Ok(reply(&status(ctx)?))
}

/// `POST /api/active-learning/stop`
pub fn stop(ctx: &AppContext, _req: &Req) -> HandlerResult {
    ctx.active_learning.stop();
    Ok(reply(&status(ctx)?))
}

fn backend_info(info: &BackendInfo) -> Value {
    json!({
        "id": info.id,
        "name": info.name,
        "kind": info.kind,
        "available": info.available,
        "detail": info.detail,
        "boxes": info.boxes,
    })
}

/// `GET /api/active-learning/backends`: the models that can watch and label
/// frames, and whether each can run here.
pub fn labeling_backends(ctx: &AppContext, _req: &Req) -> HandlerResult {
    if !ctx.has_role("training") || !ctx.has_role("analysis") {
        return Ok(reply(&json!([])));
    }
    let infos = list_labeling_backends(ctx.active_learning.sources()).map_err(failed)?;
    Ok(reply(&infos.iter().map(backend_info).collect::<Vec<_>>()))
}

fn finetune_info(info: &FinetuneInfo) -> Value {
    json!({
        "id": info.id,
        "name": info.name,
        "available": info.available,
        "detail": info.detail,
    })
}

/// `GET /api/active-learning/finetune-backends`: the fine-tune targets, and
/// what this machine supports.
pub fn finetune_backends(ctx: &AppContext, _req: &Req) -> HandlerResult {
    if !ctx.has_role("training") {
        return Ok(reply(&json!([])));
    }
    let sources = ctx.active_learning.sources();
    let infos = list_finetune_backends(ctx.training.engine().as_ref(), sources.vision.as_ref());
    Ok(reply(&infos.iter().map(finetune_info).collect::<Vec<_>>()))
}

/// `POST /api/active-learning/labelstudio/test`: try the configured Label
/// Studio server and token.
pub fn test_label_studio(ctx: &AppContext, _req: &Req) -> HandlerResult {
    ctx.require_role("training")?;
    let settings = label_studio_settings(&ctx.config.read().active_learning);
    let status = ctx.active_learning.label_studio.status(&settings);
    Ok(reply(&json!({
        "sdk_installed": status.sdk_installed,
        "configured": status.configured,
        "connected": status.connected,
        "url": status.url,
        "project_id": status.project_id,
        "project_name": status.project_name,
        "error": status.error,
    })))
}

/// `GET /api/active-learning/labelstudio/projects`
pub fn label_studio_projects(ctx: &AppContext, _req: &Req) -> HandlerResult {
    ctx.require_role("training")?;
    let settings = label_studio_settings(&ctx.config.read().active_learning);
    let projects = ctx
        .active_learning
        .label_studio
        .list_projects(&settings)
        .map_err(|error| ApiError::unavailable(error.0))?;
    let projects: Vec<Value> = projects
        .iter()
        .map(|project| {
            json!({"id": project.id, "title": project.title, "task_count": project.task_count})
        })
        .collect();
    Ok(reply(&projects))
}

/// `POST /api/active-learning/sync`: bring the annotations people finished
/// in Label Studio back onto their samples.
pub fn sync(ctx: &AppContext, _req: &Req) -> HandlerResult {
    ctx.require_role("training")?;
    Ok(reply(&ctx.active_learning.sync().map_err(failed)?))
}

/// `POST /api/active-learning/train`: fine-tune the configured target on
/// what has been gathered.
pub fn train(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let epochs = Fields::of_request(req, &problems)?.opt_int("epochs", int().ge(1).le(300));
    problems.finish()?;
    ctx.require_role("training")?;
    let run = ctx
        .active_learning
        .train(epochs)
        .map_err(|error| match error {
            StudioError::Invalid(message) => ApiError::bad_request(message),
            StudioError::Unavailable(message) => ApiError::conflict(message),
            other => failed(other),
        })?
        .ok_or_else(|| ApiError::not_found("dataset not found"))?;
    Ok(reply(&run_info(&run)))
}

/// `POST /api/active-learning/runs/{run_id}/stop`: stop a fine-tune,
/// whichever kind it is.
pub fn stop_run(ctx: &AppContext, req: &Req) -> HandlerResult {
    let run_id = id_param(req, "run_id")?;
    if !ctx.active_learning.stop_run(run_id) && !ctx.training.stop_run(run_id) {
        return Err(ApiError::not_found("run not found or already finished"));
    }
    Ok(reply(&json!({ "ok": true, "detail": "stopping" })))
}
