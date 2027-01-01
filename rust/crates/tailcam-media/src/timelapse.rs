//! Timelapses: capture stills at an interval, encode them, smooth the result.
//!
//! Ported from `src/tailcam/timelapse/`. Capture runs on a thread per job.
//! Encoding and smoothing also run off the request, so a long print's many
//! frames never hold up the API. The captured stills are kept after encoding
//! so they can be re-encoded or smoothed again at any time.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tailcam_capture::{CameraManager, Frame, FrameBuffer, FrameConsumer};
use tailcam_core::config::TimelapseConfig;
use tailcam_core::paths::Paths;
use tailcam_core::{hostinfo, proc};
use tailcam_imaging::{jpeg, ops, StreamTransform};
use tailcam_storage::models::ContentKind;
use tailcam_storage::StorageService;
use tailcam_store::{Patch, Store, TimelapseRecord};

use crate::recorder::Reacquire;
use crate::snapshot::require_media_root;
use crate::storage::{self, Details, ProducerWorkspace};
use crate::MediaError;

const THUMB_WIDTH: u32 = 320;
const MAX_SAVE_FAILURES: u32 = 5;
const ENCODE_TIMEOUT: Duration = Duration::from_secs(1800);
const RIFE_TIMEOUT: Duration = Duration::from_secs(3600);
/// How long stopping waits for the capture thread to finish its frame.
const WORKER_STOP_TIMEOUT: Duration = Duration::from_secs(12);

// -- ffmpeg and RIFE commands --------------------------------------------------

/// The x264 preset and CRF for a quality name. Only these three exist: the
/// value reaches a command line, so it is never passed through.
pub fn output_quality_args(quality: &str) -> Option<(&'static str, &'static str)> {
    match quality {
        "standard" => Some(("medium", "20")),
        "high" => Some(("slow", "18")),
        "maximum" => Some(("slower", "15")),
        _ => None,
    }
}

fn base_args(fps: i64) -> Vec<String> {
    ["-hide_banner", "-loglevel", "error", "-y", "-framerate", &fps.max(1).to_string()]
        .map(String::from)
        .to_vec()
}

fn x264_tail(preset: &str, crf: &str, out: &Path) -> Vec<String> {
    [
        "-c:v",
        "libx264",
        "-preset",
        preset,
        "-crf",
        crf,
        "-pix_fmt",
        "yuv420p",
        "-movflags",
        "+faststart",
    ]
    .map(String::from)
    .into_iter()
    .chain([out.display().to_string()])
    .collect()
}

/// Encode the numbered stills straight to an H.264 mp4 at `fps`. `size` pins
/// the output to the first frame's dimensions, so a resolution change in the
/// middle of a capture cannot break the encode; odd sizes are rounded down.
pub fn plain_encode_args(frames_dir: &Path, fps: i64, out: &Path, size: (u32, u32)) -> Vec<String> {
    let (w, h) = crate::sink::even(size);
    let mut args = base_args(fps);
    args.extend(["-i".to_string(), frames_dir.join("%06d.jpg").display().to_string()]);
    args.extend(["-vf".to_string(), format!("scale={w}:{h}")]);
    let preset = if hostinfo::is_low_power() { "ultrafast" } else { "veryfast" };
    args.extend(["-c:v", "libx264", "-preset", preset, "-crf", "20", "-threads"].map(String::from));
    args.push(hostinfo::encode_threads().to_string());
    args.extend(["-pix_fmt", "yuv420p", "-movflags", "+faststart"].map(String::from));
    args.push(out.display().to_string());
    args
}

/// Read the stills and write a smoothed mp4: `minterpolate` synthesizes the
/// in-between frames up to `target_fps`, and `deflicker` evens out the
/// shimmer of auto-exposure.
pub fn smooth_args(
    frames_dir: &Path,
    source_fps: i64,
    out: &Path,
    target_fps: i64,
    interpolate: bool,
    deflicker: bool,
    quality: &str,
) -> Option<Vec<String>> {
    let (preset, crf) = output_quality_args(quality)?;
    let mut filters = Vec::new();
    if deflicker {
        filters.push("deflicker=mode=pm:size=10".to_string());
    }
    filters.push(if interpolate {
        format!("minterpolate=fps={target_fps}:mi_mode=mci:mc_mode=aobmc:me_mode=bidir:vsbmc=1")
    } else {
        format!("fps={target_fps}")
    });
    let mut args = base_args(source_fps);
    args.extend(["-i".to_string(), frames_dir.join("%06d.jpg").display().to_string()]);
    args.extend(["-vf".to_string(), filters.join(",")]);
    args.extend(x264_tail(preset, crf, out));
    Some(args)
}

/// Encode a frame sequence that is already at its final cadence (RIFE's
/// output) to mp4.
pub fn glob_encode_args(
    input_glob: &str,
    fps: i64,
    out: &Path,
    deflicker: bool,
    quality: &str,
) -> Option<Vec<String>> {
    let (preset, crf) = output_quality_args(quality)?;
    let mut args = base_args(fps);
    args.extend(["-pattern_type", "glob", "-i", input_glob].map(String::from));
    if deflicker {
        args.extend(["-vf", "deflicker=mode=pm:size=10"].map(String::from));
    }
    args.extend(x264_tail(preset, crf, out));
    Some(args)
}

fn run_tool(
    program: &Path,
    args: &[String],
    timeout: Duration,
    working_dir: Option<&Path>,
) -> bool {
    let name = program.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut command = proc::hidden(program);
    command.args(args).stdin(std::process::Stdio::null());
    if let Some(dir) = working_dir {
        command.current_dir(dir);
    }
    match proc::run_command(command, timeout) {
        Some(out) if out.success() => true,
        Some(out) => {
            let tail: String =
                out.stderr.chars().rev().take(800).collect::<Vec<_>>().into_iter().rev().collect();
            tracing::error!("{name} failed ({}): {tail}", out.status);
            false
        }
        None => {
            tracing::error!("{name} could not be run or did not finish in time");
            false
        }
    }
}

const RIFE_NAMES: [&str; 3] = ["rife-ncnn-vulkan", "rife-ncnn-vulkan.exe", "rife"];
#[cfg(windows)]
const RIFE_DIRS: &[&str] = &[r"C:\Program Files\rife-ncnn-vulkan", r"C:\rife-ncnn-vulkan"];
#[cfg(target_os = "macos")]
const RIFE_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin"];
#[cfg(not(any(windows, target_os = "macos")))]
const RIFE_DIRS: &[&str] = &[];

/// The optional RIFE interpolation engine (`rife-ncnn-vulkan`), which makes
/// better in-between frames than ffmpeg using the GPU. It is not bundled;
/// this finds an installed one: the configured path, `TAILCAM_RIFE`, `PATH`,
/// then the usual locations.
pub fn rife_path(configured: &str) -> Option<PathBuf> {
    let from_env = std::env::var("TAILCAM_RIFE").unwrap_or_default();
    for explicit in [configured, from_env.as_str()] {
        if !explicit.is_empty() && Path::new(explicit).exists() {
            return Some(PathBuf::from(explicit));
        }
    }
    if let Some(found) = RIFE_NAMES.iter().find_map(|name| proc::which(name)) {
        return Some(found);
    }
    let local_bin = tailcam_core::paths::expand_user("~/.local/bin");
    std::iter::once(local_bin)
        .chain(RIFE_DIRS.iter().map(PathBuf::from))
        .flat_map(|dir| RIFE_NAMES.iter().map(move |name| dir.join(name)))
        .find(|candidate| candidate.exists())
}

