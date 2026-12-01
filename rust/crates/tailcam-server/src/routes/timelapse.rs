//! Timelapse control: start, stop, encode, smooth, delete, and the checks a
//! dashboard runs before starting one.
//!
//! Ported from `src/tailcam/web/routes_api.py`, `routes_remote.py` and
//! `timelapse_preflight.py`.

use std::sync::Arc;
use std::time::Duration;

use http::StatusCode;
use serde::Serialize;
use serde_json::{json, Value};
use tailcam_media::timelapse::{rife_path, SmoothOptions};
use tailcam_media::{ffmpeg, MediaError, TimelapseStart};

use crate::api::{json as reply, ApiError, HandlerResult, Req};
use crate::capture::TimelapseOutcome;
use crate::context::AppContext;
use crate::contract::conform;
use crate::routes::media::timelapse_info;
use crate::routes::remote;
use crate::validate::{float, int, read_body, text, Body, Fields, Problems};

const ENGINES: [&str; 2] = ["ffmpeg", "rife"];
const QUALITIES: [&str; 3] = ["standard", "high", "maximum"];

/// The fields of a start request, shared by the local and the remote route.
fn start_options(fields: Option<&Fields<'_>>) -> TimelapseStart {
    let Some(body) = fields else { return TimelapseStart::default() };
    TimelapseStart {
        name: body.opt_str("name", text()),
        interval_seconds: body.opt_float("interval_seconds", float().ge(0.1).le(3600.0)),
        output_fps: body.opt_int("output_fps", int().ge(1).le(120)),
        duration_seconds: body.float_or("duration_seconds", 0.0, float().ge(0.0).le(604_800.0)),
        jpeg_quality: body.opt_int("jpeg_quality", int().ge(1).le(100)),
        max_frames: body.opt_int("max_frames", int().ge(0).le(10_000_000)),
        auto_smooth: body.opt_bool("auto_smooth"),
        smooth_target_fps: body.opt_int("smooth_target_fps", int().ge(1).le(120)),
        smooth_interpolate: body.opt_bool("smooth_interpolate"),
        smooth_deflicker: body.opt_bool("smooth_deflicker"),
        smooth_engine: body.opt_literal("smooth_engine", &ENGINES),
        smooth_quality: body.opt_literal("smooth_quality", &QUALITIES),
        analysis_enabled: body.opt_bool("analysis_enabled"),
        analysis_cadence_seconds: body
            .opt_float("analysis_cadence_seconds", float().ge(1.0).le(3600.0)),
        ..Default::default()
    }
}

async fn blocking<T: Send + 'static>(
    ctx: &Arc<AppContext>,
    work: impl FnOnce(&AppContext) -> T + Send + 'static,
) -> Result<T, ApiError> {
    let ctx = ctx.clone();
    tokio::task::spawn_blocking(move || work(&ctx)).await.map_err(ApiError::internal)
}

fn record_reply(ctx: &AppContext, record: tailcam_store::TimelapseRecord) -> HandlerResult {
    let summary = ctx.store.timelapse_analysis_summary(record.id)?;
    Ok(reply(&timelapse_info(ctx, record, summary)))
}

/// `POST /api/cameras/{id}/timelapse/start`: runs here, or on the storage
/// node, which then pulls this camera's stream.
pub async fn start(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let body = read_body(&req)?;
    let problems = Problems::new();
    let fields = Fields::optional_body(&body, &problems)?;
    let options = start_options(fields.as_ref());
    problems.finish()?;
    ctx.require_role("capture")?;
    if ctx.capture.configured_node(&ctx).starts_with("http") {
        ctx.cluster.refresh(true).await;
    }
    let camera_id = req.param("camera_id").to_string();
    let outcome =
        blocking(&ctx, move |ctx| ctx.capture.start_timelapse(ctx, &camera_id, options)).await??;
    match outcome {
        TimelapseOutcome::Local(record) => record_reply(&ctx, *record),
        TimelapseOutcome::Remote(info) => Ok(reply(&info)),
        TimelapseOutcome::Unavailable => Err(ApiError::unavailable("camera unavailable")),
    }
}

