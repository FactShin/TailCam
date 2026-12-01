//! Per-camera recording sessions writing browser-playable H.264 mp4 files.
//!
//! Ported from `src/tailcam/media/recorder.py`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tailcam_capture::{CameraManager, Frame, FrameBuffer, FrameConsumer};
use tailcam_core::paths::Paths;
use tailcam_imaging::{jpeg, ops};
use tailcam_storage::models::ContentKind;
use tailcam_storage::StorageService;
use tailcam_store::{MediaRecord, NewMedia, Store};

use crate::sink::{open_video_sink, FfmpegSink, Input};
use crate::snapshot::{require_media_root, safe_filename, stamp, write_thumbnail};
use crate::storage::{self, Details, ProducerWorkspace};
use crate::MediaError;

/// Quality for a frame that has to be re-encoded on its way into a recording
/// fed with the camera's own JPEGs (the frame size changed mid-recording).
const REENCODE_QUALITY: u8 = 95;
/// How long `stop` waits for the session thread before reporting it stuck.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// The widest thumbnail kept beside a clip that is stored as an artifact.
const THUMB_WIDTH: u32 = 320;

pub type Reacquire = Arc<dyn Fn() -> Option<Arc<FrameBuffer>> + Send + Sync>;

#[derive(Default)]
struct Outcome {
    path: Option<PathBuf>,
    frames_written: u64,
    first_frame: Option<Arc<Frame>>,
    /// Why the session ended early (disk full, encoder died).
    error: String,
}

struct Session {
    /// The id the media record carries.
    media_camera_id: String,
    source_host: String,
    trigger: String,
    start_ts: f64,
    stop: Arc<AtomicBool>,
    outcome: Arc<Mutex<Outcome>>,
    done: Receiver<()>,
    /// Where the encoder writes and where the clip will go, when unified
    /// storage takes it. `None` writes into the media folder as 1.x did.
    workspace: Option<Arc<ProducerWorkspace>>,
}

struct Writer {
    sink: FfmpegSink,
    resize_warned: bool,
}

