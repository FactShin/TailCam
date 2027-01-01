//! The gallery, the motion event log and the timelapse list, and the files
//! behind them.
//!
//! Ported from `src/tailcam/web/routes_api.py` and `routes_stream.py`. Every
//! list answers on every node, with an empty list if this node holds
//! nothing: a hub marks a peer offline when one of these fails.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use serde_json::{json, Value};
use tailcam_store::{MediaRecord, MotionEventRecord, TimelapseRecord};

use crate::api::{json as reply, ApiError, HandlerResult, Req, Response};
use crate::context::AppContext;
use crate::contract::conform_all;
use crate::files;
use crate::principal::{self, Role};
use crate::routes::storage_v1;
use crate::validate::{int, text, Fields, Problems};

async fn blocking<T: Send + 'static>(
    ctx: &Arc<AppContext>,
    work: impl FnOnce(&AppContext) -> T + Send + 'static,
) -> Result<T, ApiError> {
    let ctx = ctx.clone();
    tokio::task::spawn_blocking(move || work(&ctx)).await.map_err(ApiError::internal)
}

fn timestamp(item: &Value, key: &str) -> f64 {
    item.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

/// Newest first, by a timestamp field.
fn newest_first(items: &mut [Value], key: &str) {
    items.sort_by(|a, b| timestamp(b, key).total_cmp(&timestamp(a, key)));
}

fn window(items: Vec<Value>, offset: i64, limit: Option<i64>) -> Vec<Value> {
    // Negative values behave as Python slices do for the cases a client can
    // produce by accident: nothing is skipped, nothing is returned.
    let items = items.into_iter().skip(offset.max(0) as usize);
    match limit {
        Some(limit) => items.take(limit.max(0) as usize).collect(),
        None => items.collect(),
    }
}

// -- media -------------------------------------------------------------------

#[derive(Serialize)]
struct MediaInfo {
    id: i64,
    camera_id: String,
    media_type: String,
    created_ts: f64,
    trigger: String,
    size_bytes: i64,
    has_thumbnail: bool,
    /// The node that holds the file, and the prefix that reaches it from here.
    host: String,
    proxy_prefix: &'static str,
    /// The node whose camera produced this, when this node recorded it on
    /// that node's behalf. Empty for this node's own cameras.
    source_host: String,
}

fn media_info(ctx: &AppContext, record: MediaRecord) -> MediaInfo {
    MediaInfo {
        id: record.id,
        camera_id: record.camera_id,
        media_type: record.media_type,
        created_ts: record.created_ts,
        trigger: record.trigger,
        size_bytes: record.size_bytes,
        has_thumbnail: record.thumbnail.is_some_and(|thumb| !thumb.is_empty()),
        host: ctx.local_host.clone(),
        proxy_prefix: "",
        source_host: record.source_host,
    }
}

fn values<T: Serialize>(items: Vec<T>) -> Vec<Value> {
    items.iter().filter_map(|item| serde_json::to_value(item).ok()).collect()
}

struct ListQuery {
    camera_id: Option<String>,
    media_type: Option<String>,
    limit: i64,
    offset: i64,
    scope: String,
}

fn list_query(req: &Req, default_limit: i64) -> Result<ListQuery, ApiError> {
    let problems = Problems::new();
    let query = Fields::query(req, &problems);
    let parsed = ListQuery {
        camera_id: query.opt_str("camera_id", text()),
        media_type: query.opt_str("media_type", text()),
        limit: query.int_or("limit", default_limit, int()),
        offset: query.int_or("offset", 0, int()),
        scope: query.str_or("scope", "all", text().pattern("^(all|local)$")),
    };
    problems.finish()?;
    Ok(parsed)
}

fn peer_params(query: &ListQuery, limit: i64) -> Vec<(&'static str, String)> {
    let mut params = vec![("limit", limit.to_string())];
    if let Some(camera_id) = query.camera_id.clone().filter(|id| !id.is_empty()) {
        params.push(("camera_id", camera_id));
    }
    if let Some(media_type) = query.media_type.clone().filter(|kind| !kind.is_empty()) {
        params.push(("media_type", media_type));
    }
    params
}

/// `GET /api/media`
pub async fn list_media(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let query = list_query(&req, 50)?;
    let reach = query.limit.saturating_add(query.offset);
    let (camera_id, media_type) = (query.camera_id.clone(), query.media_type.clone());
    let local = blocking(&ctx, move |ctx| {
        ctx.store.list_media(camera_id.as_deref(), media_type.as_deref(), reach, 0).map(|records| {
            values(records.into_iter().map(|record| media_info(ctx, record)).collect())
        })
    })
    .await??;
    if query.scope == "local" {
        return Ok(reply(&window(local, query.offset, None)));
    }
    let mut merged = local;
    merged.extend(conform_all(
        "MediaInfo",
        ctx.cluster.remote_items("/api/media", &peer_params(&query, reach)).await,
    ));
    newest_first(&mut merged, "created_ts");
    Ok(reply(&window(merged, query.offset, Some(query.limit))))
}

fn id_param(req: &Req, name: &str) -> Result<i64, ApiError> {
    let problems = Problems::new();
    let id = Fields::path(req, &problems).req_int(name, int());
    problems.finish()?;
    Ok(id)
}

/// `GET /api/media/{media_id}`: one entry of this node's gallery, including
/// one that has scrolled out of the recent page.
pub fn get_media(ctx: &AppContext, req: &Req) -> HandlerResult {
    let record = ctx
        .store
        .get_media(id_param(req, "media_id")?)?
        .ok_or_else(|| ApiError::not_found("media not found"))?;
    Ok(reply(&media_info(ctx, record)))
}

/// Remove a record's files, then its row. False if a file could not be
/// removed, which includes its folder being gone: the drive it lives on may
/// only be unplugged, and the row is what will find the file again. An
/// error is something else: this node may not delete stored content at all
/// (its storage role is off), or its database failed.
pub fn delete_media_record(ctx: &AppContext, record: &MediaRecord) -> Result<bool, ApiError> {
    // A record the artifact catalog manages is deleted through it, copies on
    // other locations included; the paths on the row are not authoritative.
    let legacy_id = record.id.to_string();
    if !ctx.storage_service.catalog.aliases("media", &legacy_id)?.is_empty() {
        return match ctx.storage_service.delete_family("media", &legacy_id) {
            Ok(_) => {
                ctx.store.delete_media(record.id)?;
                Ok(true)
            }
            // A refusal (the artifact is protected, another node holds it,
            // its drive is away) leaves the row for another try.
            Err(tailcam_storage::Error::Storage(refusal)) => {
                tracing::warn!("Could not delete managed media {}: {}", record.id, refusal.detail);
                Ok(false)
            }
            Err(other) => Err(other.into()),
        };
    }
    for path in [Some(record.path.as_str()), record.thumbnail.as_deref()].into_iter().flatten() {
        if path.is_empty() {
            continue;
        }
        let path = Path::new(path);
        if !path.parent().is_some_and(Path::is_dir) {
            return Ok(false);
        }
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!("Could not delete {}: {error}", path.display());
                return Ok(false);
            }
        }
    }
    ctx.store.delete_media(record.id)?;
    Ok(true)
}