fn timelapse_id(req: &Req) -> Result<i64, ApiError> {
    let problems = Problems::new();
    let id = Fields::path(req, &problems).req_int("tl_id", int());
    problems.finish()?;
    Ok(id)
}

fn not_found() -> ApiError {
    ApiError::not_found("timelapse not found")
}

/// `GET /api/timelapse/{id}/analysis-events`
pub fn analysis_events(ctx: &AppContext, req: &Req) -> HandlerResult {
    let id = timelapse_id(req)?;
    ctx.timelapse.get(id).ok_or_else(not_found)?;
    let events: Vec<Value> = ctx
        .store
        .list_timelapse_analysis_events(id)?
        .into_iter()
        .map(|event| {
            json!({
                "id": event.id,
                "timelapse_id": event.timelapse_id,
                "frame_number": event.frame_number,
                "state": event.state,
                "confidence": event.confidence,
                "description": event.description,
                "created_ts": event.created_ts,
            })
        })
        .collect();
    Ok(reply(&events))
}

/// `POST /api/timelapse/{id}/stop`: stop capturing and start encoding.
pub fn stop(ctx: &AppContext, req: &Req) -> HandlerResult {
    let id = timelapse_id(req)?;
    if !ctx.timelapse.is_capturing(id) {
        // Nothing to stop; what remains is encoding, which is storage work.
        ctx.require_role("storage")?;
    }
    record_reply(ctx, ctx.timelapse.stop(id).map_err(media_error)?.ok_or_else(not_found)?)
}

/// `POST /api/timelapse/{id}/encode`: encode again from the stored frames.
pub fn encode(ctx: &AppContext, req: &Req) -> HandlerResult {
    let id = timelapse_id(req)?;
    ctx.require_role("storage")?;
    record_reply(ctx, ctx.timelapse.encode(id).map_err(media_error)?.ok_or_else(not_found)?)
}

fn media_error(error: MediaError) -> ApiError {
    match error {
        MediaError::CaptureBusy => {
            ApiError::with_code(StatusCode::CONFLICT, error.to_string(), "capture_busy")
        }
        other => other.into(),
    }
}

/// `POST /api/timelapse/{id}/smooth`: turn the frames into smooth motion.
pub fn smooth(ctx: &AppContext, req: &Req) -> HandlerResult {
    let id = timelapse_id(req)?;
    let body = read_body(req)?;
    let problems = Problems::new();
    let options = match Fields::optional_body(&body, &problems)? {
        Some(fields) => SmoothOptions {
            target_fps: fields.opt_int("target_fps", int().ge(1).le(120)),
            interpolate: fields.opt_bool("interpolate"),
            deflicker: fields.opt_bool("deflicker"),
            engine: fields.opt_literal("engine", &ENGINES),
            quality: fields.opt_literal("quality", &QUALITIES),
        },
        None => SmoothOptions::default(),
    };
    problems.finish()?;
    ctx.require_role("storage")?;
    if !ffmpeg::available() {
        return Err(ApiError::unavailable("ffmpeg not available"));
    }
    let engine =
        options.engine.clone().or_else(|| ctx.timelapse.get(id).map(|record| record.smooth_engine));
    if engine.as_deref() == Some("rife") {
        ctx.require_role("analysis")?;
    }
    let record = ctx
        .timelapse
        .smooth(id, options)
        .map_err(media_error)?
        .ok_or_else(|| ApiError::not_found("timelapse not found or has no frames"))?;
    record_reply(ctx, record)
}

/// `DELETE /api/timelapse/{id}`
pub fn delete(ctx: &AppContext, req: &Req) -> HandlerResult {
    if !ctx.timelapse.delete(timelapse_id(req)?).map_err(media_error)? {
        return Err(not_found());
    }
    Ok(reply(&json!({ "ok": true, "detail": "deleted" })))
}