impl Writer {
    /// One frame in the form the encoder was opened for.
    ///
    /// An encoder is fixed to its first frame's size. A change mid-recording
    /// (a rotation, a reconnect at another resolution) would otherwise drop
    /// every later frame; resizing keeps the clip continuous.
    fn encode(&mut self, key: &str, frame: &Frame) -> Option<bytes::Bytes> {
        let fits = (frame.width, frame.height) == self.sink.size;
        if !fits && !self.resize_warned {
            tracing::warn!(
                "recording {key}: frame {}x{} != writer {:?}; resizing to keep the clip continuous",
                frame.width,
                frame.height,
                self.sink.size
            );
            self.resize_warned = true;
        }
        if fits && self.sink.input == Input::Jpeg {
            if let Some(native) = frame.native_jpeg() {
                return Some(native.clone());
            }
        }
        let image = frame.rgb()?;
        let (width, height) = self.sink.size;
        match (self.sink.input, fits) {
            (Input::Rgb, true) => Some(bytes::Bytes::copy_from_slice(&image.data)),
            (Input::Rgb, false) => {
                ops::resize_exact(&image, width, height).ok().map(|fitted| fitted.data.into())
            }
            (Input::Jpeg, true) => jpeg::encode(&image, REENCODE_QUALITY).ok().map(Into::into),
            (Input::Jpeg, false) => {
                let fitted = ops::resize_exact(&image, width, height).ok()?;
                jpeg::encode(&fitted, REENCODE_QUALITY).ok().map(Into::into)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    key: String,
    file_stem: String,
    fps: u32,
    buffer: Arc<FrameBuffer>,
    reacquire: Option<Reacquire>,
    paths: Arc<Paths>,
    workspace: Option<Arc<ProducerWorkspace>>,
    stop: Arc<AtomicBool>,
    outcome: Arc<Mutex<Outcome>>,
) {
    // The encoder is told "one frame is 1/fps seconds", so a clip plays at
    // real speed only if it is handed exactly `fps` frames per second of
    // wall-clock time: extras are dropped when the camera is faster, and the
    // last frame is repeated when it is slower (a Pi camera negotiated down
    // to 10 fps, a 5 fps pull from a peer). Without this, slow sources
    // produced clips that played 1.5 to 3 times too fast.
    let interval = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
    let mut next_due = Instant::now();
    let mut consumer = match reacquire {
        Some(reacquire) => FrameConsumer::following(buffer, move || reacquire()),
        None => FrameConsumer::new(buffer),
    };
    let mut last: Option<Arc<Frame>> = None;
    let mut writer: Option<Writer> = None;
    let mut error = String::new();
    let mut frames_written = 0u64;
    let mut path: Option<PathBuf> = None;
    let mut first: Option<Arc<Frame>> = None;

    while !stop.load(Ordering::Acquire) {
        match consumer.next_frame(interval.min(Duration::from_secs(1))) {
            Some(frame) => last = Some(frame),
            None if consumer.ended => break, // the camera was removed
            None => {}
        }
        let Some(frame) = last.clone() else { continue };
        let now = Instant::now();
        if now < next_due {
            continue;
        }
        if writer.is_none() {
            // Opened on the first frame, whose size it is fixed to. A camera
            // that sends JPEG is recorded from those JPEGs as they are.
            let input = if frame.native_jpeg().is_some() { Input::Jpeg } else { Input::Rgb };
            let size = (frame.width, frame.height);
            let (target, opened) = match &workspace {
                // The job's own folder: it was reserved when recording began.
                Some(job) => {
                    let target = job.path().join(format!("{file_stem}.mp4"));
                    let opened = open_video_sink(&target, f64::from(fps), size, input);
                    (target, opened)
                }
                None => {
                    let target = paths.media_dir().join(format!("{file_stem}.mp4"));
                    let opened = require_media_root(&paths)
                        .ok()
                        .and_then(|()| open_video_sink(&target, f64::from(fps), size, input));
                    (target, opened)
                }
            };
            match opened {
                Some(sink) => {
                    path = Some(target);
                    writer = Some(Writer { sink, resize_warned: false });
                }
                None => {
                    tracing::error!("Failed to open a video writer for {}", target.display());
                    error = "could not open a video writer (disk full?)".to_string();
                    break;
                }
            }
        }
        let Some(active) = writer.as_mut() else { break };
        // One write per elapsed slot (repeating the frame fills the gaps),
        // capped so a stall cannot turn into a burst.
        let behind = now.duration_since(next_due).as_secs_f64() / interval.as_secs_f64();
        let slots = (behind as u32 + 1).min(5);
        let data = active.encode(&key, &frame);
        let mut refused = None;
        for _ in 0..slots {
            if let Some(job) = &workspace {
                // Room for one more uncompressed frame is asked for before
                // the encoder, whose output cannot be bounded, is handed it.
                let raw = i64::from(frame.width) * i64::from(frame.height) * 3 + 65536;
                if let Err(refusal) = job.check(raw) {
                    refused = Some(refusal);
                    break;
                }
            }
            if data.as_ref().is_some_and(|data| active.sink.write(data)) {
                frames_written += 1;
            }
        }
        if let Some(refusal) = refused {
            // The budget is spent, or the workspace's drive is gone. What
            // was written so far is still a clip.
            error = refusal.to_string();
            tracing::warn!("recording {key}: {error}");
            break;
        }
        next_due += interval * slots;
        if now > next_due + Duration::from_secs(2) {
            next_due = now; // fell far behind (the host was suspended): start over
        }
        if first.is_none() {
            first = Some(frame);
        }
        if active.sink.failed() {
            error = "encoder stopped (disk full?)".to_string();
            tracing::error!("recording {key}: {error}");
            break;
        }
    }
    if let Some(writer) = writer {
        if !writer.sink.close() {
            tracing::error!("recording {key}: encoder reported failure");
            if error.is_empty() {
                error = "encoder failed to finalize the clip".to_string();
            }
            frames_written = 0;
        }
    }
    *outcome.lock() = Outcome { path, frames_written, first_frame: first, error };
}

/// How to start a recording.
#[derive(Default)]
pub struct StartOptions {
    pub fps: u32,
    /// `manual` or `motion`.
    pub trigger: String,
    /// The frames to record. `None` records the local camera named by the
    /// session key. A storage node recording a peer's camera passes the
    /// buffer it pulls that camera's stream into.
    pub buffer: Option<Arc<FrameBuffer>>,
    pub reacquire: Option<Reacquire>,
    /// The camera id for the media record, when the session key is not it.
    pub media_camera_id: Option<String>,
    /// The node that owns the camera; empty for this node's own.
    pub source_host: String,
    /// That node's persistent id, read from the node itself. Unified storage
    /// places a peer's footage by it, so it must be known, not guessed from
    /// a name.
    pub origin_node_id: Option<String>,
}

pub struct RecordingService {
    manager: Arc<CameraManager>,
    store: Arc<Store>,
    paths: Arc<Paths>,
    /// Unified storage, which takes the clips once a policy is applied.
    storage: Option<Arc<StorageService>>,
    sessions: Mutex<HashMap<String, Session>>,
}

impl RecordingService {
    pub fn new(manager: Arc<CameraManager>, store: Arc<Store>, paths: Arc<Paths>) -> Self {
        Self { manager, store, paths, storage: None, sessions: Mutex::new(HashMap::new()) }
    }

    /// Store clips through `storage` whenever a policy is applied on it.
    pub fn with_storage(mut self, storage: Arc<StorageService>) -> Self {
        self.storage = Some(storage);
        self
    }

    pub fn is_recording(&self, key: &str) -> bool {
        self.sessions.lock().contains_key(key)
    }

    pub fn session_keys(&self) -> Vec<String> {
        self.sessions.lock().keys().cloned().collect()
    }

    /// Why a still-registered session already stopped writing; empty if fine.
    pub fn session_error(&self, key: &str) -> String {
        self.sessions
            .lock()
            .get(key)
            .map(|session| session.outcome.lock().error.clone())
            .unwrap_or_default()
    }

    /// Start recording under `key`, which for a local camera is its id.
    /// False if `key` is already recording or there is no such camera.
    pub fn start(&self, key: &str, options: StartOptions) -> Result<bool, MediaError> {
        let managed = match &self.storage {
            Some(storage) if storage::enabled(storage)? => Some(storage),
            _ => None,
        };
        let origin_node_id = options.origin_node_id.as_deref().filter(|id| !id.is_empty());
        if managed.is_some() && !options.source_host.is_empty() && origin_node_id.is_none() {
            return Err(storage::refused(
                "source_identity_unavailable",
                "Delegated capture requires a verified source node identity",
            )
            .into());
        }
        if managed.is_none() {
            require_media_root(&self.paths)?;
        }
        let mut sessions = self.sessions.lock();
        if sessions.contains_key(key) {
            return Ok(false);
        }
        let (buffer, reacquire) = match options.buffer {
            Some(buffer) => (buffer, options.reacquire),
            None => {
                let Some(buffer) = self.manager.get_buffer(key) else { return Ok(false) };
                let (manager, camera_id) = (self.manager.clone(), key.to_string());
                let follow: Reacquire = Arc::new(move || manager.get_buffer(&camera_id));
                (buffer, Some(follow))
            }
        };
        let media_camera_id = options.media_camera_id.unwrap_or_else(|| key.to_string());
        // Both destinations, the clip's and its thumbnail's, and the scratch
        // space are settled now: a recording that could not be kept is
        // refused before a frame is encoded.
        let workspace = match managed {
            Some(storage) => Some(Arc::new(ProducerWorkspace::new(
                storage,
                &[ContentKind::Recording, ContentKind::Thumbnail],
                &media_camera_id,
                origin_node_id,
            )?)),
            None => None,
        };
        let start_ts = tailcam_store::now();
        let raw_id = if options.source_host.is_empty() {
            media_camera_id.clone()
        } else {
            format!("{}_{media_camera_id}", options.source_host.split('.').next().unwrap_or(""))
        };
        let file_stem = format!("{}_{}", safe_filename(&raw_id), stamp(start_ts, false));
        let stop = Arc::new(AtomicBool::new(false));
        let outcome = Arc::new(Mutex::new(Outcome::default()));
        let (finished, done) = mpsc::channel();
        let fps = options.fps.max(1);
        let thread = {
            let (key, paths, stop, outcome) =
                (key.to_string(), self.paths.clone(), stop.clone(), outcome.clone());
            let workspace = workspace.clone();
            std::thread::Builder::new().name(format!("record-{key}")).spawn(move || {
                run(key, file_stem, fps, buffer, reacquire, paths, workspace, stop, outcome);
                let _ = finished.send(());
            })
        };
        if let Err(error) = thread {
            tracing::error!("could not start a recording thread: {error}");
            if let Some(job) = &workspace {
                // Nothing was written: the reservation has nothing to keep.
                let _ = job.release();
            }
            return Ok(false);
        }
        sessions.insert(
            key.to_string(),
            Session {
                media_camera_id,
                source_host: options.source_host,
                trigger: if options.trigger.is_empty() {
                    "manual".to_string()
                } else {
                    options.trigger
                },
                start_ts,
                stop,
                outcome,
                done,
                workspace,
            },
        );
        Ok(true)
    }

    /// Stop a recording and file it in the gallery. `None` if `key` was not
    /// recording or nothing playable was written.
    pub fn stop(&self, key: &str) -> Result<Option<MediaRecord>, MediaError> {
        let Some(session) = self.sessions.lock().remove(key) else { return Ok(None) };
        session.stop.store(true, Ordering::Release);
        if session.done.recv_timeout(STOP_TIMEOUT).is_err() {
            // The thread is still inside the encoder. Its file is left alone,
            // and so is the workspace it is writing into.
            return Err(MediaError::EncoderStuck);
        }
        let outcome = std::mem::take(&mut *session.outcome.lock());
        let Some(path) = outcome.path.filter(|path| path.exists() && outcome.frames_written > 0)
        else {
            if let Some(job) = &session.workspace {
                job.release()?;
            }
            return Ok(None);
        };
        if let Some(job) = session.workspace.clone() {
            return self.file_managed(&job, &path, outcome.first_frame, session);
        }
        let name =
            path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let thumbnail =
            outcome.first_frame.and_then(|frame| write_thumbnail(&self.paths, &frame, &name));
        let id = self.store.add_media(&NewMedia {
            camera_id: session.media_camera_id,
            media_type: "recording".to_string(),
            path: path.display().to_string(),
            thumbnail: thumbnail.map(|thumb| thumb.display().to_string()),
            created_ts: session.start_ts,
            trigger: session.trigger,
            size_bytes: std::fs::metadata(&path).map(|meta| meta.len() as i64).unwrap_or(0),
            source_host: session.source_host,
        })?;
        Ok(self.store.get_media(id)?)
    }

    /// File a finished clip as two artifacts, the video and its thumbnail,
    /// with a gallery row whose id keeps naming them. If the clip cannot be
    /// published (its destination went away while it was recording), the
    /// workspace keeps it and its reservation, so the footage is not lost.
    fn file_managed(
        &self,
        job: &ProducerWorkspace,
        path: &std::path::Path,
        first_frame: Option<Arc<Frame>>,
        session: Session,
    ) -> Result<Option<MediaRecord>, MediaError> {
        let service = &job.service;
        let mut metadata = serde_json::Map::new();
        metadata.insert("trigger".to_string(), session.trigger.clone().into());
        metadata.insert("source_host".to_string(), session.source_host.clone().into());
        let details = Details { mime_type: Some("video/mp4"), metadata, parent_id: None };
        let artifact = job.finish(path, ContentKind::Recording, details)?;
        let thumbnail = first_frame.and_then(|frame| storage::frame_thumbnail(&frame, THUMB_WIDTH));
        let thumb = match thumbnail {
            Some(bytes) => {
                let details = Details {
                    mime_type: Some("image/jpeg"),
                    parent_id: Some(&artifact.artifact_id),
                    ..Details::default()
                };
                Some(job.put(ContentKind::Thumbnail, &bytes, details)?)
            }
            None => None,
        };
        // The row names a file only where this node holds the bytes.
        let thumb_path = match &thumb {
            Some(thumb) => Some(storage::local_path(service, thumb)?).filter(|p| !p.is_empty()),
            None => None,
        };
        let id = self.store.add_media(&NewMedia {
            camera_id: session.media_camera_id,
            media_type: "recording".to_string(),
            path: storage::local_path(service, &artifact)?,
            thumbnail: thumb_path,
            created_ts: session.start_ts,
            trigger: session.trigger,
            size_bytes: artifact.size_bytes,
            source_host: session.source_host,
        })?;
        storage::alias(service, "media", id, "file", &artifact)?;
        if let Some(thumb) = &thumb {
            storage::alias(service, "media", id, "thumbnail", thumb)?;
        }
        job.release()?;
        Ok(self.store.get_media(id)?)
    }

    /// Finish every session at once. Each stop waits for its encoder, and
    /// stopping several recordings one after another outlasted the service
    /// manager's stop timeout: the process was killed mid-finalize.
    pub fn stop_all(self: &Arc<Self>) {
        let stops: Vec<_> = self
            .session_keys()
            .into_iter()
            .filter_map(|key| {
                let service = self.clone();
                std::thread::Builder::new()
                    .name(format!("rec-stop-{key}"))
                    .spawn(move || {
                        if let Err(error) = service.stop(&key) {
                            tracing::warn!("stopping recording {key}: {error}");
                        }
                    })
                    .ok()
            })
            .collect();
        for stop in stops {
            let _ = stop.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tailcam_capture::synthetic::SyntheticSource;
    use tailcam_capture::{CameraDescriptor, CameraProperties};

    struct Fixture {
        root: PathBuf,
        store: Arc<Store>,
        paths: Arc<Paths>,
        manager: Arc<CameraManager>,
    }

    fn fixture() -> Fixture {
        let root = std::env::temp_dir().join(format!("tailcam-media-{}", uuid::Uuid::new_v4()));
        let paths = Arc::new(Paths::at(root.join("config"), root.join("data")));
        paths.ensure_dirs().unwrap();
        let store = Arc::new(Store::open(paths.database_file()).unwrap());
        let manager = Arc::new(CameraManager::with_sources(
            store.clone(),
            true,
            Arc::new(|| {
                vec![CameraDescriptor {
                    id: "/dev/video0".into(),
                    name: "Test".into(),
                    backend: "synthetic".into(),
                }]
            }),
            Arc::new(|_, props| {
                Box::new(SyntheticSource::new(CameraProperties {
                    width: 320,
                    height: 180,
                    fps: 30,
                    ..props.clone()
                }))
            }),
        ));
        manager.discover(&[]);
        Fixture { root, store, paths, manager }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.manager.stop_all();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn snapshot_is_saved_with_a_thumbnail() {
        let fx = fixture();
        let snapshots =
            crate::SnapshotService::new(fx.manager.clone(), fx.store.clone(), fx.paths.clone());
        assert!(snapshots.capture("missing", "manual").unwrap().is_none());
        let record = snapshots.capture("/dev/video0", "manual").unwrap().unwrap();
        assert_eq!((record.media_type.as_str(), record.trigger.as_str()), ("snapshot", "manual"));
        let image = std::fs::read(&record.path).unwrap();
        assert_eq!(jpeg::dimensions(&image), Some((320, 180)));
        assert_eq!(record.size_bytes as usize, image.len());
        assert!(record.path.contains("dev_video0_"));
        let thumb = std::fs::read(record.thumbnail.unwrap()).unwrap();
        assert_eq!(jpeg::dimensions(&thumb), Some((320, 180)));
    }

    #[test]
    fn an_unplugged_media_drive_refuses_captures() {
        let fx = fixture();
        fx.paths.set_media_override("/definitely/not/mounted/here");
        let recorder =
            RecordingService::new(fx.manager.clone(), fx.store.clone(), fx.paths.clone());
        assert!(matches!(
            recorder.start("/dev/video0", StartOptions { fps: 15, ..Default::default() }),
            Err(MediaError::MediaRootUnavailable(_))
        ));
        let snapshots =
            crate::SnapshotService::new(fx.manager.clone(), fx.store.clone(), fx.paths.clone());
        assert!(snapshots.capture("/dev/video0", "manual").is_err());
    }

    #[test]
    fn recording_lifecycle() {
        if !crate::ffmpeg::available() {
            eprintln!("skipped: ffmpeg is not installed");
            return;
        }
        let fx = fixture();
        let recorder =
            Arc::new(RecordingService::new(fx.manager.clone(), fx.store.clone(), fx.paths.clone()));
        assert!(!recorder
            .start("missing", StartOptions { fps: 10, ..Default::default() })
            .unwrap());
        assert!(recorder.stop("/dev/video0").unwrap().is_none());
        assert!(recorder
            .start(
                "/dev/video0",
                StartOptions { fps: 10, trigger: "motion".into(), ..Default::default() }
            )
            .unwrap());
        assert!(
            !recorder.start("/dev/video0", StartOptions { fps: 10, ..Default::default() }).unwrap(),
            "already recording"
        );
        assert!(recorder.is_recording("/dev/video0"));
        std::thread::sleep(Duration::from_millis(1500));
        let record = recorder.stop("/dev/video0").unwrap().expect("a clip");
        assert!(!recorder.is_recording("/dev/video0"));
        assert_eq!((record.media_type.as_str(), record.trigger.as_str()), ("recording", "motion"));
        let clip = std::fs::read(&record.path).unwrap();
        assert_eq!(&clip[4..8], b"ftyp");
        assert_eq!(record.size_bytes as usize, clip.len());
        assert!(record.thumbnail.is_some_and(|thumb| std::path::Path::new(&thumb).exists()));
        assert_eq!(fx.store.count_media().unwrap(), 1);
        // Stopping everything with nothing running is fine.
        recorder.stop_all();
    }

    #[test]
    fn a_recording_of_a_peer_camera_is_named_for_its_owner() {
        if !crate::ffmpeg::available() {
            eprintln!("skipped: ffmpeg is not installed");
            return;
        }
        let fx = fixture();
        let recorder =
            RecordingService::new(fx.manager.clone(), fx.store.clone(), fx.paths.clone());
        let buffer = fx.manager.get_buffer("/dev/video0").unwrap();
        let options = StartOptions {
            fps: 10,
            buffer: Some(buffer),
            media_camera_id: Some("/dev/video0".into()),
            source_host: "cam.tail1.ts.net".into(),
            ..Default::default()
        };
        assert!(recorder.start("cam|/dev/video0", options).unwrap());
        std::thread::sleep(Duration::from_millis(1200));
        let record = recorder.stop("cam|/dev/video0").unwrap().expect("a clip");
        assert_eq!(
            (record.camera_id.as_str(), record.source_host.as_str()),
            ("/dev/video0", "cam.tail1.ts.net")
        );
        assert!(record.path.contains("cam__dev_video0_"), "{}", record.path);
        assert_eq!(record.trigger, "manual");
    }
}