// -- the capture worker ----------------------------------------------------

struct Worker {
    id: i64,
    stop: AtomicBool,
    alive: AtomicBool,
    frames_captured: AtomicI64,
    width: AtomicU32,
    height: AtomicU32,
    /// Capture gave up because frames could not be written.
    failed: AtomicBool,
    done: Mutex<Option<Receiver<()>>>,
}

impl Worker {
    fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        if let Some(done) = self.done.lock().as_ref() {
            let _ = done.recv_timeout(WORKER_STOP_TIMEOUT);
        }
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }
}

/// Stores one still: where the job wants the file, its bytes, its index.
type SaveFrame = Box<dyn Fn(&Path, &[u8], i64) -> tailcam_storage::Result<()> + Send>;

struct CaptureJob {
    worker: Arc<Worker>,
    buffer: Arc<FrameBuffer>,
    reacquire: Option<Reacquire>,
    frames_dir: PathBuf,
    interval: Duration,
    jpeg_quality: u8,
    max_frames: i64,
    duration: Option<Duration>,
    /// Keeps a still some other way than writing `path`: under unified
    /// storage each one is an artifact as well as a file of the job.
    save_frame: Option<SaveFrame>,
    on_frame: Box<dyn Fn(i64) + Send>,
    /// Called only when capture ends by itself (the duration or frame cap was
    /// reached, or it failed). A stop from outside does not call it: whoever
    /// stopped it drives what happens next.
    on_complete: Box<dyn FnOnce() + Send>,
}

impl CaptureJob {
    /// Save one frame as the next numbered still. A camera's own JPEG is
    /// saved as it is: no encode, and no loss.
    fn save(&self, frame: &Frame, failures: &mut u32) {
        let index = self.worker.frames_captured.load(Ordering::Relaxed);
        let path = self.frames_dir.join(format!("{index:06}.jpg"));
        let unreadable =
            || tailcam_storage::Error::Io(std::io::Error::other("frame could not be encoded"));
        let written = frame
            .jpeg(&StreamTransform::default(), self.jpeg_quality, true)
            .ok_or_else(unreadable)
            .and_then(|data| match &self.save_frame {
                Some(save) => save(&path, &data, index),
                None => Ok(std::fs::write(&path, &data)?),
            });
        if let Err(error) = written {
            // The disk is full, or the drive was unplugged.
            *failures += 1;
            if matches!(error.code(), Some("workspace_full" | "workspace_forbidden")) {
                // The job's budget is spent: trying again cannot help.
                *failures = MAX_SAVE_FAILURES;
            }
            tracing::warn!("timelapse {}: failed to save frame: {error}", self.worker.id);
            if *failures >= MAX_SAVE_FAILURES {
                tracing::error!(
                    "timelapse {}: {failures} consecutive save failures; stopping capture",
                    self.worker.id
                );
                self.worker.failed.store(true, Ordering::Release);
                self.worker.stop.store(true, Ordering::Release);
            }
            return;
        }
        *failures = 0;
        if index == 0 {
            self.worker.width.store(frame.width, Ordering::Relaxed);
            self.worker.height.store(frame.height, Ordering::Relaxed);
        }
        self.worker.frames_captured.store(index + 1, Ordering::Release);
        (self.on_frame)(index + 1);
    }

    fn run(self) {
        let mut next_due = Instant::now();
        let deadline = self.duration.map(|duration| Instant::now() + duration);
        let mut natural = false;
        let mut failures = 0;
        let mut consumer = match self.reacquire.clone() {
            Some(reacquire) => FrameConsumer::following(self.buffer.clone(), move || reacquire()),
            None => FrameConsumer::new(self.buffer.clone()),
        };
        while !self.worker.stop.load(Ordering::Acquire) {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                natural = true;
                break;
            }
            let Some(frame) = consumer.next_frame(Duration::from_secs(1)) else {
                if consumer.ended {
                    break; // the camera was removed
                }
                continue;
            };
            let now = Instant::now();
            if now < next_due {
                continue;
            }
            next_due = now + self.interval;
            self.save(&frame, &mut failures);
            if self.max_frames > 0
                && self.worker.frames_captured.load(Ordering::Relaxed) >= self.max_frames
            {
                natural = true;
                break;
            }
        }
        self.worker.alive.store(false, Ordering::Release);
        // A capture that failed still finalizes what it has.
        if natural || self.worker.failed.load(Ordering::Acquire) {
            (self.on_complete)();
        }
    }
}

// -- the service -----------------------------------------------------------

/// How to start a timelapse. `None` takes the configured default.
#[derive(Default)]
pub struct TimelapseStart {
    pub name: Option<String>,
    pub interval_seconds: Option<f64>,
    pub output_fps: Option<i64>,
    pub duration_seconds: f64,
    pub jpeg_quality: Option<i64>,
    pub max_frames: Option<i64>,
    pub auto_smooth: Option<bool>,
    pub smooth_target_fps: Option<i64>,
    pub smooth_interpolate: Option<bool>,
    pub smooth_deflicker: Option<bool>,
    pub smooth_engine: Option<String>,
    pub smooth_quality: Option<String>,
    pub analysis_enabled: Option<bool>,
    pub analysis_cadence_seconds: Option<f64>,
    /// The node that owns the camera; empty for this node's own.
    pub source_host: String,
    /// The frames to capture. `None` uses this node's camera `camera_id`. A
    /// storage node capturing a peer's camera passes the buffer it pulls
    /// that camera's stream into.
    pub buffer: Option<Arc<FrameBuffer>>,
    pub reacquire: Option<Reacquire>,
    pub camera_name: Option<String>,
    /// The owning node's persistent id, read from that node. Unified storage
    /// places a peer's frames by it.
    pub origin_node_id: Option<String>,
}

/// How to smooth a timelapse. `None` takes what the timelapse was started with.
#[derive(Default, Clone)]
pub struct SmoothOptions {
    pub target_fps: Option<i64>,
    pub interpolate: Option<bool>,
    pub deflicker: Option<bool>,
    pub engine: Option<String>,
    pub quality: Option<String>,
}

#[derive(Default)]
struct State {
    workers: HashMap<i64, Arc<Worker>>,
    encoding: HashSet<i64>,
    smoothing: HashSet<i64>,
    deleting: HashSet<i64>,
    /// The workspace of each timelapse that unified storage is taking: its
    /// stills while it captures, the encoder's output while it encodes.
    storage_jobs: HashMap<i64, Arc<ProducerWorkspace>>,
    /// Timelapses started as plain files in this run. They finish that way
    /// even if a policy is applied while they capture.
    legacy_jobs: HashSet<i64>,
}

