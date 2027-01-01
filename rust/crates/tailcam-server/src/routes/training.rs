//! Datasets, samples, the model registry and training runs:
//! `/api/training...`, `/api/datasets...`, `/api/samples...`, `/api/models...`
//! and the sample images.
//!
//! Ported from `src/tailcam/web/routes_api.py` and `routes_stream.py`. Read
//! endpoints answer on every node, with empty lists where this node holds
//! nothing; work is refused with 503 `role_disabled` where the training or
//! analysis role is off. A request body is checked before the role is, as
//! FastAPI checks it before the handler runs.

use std::sync::Arc;

use serde_json::{json, Map, Value};
use tailcam_store::{
    class_label_is_safe, AnnotationRecord, DatasetRecord, ModelRecord, NewAnnotation, RunRecord,
    SampleRecord,
};
use tailcam_studio::StudioError;

use crate::api::{json as reply, ApiError, HandlerResult, Req};
use crate::context::AppContext;
use crate::routes::media::{path_of, serve_record};
use crate::validate::{float, int, text, Fields, Loc, Problem, Problems};

/// The most boxes one sample may carry.
const MAX_BOXES: usize = 200;

/// How a failed training operation is answered when the handler has nothing
/// more specific to say: a refusal keeps its own status and code, and
/// anything else is a fault in this node.
pub(crate) fn failed(error: StudioError) -> ApiError {
    match error {
        StudioError::RoleDisabled(disabled) => disabled.into(),
        StudioError::Storage(error) => error.into(),
        StudioError::Store(error) => error.into(),
        StudioError::LabelStudio(error) => ApiError::unavailable(error.0),
        other => ApiError::internal(other),
    }
}

pub(crate) fn save_config(ctx: &AppContext) -> Result<(), ApiError> {
    ctx.config.read().save().map_err(ApiError::internal)
}

pub(crate) fn id_param(req: &Req, name: &str) -> Result<i64, ApiError> {
    let problems = Problems::new();
    let id = Fields::path(req, &problems).req_int(name, int());
    problems.finish()?;
    Ok(id)
}

fn deleted() -> Value {
    json!({ "ok": true, "detail": "deleted" })
}

// -- the summary ---------------------------------------------------------------

fn training_info(ctx: &AppContext) -> Result<Value, ApiError> {
    let enabled = ctx.has_role("training");
    let engine = ctx.training.engine().info();
    let config = ctx.config.read().training.clone();
    Ok(json!({
        // A node without the training role does not look for an engine.
        "engine_available": enabled && engine.available,
        "framework": if enabled { engine.framework.as_str() } else { "ultralytics" },
        "version": if enabled { engine.version } else { None },
        "device": if enabled { engine.device.as_str() } else { "disabled" },
        "collecting": ctx.training.is_collecting(),
        "collect_enabled": config.collect_enabled && enabled,
        "collect_interval_seconds": config.collect_interval_seconds,
        "auto_label": config.auto_label,
        "active_dataset_id": config.active_dataset_id,
        "active_model_id": config.active_model_id,
        "classes": config.classes,
        "total_samples": ctx.store.total_sample_count()?,
        "dataset_count": ctx.store.list_datasets()?.len(),
        "model_count": ctx.store.list_models()?.len(),
        "collected_session": ctx.training.collected_this_session(),
    }))
}

/// `GET /api/training`: the engine's state and a summary for the Training
/// page.
pub fn info(ctx: &AppContext, _req: &Req) -> HandlerResult {
    Ok(reply(&training_info(ctx)?))
}