/// `DELETE /api/media/{media_id}`
pub fn delete_media(ctx: &AppContext, req: &Req) -> HandlerResult {
    let not_found = || ApiError::not_found("media not found");
    let record = ctx.store.get_media(id_param(req, "media_id")?)?.ok_or_else(not_found)?;
    if !delete_media_record(ctx, &record)? {
        return Err(not_found());
    }
    Ok(reply(&json!({ "ok": true, "detail": "deleted" })))
}

// -- motion events -----------------------------------------------------------

#[derive(Serialize)]
pub(crate) struct MotionEventInfo {
    id: i64,
    camera_id: String,
    start_ts: f64,
    end_ts: Option<f64>,
    peak_score: f64,
    recording_id: Option<i64>,
    /// The node that holds the clip, and the prefix that reaches it from
    /// here. `None` when that node cannot be resolved right now.
    recording_host: String,
    recording_proxy_prefix: Option<String>,
    label: Option<String>,
    description: Option<String>,
    confidence: Option<f64>,
    has_thumb: bool,
    host: String,
    proxy_prefix: &'static str,
}

pub(crate) fn event_info(ctx: &AppContext, event: MotionEventRecord) -> MotionEventInfo {
    let (owner, prefix) = ctx.cluster.media_owner_reference(&event.recording_host);
    let has_clip = event.recording_id.is_some();
    MotionEventInfo {
        id: event.id,
        camera_id: event.camera_id,
        start_ts: event.start_ts,
        end_ts: event.end_ts,
        peak_score: event.peak_score,
        recording_id: event.recording_id,
        recording_host: if has_clip { owner } else { String::new() },
        recording_proxy_prefix: if has_clip { prefix } else { None },
        label: event.label,
        description: event.description,
        confidence: event.confidence,
        has_thumb: event.thumb_path.is_some_and(|thumb| !thumb.is_empty()),
        host: ctx.local_host.clone(),
        proxy_prefix: "",
    }
}