type ConfigSource = Arc<dyn Fn() -> TimelapseConfig + Send + Sync>;
/// Called for a captured frame that should be analyzed: timelapse id, frame
/// index, and the still's path.
pub type AnalysisHook = Arc<dyn Fn(i64, i64, PathBuf) + Send + Sync>;

pub struct TimelapseService {
    manager: Arc<CameraManager>,
    store: Arc<Store>,
    paths: Arc<Paths>,
    config: ConfigSource,
    /// Unified storage, which takes timelapses once a policy is applied.
    storage: Option<Arc<StorageService>>,
    analysis: Mutex<Option<AnalysisHook>>,
    state: Mutex<State>,
    me: Weak<TimelapseService>,
}

/// The four things a timelapse can leave in the catalog. The stills come
/// first: the workspace is accounted to them.
const STORED_KINDS: [ContentKind; 4] = [
    ContentKind::TimelapseFrame,
    ContentKind::TimelapseVideo,
    ContentKind::TimelapseSmooth,
    ContentKind::Thumbnail,
];

fn timelapse_metadata(id: i64) -> serde_json::Map<String, serde_json::Value> {
    let mut metadata = serde_json::Map::new();
    metadata.insert("timelapse_id".to_string(), id.into());
    metadata
}

/// Keep one still under unified storage: as an artifact, which outlives the
/// workspace and the process, and as a file of the job for the encoder.
fn save_storage_frame(
    id: i64,
    job: &ProducerWorkspace,
    path: &Path,
    data: &[u8],
    index: i64,
) -> tailcam_storage::Result<()> {
    job.check(data.len() as i64)?;
    let mut metadata = timelapse_metadata(id);
    metadata.insert("frame_index".to_string(), index.into());
    let details = Details { mime_type: Some("image/jpeg"), metadata, parent_id: None };
    let artifact = job.put(ContentKind::TimelapseFrame, data, details)?;
    storage::alias(&job.service, "timelapse", id, &format!("frame/{index:06}"), &artifact)?;
    job.write(path, data)
}

/// File a smoothed video as an artifact. Returns the path its row may name:
/// nothing when another node holds the bytes.
fn file_smoothed(job: &ProducerWorkspace, id: i64, out: &Path) -> tailcam_storage::Result<String> {
    let details =
        Details { mime_type: Some("video/mp4"), metadata: timelapse_metadata(id), parent_id: None };
    let artifact = job.finish(out, ContentKind::TimelapseSmooth, details)?;
    storage::alias(&job.service, "timelapse", id, "smooth", &artifact)?;
    storage::local_path(&job.service, &artifact)
}

fn spawn(name: String, work: impl FnOnce() + Send + 'static) {
    if let Err(error) = std::thread::Builder::new().name(name).spawn(work) {
        tracing::error!("could not start a timelapse thread: {error}");
    }
}

fn stills(frames_dir: &Path) -> Vec<PathBuf> {
    let mut frames: Vec<PathBuf> = std::fs::read_dir(frames_dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("jpg"))
        .collect();
    frames.sort();
    frames
}

fn write_thumb(first: &[u8], job_dir: &Path) -> Option<PathBuf> {
    let image = jpeg::decode_at_least(first, THUMB_WIDTH).ok()?;
    let height = ((u64::from(image.height) * u64::from(THUMB_WIDTH))
        / u64::from(image.width.max(1)))
    .max(1) as u32;
    let thumb = ops::resize_exact(&image, THUMB_WIDTH, height).ok()?;
    let path = job_dir.join("thumb.jpg");
    std::fs::write(&path, jpeg::encode(&thumb, 75).ok()?).ok()?;
    Some(path)
}

struct Encoded {
    video: PathBuf,
    thumb: Option<PathBuf>,
    width: u32,
    height: u32,
    frames: i64,
}

fn encode_frames(frames_dir: &Path, fps: i64) -> Option<Encoded> {
    let frames = stills(frames_dir);
    let first = std::fs::read(frames.first()?).ok()?;
    let (width, height) = jpeg::dimensions(&first)?;
    let job_dir = frames_dir.parent()?;
    let out = job_dir.join("timelapse.mp4");
    let pending = job_dir.join("timelapse.pending.mp4");
    let _ = std::fs::remove_file(&pending);
    let ffmpeg = crate::ffmpeg::path()?;
    let ok = run_tool(
        &ffmpeg,
        &plain_encode_args(frames_dir, fps, &pending, (width, height)),
        ENCODE_TIMEOUT,
        None,
    );
    if !(ok && std::fs::metadata(&pending).is_ok_and(|meta| meta.len() > 0)) {
        let _ = std::fs::remove_file(&pending);
        tracing::warn!("timelapse: ffmpeg encode failed");
        return None;
    }
    std::fs::rename(&pending, &out).ok()?;
    Some(Encoded {
        thumb: write_thumb(&first, job_dir),
        video: out,
        width,
        height,
        frames: frames.len() as i64,
    })
}