/// `GET /api/timelapse-presets`: safe starting points for printing.
pub fn presets(_ctx: &AppContext, _req: &Req) -> HandlerResult {
    let preset = |name: &str,
                  interval: f64,
                  fps: i64,
                  quality: i64,
                  target: i64,
                  interpolate: bool,
                  engine: &str,
                  smooth: &str| {
        json!({
            "name": name,
            "settings": {
                "interval_seconds": interval,
                "output_fps": fps,
                "jpeg_quality": quality,
                "max_frames": 0,
                "auto_smooth": true,
                "smooth_target_fps": target,
                "smooth_interpolate": interpolate,
                "smooth_deflicker": true,
                "smooth_engine": engine,
                "smooth_quality": smooth,
                "analysis_enabled": false,
                "analysis_cadence_seconds": 60.0,
            },
        })
    };
    Ok(reply(&json!([
        preset("Reliable Print", 2.0, 30, 95, 60, true, "ffmpeg", "high"),
        preset("Storage Saver", 10.0, 24, 85, 30, false, "ffmpeg", "standard"),
        preset("Maximum Quality", 1.0, 30, 98, 60, true, "rife", "maximum"),
    ])))
}

// -- what this node can do -----------------------------------------------------

#[derive(Serialize)]
struct EngineInfo {
    id: &'static str,
    label: &'static str,
    available: bool,
    /// `system`, `bundled` or `missing`.
    source: &'static str,
    version: Option<String>,
}

#[derive(Serialize)]
struct PostprocessInfo {
    /// At least one engine can be used.
    available: bool,
    default_engine: String,
    default_target_fps: i64,
    engines: Vec<EngineInfo>,
}

/// A configured endpoint without credentials or a query string.
pub fn display_endpoint(value: &str) -> String {
    let Ok(url) = reqwest::Url::parse(value) else { return "Invalid endpoint".to_string() };
    let (Some(host), true) = (url.host_str(), matches!(url.scheme(), "http" | "https")) else {
        return "Invalid endpoint".to_string();
    };
    let port = url.port().map(|port| format!(":{port}")).unwrap_or_default();
    format!(
        "{}://{host}{port}{}",
        url.scheme(),
        if url.path() == "/" && !value.trim_end().ends_with('/') { "" } else { url.path() }
    )
}