/// `POST /api/training/collection`: switch continuous collection from the
/// cameras on or off, or change how it runs.
pub fn update_collection(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    let enabled = body.opt_bool("enabled");
    let interval_seconds = body.opt_float("interval_seconds", float());
    let auto_label = body.opt_bool("auto_label");
    let active_dataset_id = body.opt_int("active_dataset_id", int());
    problems.finish()?;
    ctx.require_role("training")?;
    {
        let mut config = ctx.config.write();
        let training = &mut config.training;
        if let Some(seconds) = interval_seconds {
            training.collect_interval_seconds = 2f64.max(seconds);
        }
        if let Some(auto_label) = auto_label {
            training.auto_label = auto_label;
        }
        if let Some(dataset_id) = active_dataset_id {
            training.active_dataset_id = dataset_id;
        }
        if let Some(enabled) = enabled {
            training.collect_enabled = enabled;
        }
    }
    match enabled {
        Some(true) => {
            // Collection needs somewhere to put what it collects.
            if ctx.config.read().training.active_dataset_id == 0 {
                let dataset = ctx
                    .training
                    .create_dataset("All cameras", "", "classification")
                    .map_err(failed)?;
                ctx.config.write().training.active_dataset_id = dataset.id;
            }
            ctx.training.start_collection().map_err(failed)?;
        }
        Some(false) => ctx.training.stop_collection(),
        None => {}
    }
    save_config(ctx)?;
    Ok(reply(&training_info(ctx)?))
}

// -- datasets ------------------------------------------------------------------

fn counts(pairs: Vec<(String, i64)>) -> Map<String, Value> {
    pairs.into_iter().map(|(label, count)| (label, count.into())).collect()
}

fn dataset_info(ctx: &AppContext, dataset: &DatasetRecord) -> Result<Value, ApiError> {
    let labels = ctx.store.dataset_label_counts(dataset.id)?;
    let sample_count: i64 = labels.iter().map(|(_, count)| count).sum();
    let (annotated, boxes) = if dataset.task == "detection" {
        (
            ctx.store.annotation_counts(dataset.id)?.len(),
            ctx.store.dataset_annotation_label_counts(dataset.id)?,
        )
    } else {
        (0, Vec::new())
    };
    Ok(json!({
        "id": dataset.id,
        "name": dataset.name,
        "task": dataset.task,
        "created_ts": dataset.created_ts,
        "note": dataset.note,
        "sample_count": sample_count,
        "label_counts": counts(labels),
        // Detection datasets: how many samples carry boxes, and boxes per class.
        "annotated_count": annotated,
        "box_label_counts": counts(boxes),
    }))
}

/// `GET /api/datasets`
pub fn list_datasets(ctx: &AppContext, _req: &Req) -> HandlerResult {
    let datasets = ctx.store.list_datasets()?;
    let infos: Result<Vec<Value>, ApiError> =
        datasets.iter().map(|dataset| dataset_info(ctx, dataset)).collect();
    Ok(reply(&infos?))
}

/// `POST /api/datasets`
pub fn create_dataset(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    let name = body.req_str("name", text());
    let note = body.str_or("note", "", text());
    let task = body.literal_or("task", "classification", &["classification", "detection"]);
    problems.finish()?;
    ctx.require_role("training")?;
    let dataset = ctx.training.create_dataset(&name, &note, &task).map_err(failed)?;
    save_config(ctx)?;
    Ok(reply(&dataset_info(ctx, &dataset)?))
}

fn dataset_or_404(ctx: &AppContext, dataset_id: i64) -> Result<DatasetRecord, ApiError> {
    ctx.store.get_dataset(dataset_id)?.ok_or_else(|| ApiError::not_found("dataset not found"))
}

/// `GET /api/datasets/{dataset_id}`
pub fn get_dataset(ctx: &AppContext, req: &Req) -> HandlerResult {
    let dataset = dataset_or_404(ctx, id_param(req, "dataset_id")?)?;
    Ok(reply(&dataset_info(ctx, &dataset)?))
}

/// `DELETE /api/datasets/{dataset_id}`
pub fn delete_dataset(ctx: &AppContext, req: &Req) -> HandlerResult {
    let dataset_id = id_param(req, "dataset_id")?;
    if !ctx.training.delete_dataset(dataset_id).map_err(failed)? {
        return Err(ApiError::not_found("dataset not found"));
    }
    save_config(ctx)?;
    Ok(reply(&deleted()))
}