async fn local_events(
    ctx: &Arc<AppContext>,
    camera_id: Option<String>,
    reach: i64,
) -> Result<Vec<Value>, ApiError> {
    Ok(blocking(ctx, move |ctx| {
        ctx.store
            .list_motion_events(camera_id.as_deref(), reach, 0)
            .map(|events| values(events.into_iter().map(|event| event_info(ctx, event)).collect()))
    })
    .await??)
}

/// `GET /api/events`
pub async fn list_events(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let query = list_query(&req, 50)?;
    let reach = query.limit.saturating_add(query.offset);
    if query.scope == "local" {
        let local = local_events(&ctx, query.camera_id.clone(), reach).await?;
        return Ok(reply(&window(local, query.offset, None)));
    }
    let remote = conform_all(
        "MotionEventInfo",
        ctx.cluster.remote_items("/api/events", &peer_params(&query, reach)).await,
    );
    // Asking the peers refreshes discovery. Resolve the owners of local
    // clips afterwards, so the first dashboard request after a storage node
    // appears can already link to it.
    let mut merged = local_events(&ctx, query.camera_id.clone(), reach).await?;
    merged.extend(remote);
    newest_first(&mut merged, "start_ts");
    Ok(reply(&window(merged, query.offset, Some(query.limit))))
}

// -- timelapses --------------------------------------------------------------

#[derive(Serialize)]
pub struct TimelapseInfo {
    id: i64,
    camera_id: String,
    name: String,
    state: String,
    mode: String,
    interval_seconds: f64,
    output_fps: i64,
    frames_captured: i64,
    created_ts: f64,
    start_ts: f64,
    end_ts: Option<f64>,
    size_bytes: i64,
    width: i64,
    height: i64,
    has_video: bool,
    has_thumb: bool,
    smooth_state: String,
    has_smooth: bool,
    smooth_size_bytes: i64,
    smooth_engine: String,
    jpeg_quality: i64,
    max_frames: i64,
    auto_smooth: bool,
    smooth_target_fps: i64,
    smooth_interpolate: bool,
    smooth_deflicker: bool,
    smooth_quality: String,
    analysis_enabled: bool,
    analysis_cadence_seconds: f64,
    analysis_event_count: i64,
    analysis_latest_state: String,
    host: String,
    proxy_prefix: &'static str,
    source_host: String,
}

fn present(path: &Option<String>) -> bool {
    path.as_deref().is_some_and(|path| !path.is_empty())
}

pub fn timelapse_info(
    ctx: &AppContext,
    record: TimelapseRecord,
    summary: (i64, String),
) -> TimelapseInfo {
    TimelapseInfo {
        id: record.id,
        has_video: present(&record.video_path),
        has_thumb: present(&record.thumb_path),
        has_smooth: present(&record.smooth_path),
        camera_id: record.camera_id,
        name: record.name,
        state: record.state,
        mode: record.mode,
        interval_seconds: record.interval_seconds,
        output_fps: record.output_fps,
        frames_captured: record.frames_captured,
        created_ts: record.created_ts,
        start_ts: record.start_ts,
        end_ts: record.end_ts,
        size_bytes: record.size_bytes,
        width: record.width,
        height: record.height,
        smooth_state: record.smooth_state,
        smooth_size_bytes: record.smooth_size_bytes,
        smooth_engine: record.smooth_engine,
        jpeg_quality: record.jpeg_quality,
        max_frames: record.max_frames,
        auto_smooth: record.auto_smooth,
        smooth_target_fps: record.smooth_target_fps,
        smooth_interpolate: record.smooth_interpolate,
        smooth_deflicker: record.smooth_deflicker,
        smooth_quality: record.smooth_quality,
        analysis_enabled: record.analysis_enabled,
        analysis_cadence_seconds: record.analysis_cadence_seconds,
        analysis_event_count: summary.0,
        analysis_latest_state: summary.1,
        host: ctx.local_host.clone(),
        proxy_prefix: "",
        source_host: record.source_host,
    }
}