fn engines(
    ctx: &AppContext,
    labels: [&'static str; 2],
    with_version: bool,
) -> (Vec<EngineInfo>, String, i64) {
    let (smooth_engine, target_fps, rife_configured) = {
        let config = ctx.config.read();
        (
            config.timelapse.smooth_engine.clone(),
            config.timelapse.smooth_target_fps,
            config.timelapse.rife_path.clone(),
        )
    };
    let storage = ctx.has_role("storage");
    let source = ffmpeg::source();
    let rife = storage && ctx.has_role("analysis") && rife_path(&rife_configured).is_some();
    let engines = vec![
        EngineInfo {
            id: "ffmpeg",
            label: labels[0],
            available: storage && source != "missing",
            source,
            version: if with_version && storage { ffmpeg::version() } else { None },
        },
        EngineInfo {
            id: "rife",
            label: labels[1],
            available: rife,
            source: if rife { "system" } else { "missing" },
            version: None,
        },
    ];
    (engines, smooth_engine, target_fps)
}

/// The capture configuration of this node only. Never follows the storage
/// route: a storage node asked this must answer for itself.
fn capabilities_value(ctx: &AppContext) -> Value {
    let (engines, default_engine, default_target_fps) = engines(ctx, ["FFmpeg", "RIFE"], false);
    let storage = ctx.has_role("storage");
    let ai = ctx.config.read().ai.clone();
    json!({
        "host": ctx.local_host,
        "capture_enabled": storage,
        "capture_reason": if storage { "" } else { "Storage role is disabled on this device." },
        "printer_analyzer": {
            "enabled": ai.enabled && ctx.has_role("analysis"),
            "endpoint": display_endpoint(&ai.base_url),
            "model": ai.model,
            // Configuration is not a successful model call.
            "reachability": "unchecked",
        },
        "postprocess": PostprocessInfo {
            // Both smoothing paths need ffmpeg to produce the final video.
            available: engines[0].available,
            default_engine,
            default_target_fps,
            engines,
        },
    })
}

/// `GET /api/timelapse-capabilities`
pub fn capabilities(ctx: &AppContext, _req: &Req) -> HandlerResult {
    Ok(reply(&capabilities_value(ctx)))
}

fn postprocess_info(ctx: &AppContext) -> PostprocessInfo {
    let (engines, default_engine, default_target_fps) =
        engines(ctx, ["ffmpeg (minterpolate)", "RIFE (rife-ncnn-vulkan)"], true);
    PostprocessInfo {
        available: engines.iter().any(|engine| engine.available),
        default_engine,
        default_target_fps,
        engines,
    }
}

/// `GET /api/postprocess`: the smoothing engines, for the status page.
pub fn postprocess(ctx: &AppContext, _req: &Req) -> HandlerResult {
    Ok(reply(&postprocess_info(ctx)))
}

/// `POST /api/postprocess`: choose the default smoothing engine.
pub fn set_postprocess(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let engine = Fields::of_request(req, &problems)?.opt_str("default_engine", text());
    problems.finish()?;
    if let Some(engine) = engine {
        if !ENGINES.contains(&engine.as_str()) {
            return Err(ApiError::bad_request("engine must be ffmpeg or rife"));
        }
        let mut config = ctx.config.write();
        config.timelapse.smooth_engine = engine;
        config.save().map_err(ApiError::internal)?;
    }
    Ok(reply(&postprocess_info(ctx)))
}

/// `GET /api/cameras/{id}/timelapse/preflight`: where a timelapse of this
/// camera would run, and what that node can do. Starts nothing and changes
/// nothing.
pub async fn preflight(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    if ctx.manager.get(req.param("camera_id")).is_none() {
        return Err(ApiError::not_found("camera not found"));
    }
    let configured = ctx.capture.configured_node(&ctx);
    if configured.starts_with("http://") || configured.starts_with("https://") {
        ctx.cluster.peers().await;
    }
    let shown =
        if configured.contains("://") { display_endpoint(&configured) } else { configured.clone() };
    let answer = |capture_host: String, status: &str, message: &str, capabilities: Value| {
        Ok(reply(&json!({
            "camera_host": ctx.local_host,
            "capture_host": capture_host,
            "configured_storage": shown,
            "route_status": status,
            "message": message,
            "capabilities": capabilities,
        })))
    };
    let Some((key, base)) = ctx.capture.target(&ctx) else {
        let (status, message) = if configured.is_empty() {
            ("local", "Capture and storage run on the camera node.")
        } else {
            (
                "unknown",
                "Storage destination unresolved or in connection backoff. Capture currently falls back \
                 to this camera node; the actual destination is confirmed on start.",
            )
        };
        return answer(ctx.local_host.clone(), status, message, capabilities_value(&ctx));
    };
    let peer = ctx.cluster.cached_peers().into_iter().find(|peer| peer.base_url == base);
    let capture_host = peer.map_or_else(
        || Some(display_endpoint(&base)).filter(|shown| !shown.is_empty()).unwrap_or(key),
        |peer| peer.host,
    );
    let request = ctx
        .cluster
        .client()
        .get(format!("{base}/api/timelapse-capabilities"))
        .timeout(Duration::from_secs(3));
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) if error.is_connect() => {
            return answer(
                capture_host,
                "unreachable",
                "Cannot connect to the storage node. A connection failure on start may use the camera \
                 node's local storage and capabilities.",
                Value::Null,
            );
        }
        Err(_) => {
            return answer(
                capture_host,
                "unknown",
                "Storage capability check did not complete; reachability is unknown.",
                Value::Null,
            );
        }
    };
    let status = response.status().as_u16();
    if status != 200 {
        let message = format!("Storage node returned HTTP {status} to the capability check. Its capture capabilities are unknown.");
        return answer(capture_host, "unknown", &message, Value::Null);
    }
    let shaped = response
        .json::<Value>()
        .await
        .ok()
        .and_then(|data| conform("TimelapseCapabilities", &data));
    let Some(mut capabilities) = shaped else {
        return answer(
            capture_host,
            "unknown",
            "Storage node returned an unsupported capability response.",
            Value::Null,
        );
    };
    // An older peer may not have hidden the credentials in its own endpoint.
    let endpoint =
        display_endpoint(capabilities["printer_analyzer"]["endpoint"].as_str().unwrap_or(""));
    capabilities["printer_analyzer"]["endpoint"] = endpoint.into();
    let host = capabilities["host"].as_str().unwrap_or("").to_string();
    answer(host, "reachable", "Storage node responded to the capability check.", capabilities)
}