/// `POST /api/datasets/{dataset_id}/import-events`: add the frames motion
/// events kept to the dataset as labelled samples.
pub fn import_events(ctx: &AppContext, req: &Req) -> HandlerResult {
    let dataset_id = id_param(req, "dataset_id")?;
    ctx.require_role("training")?;
    dataset_or_404(ctx, dataset_id)?;
    ctx.training.import_from_events(dataset_id, 1000).map_err(failed)?;
    Ok(reply(&dataset_info(ctx, &dataset_or_404(ctx, dataset_id)?)?))
}

// -- samples -------------------------------------------------------------------

fn sample_info(sample: &SampleRecord, annotation_count: i64) -> Value {
    json!({
        "id": sample.id,
        "dataset_id": sample.dataset_id,
        "label": sample.label,
        "source": sample.source,
        "camera_id": sample.camera_id,
        "host": sample.host,
        "created_ts": sample.created_ts,
        "confidence": sample.confidence,
        "has_thumb": sample.thumb.as_deref().is_some_and(|thumb| !thumb.is_empty()),
        // Detection: how many boxes are drawn on this sample.
        "annotation_count": annotation_count,
    })
}

/// `GET /api/datasets/{dataset_id}/samples`
pub fn list_samples(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let dataset_id = Fields::path(req, &problems).req_int("dataset_id", int());
    let query = Fields::query(req, &problems);
    let label = query.opt_str("label", text());
    let limit = query.int_or("limit", 200, int());
    let offset = query.int_or("offset", 0, int());
    problems.finish()?;
    let boxes = ctx.store.annotation_counts(dataset_id)?;
    let samples = ctx.store.list_samples(dataset_id, label.as_deref(), limit, offset)?;
    let infos: Vec<Value> = samples
        .iter()
        .map(|sample| sample_info(sample, boxes.get(&sample.id).copied().unwrap_or(0)))
        .collect();
    Ok(reply(&infos))
}

fn sample_not_found() -> ApiError {
    ApiError::not_found("sample not found")
}

/// `PATCH /api/samples/{sample_id}`: give a sample a label, or with `null`
/// take it away.
pub fn relabel_sample(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let sample_id = Fields::path(req, &problems).req_int("sample_id", int());
    let body = Fields::of_request(req, &problems)?;
    let label = body.opt_str("label", text());
    if label.as_deref().is_some_and(|label| !class_label_is_safe(label)) {
        body.reject("label", "Class labels must be safe names of at most 64 characters");
    }
    problems.finish()?;
    ctx.require_role("training")?;
    let updated = ctx
        .training
        .relabel_sample(sample_id, label.as_deref())
        .map_err(failed)?
        .ok_or_else(sample_not_found)?;
    let boxes = ctx.store.list_annotations(sample_id)?.len() as i64;
    Ok(reply(&sample_info(&updated, boxes)))
}

/// `DELETE /api/samples/{sample_id}`
pub fn delete_sample(ctx: &AppContext, req: &Req) -> HandlerResult {
    let sample_id = id_param(req, "sample_id")?;
    if !ctx.training.delete_sample(sample_id).map_err(failed)? {
        return Err(sample_not_found());
    }
    Ok(reply(&deleted()))
}

fn annotations(sample_id: i64, boxes: &[AnnotationRecord]) -> Value {
    let boxes: Vec<Value> = boxes
        .iter()
        .map(|b| json!({"label": b.label, "cx": b.cx, "cy": b.cy, "w": b.w, "h": b.h}))
        .collect();
    json!({ "sample_id": sample_id, "boxes": boxes })
}

/// `GET /api/samples/{sample_id}/annotations`
pub fn get_annotations(ctx: &AppContext, req: &Req) -> HandlerResult {
    let sample_id = id_param(req, "sample_id")?;
    if ctx.store.get_sample(sample_id)?.is_none() {
        return Err(sample_not_found());
    }
    Ok(reply(&annotations(sample_id, &ctx.store.list_annotations(sample_id)?)))
}

