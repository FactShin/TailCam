//! The per-camera motion worker.
//!
//! Ported from `src/tailcam/motion/worker.py`. Samples the camera's frames,
//! detects motion with a cool-down so one burst of activity is one event,
//! logs events, and (when motion clips are on) starts and stops a recording
//! around each one.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Condvar, Mutex};
use tailcam_capture::{Frame, FrameBuffer, FrameConsumer};
use tailcam_imaging::motion::MotionDetector;
use tailcam_imaging::ops;
use tailcam_media::snapshot::stamp;
use tailcam_media::{safe_filename, storage, write_thumbnail};
use tailcam_notify::MotionEventData;
use tailcam_storage::models::ContentKind;
use tailcam_storage::{AdmitOptions, ArtifactOptions};

use crate::ai::analysis_pixels;
use crate::context::AppContext;
use crate::routes::v2::motion_settings;

/// Motion is detected on a small copy of each frame: differencing 320-pixel
/// images costs about a sixteenth of 1280-pixel ones and finds the same
/// motion. Boxes are scaled back to full-frame pixels.
const ANALYSIS_WIDTH: u32 = 320;
/// The largest width of an event thumbnail kept as an artifact.
const EVIDENCE_WIDTH: u32 = 320;
/// How long `stop` waits for the worker before leaving it to finish alone.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

struct Signal {
    stop: AtomicBool,
    lock: Mutex<()>,
    wake: Condvar,
}

impl Signal {
    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Sleep unless stopped first. A stop request cuts the wait short.
    fn wait(&self, duration: Duration) {
        let deadline = std::time::Instant::now() + duration;
        let mut guard = self.lock.lock();
        while !self.stopping() {
            if self.wake.wait_until(&mut guard, deadline).timed_out() {
                break;
            }
        }
    }
}

pub struct MotionWorker {
    signal: Arc<Signal>,
    done: Receiver<()>,
    /// Whether a motion event is going on right now.
    active: Arc<AtomicBool>,
}

/// Store an event's trigger frame through unified storage and point the
/// event at it. The path is `None` when another node holds the bytes.
fn store_event_thumbnail(
    ctx: &AppContext,
    camera_id: &str,
    event_id: i64,
    frame: &Frame,
) -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
    let service = &ctx.storage_service;
    // Admission is asked for before anything is encoded, with a bound no
    // JPEG of this frame can exceed; the real size is checked on the way in.
    let bound = storage::image_bound(frame.width, frame.height);
    let plan = service.admit(
        ContentKind::AnalysisEvidence,
        &AdmitOptions { camera_id, expected_bytes: bound, ..AdmitOptions::default() },
    )?;
    // Unlike the thumbnail file 1.x wrote, a smaller frame is not enlarged.
    let jpeg =
        storage::frame_thumbnail(frame, EVIDENCE_WIDTH).ok_or("the frame could not be encoded")?;
    let mut metadata = serde_json::Map::new();
    metadata.insert("event_id".to_string(), event_id.into());
    let artifact = service.put_bytes(
        ContentKind::AnalysisEvidence,
        &jpeg,
        Some(&plan),
        &ArtifactOptions {
            camera_id: camera_id.to_string(),
            metadata,
            mime_type: "image/jpeg".to_string(),
            ..ArtifactOptions::default()
        },
    )?;
    storage::alias(service, "motion", event_id, "thumbnail", &artifact)?;
    // The event row names a file only when this node holds the bytes.
    let recorded = storage::local_path(service, &artifact)?;
    if let Err(error) = ctx.store.set_event_thumb(event_id, &recorded) {
        tracing::debug!("event thumbnail failed: {error}");
    }
    Ok(Some(recorded).filter(|path| !path.is_empty()).map(PathBuf::from))
}

