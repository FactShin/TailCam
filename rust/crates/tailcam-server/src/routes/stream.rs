//! Live video: the MJPEG stream and the single-frame snapshot.
//!
//! Ported from `src/tailcam/web/routes_stream.py` and
//! `src/tailcam/streaming/mjpeg.py`.
//!
//! A viewer waits on the camera's frame buffer without holding a thread. A
//! slow viewer drops frames; it can never delay the camera or other viewers.
//! The part framing is contract: TailCam's own storage node and HomeKit's
//! ffmpeg read this stream, not only browsers.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use bytes::Bytes;
use futures_util::stream::{self, StreamExt};
use http::header::{HeaderValue, CONTENT_TYPE};
use http::StatusCode;
use tailcam_capture::{Frame, FrameBuffer, ONE_SHOT_TIMEOUT};
use tailcam_imaging::StreamTransform;

use crate::api::{bytes, ApiError, HandlerResult, Req, Response};
use crate::context::AppContext;
use crate::validate::{float, int, Fields, Problems};

pub const MJPEG_CONTENT_TYPE: &str = "multipart/x-mixed-replace; boundary=frame";

/// What one viewer asked for, resolved against the camera's own settings.
struct View {
    buffer: Arc<FrameBuffer>,
    transform: StreamTransform,
    fps: i64,
    quality: u8,
    /// Whether the camera's own JPEG may be sent as it is.
    native_ok: bool,
}

/// Read the view parameters and resolve them. A viewer may only go lower
/// than the camera is set to: dashboard tiles ask for a small, slow stream,
/// and nobody can ask for more than the camera's owner allowed.
fn view(ctx: &AppContext, req: &Req, with_fps: bool) -> Result<View, ApiError> {
    let problems = Problems::new();
    let query = Fields::query(req, &problems);
    let fps = if with_fps { query.opt_int("fps", int().ge(1).le(60)) } else { None };
    let zoom = query.float_or("zoom", 1.0, float().ge(1.0).le(8.0));
    let pan_x = query.float_or("pan_x", 0.5, float().ge(0.0).le(1.0));
    let pan_y = query.float_or("pan_y", 0.5, float().ge(0.0).le(1.0));
    let width = query.opt_int("w", int().ge(0).le(3840));
    let quality = query.opt_int("q", int().ge(1).le(100));
    problems.finish()?;

    let camera_id = req.param("camera_id");
    let not_found = || ApiError::not_found("camera not found");
    let buffer = ctx.manager.get_buffer(camera_id).ok_or_else(not_found)?;
    let camera = ctx.manager.get(camera_id).ok_or_else(not_found)?;
    let settings = super::cameras::stream_settings(ctx, &camera);

    let max_width = match width.filter(|w| *w != 0) {
        Some(w) if settings.max_width != 0 => w.min(settings.max_width),
        Some(w) => w,
        None => settings.max_width,
    };
    Ok(View {
        buffer,
        transform: StreamTransform {
            zoom,
            pan_x,
            pan_y,
            max_width: max_width.clamp(0, 3840) as u32,
        },
        fps: fps.map_or(settings.fps, |fps| fps.min(settings.fps)),
        quality: quality.map_or(settings.quality, |q| q.min(settings.quality)).clamp(1, 100) as u8,
        // The camera's own picture is the best there is. It is sent as it is
        // unless someone asked for a specific quality: the viewer with `q`
        // below the camera's, or the owner with a quality set on the camera.
        native_ok: camera.stream.quality.is_none() && quality.is_none_or(|q| q >= settings.quality),
    })
}

async fn render(
    frame: Arc<Frame>,
    transform: StreamTransform,
    quality: u8,
    native_ok: bool,
) -> Option<Bytes> {
    if native_ok && transform.is_identity_for(frame.width) && frame.native_jpeg().is_some() {
        return frame.jpeg(&transform, quality, true); // a reference-count bump
    }
    // Decoding, resizing and encoding are CPU work: keep them off the
    // threads that serve every other request.
    tokio::task::spawn_blocking(move || frame.jpeg(&transform, quality, native_ok))
        .await
        .ok()
        .flatten()
}

struct Viewer {
    view: View,
    last_seq: Option<u64>,
    next_due: Option<Instant>,
}

impl Viewer {
    /// The next part of the stream, or `None` when the camera's buffer has
    /// closed (the camera was restarted or removed).
    async fn next_part(mut self) -> Option<(Vec<Bytes>, Self)> {
        let interval = Duration::from_secs_f64(1.0 / self.view.fps.max(1) as f64);
        loop {
            if self.view.buffer.is_closed() {
                return None;
            }
            // The one-second limit keeps a stalled camera from parking this
            // viewer forever.
            let Some(frame) =
                self.view.buffer.wait_latest(self.last_seq, Duration::from_secs(1)).await
            else {
                continue;
            };
            self.last_seq = Some(frame.seq);
            let now = Instant::now();
            // A 30 fps camera viewed at 15 fps delivers every second frame
            // right on the due time, give or take scheduling jitter. Without
            // some slack those frames lose the race half the time and the
            // viewer gets 10 fps instead of 15.
            let slack = (interval / 5).min(Duration::from_millis(12));
            if self.next_due.is_some_and(|due| now + slack < due) {
                continue; // throttled: this frame is dropped, never delayed
            }
            // Keep to the schedule rather than restarting it at each frame,
            // so the average rate is the requested one; after a stall, start
            // over from now instead of bursting to catch up.
            self.next_due = Some(match self.next_due {
                Some(due) if now < due + interval => due + interval,
                _ => now + interval,
            });
            let Some(jpeg) =
                render(frame, self.view.transform, self.view.quality, self.view.native_ok).await
            else {
                continue;
            };
            let header = format!(
                "--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
                jpeg.len()
            );
            return Some((vec![Bytes::from(header), jpeg, Bytes::from_static(b"\r\n")], self));
        }
    }
}

/// `GET /stream/{camera_id}.mjpg`
pub async fn mjpeg(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let viewer = Viewer { view: view(&ctx, &req, true)?, last_seq: None, next_due: None };
    let parts = stream::unfold(viewer, Viewer::next_part)
        .flat_map(|chunks| stream::iter(chunks.into_iter().map(Ok::<_, std::convert::Infallible>)));
    let mut response = Response::new(Body::from_stream(parts));
    response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(MJPEG_CONTENT_TYPE));
    Ok(response)
}

/// `GET /stream/{camera_id}/snapshot.jpg`: one frame, captured after the
/// request, with the same view parameters as the stream. Viewers that cannot
/// hold an MJPEG stream open (WebKit) poll this instead.
pub async fn snapshot(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let view = view(&ctx, &req, false)?;
    let unavailable = || ApiError::unavailable("no frame available");
    let frame = view.buffer.wait_fresh(ONE_SHOT_TIMEOUT).await.ok_or_else(unavailable)?;
    let jpeg = render(frame, view.transform, view.quality, view.native_ok)
        .await
        .ok_or_else(unavailable)?;
    Ok(bytes(StatusCode::OK, "image/jpeg", jpeg))
}