/// `PUT /api/samples/{sample_id}/annotations`: replace a sample's boxes. The
/// annotation editor sends the whole set on save.
pub fn set_annotations(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let sample_id = Fields::path(req, &problems).req_int("sample_id", int());
    let body = Fields::of_request(req, &problems)?;
    let mut boxes = Vec::new();
    match body.raw("boxes") {
        Some(Value::Array(items)) if items.len() > MAX_BOXES => problems.push(Problem {
            kind: "too_long".to_string(),
            loc: vec![Loc::from("body"), Loc::from("boxes")],
            msg: format!(
                "List should have at most {MAX_BOXES} items after validation, not {}",
                items.len()
            ),
            input: Value::Array(items.clone()),
            ctx: Some(json!({
                "field_type": "List",
                "max_length": MAX_BOXES,
                "actual_length": items.len(),
            })),
        }),
        _ => {
            for item in body.object_list("boxes").unwrap_or_default() {
                boxes.push(NewAnnotation {
                    label: item.req_str("label", text().min(1).max(64)),
                    cx: item.req_float("cx", float().ge(0.0).le(1.0)),
                    cy: item.req_float("cy", float().ge(0.0).le(1.0)),
                    w: item.req_float("w", float().gt(0.0).le(1.0)),
                    h: item.req_float("h", float().gt(0.0).le(1.0)),
                    created_ts: 0.0,
                });
            }
        }
    }
    problems.finish()?;
    ctx.require_role("training")?;
    let stored = ctx
        .training
        .set_annotations(sample_id, &boxes)
        .map_err(failed)?
        .ok_or_else(sample_not_found)?;
    Ok(reply(&annotations(sample_id, &stored)))
}

// -- sample images ---------------------------------------------------------------

/// `GET /datasets/sample/{sample_id}/thumbnail`: the sample's thumbnail, or
/// its image where it has none.
pub async fn sample_thumbnail(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let alias = ("sample", "thumbnail".to_string());
    serve_record(ctx, req, "sample_id", alias, "sample not found", None, |ctx, id, _params| {
        let sample = ctx.store.get_sample(id).ok().flatten()?;
        path_of(sample.thumb).or_else(|| path_of(Some(sample.path)))
    })
    .await
}

/// `GET /datasets/sample/{sample_id}/image`
pub async fn sample_image(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let alias = ("sample", "file".to_string());
    serve_record(ctx, req, "sample_id", alias, "sample not found", None, |ctx, id, _params| {
        ctx.store.get_sample(id).ok().flatten().and_then(|sample| path_of(Some(sample.path)))
    })
    .await
}

// -- models --------------------------------------------------------------------

/// A JSON column, if it holds what it should: Python read anything else as
/// empty.
fn stored_json(text: &str, wanted: fn(&Value) -> bool, empty: Value) -> Value {
    serde_json::from_str(text).ok().filter(wanted).unwrap_or(empty)
}

fn model_info(model: &ModelRecord) -> Value {
    json!({
        "id": model.id,
        "name": model.name,
        "kind": model.kind,
        "task": model.task,
        "active": model.active,
        "base_model": model.base_model,
        "classes": stored_json(&model.classes_json, Value::is_array, json!([])),
        "metrics": stored_json(&model.metrics_json, Value::is_object, json!({})),
        "created_ts": model.created_ts,
        "has_artifact": !model.path.is_empty(),
    })
}

/// `GET /api/models`
pub fn list_models(ctx: &AppContext, _req: &Req) -> HandlerResult {
    let models: Vec<Value> = ctx.store.list_models()?.iter().map(model_info).collect();
    Ok(reply(&models))
}

/// `POST /api/models`: register a model file the user brought, by its path.
pub fn register_model(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    let name = body.req_str("name", text());
    let path = body.req_str("path", text());
    let task = body.literal_or("task", "classification", &["classification", "detection"]);
    problems.finish()?;
    ctx.require_role("analysis")?;
    let model = ctx
        .training
        .register_byo(&name, &path, &task)
        .map_err(failed)?
        .ok_or_else(|| ApiError::bad_request("model file not found at that path"))?;
    Ok(reply(&model_info(&model)))
}