/// Keep an event's evidence: its best frame, as it went out with the alert.
/// Through unified storage where a policy is applied, which may place it on
/// another node; else as a file of this node's when it keeps media. `None`
/// when it was not kept; otherwise the file's path, which is empty when
/// unified storage holds the picture.
fn save_evidence(ctx: &AppContext, camera_id: &str, event_id: i64, jpeg: &[u8]) -> Option<String> {
    let kept = || -> Result<Option<String>, Box<dyn std::error::Error>> {
        let service = &ctx.storage_service;
        if service.enabled()? {
            let plan = service.admit(
                ContentKind::AnalysisEvidence,
                &AdmitOptions {
                    camera_id,
                    expected_bytes: jpeg.len() as i64,
                    ..AdmitOptions::default()
                },
            )?;
            let mut metadata = serde_json::Map::new();
            metadata.insert("event_id".to_string(), event_id.into());
            metadata.insert("role".to_string(), "evidence".into());
            let artifact = service.put_bytes(
                ContentKind::AnalysisEvidence,
                jpeg,
                Some(&plan),
                &ArtifactOptions {
                    camera_id: camera_id.to_string(),
                    metadata,
                    mime_type: "image/jpeg".to_string(),
                    ..ArtifactOptions::default()
                },
            )?;
            storage::alias(service, "motion", event_id, "evidence", &artifact)?;
            return Ok(Some(String::new()));
        }
        if !ctx.has_role("storage") {
            return Ok(None);
        }
        ctx.paths.require_media_root()?;
        let folder = ctx.paths.media_dir().join("evidence");
        std::fs::create_dir_all(&folder)?;
        let name = format!(
            "event_{}_{}_{event_id}.jpg",
            safe_filename(camera_id),
            stamp(tailcam_store::now(), true)
        );
        let path = folder.join(name);
        std::fs::write(&path, jpeg)?;
        Ok(Some(path.display().to_string()))
    };
    match kept() {
        Ok(kept) => kept,
        Err(error) => {
            tracing::debug!("event evidence failed: {error}");
            None
        }
    }
}

/// Save a frame as an event's thumbnail, the way this node keeps them.
/// The path is `None` when nothing was saved here.
fn save_thumbnail(
    ctx: &AppContext,
    camera_id: &str,
    event_id: i64,
    frame: &Frame,
) -> Option<PathBuf> {
    let mut thumbnail = None;
    // With unified storage on, the thumbnail is an artifact placed by the
    // storage policy, on this node or another, whatever this node's roles.
    match ctx.storage_service.enabled() {
        Ok(true) => match store_event_thumbnail(ctx, camera_id, event_id, frame) {
            Ok(path) => thumbnail = path,
            Err(error) => tracing::debug!("event thumbnail failed: {error}"),
        },
        Ok(false) if ctx.has_role("storage") => {
            let name = format!(
                "event_{}_{}.jpg",
                safe_filename(camera_id),
                stamp(tailcam_store::now(), true)
            );
            if let Some(thumb) = write_thumbnail(&ctx.paths, frame, &name) {
                if let Err(error) =
                    ctx.store.set_event_thumb(event_id, &thumb.display().to_string())
                {
                    tracing::debug!("event thumbnail failed: {error}");
                }
                thumbnail = Some(thumb);
            }
        }
        Ok(false) => {}
        Err(error) => tracing::debug!("event thumbnail failed: {error}"),
    }
    thumbnail
}

