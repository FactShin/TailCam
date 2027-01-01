//! The per-camera capture thread.
//!
//! Ported from `src/tailcam/camera/worker.py`. The thread owns a
//! [`CameraSource`] and publishes the latest frame to a [`FrameBuffer`].
//! Every device mutation (a property change, a reconnect) happens on this
//! thread through a command queue, so the device handle is never touched
//! from a request.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tailcam_imaging::CameraTransform;

use crate::frame::FrameBuffer;
use crate::source::{
    CameraDescriptor, CameraProperties, CameraSource, Delivering, DeviceCapabilities,
    FormatPreference,
};

const MAX_CONSECUTIVE_FAILURES: u32 = 10;
/// Cap the retry interval: a permanently failing camera (unplugged, out of
/// reach, permission denied) must not hammer reopen attempts, but a replugged
/// webcam should be back within seconds, not a minute.
const RECONNECT_BACKOFF_MAX: Duration = Duration::from_secs(15);
const RECONNECT_BACKOFF_START: Duration = Duration::from_millis(500);
/// With nobody waiting on the buffer for this long, the loop only grabs
/// frames (keeps the device streaming, hands nothing on): the biggest idle
/// saving on a Pi with cameras nobody is watching.
const IDLE_GRAB_AFTER: Duration = Duration::from_secs(3);
/// How long `stop` waits for the capture thread before giving up on it.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameraStatus {
    Offline,
    Online,
    Degraded,
}

impl CameraStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CameraStatus::Offline => "offline",
            CameraStatus::Online => "online",
            CameraStatus::Degraded => "degraded",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CameraState {
    pub status: CameraStatus,
    /// Frames read in the last second.
    pub fps: f64,
    pub last_error: Option<String>,
    pub properties: CameraProperties,
    pub transform: CameraTransform,
    /// The format and size the device is delivering, while it is open.
    pub delivering: Option<Delivering>,
    /// What the device offers, as last reported by a source that can only
    /// be asked while it is open.
    pub capabilities: Option<Arc<DeviceCapabilities>>,
}

/// Device-level choices that outlive one open: they are applied again every
/// time the camera is (re)opened.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DeviceSettings {
    pub format: FormatPreference,
    /// Device controls the user has set, by key.
    pub controls: BTreeMap<String, i64>,
}

pub type SourceFactory =
    Arc<dyn Fn(&CameraDescriptor, &CameraProperties) -> Box<dyn CameraSource> + Send + Sync>;

type Command = Box<dyn FnOnce(&mut dyn CameraSource) + Send>;

struct Shared {
    descriptor: CameraDescriptor,
    buffer: Arc<FrameBuffer>,
    state: Mutex<CameraState>,
    device: Mutex<DeviceSettings>,
    stop: AtomicBool,
    alive: AtomicBool,
    /// Wakes the reconnect back-off early on stop.
    wake: (parking_lot::Mutex<()>, parking_lot::Condvar),
}

pub struct CameraWorker {
    shared: Arc<Shared>,
    commands: Sender<Command>,
    pending: Option<Receiver<Command>>,
    factory: SourceFactory,
    done: Option<Receiver<()>>,
}

fn open_failure(source: &dyn CameraSource) -> String {
    if cfg!(target_os = "macos") {
        "can't open device — if this persists, grant camera access in System Settings › \
         Privacy & Security › Camera"
            .to_string()
    } else if cfg!(windows) {
        "no frames from device — close other apps using the camera, and check Windows Settings › \
         Privacy & security › Camera › “Let desktop apps access your camera”"
            .to_string()
    } else {
        let detail = source.last_error();
        if detail.is_empty() {
            "can't open device (in use, unplugged, or denied)".to_string()
        } else {
            detail
        }
    }
}

impl Shared {
    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Sleep for `duration` unless stopped first. True if stopped.
    fn wait(&self, duration: Duration) -> bool {
        let deadline = Instant::now() + duration;
        let mut guard = self.wake.0.lock();
        while !self.stopping() {
            if self.wake.1.wait_until(&mut guard, deadline).timed_out() {
                break;
            }
        }
        self.stopping()
    }