/// `POST /api/models/{model_id}/activate`
pub fn activate_model(ctx: &AppContext, req: &Req) -> HandlerResult {
    let model_id = id_param(req, "model_id")?;
    ctx.require_role("analysis")?;
    let not_found = || ApiError::not_found("model not found");
    ctx.store.get_model(model_id)?.ok_or_else(not_found)?;
    ctx.training.activate_model(Some(model_id)).map_err(failed)?;
    save_config(ctx)?;
    Ok(reply(&model_info(&ctx.store.get_model(model_id)?.ok_or_else(not_found)?)))
}

/// `POST /api/models/deactivate`: go back to the default analyzer.
pub fn deactivate_model(ctx: &AppContext, _req: &Req) -> HandlerResult {
    ctx.training.activate_model(None).map_err(failed)?;
    save_config(ctx)?;
    Ok(reply(&json!({ "ok": true, "detail": "using default analyzer" })))
}

/// `DELETE /api/models/{model_id}`
pub fn delete_model(ctx: &AppContext, req: &Req) -> HandlerResult {
    let model_id = id_param(req, "model_id")?;
    if !ctx.training.delete_model(model_id).map_err(failed)? {
        return Err(ApiError::bad_request("cannot delete (not found or base model)"));
    }
    save_config(ctx)?;
    Ok(reply(&deleted()))
}

// -- training runs ---------------------------------------------------------------

pub(crate) fn run_info(run: &RunRecord) -> Value {
    json!({
        "id": run.id,
        "dataset_id": run.dataset_id,
        "model_id": run.model_id,
        "base_model": run.base_model,
        "status": run.status,
        "epochs": run.epochs,
        "epoch": run.epoch,
        "metrics": stored_json(&run.metrics_json, Value::is_object, json!({})),
        "log": run.log,
        "created_ts": run.created_ts,
        "started_ts": run.started_ts,
        "ended_ts": run.ended_ts,
    })
}

/// `POST /api/training/runs`: fine-tune a model on a dataset. Needs the
/// training engine.
pub fn start_run(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    let dataset_id = body.req_int("dataset_id", int());
    let base_model = body.opt_str("base_model", text());
    let epochs = body.opt_int("epochs", int());
    let image_size = body.opt_int("image_size", int());
    problems.finish()?;
    ctx.require_role("training")?;
    if !ctx.training.engine().info().available {
        return Err(ApiError::unavailable("training engine not installed"));
    }
    let run = ctx
        .training
        .train(dataset_id, base_model.as_deref(), epochs, image_size)
        .map_err(|error| match error {
            // A run is already in progress.
            StudioError::Unavailable(message) => ApiError::conflict(message),
            other => failed(other),
        })?
        .ok_or_else(|| ApiError::not_found("dataset not found"))?;
    Ok(reply(&run_info(&run)))
}

/// `GET /api/training/runs`
pub fn list_runs(ctx: &AppContext, _req: &Req) -> HandlerResult {
    let runs: Vec<Value> = ctx.store.list_runs(50)?.iter().map(run_info).collect();
    Ok(reply(&runs))
}

fn run_or_404(ctx: &AppContext, run_id: i64) -> Result<RunRecord, ApiError> {
    ctx.store.get_run(run_id)?.ok_or_else(|| ApiError::not_found("run not found"))
}

/// `GET /api/training/runs/{run_id}`
pub fn get_run(ctx: &AppContext, req: &Req) -> HandlerResult {
    Ok(reply(&run_info(&run_or_404(ctx, id_param(req, "run_id")?)?)))
}

/// `POST /api/training/runs/{run_id}/stop`
pub fn stop_run(ctx: &AppContext, req: &Req) -> HandlerResult {
    let run_id = id_param(req, "run_id")?;
    run_or_404(ctx, run_id)?;
    ctx.training.stop_run(run_id);
    Ok(reply(&run_info(&run_or_404(ctx, run_id)?)))
}