/// Save the frame that triggered an event as its thumbnail and, when
/// something on this node labels frames, say what is in it. Runs on its own
/// thread: it must never hold up the detection loop, and any failure only
/// costs the thumbnail or the label.
///
/// With smart alerts on, for the node or for this camera, the event is
/// settled by `crate::watch` instead: several frames are looked at, and
/// the best one becomes the picture.
fn enrich_event(ctx: &AppContext, camera_id: &str, event_id: i64, frame: Arc<Frame>) {
    let watched = match ctx.manager.get(camera_id) {
        Some(camera) => crate::routes::v2::watch_settings(ctx, &camera).enabled,
        None => ctx.config.read().watch.enabled,
    };
    if watched {
        crate::watch::settle(
            ctx,
            camera_id,
            event_id,
            frame,
            |shown| save_thumbnail(ctx, camera_id, event_id, shown),
            |jpeg| save_evidence(ctx, camera_id, event_id, jpeg),
        );
        return;
    }
    let frame = &*frame;
    let thumbnail = save_thumbnail(ctx, camera_id, event_id, frame);
    let inference = &ctx.ai.inference;
    let analysis = if inference.enabled() {
        analysis_pixels(frame).and_then(|image| inference.analyze(&image))
    } else {
        None
    };
    if let Some(analysis) = &analysis {
        let saved = ctx.store.set_event_analysis(
            event_id,
            &analysis.label,
            Some(&analysis.description),
            Some(analysis.confidence),
        );
        if let Err(error) = saved {
            tracing::debug!("event label failed: {error}");
        }
    }
    ctx.alerts.motion(&MotionEventData {
        camera_id: camera_id.to_string(),
        label: analysis.as_ref().map(|a| a.label.clone()),
        confidence: analysis.as_ref().map(|a| a.confidence),
        description: analysis.map(|a| a.description),
        event_id: Some(event_id),
        image_path: thumbnail,
        ..MotionEventData::default()
    });
}

/// The last sampled frame, shrunk for analysis, and the scale it was shrunk by.
fn analysis_image(frame: &Frame) -> Option<(Arc<tailcam_imaging::RgbImage>, f64)> {
    if frame.width <= ANALYSIS_WIDTH {
        return Some((frame.rgb()?, 1.0));
    }
    // A JPEG frame is decoded straight to a small size.
    let small = frame.rgb_at_least(ANALYSIS_WIDTH)?;
    let fitted = ops::resize_max_width(&small, ANALYSIS_WIDTH).ok()?;
    Some((Arc::new(fitted), f64::from(ANALYSIS_WIDTH) / f64::from(frame.width)))
}