/// `POST /api/remote/{source_key}/cameras/{camera_id}/timelapse/start`: a
/// peer asks this storage node to timelapse one of its cameras.
pub async fn remote_start(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let problems = Problems::new();
    let body = Fields::body(&read_body(&req)?, &problems)?;
    let mut options = start_options(Some(&body));
    let camera_name = body.str_or("camera_name", "", text());
    let source_host = body.str_or("source_host", "", text());
    let source_fps = body.opt_int("source_fps", int().ge(1).le(60));
    problems.finish()?;

    ctx.require_role("storage")?;
    let (source_key, camera_id) =
        (req.param("source_key").to_string(), req.param("camera_id").to_string());
    remote::check_camera_id(&camera_id)?;
    let base = remote::source_base(&ctx, &source_key).await?;
    options.origin_node_id = remote::source_identity(&ctx, &base).await?;
    let (config, ai_enabled) = {
        let config = ctx.config.read();
        (config.timelapse.clone(), config.ai.enabled)
    };
    let analysis = options.analysis_enabled.unwrap_or(config.analysis_enabled);
    let smooth = options.auto_smooth.unwrap_or(config.auto_smooth);
    let engine = options
        .smooth_engine
        .clone()
        .filter(|engine| !engine.is_empty())
        .unwrap_or(config.smooth_engine);
    if analysis || (smooth && engine == "rife") {
        ctx.require_role("analysis")?;
    }
    if analysis && !ai_enabled {
        return Err(ApiError::conflict(
            "printer analysis needs Ollama enabled on the storage node",
        ));
    }
    // Timelapse frames are seconds apart: pull the source gently, and never
    // faster than its own stream setting (the source caps it anyway).
    let pull_fps = source_fps.unwrap_or(5).clamp(1, 10) as u32;
    options.buffer =
        Some(ctx.remote_feeds.get_buffer(&base, &source_key, &camera_id, Some(pull_fps)));
    options.reacquire = Some({
        let (ctx, source_key, camera_id) = (ctx.clone(), source_key.clone(), camera_id.clone());
        Arc::new(move || {
            let base = ctx.cluster.peer_base(&source_key)?;
            Some(ctx.remote_feeds.get_buffer(&base, &source_key, &camera_id, Some(pull_fps)))
        })
    });
    options.source_host = if source_host.is_empty() { source_key } else { source_host };
    options.camera_name = Some(camera_name);
    let record = blocking(&ctx, move |ctx| ctx.timelapse.start(&camera_id, options)).await??;
    record_reply(&ctx, record.ok_or_else(|| ApiError::unavailable("could not start capture"))?)
}

/// A body that is present must be an object; used by the remote route, whose
/// model has no optional form.
#[allow(dead_code)]
fn require_object(body: &Body) -> bool {
    matches!(body, Body::Json(Value::Object(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_are_shown_without_secrets() {
        assert_eq!(
            display_endpoint("http://user:secret@ollama.lan:11434/v1?key=abc#frag"),
            "http://ollama.lan:11434/v1"
        );
        assert_eq!(display_endpoint("http://127.0.0.1:11434"), "http://127.0.0.1:11434");
        assert_eq!(display_endpoint("http://127.0.0.1:11434/"), "http://127.0.0.1:11434/");
        assert_eq!(display_endpoint("https://[::1]:8443/x"), "https://[::1]:8443/x");
        assert_eq!(display_endpoint("ftp://host/x"), "Invalid endpoint");
        assert_eq!(display_endpoint("not a url"), "Invalid endpoint");
        assert_eq!(display_endpoint(""), "Invalid endpoint");
    }
}