/// `GET /api/timelapse`: timelapses across the fleet, or only this node's.
///
/// A capture started on a peer's camera runs on that peer or on the storage
/// node. Without merging, it would be invisible from the node you opened,
/// and impossible to stop.
pub async fn list_timelapses(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let query = list_query(&req, 100)?;
    let camera_id = query.camera_id.clone();
    let limit = query.limit;
    let mut merged = blocking(&ctx, move |ctx| -> Result<Vec<Value>, ApiError> {
        let mut summaries = ctx.store.timelapse_analysis_summaries()?;
        // Through the service, so a capture in progress shows its live count.
        let records = ctx.timelapse.list(camera_id.as_deref(), limit);
        Ok(values(
            records
                .into_iter()
                .map(|record| {
                    let summary = summaries.remove(&record.id).unwrap_or_default();
                    timelapse_info(ctx, record, summary)
                })
                .collect(),
        ))
    })
    .await??;
    if query.scope == "local" {
        return Ok(reply(&merged));
    }
    merged.extend(conform_all(
        "TimelapseInfo",
        ctx.cluster.remote_items("/api/timelapse", &peer_params(&query, limit)).await,
    ));
    newest_first(&mut merged, "created_ts");
    Ok(reply(&window(merged, 0, Some(limit))))
}

/// `GET /api/timelapse/{tl_id}`
pub fn get_timelapse(ctx: &AppContext, req: &Req) -> HandlerResult {
    let id = id_param(req, "tl_id")?;
    let record = ctx.timelapse.get(id).ok_or_else(|| ApiError::not_found("timelapse not found"))?;
    let summary = ctx.store.timelapse_analysis_summary(id)?;
    Ok(reply(&timelapse_info(ctx, record, summary)))
}

// -- files -------------------------------------------------------------------

pub(crate) type Params = [(String, String)];