fn run(
    ctx: Arc<AppContext>,
    camera_id: String,
    buffer: Arc<FrameBuffer>,
    signal: Arc<Signal>,
    going_on: Arc<AtomicBool>,
) {
    // This camera's own settings where it has them, the node's otherwise.
    // They are read once: changing them restarts the worker.
    let camera = ctx.manager.get(&camera_id);
    let settings = match &camera {
        Some(camera) => motion_settings(&ctx, camera),
        None => ctx.config.read().motion.clone(),
    };
    let own = camera.map(|camera| camera.motion).unwrap_or_default();
    let interval = Duration::from_secs_f64(1.0 / settings.sample_fps.max(1) as f64);
    let mut detector = MotionDetector::new(settings.sensitivity, settings.min_area);
    let mut scale = 1.0f64;
    let follow = {
        let (ctx, camera_id) = (ctx.clone(), camera_id.clone());
        move || ctx.manager.get_buffer(&camera_id)
    };
    let mut consumer = FrameConsumer::following(buffer, follow);
    let mut active = false;
    let mut event_id: Option<i64> = None;
    let mut peak_score = 0.0f64;
    let mut last_motion_ts = 0.0f64;
    let mut recording_triggered = false;

    while !signal.stopping() {
        let Some(frame) = consumer.next_frame(Duration::from_secs(1)) else {
            if consumer.ended {
                break; // the camera was removed
            }
            continue;
        };
        let Some((image, frame_scale)) = analysis_image(&frame) else { continue };
        if frame_scale != scale {
            scale = frame_scale;
            // The minimum area is configured in full-frame pixels; the
            // detector sees the small frame, so scale it by the area ratio.
            detector.min_area = ((settings.min_area as f64 * scale * scale) as i64).max(1);
        }
        let result = detector.process(&image);
        let now = tailcam_store::now();
        // Node-wide settings that take effect while detection is running,
        // unless this camera has its own.
        let (cooldown, auto_record, tail) = {
            let config = ctx.config.read();
            (
                own.cooldown_seconds.unwrap_or(config.motion.cooldown_seconds),
                own.auto_record.unwrap_or(config.motion.auto_record),
                own.record_tail_seconds.unwrap_or(config.motion.record_tail_seconds),
            )
        };

        if result.motion {
            last_motion_ts = now;
            peak_score = peak_score.max(result.score);
            if !active {
                active = true;
                going_on.store(true, Ordering::Relaxed);
                event_id = ctx.store.add_motion_event(&camera_id, now, result.score).ok();
                if let Some(id) = event_id {
                    let (ctx, camera_id) = (ctx.clone(), camera_id.clone());
                    let _ = std::thread::Builder::new()
                        .name("motion-event".to_string())
                        .spawn(move || enrich_event(&ctx, &camera_id, id, frame));
                }
                if auto_record {
                    match ctx.capture.start_recording(&ctx, &camera_id, "motion") {
                        Ok(started) => recording_triggered = started,
                        // Keep detecting and logging when the chosen storage
                        // node refuses the work. Never invent a clip.
                        Err(error) => tracing::warn!("motion recording unavailable: {error:?}"),
                    }
                }
            }
        } else if active && now - last_motion_ts > cooldown {
            active = false;
            going_on.store(false, Ordering::Relaxed);
            let mut clip = (None, String::new());
            if recording_triggered {
                // Let the tail finish, then close the recording.
                signal.wait(Duration::from_secs_f64(tail.max(0.0)));
                clip = stop_clip(&ctx, &camera_id);
                recording_triggered = false;
            }
            if let Some(id) = event_id.take() {
                let _ = ctx.store.close_motion_event(id, now, peak_score, clip.0, &clip.1);
            }
            peak_score = 0.0;
        }
        std::thread::sleep(interval);
    }
    // The worker is stopping (motion switched off, or shutdown). Close any
    // open event and recording, or they would stay "ongoing" forever.
    if let Some(id) = event_id {
        let clip =
            if recording_triggered { stop_clip(&ctx, &camera_id) } else { (None, String::new()) };
        let end_ts = if last_motion_ts > 0.0 { last_motion_ts } else { tailcam_store::now() };
        let _ = ctx.store.close_motion_event(id, end_ts, peak_score, clip.0, &clip.1);
    }
}

/// Stop the clip a motion event started: its media id and the node holding it.
fn stop_clip(ctx: &AppContext, camera_id: &str) -> (Option<i64>, String) {
    match ctx.capture.stop_recording(ctx, camera_id) {
        Ok(Some(stopped)) => (stopped.media_id, stopped.remote_host),
        Ok(None) => (None, String::new()),
        Err(error) => {
            tracing::warn!("could not stop motion recording of {camera_id}: {error:?}");
            (None, String::new())
        }
    }
}

impl MotionWorker {
    pub fn start(ctx: Arc<AppContext>, camera_id: &str, buffer: Arc<FrameBuffer>) -> Option<Self> {
        let signal = Arc::new(Signal {
            stop: AtomicBool::new(false),
            lock: Mutex::new(()),
            wake: Condvar::new(),
        });
        let (finished, done) = mpsc::channel();
        let active = Arc::new(AtomicBool::new(false));
        let (worker_signal, id, going_on) = (signal.clone(), camera_id.to_string(), active.clone());
        std::thread::Builder::new()
            .name(format!("motion-{camera_id}"))
            .spawn(move || {
                run(ctx, id, buffer, worker_signal, going_on.clone());
                going_on.store(false, Ordering::Relaxed);
                let _ = finished.send(());
            })
            .ok()?;
        Some(Self { signal, done, active })
    }

    /// Whether a motion event is going on right now.
    pub fn active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    pub fn stop(self) {
        self.signal.stop.store(true, Ordering::Release);
        drop(self.signal.lock.lock());
        self.signal.wake.notify_all();
        let _ = self.done.recv_timeout(STOP_TIMEOUT);
    }
}
