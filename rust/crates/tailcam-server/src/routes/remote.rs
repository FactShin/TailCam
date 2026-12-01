//! Storage-node endpoints: capture a peer's camera on this node.
//!
//! Ported from `src/tailcam/web/routes_remote.py`. A source node whose
//! `[storage] node` points here calls these to record one of its cameras.
//! This node pulls that camera's MJPEG stream from the source, which must be
//! a discovered peer and never an arbitrary URL, and runs the ordinary
//! recorder against the pulled frames. The files, thumbnails and database
//! rows live here, and carry `source_host` so the dashboard can attribute
//! them to the camera's own node while serving them from this one.

use std::sync::Arc;

use serde_json::json;
use tailcam_media::StartOptions;

use crate::api::{json as reply, ApiError, HandlerResult, Req};
use crate::context::AppContext;
use crate::remote_feed::feed_key;
use crate::validate::{int, text, Fields, Problems};

/// A camera id is a device path or an index, never a URL fragment. A URL
/// library normalizes `..` segments, so a crafted id could otherwise aim the
/// pull at any path on the source node.
pub fn check_camera_id(camera_id: &str) -> Result<(), ApiError> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | ':' | '-');
    let length = camera_id.chars().count();
    if camera_id.contains("..") || !(1..=200).contains(&length) || !camera_id.chars().all(allowed) {
        return Err(ApiError::bad_request("invalid camera id"));
    }
    Ok(())
}

fn session_key(req: &Req) -> Result<String, ApiError> {
    let camera_id = req.param("camera_id");
    check_camera_id(camera_id)?;
    Ok(feed_key(req.param("source_key"), camera_id))
}

/// The base URL of the source node, which has to be a peer this node knows.
pub async fn source_base(ctx: &AppContext, source_key: &str) -> Result<String, ApiError> {
    if let Some(base) = ctx.cluster.peer_base(source_key) {
        return Ok(base);
    }
    ctx.cluster.refresh(true).await;
    ctx.cluster.peer_base(source_key).ok_or_else(|| {
        ApiError::not_found(&format!(
            "source node '{source_key}' is not visible from this storage node"
        ))
    })
}

/// The source node's persistent id, when unified storage will place what is
/// captured for it. `None` with unified storage off: 1.x captures need none.
///
/// The id has to come from the peer itself, at the address this node already
/// trusts for it; a display name or a key in a URL proves nothing. Without
/// one the capture is refused, because the policy could not say whose
/// footage it is placing.
pub async fn source_identity(
    ctx: &Arc<AppContext>,
    base: &str,
) -> Result<Option<String>, ApiError> {
    let (lookup, base) = (ctx.clone(), base.to_string());
    let identity = tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
        if !lookup.storage_service.enabled()? {
            return Ok(None);
        }
        let identity = lookup.storage_peers.identity_for_base(&base)?;
        Ok(Some(identity.ok_or_else(|| {
            ApiError::conflict(
                "Unified storage needs an unambiguous persistent UUID from the source node",
            )
        })?))
    })
    .await
    .map_err(ApiError::internal)??;
    Ok(identity)
}

/// `POST /api/remote/{source_key}/cameras/{camera_id}/recording/start`
pub async fn recording_start(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let problems = Problems::new();
    let body = Fields::of_request(&req, &problems)?;
    let trigger = body.str_or("trigger", "manual", text().pattern("^(manual|motion)$"));
    let fps = body.int_or("fps", 15, int().ge(1).le(60)) as u32;
    body.str_or("camera_name", "", text());
    let source_host = body.str_or("source_host", "", text());
    problems.finish()?;

    ctx.require_role("storage")?;
    let (source_key, camera_id) =
        (req.param("source_key").to_string(), req.param("camera_id").to_string());
    let base = source_base(&ctx, &source_key).await?;
    let origin_node_id = source_identity(&ctx, &base).await?;
    let key = session_key(&req)?;
    let source_host = if source_host.is_empty() { source_key.clone() } else { source_host };

    let buffer = ctx.remote_feeds.get_buffer(&base, &source_key, &camera_id, Some(fps));
    let follow = {
        let (ctx, source_key, camera_id) = (ctx.clone(), source_key.clone(), camera_id.clone());
        Arc::new(move || {
            // Follow the source across a restart of its camera or of the pull.
            let base = ctx.cluster.peer_base(&source_key)?;
            Some(ctx.remote_feeds.get_buffer(&base, &source_key, &camera_id, Some(fps)))
        })
    };
    let options = StartOptions {
        fps,
        trigger,
        buffer: Some(buffer),
        reacquire: Some(follow),
        media_camera_id: Some(camera_id.clone()),
        source_host: source_host.clone(),
        origin_node_id,
    };
    let recorder = ctx.recorder.clone();
    let started = tokio::task::spawn_blocking(move || recorder.start(&key, options))
        .await
        .map_err(ApiError::internal)??;
    if !started {
        return Err(ApiError::conflict("already recording"));
    }
    Ok(reply(&json!({ "ok": true, "detail": format!("recording {camera_id} from {source_host}") })))
}

/// `POST /api/remote/{source_key}/cameras/{camera_id}/recording/stop`
pub fn recording_stop(ctx: &AppContext, req: &Req) -> HandlerResult {
    let record = ctx
        .recorder
        .stop(&session_key(req)?)?
        .ok_or_else(|| ApiError::conflict("not recording"))?;
    Ok(reply(&json!({ "ok": true, "media_id": record.id })))
}

/// `GET /api/remote/{source_key}/cameras/{camera_id}/recording`
pub fn recording_status(ctx: &AppContext, req: &Req) -> HandlerResult {
    Ok(reply(&json!({ "recording": ctx.recorder.is_recording(&session_key(req)?) })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_ids_are_device_paths_or_indexes() {
        for id in ["/dev/video0", "0", "synthetic-0", "usb:1.2", "a_b"] {
            assert!(check_camera_id(id).is_ok(), "{id}");
        }
        for id in ["", "../etc", "/dev/../x", "a b", "a?b", "a%2e", "a\\b", &"x".repeat(201)] {
            assert!(check_camera_id(id).is_err(), "{id:?}");
        }
    }
}