/// The artifact behind one of the older media URLs, served the way artifacts
/// are. `None` when the catalog has no such alias, and the row's own path is
/// what there is. The alias is looked up first: for content the catalog
/// manages, the path on the row is from before it took over.
async fn managed(
    ctx: &Arc<AppContext>,
    req: &Req,
    (namespace, variant): (&'static str, String),
    id: i64,
) -> Result<Option<Response>, ApiError> {
    let item = blocking(ctx, move |ctx| {
        ctx.storage_service.catalog.resolve_alias(namespace, &id.to_string(), &variant)
    })
    .await??;
    let Some(item) = item else { return Ok(None) };
    principal::require(req, Role::Viewer)?;
    storage_v1::artifact_response(ctx.clone(), item, req).await.map(Some)
}

/// Look a record's file up off the request threads, then stream it.
pub(crate) async fn serve_record(
    ctx: Arc<AppContext>,
    req: Req,
    id_name: &'static str,
    alias: (&'static str, String),
    missing: &'static str,
    forced_type: Option<&'static str>,
    locate: fn(&AppContext, i64, &Params) -> Option<PathBuf>,
) -> HandlerResult {
    let id = id_param(&req, id_name)?;
    if let Some(response) = managed(&ctx, &req, alias, id).await? {
        return Ok(response);
    }
    let params = req.params.clone();
    let located = blocking(&ctx, move |ctx| locate(ctx, id, &params)).await?;
    let path = located.filter(|path| path.is_file()).ok_or_else(|| ApiError::not_found(missing))?;
    files::serve(&req, &path, forced_type, missing).await
}

pub(crate) fn path_of(value: Option<String>) -> Option<PathBuf> {
    value.filter(|path| !path.is_empty()).map(PathBuf::from)
}

pub async fn media_file(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let alias = ("media", "file".to_string());
    serve_record(ctx, req, "media_id", alias, "media not found", None, |ctx, id, _params| {
        ctx.store.get_media(id).ok().flatten().and_then(|record| path_of(Some(record.path)))
    })
    .await
}

pub async fn media_thumbnail(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let alias = ("media", "thumbnail".to_string());
    serve_record(ctx, req, "media_id", alias, "thumbnail not found", None, |ctx, id, _params| {
        ctx.store.get_media(id).ok().flatten().and_then(|record| path_of(record.thumbnail))
    })
    .await
}

pub async fn event_thumbnail(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let alias = ("motion", "thumbnail".to_string());
    serve_record(ctx, req, "event_id", alias, "event thumbnail not found", None, |ctx, id, _| {
        ctx.store.get_motion_event(id).ok().flatten().and_then(|event| path_of(event.thumb_path))
    })
    .await
}

/// `GET /api/v2/events/{event_id}/evidence`: the event's best frame, whole.
pub async fn event_evidence(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let alias = ("motion", "evidence".to_string());
    let missing = "event evidence not found";
    serve_record(ctx, req, "event_id", alias, missing, Some("image/jpeg"), |ctx, id, _| {
        let insight = ctx.store.get_event_insight(id).ok().flatten()?;
        path_of(Some(insight.evidence_path))
    })
    .await
}

pub async fn timelapse_file(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    serve_record(
        ctx,
        req,
        "tl_id",
        ("timelapse", "video".to_string()),
        "timelapse video not found",
        Some("video/mp4"),
        |ctx, id, _params| {
            ctx.store.get_timelapse(id).ok().flatten().and_then(|record| path_of(record.video_path))
        },
    )
    .await
}

pub async fn timelapse_thumbnail(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let alias = ("timelapse", "thumbnail".to_string());
    serve_record(ctx, req, "tl_id", alias, "timelapse thumbnail not found", None, |ctx, id, _| {
        ctx.store.get_timelapse(id).ok().flatten().and_then(|record| path_of(record.thumb_path))
    })
    .await
}

pub async fn timelapse_smooth(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    serve_record(
        ctx,
        req,
        "tl_id",
        ("timelapse", "smooth".to_string()),
        "smoothed timelapse not found",
        Some("video/mp4"),
        |ctx, id, _params| {
            ctx.store
                .get_timelapse(id)
                .ok()
                .flatten()
                .and_then(|record| path_of(record.smooth_path))
        },
    )
    .await
}

/// One captured frame of a timelapse, such as the evidence frame a print
/// failure analysis flagged. Frames are the retained `NNNNNN.jpg` stills.
pub async fn timelapse_frame(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let problems = Problems::new();
    let path = Fields::path(&req, &problems);
    path.req_int("tl_id", int());
    let frame = path.req_int("frame_number", int());
    problems.finish()?;
    if frame < 0 {
        return Err(ApiError::not_found("frame not found"));
    }
    let alias = ("timelapse", format!("frame/{frame:06}"));
    let image = Some("image/jpeg");
    serve_record(ctx, req, "tl_id", alias, "frame not found", image, |ctx, id, params| {
        let frame: i64 =
            params.iter().find(|(name, _)| name == "frame_number")?.1.trim().parse().ok()?;
        let record = ctx.store.get_timelapse(id).ok().flatten()?;
        path_of(Some(record.frames_dir)).map(|dir| dir.join(format!("{frame:06}.jpg")))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merging_sorts_newest_first_and_pages() {
        let mut items = vec![
            json!({"id": 1, "created_ts": 10.0}),
            json!({"id": 2, "created_ts": 30.0}),
            json!({"id": 3, "created_ts": 20.0}),
        ];
        newest_first(&mut items, "created_ts");
        let ids = |items: &[Value]| {
            items.iter().map(|item| item["id"].as_i64().unwrap()).collect::<Vec<_>>()
        };
        assert_eq!(ids(&items), [2, 3, 1]);
        assert_eq!(ids(&window(items.clone(), 1, Some(1))), [3]);
        assert_eq!(ids(&window(items.clone(), 1, None)), [3, 1]);
        assert!(window(items.clone(), 5, Some(10)).is_empty());
        assert!(window(items, 0, Some(-1)).is_empty());
    }
}