impl TimelapseService {
    /// `storage` is unified storage: with it, timelapses become artifacts
    /// whenever a policy is applied. Without it they are always plain files.
    pub fn new(
        manager: Arc<CameraManager>,
        store: Arc<Store>,
        paths: Arc<Paths>,
        config: ConfigSource,
        storage: Option<Arc<StorageService>>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            manager,
            store,
            paths,
            config,
            storage,
            analysis: Mutex::new(None),
            state: Mutex::new(State::default()),
            me: me.clone(),
        })
    }

    fn new_storage_job(
        &self,
        service: &Arc<StorageService>,
        camera_id: &str,
        origin_node_id: Option<&str>,
    ) -> Result<Arc<ProducerWorkspace>, MediaError> {
        Ok(Arc::new(ProducerWorkspace::new(service, &STORED_KINDS, camera_id, origin_node_id)?))
    }

    fn storage_job(&self, id: i64) -> Option<Arc<ProducerWorkspace>> {
        self.state.lock().storage_jobs.get(&id).cloned()
    }

    /// The workspace an encode or a smoothing pass of this timelapse works
    /// in, with its stills in place. `None` means plain files, where the row
    /// says they are.
    ///
    /// A capture still running in this process has its workspace already.
    /// Otherwise one is made now and filled: from the catalog, if the stills
    /// are artifacts (they outlive the workspace they were captured in), or
    /// from the timelapse's own folder if they are plain files and a policy
    /// has been applied since. An encoder is never left to write beside
    /// files on a drive the policy no longer names.
    fn prepare_storage_frames(
        &self,
        id: i64,
        record: &TimelapseRecord,
    ) -> Result<Option<Arc<ProducerWorkspace>>, MediaError> {
        {
            let state = self.state.lock();
            if state.legacy_jobs.contains(&id) {
                return Ok(None);
            }
            if let Some(job) = state.storage_jobs.get(&id) {
                return Ok(Some(job.clone()));
            }
        }
        let Some(service) = &self.storage else { return Ok(None) };
        let aliases = service.catalog.aliases("timelapse", &id.to_string())?;
        let frames: Vec<_> =
            aliases.iter().filter(|alias| alias.variant.starts_with("frame/")).collect();
        if !storage::enabled(service)? && frames.is_empty() {
            return Ok(None);
        }
        // Stills captured for a peer stay that peer's, so the new video is
        // placed by the same rules they were.
        let origin_node_id = match frames.first() {
            Some(first) => {
                service.catalog.get(&first.artifact_id)?.map(|artifact| artifact.origin_node_id)
            }
            None => None,
        };
        let job = self.new_storage_job(service, &record.camera_id, origin_node_id.as_deref())?;
        let frames_dir = job.path().join("frames");
        std::fs::create_dir(&frames_dir)?;
        if frames.is_empty() {
            for source in stills(Path::new(&record.frames_dir)) {
                let Some(name) = source.file_name() else { continue };
                job.check(std::fs::metadata(&source)?.len() as i64)?;
                std::fs::copy(&source, frames_dir.join(name))?;
            }
        } else {
            // In frame order, which is how the catalog lists the variants.
            for entry in frames {
                let index = entry.variant.split_once('/').map_or("", |(_, index)| index);
                if index.len() != 6 || !index.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(tailcam_storage::Error::value(
                        "Invalid cataloged timelapse frame index",
                    )
                    .into());
                }
                let source = service.materialize(&entry.artifact_id, &job.lease)?;
                job.check(std::fs::metadata(&source)?.len() as i64)?;
                std::fs::copy(&source, frames_dir.join(format!("{index}.jpg")))?;
            }
        }
        self.state.lock().storage_jobs.insert(id, job.clone());
        // From here the row names the job's copy of the stills, as it does
        // in 1.x: also for stills that are plain files in the timelapse's
        // own folder, and although this workspace goes when the job is done.
        self.patch(id, &[Patch::Text("frames_dir", frames_dir.display().to_string())]);
        Ok(Some(job))
    }

    /// Drop a finished job's workspace, if it has one.
    fn release_job(&self, id: i64) {
        let job = {
            let mut state = self.state.lock();
            state.legacy_jobs.remove(&id);
            state.storage_jobs.remove(&id)
        };
        if let Some(job) = job {
            if let Err(error) = job.release() {
                tracing::warn!("timelapse {id}: could not release its workspace: {error}");
            }
        }
    }

    /// Have frames of timelapses started with analysis on sent to `hook`.
    pub fn set_analysis_hook(&self, hook: AnalysisHook) {
        *self.analysis.lock() = Some(hook);
    }

    fn patch(&self, id: i64, patches: &[Patch]) {
        if let Err(error) = self.store.update_timelapse(id, patches) {
            tracing::warn!("timelapse {id}: could not save its state: {error}");
        }
    }

    /// Start a capture. `None` if there is no such camera.
    pub fn start(
        &self,
        camera_id: &str,
        options: TimelapseStart,
    ) -> Result<Option<TimelapseRecord>, MediaError> {
        let config = (self.config)();
        let managed = match &self.storage {
            Some(service) if storage::enabled(service)? => Some(service),
            _ => None,
        };
        let origin_node_id = options.origin_node_id.clone().filter(|id| !id.is_empty());
        if managed.is_some() && !options.source_host.is_empty() && origin_node_id.is_none() {
            return Err(storage::refused(
                "source_identity_unavailable",
                "Delegated capture requires a verified source node identity",
            )
            .into());
        }
        let (buffer, reacquire) = match options.buffer {
            Some(buffer) => (buffer, options.reacquire),
            None => {
                let Some(buffer) = self.manager.get_buffer(camera_id) else { return Ok(None) };
                let (manager, id) = (self.manager.clone(), camera_id.to_string());
                let follow: Reacquire = Arc::new(move || manager.get_buffer(&id));
                (buffer, Some(follow))
            }
        };
        // Zero means "not given" for these, as in 1.x.
        let interval = options
            .interval_seconds
            .filter(|v| *v != 0.0)
            .unwrap_or(config.default_interval_seconds);
        let fps = options.output_fps.filter(|v| *v != 0).unwrap_or(config.default_output_fps);
        let quality = options.jpeg_quality.filter(|v| *v != 0).unwrap_or(config.jpeg_quality);
        let camera =
            if options.source_host.is_empty() { self.manager.get(camera_id) } else { None };
        let camera_name = options
            .camera_name
            .filter(|name| !name.is_empty())
            .or_else(|| camera.map(|camera| camera.name))
            .unwrap_or_else(|| camera_id.to_string());
        let now = tailcam_store::now();
        let text = |given: Option<String>, default: &str| {
            given.filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_string())
        };
        let mut record = TimelapseRecord {
            camera_id: camera_id.to_string(),
            name: options
                .name
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| format!("{camera_name} timelapse")),
            interval_seconds: interval,
            output_fps: fps,
            created_ts: now,
            start_ts: now,
            jpeg_quality: quality,
            max_frames: options.max_frames.unwrap_or(config.max_frames),
            auto_smooth: options.auto_smooth.unwrap_or(config.auto_smooth),
            smooth_target_fps: options
                .smooth_target_fps
                .filter(|v| *v != 0)
                .unwrap_or(config.smooth_target_fps),
            smooth_interpolate: options.smooth_interpolate.unwrap_or(config.smooth_interpolate),
            smooth_deflicker: options.smooth_deflicker.unwrap_or(config.smooth_deflicker),
            smooth_engine: text(options.smooth_engine, &config.smooth_engine),
            smooth_quality: text(options.smooth_quality, &config.smooth_quality),
            analysis_enabled: options.analysis_enabled.unwrap_or(config.analysis_enabled),
            analysis_cadence_seconds: options
                .analysis_cadence_seconds
                .filter(|v| *v != 0.0)
                .unwrap_or(config.analysis_cadence_seconds),
            source_host: options.source_host,
            ..Default::default()
        };
        // Under unified storage the destinations of everything this capture
        // will produce, and its scratch space, are settled before it starts.
        let job = match managed {
            Some(service) => {
                Some(self.new_storage_job(service, camera_id, origin_node_id.as_deref())?)
            }
            None => None,
        };
        if job.is_none() {
            require_media_root(&self.paths)?;
        }
        let id = match self.store.add_timelapse(&record) {
            Ok(id) => id,
            Err(error) => {
                if let Some(job) = &job {
                    // Nothing was captured: the reservation has nothing to keep.
                    let _ = job.release();
                }
                return Err(error.into());
            }
        };
        record.id = id;
        let frames_dir = {
            let mut state = self.state.lock();
            match &job {
                Some(job) => {
                    state.storage_jobs.insert(id, job.clone());
                    job.path().join("frames")
                }
                None => {
                    state.legacy_jobs.insert(id);
                    self.paths.timelapse_dir().join(id.to_string()).join("frames")
                }
            }
        };
        record.frames_dir = frames_dir.display().to_string();
        self.patch(id, &[Patch::Text("frames_dir", record.frames_dir.clone())]);
        std::fs::create_dir_all(&frames_dir)?;

        // Analyze every Nth captured frame; constant for the whole capture.
        let analyze_every = ((record.analysis_cadence_seconds / interval).ceil() as i64).max(1);
        let analysis = if record.analysis_enabled { self.analysis.lock().clone() } else { None };
        let worker = Arc::new(Worker {
            id,
            stop: AtomicBool::new(false),
            alive: AtomicBool::new(true),
            frames_captured: AtomicI64::new(0),
            width: AtomicU32::new(0),
            height: AtomicU32::new(0),
            failed: AtomicBool::new(false),
            done: Mutex::new(None),
        });
        let (store, hook_dir) = (self.store.clone(), frames_dir.clone());
        let on_frame = move |count: i64| {
            // Save progress now and then, so a crash loses little. Live reads
            // use the worker's own counter.
            if count % 10 == 0 {
                let _ = store.update_timelapse(id, &[Patch::Int("frames_captured", count)]);
            }
            if let Some(analyze) =
                analysis.as_ref().filter(|_| count == 1 || count % analyze_every == 0)
            {
                analyze(id, count - 1, hook_dir.join(format!("{:06}.jpg", count - 1)));
            }
        };
        let me = self.me.clone();
        let job = CaptureJob {
            worker: worker.clone(),
            buffer,
            reacquire,
            frames_dir,
            interval: Duration::from_secs_f64(interval.max(0.1)),
            jpeg_quality: quality.clamp(1, 100) as u8,
            max_frames: record.max_frames,
            duration: (options.duration_seconds > 0.0)
                .then(|| Duration::from_secs_f64(options.duration_seconds)),
            save_frame: job.map(|job| -> SaveFrame {
                Box::new(move |path, data, index| save_storage_frame(id, &job, path, data, index))
            }),
            on_frame: Box::new(on_frame),
            on_complete: Box::new(move || {
                if let Some(service) = me.upgrade() {
                    service.finalize_in_background(id);
                }
            }),
        };
        let (finished, done) = mpsc::channel();
        *worker.done.lock() = Some(done);
        self.state.lock().workers.insert(id, worker);
        spawn(format!("timelapse-{id}"), move || {
            job.run();
            let _ = finished.send(());
        });
        tracing::info!("timelapse {id} started on {camera_id} (interval={interval:.1}s)");
        Ok(Some(record))
    }

    /// Whether a capture thread exists for this timelapse.
    pub fn is_capturing(&self, id: i64) -> bool {
        self.state.lock().workers.contains_key(&id)
    }

    fn worker(&self, id: i64) -> Option<Arc<Worker>> {
        self.state.lock().workers.get(&id).cloned()
    }

    fn progress(worker: &Worker) -> [Patch; 3] {
        [
            Patch::Int("frames_captured", worker.frames_captured.load(Ordering::Acquire)),
            Patch::Int("width", i64::from(worker.width.load(Ordering::Relaxed))),
            Patch::Int("height", i64::from(worker.height.load(Ordering::Relaxed))),
        ]
    }

    /// Stop a running capture and start encoding. Returns at once: joining
    /// the capture thread and encoding happen in the background, so neither
    /// the request nor the dashboard waits for them.
    pub fn stop(&self, id: i64) -> Result<Option<TimelapseRecord>, MediaError> {
        let Some(worker) = self.worker(id) else {
            // Nothing is capturing (already stopped, or interrupted): encode
            // whatever frames there are.
            self.finalize_async(id)?;
            return Ok(self.get(id));
        };
        // Show the change straight away, for a Stop button that feels instant.
        let mut patches = vec![
            Patch::Text("state", "encoding".into()),
            Patch::OptReal("end_ts", Some(tailcam_store::now())),
        ];
        patches.extend(Self::progress(&worker));
        self.patch(id, &patches);
        let me = self.me.clone();
        spawn(format!("timelapse-stop-{id}"), move || {
            let Some(service) = me.upgrade() else { return };
            worker.stop(); // finishes the current frame
            if worker.is_alive() {
                tracing::warn!(
                    "timelapse {id}: capture has not stopped; retaining frames for recovery"
                );
                service.patch(id, &[Patch::Text("state", "error".into())]);
                return;
            }
            service.patch(id, &Self::progress(&worker));
            service.finalize_in_background(id);
        });
        Ok(self.get(id))
    }

    /// Encode, or encode again, a stopped or interrupted timelapse from its
    /// stored frames.
    pub fn encode(&self, id: i64) -> Result<Option<TimelapseRecord>, MediaError> {
        if self.worker(id).is_some_and(|worker| worker.is_alive()) {
            return self.stop(id); // the capture must finish before its frames are encoded
        }
        self.finalize_async(id)?;
        Ok(self.get(id))
    }

    /// Start encoding, unless the timelapse is already being encoded or
    /// deleted. Fails only if its stills cannot be made ready: they are kept
    /// on a node that is away, or there is no room to work on them.
    fn finalize_async(&self, id: i64) -> Result<(), MediaError> {
        let Ok(Some(record)) = self.store.get_timelapse(id) else { return Ok(()) };
        {
            let mut state = self.state.lock();
            if state.encoding.contains(&id) || state.deleting.contains(&id) {
                return Ok(());
            }
            state.encoding.insert(id);
        }
        if let Err(error) = self.prepare_storage_frames(id, &record) {
            self.state.lock().encoding.remove(&id);
            return Err(error);
        }
        self.state.lock().workers.remove(&id);
        self.patch(id, &[Patch::Text("state", "encoding".into())]);
        let me = self.me.clone();
        spawn(format!("timelapse-encode-{id}"), move || {
            if let Some(service) = me.upgrade() {
                service.encode_job(id);
            }
        });
        Ok(())
    }

    /// [`finalize_async`](Self::finalize_async) from a thread nobody waits
    /// on: a capture that ended by itself, or was stopped.
    fn finalize_in_background(&self, id: i64) {
        if let Err(error) = self.finalize_async(id) {
            tracing::warn!("timelapse {id}: could not start encoding: {error}");
        }
    }

    /// Encode the stills. Returns the timelapse as it was when encoding
    /// began, once the video is filed; `None` if there was nothing to encode.
    fn encode_and_file(&self, id: i64) -> Result<Option<TimelapseRecord>, MediaError> {
        let Some(record) = self.store.get_timelapse(id)? else { return Ok(None) };
        let job = self.storage_job(id);
        if let Some(job) = &job {
            job.check(0)?;
        }
        let encoded = encode_frames(Path::new(&record.frames_dir), record.output_fps);
        if let Some(job) = &job {
            // The encoder's output cannot be bounded while it runs.
            job.check(0)?;
        }
        let Some(encoded) = encoded else {
            // Interrupted before a frame landed, or the encoder failed.
            self.patch(id, &[Patch::Text("state", "error".into())]);
            tracing::warn!("timelapse {id}: nothing to encode");
            return Ok(None);
        };
        let size = std::fs::metadata(&encoded.video)?.len() as i64;
        let mut video_path = encoded.video.display().to_string();
        let mut thumb_path = encoded.thumb.as_ref().map(|thumb| thumb.display().to_string());
        if let Some(job) = &job {
            // The video and its thumbnail become artifacts. The row names
            // their files only where this node holds the bytes.
            let details = Details {
                mime_type: Some("video/mp4"),
                metadata: timelapse_metadata(id),
                parent_id: None,
            };
            let artifact = job.finish(&encoded.video, ContentKind::TimelapseVideo, details)?;
            storage::alias(&job.service, "timelapse", id, "video", &artifact)?;
            video_path = storage::local_path(&job.service, &artifact)?;
            if let Some(thumb_file) = &encoded.thumb {
                let details = Details {
                    mime_type: Some("image/jpeg"),
                    parent_id: Some(&artifact.artifact_id),
                    ..Details::default()
                };
                let thumb = job.finish(thumb_file, ContentKind::Thumbnail, details)?;
                storage::alias(&job.service, "timelapse", id, "thumbnail", &thumb)?;
                thumb_path =
                    Some(storage::local_path(&job.service, &thumb)?).filter(|p| !p.is_empty());
            }
        }
        self.patch(
            id,
            &[
                Patch::Text("state", "complete".into()),
                Patch::OptText("video_path", Some(video_path)),
                Patch::OptText("thumb_path", thumb_path),
                Patch::Int("size_bytes", size),
                Patch::Int("width", i64::from(encoded.width)),
                Patch::Int("height", i64::from(encoded.height)),
                Patch::Int("frames_captured", encoded.frames),
                Patch::OptReal("end_ts", Some(record.end_ts.unwrap_or_else(tailcam_store::now))),
            ],
        );
        tracing::info!("timelapse {id} encoded: {} frames", encoded.frames);
        Ok(Some(record))
    }

    fn encode_job(&self, id: i64) {
        let encoded = match self.encode_and_file(id) {
            Ok(encoded) => encoded,
            Err(error) => {
                // The workspace is kept, with whatever the encoder wrote.
                tracing::error!("timelapse {id} encode failed: {error}");
                self.patch(id, &[Patch::Text("state", "error".into())]);
                None
            }
        };
        let completed = encoded.is_some();
        if let Some(record) = encoded.filter(|record| record.auto_smooth) {
            let options = SmoothOptions {
                target_fps: Some(record.smooth_target_fps),
                interpolate: Some(record.smooth_interpolate),
                deflicker: Some(record.smooth_deflicker),
                engine: Some(record.smooth_engine),
                quality: Some(record.smooth_quality),
            };
            if let Err(error) = self.smooth(id, options) {
                // As in 1.x, a smoothing pass that cannot start marks the
                // timelapse failed, though its video was just filed.
                tracing::error!("timelapse {id}: automatic smoothing failed: {error}");
                self.patch(id, &[Patch::Text("state", "error".into())]);
            }
        }
        let smoothing = {
            let mut state = self.state.lock();
            state.encoding.remove(&id);
            state.smoothing.contains(&id)
        };
        // A smoothing pass that has started still needs the stills; it gives
        // the workspace back itself.
        if completed && !smoothing {
            self.release_job(id);
        }
    }

    /// Start a background pass that turns the captured frames into smooth,
    /// flowing motion. It can be run again at any time; the stills are kept.
    /// `None` if there is no such timelapse or it has no frames.
    pub fn smooth(
        &self,
        id: i64,
        options: SmoothOptions,
    ) -> Result<Option<TimelapseRecord>, MediaError> {
        {
            let mut state = self.state.lock();
            if state.deleting.contains(&id) {
                return Ok(None);
            }
            if state.workers.get(&id).is_some_and(|worker| worker.is_alive()) {
                return Err(MediaError::CaptureBusy);
            }
            if !state.smoothing.insert(id) {
                drop(state);
                return Ok(self.get(id));
            }
        }
        let started = self.start_smoothing(id, options);
        if !matches!(started, Ok(Some(_))) {
            self.state.lock().smoothing.remove(&id);
        }
        started
    }

    fn start_smoothing(
        &self,
        id: i64,
        options: SmoothOptions,
    ) -> Result<Option<TimelapseRecord>, MediaError> {
        let Some(mut record) = self.store.get_timelapse(id).ok().flatten() else {
            return Ok(None);
        };
        if let Some(job) = self.prepare_storage_frames(id, &record)? {
            // The stills may have just been put in a new place.
            record = self.store.get_timelapse(id).ok().flatten().unwrap_or(record);
            job.check(0)?;
        }
        if stills(Path::new(&record.frames_dir)).is_empty() {
            return Ok(None);
        }
        let target_fps = options.target_fps.filter(|v| *v != 0).unwrap_or(record.smooth_target_fps);
        let interpolate = options.interpolate.unwrap_or(record.smooth_interpolate);
        let deflicker = options.deflicker.unwrap_or(record.smooth_deflicker);
        let quality =
            options.quality.filter(|v| !v.is_empty()).unwrap_or(record.smooth_quality.clone());
        let mut engine =
            options.engine.filter(|v| !v.is_empty()).unwrap_or(record.smooth_engine.clone());
        if engine == "rife" && rife_path(&(self.config)().rife_path).is_none() {
            engine = "ffmpeg".to_string(); // not installed: do not even start with it
        }
        self.patch(
            id,
            &[
                Patch::Text("smooth_state", "processing".into()),
                Patch::Int("smooth_target_fps", target_fps),
                Patch::Int("smooth_interpolate", i64::from(interpolate)),
                Patch::Int("smooth_deflicker", i64::from(deflicker)),
                Patch::Text("smooth_engine", engine.clone()),
                Patch::Text("smooth_quality", quality.clone()),
            ],
        );
        let me = self.me.clone();
        spawn(format!("timelapse-smooth-{id}"), move || {
            if let Some(service) = me.upgrade() {
                let completed =
                    service.smooth_job(id, target_fps, interpolate, deflicker, &engine, &quality);
                service.state.lock().smoothing.remove(&id);
                if completed {
                    service.release_job(id);
                }
            }
        });
        Ok(self.get(id))
    }

    /// Smooth the stills. True once the smoothed video is filed; a failed
    /// pass keeps the workspace, so it can be tried again.
    fn smooth_job(
        &self,
        id: i64,
        target_fps: i64,
        interpolate: bool,
        deflicker: bool,
        engine: &str,
        quality: &str,
    ) -> bool {
        let failed = || {
            self.patch(id, &[Patch::Text("smooth_state", "error".into())]);
            false
        };
        let (Some(record), Some(ffmpeg)) =
            (self.store.get_timelapse(id).ok().flatten(), crate::ffmpeg::path())
        else {
            return failed();
        };
        let frames_dir = PathBuf::from(&record.frames_dir);
        let Some(job_dir) = frames_dir.parent().map(Path::to_path_buf) else { return failed() };
        let (out, pending) = (job_dir.join("smooth.mp4"), job_dir.join("smooth.pending.mp4"));
        let _ = std::fs::remove_file(&pending);
        let mut used = "ffmpeg";
        let mut ok = false;
        if engine == "rife" {
            ok = self.smooth_with_rife(
                &record,
                &frames_dir,
                &pending,
                target_fps,
                deflicker,
                quality,
                &ffmpeg,
            );
            if ok {
                used = "rife";
            } else {
                tracing::warn!("timelapse {id}: RIFE failed, falling back to ffmpeg");
            }
        }
        if !ok {
            ok = smooth_args(
                &frames_dir,
                record.output_fps,
                &pending,
                target_fps,
                interpolate,
                deflicker,
                quality,
            )
            .is_some_and(|args| run_tool(&ffmpeg, &args, ENCODE_TIMEOUT, None))
                && pending.exists();
        }
        let completed = if ok && std::fs::rename(&pending, &out).is_ok() {
            let size = std::fs::metadata(&out).map(|meta| meta.len() as i64).unwrap_or(0);
            let filed = match self.storage_job(id) {
                Some(job) => file_smoothed(&job, id, &out),
                None => Ok(out.display().to_string()),
            };
            match filed {
                Ok(smooth_path) => {
                    self.patch(
                        id,
                        &[
                            Patch::Text("smooth_state", "complete".into()),
                            Patch::OptText("smooth_path", Some(smooth_path)),
                            Patch::Int("smooth_size_bytes", size),
                            Patch::Text("smooth_engine", used.into()),
                        ],
                    );
                    tracing::info!("timelapse {id} smoothed via {used}");
                    true
                }
                Err(error) => {
                    tracing::error!("timelapse {id} smoothing failed: {error}");
                    failed()
                }
            }
        } else {
            failed()
        };
        let _ = std::fs::remove_file(&pending);
        completed
    }

    /// Interpolate with rife-ncnn-vulkan, then encode. The clip keeps its
    /// wall-clock length: the frame rate is multiplied by the same factor as
    /// the frame count. False on any failure, which falls back to ffmpeg.
    #[allow(clippy::too_many_arguments)]
    fn smooth_with_rife(
        &self,
        record: &TimelapseRecord,
        frames_dir: &Path,
        out: &Path,
        target_fps: i64,
        deflicker: bool,
        quality: &str,
        ffmpeg: &Path,
    ) -> bool {
        let config = (self.config)();
        let (Some(rife), Some(job_dir)) = (rife_path(&config.rife_path), frames_dir.parent())
        else {
            return false;
        };
        let source_count = stills(frames_dir).len() as i64;
        if source_count < 2 {
            return false;
        }
        let multiplier =
            ((target_fps as f64 / record.output_fps.max(1) as f64).round_ties_even() as i64).max(2);
        let interp_dir = job_dir.join("interp");
        let _ = std::fs::remove_dir_all(&interp_dir);
        if std::fs::create_dir_all(&interp_dir).is_err() {
            return false;
        }
        let mut args: Vec<String> = vec![
            "-i".into(),
            frames_dir.display().to_string(),
            "-o".into(),
            interp_dir.display().to_string(),
            "-n".into(),
            (source_count * multiplier).max(1).to_string(),
        ];
        if !config.rife_model.is_empty() {
            args.extend(["-m".to_string(), config.rife_model.clone()]);
        }
        // The binary finds its model folder relative to its own directory.
        let ok = run_tool(&rife, &args, RIFE_TIMEOUT, rife.parent())
            && std::fs::read_dir(&interp_dir).is_ok_and(|mut entries| entries.next().is_some())
            // RIFE writes PNGs; encode them at the multiplied rate.
            && glob_encode_args(&interp_dir.join("*.png").display().to_string(), record.output_fps * multiplier, out, deflicker, quality)
                .is_some_and(|args| run_tool(ffmpeg, &args, ENCODE_TIMEOUT, None))
            && out.exists();
        let _ = std::fs::remove_dir_all(&interp_dir);
        ok
    }

    /// A record with the live frame count and size of a capture in progress.
    fn patch_live(&self, mut record: TimelapseRecord) -> TimelapseRecord {
        if let Some(worker) = self.worker(record.id) {
            record.frames_captured = worker.frames_captured.load(Ordering::Acquire);
            let width = worker.width.load(Ordering::Relaxed);
            if width > 0 {
                record.width = i64::from(width);
                record.height = i64::from(worker.height.load(Ordering::Relaxed));
            }
        }
        record
    }

    pub fn get(&self, id: i64) -> Option<TimelapseRecord> {
        self.store.get_timelapse(id).ok().flatten().map(|record| self.patch_live(record))
    }

    pub fn list(&self, camera_id: Option<&str>, limit: i64) -> Vec<TimelapseRecord> {
        let records = self.store.list_timelapses(camera_id, limit, 0).unwrap_or_default();
        records.into_iter().map(|record| self.patch_live(record)).collect()
    }

    /// Delete a timelapse and its files. False if it does not exist, is
    /// being encoded or smoothed, or its files could not be removed. An
    /// error is something else: this node may not delete stored content at
    /// all (its storage role is off), or its database failed.
    pub fn delete(&self, id: i64) -> Result<bool, MediaError> {
        let worker = {
            let mut state = self.state.lock();
            if state.encoding.contains(&id)
                || state.smoothing.contains(&id)
                || !state.deleting.insert(id)
            {
                return Ok(false); // an encoder still owns the files
            }
            state.workers.get(&id).cloned()
        };
        let deleted = self.delete_files_and_row(id, worker);
        self.state.lock().deleting.remove(&id);
        match deleted {
            Err(error) if error.is_refusal_or_io() => {
                tracing::warn!("timelapse {id}: could not delete its files: {error}");
                Ok(false)
            }
            other => other,
        }
    }

    fn delete_files_and_row(
        &self,
        id: i64,
        worker: Option<Arc<Worker>>,
    ) -> Result<bool, MediaError> {
        if let Some(worker) = worker {
            worker.stop();
            if worker.is_alive() {
                return Ok(false);
            }
            self.state.lock().workers.remove(&id);
        }
        let Some(record) = self.store.get_timelapse(id).ok().flatten() else { return Ok(false) };
        if let Some(service) = &self.storage {
            // What the catalog holds of it goes through the catalog, copies
            // on other locations included.
            let legacy_id = id.to_string();
            if !service.catalog.aliases("timelapse", &legacy_id)?.is_empty() {
                service.delete_family("timelapse", &legacy_id)?;
            }
        }
        let job_dir = match Path::new(&record.frames_dir).parent() {
            Some(parent) if !record.frames_dir.is_empty() => parent.to_path_buf(),
            _ => self.paths.timelapse_dir().join(id.to_string()),
        };
        if let Some(job) = self.storage_job(id) {
            job.release()?;
            self.state.lock().storage_jobs.remove(&id);
        } else if self.released_workspace(&job_dir)? {
            // A workspace from an earlier run of the server: the reservation
            // is in the database, so it is found without the job.
        } else {
            // The folder above must be there (the drive is mounted), and the
            // job folder must be a real folder, not a link to somewhere else.
            if !job_dir.parent().is_some_and(Path::is_dir) || job_dir.is_symlink() {
                return Ok(false);
            }
            if job_dir.exists() {
                std::fs::remove_dir_all(&job_dir)?;
            }
        }
        self.store.delete_timelapse(id)?;
        self.state.lock().legacy_jobs.remove(&id);
        Ok(true)
    }

    /// Give back the workspace at `job_dir`, if that is what it is.
    fn released_workspace(&self, job_dir: &Path) -> Result<bool, MediaError> {
        match &self.storage {
            Some(service) => Ok(service.release_workspace(job_dir)?),
            None => Ok(false),
        }
    }

    /// Stop every capture and save its progress. The next start marks these
    /// interrupted, so their frames can still be encoded.
    pub fn shutdown(&self) {
        let workers: Vec<Arc<Worker>> =
            self.state.lock().workers.drain().map(|(_, worker)| worker).collect();
        for worker in workers {
            worker.stop();
            self.patch(worker.id, &Self::progress(&worker));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tailcam_capture::synthetic::SyntheticSource;
    use tailcam_capture::{CameraDescriptor, CameraProperties};

    #[test]
    fn commands_match_the_1x_ones() {
        let plain = plain_encode_args(
            Path::new("/t/1/frames"),
            30,
            Path::new("/t/1/timelapse.pending.mp4"),
            (1281, 721),
        )
        .join(" ");
        // The frame pattern is joined with this platform's separator.
        let pattern = Path::new("/t/1/frames").join("%06d.jpg").display().to_string();
        assert!(plain.starts_with(&format!(
            "-hide_banner -loglevel error -y -framerate 30 -i {pattern} -vf scale=1280:720 \
             -c:v libx264 -preset"
        )));
        assert!(plain.ends_with("-pix_fmt yuv420p -movflags +faststart /t/1/timelapse.pending.mp4"));
        let smooth = smooth_args(
            Path::new("/t/1/frames"),
            0,
            Path::new("/t/1/s.mp4"),
            60,
            true,
            true,
            "high",
        )
        .unwrap()
        .join(" ");
        assert!(smooth.contains(&format!(
            "-framerate 1 -i {pattern} -vf deflicker=mode=pm:size=10,minterpolate=fps=60:\
             mi_mode=mci:mc_mode=aobmc:me_mode=bidir:vsbmc=1 -c:v libx264 -preset slow -crf 18"
        )));
        let plain_fps =
            smooth_args(Path::new("/f"), 24, Path::new("/s.mp4"), 30, false, false, "standard")
                .unwrap()
                .join(" ");
        assert!(plain_fps.contains("-vf fps=30 -c:v libx264 -preset medium -crf 20"));
        let glob = glob_encode_args("/t/1/interp/*.png", 60, Path::new("/s.mp4"), false, "maximum")
            .unwrap()
            .join(" ");
        assert!(glob.contains(
            "-pattern_type glob -i /t/1/interp/*.png -c:v libx264 -preset slower -crf 15"
        ));
        // A quality name never reaches the command line unchecked.
        assert!(smooth_args(
            Path::new("/f"),
            24,
            Path::new("/s.mp4"),
            30,
            false,
            false,
            "-vf evil"
        )
        .is_none());
        assert!(output_quality_args("").is_none());
    }

    fn fixture() -> (PathBuf, Arc<Store>, Arc<TimelapseService>, Arc<CameraManager>) {
        let root = std::env::temp_dir().join(format!("tailcam-timelapse-{}", uuid::Uuid::new_v4()));
        let paths = Arc::new(Paths::at(root.join("config"), root.join("data")));
        paths.ensure_dirs().unwrap();
        let store = Arc::new(Store::open(paths.database_file()).unwrap());
        let manager = Arc::new(CameraManager::with_sources(
            store.clone(),
            true,
            Arc::new(|| {
                vec![CameraDescriptor {
                    id: "cam".into(),
                    name: "Bench".into(),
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
        let service = TimelapseService::new(
            manager.clone(),
            store.clone(),
            paths,
            Arc::new(TimelapseConfig::default),
            None,
        );
        (root, store, service, manager)
    }

    fn wait(what: &str, check: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !check() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn capture_stop_encode_and_delete() {
        if !crate::ffmpeg::available() {
            eprintln!("skipped: ffmpeg is not installed");
            return;
        }
        let (root, store, service, manager) = fixture();
        assert!(service.start("missing", TimelapseStart::default()).unwrap().is_none());
        let started = service
            .start(
                "cam",
                TimelapseStart {
                    interval_seconds: Some(0.1),
                    output_fps: Some(10),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            (started.state.as_str(), started.name.as_str()),
            ("capturing", "Bench timelapse")
        );
        let id = started.id;
        wait("frames", || service.get(id).unwrap().frames_captured >= 4);
        assert!(matches!(
            service.smooth(id, SmoothOptions::default()),
            Err(MediaError::CaptureBusy)
        ));
        assert_eq!(service.get(id).unwrap().width, 320, "live size comes from the worker");
        let stopping = service.stop(id).unwrap().unwrap();
        assert_eq!(stopping.state, "encoding");
        wait("encode", || service.get(id).unwrap().state == "complete");
        let done = service.get(id).unwrap();
        assert!(done.frames_captured >= 4 && done.size_bytes > 0);
        assert_eq!((done.width, done.height), (320, 180));
        let video = std::fs::read(done.video_path.unwrap()).unwrap();
        assert_eq!(&video[4..8], b"ftyp");
        assert_eq!(
            jpeg::dimensions(&std::fs::read(done.thumb_path.unwrap()).unwrap()),
            Some((320, 180))
        );
        // Smoothing, without interpolation to keep the test quick.
        let options = SmoothOptions {
            target_fps: Some(20),
            interpolate: Some(false),
            quality: Some("standard".into()),
            ..Default::default()
        };
        assert_eq!(service.smooth(id, options).unwrap().unwrap().smooth_state, "processing");
        wait("smoothing", || service.get(id).unwrap().smooth_state != "processing");
        let smoothed = service.get(id).unwrap();
        assert_eq!(
            (smoothed.smooth_state.as_str(), smoothed.smooth_engine.as_str()),
            ("complete", "ffmpeg")
        );
        assert!(Path::new(&smoothed.smooth_path.unwrap()).exists());
        let job_dir = Path::new(&smoothed.frames_dir).parent().unwrap().to_path_buf();
        assert!(service.delete(id).unwrap());
        assert!(!job_dir.exists());
        assert!(store.get_timelapse(id).unwrap().is_none());
        assert!(!service.delete(id).unwrap());
        manager.stop_all();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_frame_cap_ends_the_capture_and_encodes_it() {
        if !crate::ffmpeg::available() {
            eprintln!("skipped: ffmpeg is not installed");
            return;
        }
        let (root, _store, service, manager) = fixture();
        let options = TimelapseStart {
            interval_seconds: Some(0.1),
            max_frames: Some(3),
            ..Default::default()
        };
        let id = service.start("cam", options).unwrap().unwrap().id;
        wait("the capture to finish by itself", || service.get(id).unwrap().state == "complete");
        assert_eq!(service.get(id).unwrap().frames_captured, 3);
        service.shutdown();
        manager.stop_all();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn stopping_something_unknown_is_harmless() {
        let (root, _store, service, manager) = fixture();
        assert!(service.stop(999).unwrap().is_none());
        assert!(service.encode(999).unwrap().is_none());
        assert!(service.smooth(999, SmoothOptions::default()).unwrap().is_none());
        assert!(!service.delete(999).unwrap());
        manager.stop_all();
        let _ = std::fs::remove_dir_all(root);
    }
}