    fn run(&self, commands: Receiver<Command>, factory: SourceFactory) {
        let mut backoff = RECONNECT_BACKOFF_START;
        let mut frame_times: Vec<Instant> = Vec::new();
        while !self.stopping() {
            let properties = self.state.lock().properties.clone();
            let mut source = factory(&self.descriptor, &properties);
            source.set_format_preference(self.device.lock().format);
            if !source.open() {
                {
                    let mut state = self.state.lock();
                    state.status = CameraStatus::Offline;
                    state.fps = 0.0;
                    state.delivering = None;
                    state.last_error = Some(open_failure(source.as_ref()));
                }
                source.close();
                if self.wait(backoff) {
                    break;
                }
                backoff = (backoff * 2).min(RECONNECT_BACKOFF_MAX);
                continue;
            }
            backoff = RECONNECT_BACKOFF_START;
            // A device forgets its controls when it is unplugged, and some
            // forget them on every open.
            let controls = self.device.lock().controls.clone();
            source.apply_controls(&controls);
            let offered = source.capabilities().map(Arc::new);
            {
                let mut state = self.state.lock();
                state.status = CameraStatus::Online;
                state.delivering = source.delivering();
                if offered.is_some() {
                    state.capabilities = offered;
                }
                // A downgraded open keeps its note, so the camera page can
                // say why the picture is smaller than asked for.
                state.last_error = Some(source.last_error()).filter(|note| !note.is_empty());
            }
            let mut failures = 0u32;
            let record = |frame_times: &mut Vec<Instant>| {
                let now = Instant::now();
                frame_times.push(now);
                frame_times.retain(|at| now.duration_since(*at) <= Duration::from_secs(1));
                self.state.lock().fps = frame_times.len() as f64;
            };
            while !self.stopping() {
                let mut changed = false;
                while let Ok(command) = commands.try_recv() {
                    command(source.as_mut());
                    changed = true;
                }
                if changed {
                    // Some sources change size without being reopened, and
                    // a control that was set reports a new value.
                    let offered = source.capabilities().map(Arc::new);
                    let mut state = self.state.lock();
                    state.delivering = source.delivering();
                    if offered.is_some() {
                        state.capabilities = offered;
                    }
                }
                if source.needs_reopen() {
                    break; // a new frame size: open the device again with it
                }
                let delivered = if self.buffer.idle_for() > IDLE_GRAB_AFTER {
                    // Nobody is watching, recording or analyzing.
                    source.grab()
                } else {
                    match source.read() {
                        Some(pixels) => {
                            let captured_at = source.captured_at().unwrap_or_else(Instant::now);
                            let transform = self.state.lock().transform;
                            // A frame with no readable header is a failed read.
                            self.buffer.publish_captured(pixels, transform, captured_at).is_some()
                        }
                        None => false,
                    }
                };
                if delivered {
                    failures = 0;
                    record(&mut frame_times);
                    continue;
                }
                failures += 1;
                if failures >= MAX_CONSECUTIVE_FAILURES {
                    let mut state = self.state.lock();
                    state.status = CameraStatus::Degraded;
                    state.last_error = Some("read failures; reconnecting".to_string());
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            source.close();
        }
        let mut state = self.state.lock();
        state.status = CameraStatus::Offline;
        state.fps = 0.0;
        state.delivering = None;
    }
}

impl CameraWorker {
    pub fn new(
        descriptor: CameraDescriptor,
        properties: CameraProperties,
        transform: CameraTransform,
        factory: SourceFactory,
    ) -> Self {
        let (commands, pending) = mpsc::channel();
        Self {
            shared: Arc::new(Shared {
                descriptor,
                buffer: Arc::new(FrameBuffer::new()),
                state: Mutex::new(CameraState {
                    status: CameraStatus::Offline,
                    fps: 0.0,
                    last_error: None,
                    properties,
                    transform,
                    delivering: None,
                    capabilities: None,
                }),
                device: Mutex::new(DeviceSettings::default()),
                stop: AtomicBool::new(false),
                alive: AtomicBool::new(false),
                wake: (parking_lot::Mutex::new(()), parking_lot::Condvar::new()),
            }),
            commands,
            pending: Some(pending),
            factory,
            done: None,
        }
    }

    pub fn buffer(&self) -> Arc<FrameBuffer> {
        self.shared.buffer.clone()
    }

    pub fn state(&self) -> CameraState {
        self.shared.state.lock().clone()
    }

    pub fn status(&self) -> CameraStatus {
        self.shared.state.lock().status
    }

    /// Start the capture thread. A worker runs once: after `stop`, make a new
    /// one (its buffer is closed and consumers have moved on).
    pub fn start(&mut self) {
        let Some(commands) = self.pending.take() else { return };
        let shared = self.shared.clone();
        let factory = self.factory.clone();
        let (finished, done) = mpsc::channel();
        shared.alive.store(true, Ordering::Release);
        let name = format!("camera-{}", shared.descriptor.id);
        let spawned = std::thread::Builder::new().name(name).spawn(move || {
            shared.run(commands, factory);
            shared.alive.store(false, Ordering::Release);
            let _ = finished.send(());
        });
        match spawned {
            Ok(_) => self.done = Some(done),
            Err(err) => {
                self.shared.alive.store(false, Ordering::Release);
                let mut state = self.shared.state.lock();
                state.last_error = Some(format!("could not start the capture thread: {err}"));
            }
        }
    }

    /// Stop capturing and close the buffer. Waits for the thread, but not
    /// forever: one stuck inside a blocking driver read is left to finish on
    /// its own, and `running` stays true so a replacement is not opened on a
    /// device this thread still holds.
    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        drop(self.shared.wake.0.lock());
        self.shared.wake.1.notify_all();
        self.shared.buffer.close();
        if let Some(done) = self.done.take() {
            if done.recv_timeout(STOP_TIMEOUT).is_err() && self.running() {
                tracing::warn!("camera {}: capture thread slow to exit", self.shared.descriptor.id);
                self.done = Some(done);
            }
        }
    }

    pub fn running(&self) -> bool {
        self.shared.alive.load(Ordering::Acquire)
    }

    /// Change a capture property. Recorded at once; applied to the device by
    /// the capture thread before its next read.
    pub fn set_property(&self, name: &'static str, value: f64) {
        self.shared.state.lock().properties.set(name, value);
        let _ = self.commands.send(Box::new(move |source| source.set_property(name, value)));
    }

    pub fn set_transform(&self, transform: CameraTransform) {
        self.shared.state.lock().transform = transform;
    }

    /// Replace the device-level settings: remembered for every later open,
    /// and applied to the running device before its next read.
    pub fn set_device_settings(&self, settings: DeviceSettings) {
        let previous = std::mem::replace(&mut *self.shared.device.lock(), settings.clone());
        if settings.format != previous.format {
            let format = settings.format;
            let _ =
                self.commands.send(Box::new(move |source| source.set_format_preference(format)));
        }
        let changed: BTreeMap<String, i64> = settings
            .controls
            .into_iter()
            .filter(|(name, value)| previous.controls.get(name) != Some(value))
            .collect();
        if !changed.is_empty() {
            let _ = self.commands.send(Box::new(move |source| source.apply_controls(&changed)));
        }
    }

    /// Set one device control now without remembering it: used to put a
    /// control back to the device's default when its override is cleared.
    pub fn apply_control_once(&self, name: String, value: i64) {
        let _ = self.commands.send(Box::new(move |source| {
            if let Err(error) = source.set_control(&name, value) {
                tracing::debug!("control {name}={value} not applied: {error}");
            }
        }));
    }
}

impl Drop for CameraWorker {
    fn drop(&mut self) {
        // Never leave a capture thread running with nobody able to stop it.
        self.shared.stop.store(true, Ordering::Release);
        self.shared.wake.1.notify_all();
        self.shared.buffer.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::Pixels;
    use crate::synthetic::SyntheticSource;
    use std::sync::atomic::AtomicU32;
    use tailcam_imaging::RgbImage;

    fn descriptor() -> CameraDescriptor {
        CameraDescriptor { id: "test-0".into(), name: "Test".into(), backend: "synthetic".into() }
    }

    fn fast() -> CameraProperties {
        CameraProperties { width: 64, height: 36, fps: 200, ..Default::default() }
    }

    fn synthetic() -> SourceFactory {
        Arc::new(|_, props| Box::new(SyntheticSource::new(props.clone())))
    }

    fn wait_for(what: &str, check: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !check() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn publishes_frames_and_reports_online() {
        let mut worker =
            CameraWorker::new(descriptor(), fast(), CameraTransform::default(), synthetic());
        assert_eq!(worker.status(), CameraStatus::Offline);
        worker.start();
        let frame = worker.buffer().await_latest(None, Duration::from_secs(10)).expect("a frame");
        assert_eq!((frame.width, frame.height), (64, 36));
        assert_eq!(worker.status(), CameraStatus::Online);
        assert!(worker.running());
        wait_for("fps", || worker.state().fps > 1.0);
        worker.stop();
        assert!(!worker.running());
        assert!(worker.buffer().is_closed());
        assert_eq!(worker.status(), CameraStatus::Offline);
    }

    #[test]
    fn a_transform_change_applies_to_the_next_frames() {
        let mut worker =
            CameraWorker::new(descriptor(), fast(), CameraTransform::default(), synthetic());
        worker.start();
        let buffer = worker.buffer();
        buffer.await_latest(None, Duration::from_secs(10)).expect("a frame");
        worker.set_transform(CameraTransform { rotation: 90, flip_h: false, flip_v: false });
        wait_for("a rotated frame", || {
            buffer
                .await_latest(None, Duration::from_secs(1))
                .is_some_and(|f| (f.width, f.height) == (36, 64))
        });
        worker.stop();
    }

    #[test]
    fn a_property_change_reaches_the_device_on_the_capture_thread() {
        let mut worker =
            CameraWorker::new(descriptor(), fast(), CameraTransform::default(), synthetic());
        worker.start();
        let buffer = worker.buffer();
        buffer.await_latest(None, Duration::from_secs(10)).expect("a frame");
        worker.set_property("width", 128.0);
        worker.set_property("height", 72.0);
        assert_eq!(worker.state().properties.width, 128);
        wait_for("a larger frame", || {
            buffer
                .await_latest(None, Duration::from_secs(1))
                .is_some_and(|f| (f.width, f.height) == (128, 72))
        });
        worker.stop();
    }

    struct Flaky {
        opens: Arc<AtomicU32>,
        reads: u32,
    }

    impl CameraSource for Flaky {
        fn open(&mut self) -> bool {
            // The first open fails; later ones succeed.
            self.opens.fetch_add(1, Ordering::SeqCst) > 0
        }
        fn read(&mut self) -> Option<Pixels> {
            self.reads += 1;
            // After a few frames the device stops delivering.
            (self.reads <= 3).then(|| Pixels::Rgb(Arc::new(RgbImage::new(8, 8))))
        }
        fn set_property(&mut self, _name: &str, _value: f64) {}
        fn last_error(&self) -> String {
            "device is in use by another program".to_string()
        }
        fn close(&mut self) {}
    }

    #[test]
    fn a_failed_open_is_retried_and_read_failures_reconnect() {
        let opens = Arc::new(AtomicU32::new(0));
        let counter = opens.clone();
        let factory: SourceFactory =
            Arc::new(move |_, _| Box::new(Flaky { opens: counter.clone(), reads: 0 }));
        let mut worker =
            CameraWorker::new(descriptor(), fast(), CameraTransform::default(), factory);
        worker.start();
        wait_for("the first failure", || worker.state().last_error.is_some());
        if !cfg!(any(windows, target_os = "macos")) {
            assert_eq!(
                worker.state().last_error.as_deref(),
                Some("device is in use by another program")
            );
        }
        // Keep a consumer waiting so the worker reads rather than idles.
        let buffer = worker.buffer();
        wait_for("a reconnect after read failures", || {
            buffer.await_latest(None, Duration::from_millis(20));
            opens.load(Ordering::SeqCst) >= 3
        });
        worker.stop();
        assert!(!worker.running());
    }

    #[test]
    fn stop_interrupts_the_reconnect_backoff() {
        struct Dead;
        impl CameraSource for Dead {
            fn open(&mut self) -> bool {
                false
            }
            fn read(&mut self) -> Option<Pixels> {
                None
            }
            fn set_property(&mut self, _name: &str, _value: f64) {}
            fn close(&mut self) {}
        }
        let factory: SourceFactory = Arc::new(|_, _| Box::new(Dead));
        let mut worker =
            CameraWorker::new(descriptor(), fast(), CameraTransform::default(), factory);
        worker.start();
        wait_for("offline", || worker.state().last_error.is_some());
        std::thread::sleep(Duration::from_millis(700)); // now in a 1 s back-off
        let started = Instant::now();
        worker.stop();
        assert!(started.elapsed() < Duration::from_millis(500), "{:?}", started.elapsed());
        assert!(!worker.running());
    }
}
