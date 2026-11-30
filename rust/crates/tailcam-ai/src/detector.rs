//! The built-in object detector: boxes and labels with no setup.
//!
//! Ported from `src/tailcam/ai/detector.py`. The promise is one switch (on by
//! default): the camera view shows live boxes labelled person, cup, cat and
//! so on (the 80 COCO classes) with no account, no cloud and no model
//! shopping. The first time a detection is asked for, the model downloads
//! itself in the background and detection starts as soon as it lands.
//!
//! The model is YOLOv4-tiny from the official Darknet release, the same file
//! 1.x used, so an upgraded install already has it. This build runs it on a
//! pure-Rust engine and, unlike 1.x, checks the download against a pinned
//! SHA-256 before it is ever loaded.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use sha2::{Digest, Sha256};
use tailcam_core::config::AppConfig;
use tailcam_imaging::RgbImage;

use crate::engine::YoloEngine;
use crate::http::Http;
use crate::Detection;

/// The 80 COCO class names, in model output order.
#[rustfmt::skip]
pub const COCO_CLASSES: [&str; 80] = [
    "person", "bicycle", "car", "motorcycle", "airplane", "bus", "train",
    "truck", "boat", "traffic light", "fire hydrant", "stop sign",
    "parking meter", "bench", "bird", "cat", "dog", "horse", "sheep", "cow",
    "elephant", "bear", "zebra", "giraffe", "backpack", "umbrella", "handbag",
    "tie", "suitcase", "frisbee", "skis", "snowboard", "sports ball", "kite",
    "baseball bat", "baseball glove", "skateboard", "surfboard",
    "tennis racket", "bottle", "wine glass", "cup", "fork", "knife", "spoon",
    "bowl", "banana", "apple", "sandwich", "orange", "broccoli", "carrot",
    "hot dog", "pizza", "donut", "cake", "chair", "couch", "potted plant",
    "bed", "dining table", "toilet", "tv", "laptop", "mouse", "remote",
    "keyboard", "cell phone", "microwave", "oven", "toaster", "sink",
    "refrigerator", "book", "clock", "vase", "scissors", "teddy bear",
    "hair drier", "toothbrush",
];

/// What the engine reports itself as.
pub const ENGINE: &str = "tract";

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
/// After a failure (offline, blocked URL) retry at most this often: a
/// detection is asked for every second or so per open viewer.
const RETRY_BACKOFF: Duration = Duration::from_secs(60);

/// A detection model: where to get it and how to check it.
#[derive(Debug, Clone)]
pub struct ModelSource {
    pub name: String,
    /// The Darknet network description. Shipped inside the binary: it is
    /// three kilobytes, and pinning it here means an upstream edit can never
    /// disagree with the pinned weights.
    pub cfg: String,
    pub weights_file: String,
    /// Alternate sources for the same file, tried in order. Release downloads
    /// are blocked on some networks, so a mirror keeps "plug and play" true
    /// there too. Every source must pass the checksum.
    pub urls: Vec<String>,
    /// Lower-case hex SHA-256 of the weights file.
    pub sha256: String,
    /// What the dashboard calls the download.
    pub label: String,
    pub classes: Vec<&'static str>,
}

impl ModelSource {
    pub fn builtin() -> Self {
        Self {
            name: "yolov4-tiny".to_string(),
            cfg: include_str!("../models/yolov4-tiny.cfg").to_string(),
            weights_file: "yolov4-tiny.weights".to_string(),
            urls: vec![
                "https://github.com/AlexeyAB/darknet/releases/download/\
                 darknet_yolo_v4_pre/yolov4-tiny.weights"
                    .to_string(),
                "https://huggingface.co/homohapiens/darknet-yolov4/resolve/main/\
                 yolov4-tiny.weights"
                    .to_string(),
            ],
            sha256: "cf9fbfd0f6d4869b35762f56100f50ed05268084078805f0e7989efe5bb8ca87".to_string(),
            label: "yolov4-tiny.weights (23 MB)".to_string(),
            classes: COCO_CLASSES.to_vec(),
        }
    }
}

/// What the built-in detector is doing right now, for the API and dashboard.
#[derive(Debug, Clone, PartialEq)]
pub struct DetectorStatus {
    pub enabled: bool,
    pub engine: String,
    pub model: String,
    /// `off`, `idle`, `downloading`, `ready`, `error` or `remote`.
    pub status: String,
    pub percent: f64,
    pub detail: String,
    pub error: String,
    pub classes: usize,
}

struct State {
    status: &'static str,
    percent: f64,
    detail: String,
    error: String,
    provisioning: bool,
    last_attempt: Option<Instant>,
}

struct Inner {
    config: Arc<RwLock<AppConfig>>,
    models_dir: PathBuf,
    role_enabled: Box<dyn Fn() -> bool + Send + Sync>,
    http: Http,
    source: ModelSource,
    state: Mutex<State>,
    engine: RwLock<Option<Arc<YoloEngine>>>,
    /// One inference at a time: it is CPU-bound, and viewers of several
    /// cameras should queue rather than fight over the cores.
    inference: Mutex<()>,
}

/// A lazy, self-provisioning detector shared by every camera.
///
/// [`detect`](Self::detect) never waits for a download: the first call starts
/// one in the background and answers with no boxes until the model is ready.
#[derive(Clone)]
pub struct BuiltinDetector {
    inner: Arc<Inner>,
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut chunk = vec![0u8; 1 << 16];
    loop {
        let read = file.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        hasher.update(&chunk[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl BuiltinDetector {
    /// `models_dir` is where downloaded weights are kept (`models/builtin`
    /// under the data directory).
    pub fn new(
        config: Arc<RwLock<AppConfig>>,
        models_dir: PathBuf,
        http: Http,
        role_enabled: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self::with_source(config, models_dir, http, role_enabled, ModelSource::builtin())
    }

    pub fn with_source(
        config: Arc<RwLock<AppConfig>>,
        models_dir: PathBuf,
        http: Http,
        role_enabled: impl Fn() -> bool + Send + Sync + 'static,
        source: ModelSource,
    ) -> Self {
        let state = State {
            status: "idle",
            percent: 0.0,
            detail: String::new(),
            error: String::new(),
            provisioning: false,
            last_attempt: None,
        };
        Self {
            inner: Arc::new(Inner {
                config,
                models_dir,
                role_enabled: Box::new(role_enabled),
                http,
                source,
                state: Mutex::new(state),
                engine: RwLock::new(None),
                inference: Mutex::new(()),
            }),
        }
    }

    fn routed_elsewhere(&self) -> bool {
        !self.inner.config.read().detection.node.trim().is_empty()
    }

    /// Whether this node runs the built-in model itself. Routed to another
    /// node, it never downloads or loads one.
    pub fn enabled(&self) -> bool {
        (self.inner.role_enabled)()
            && self.inner.config.read().detection.enabled
            && !self.routed_elsewhere()
    }

    pub fn ready(&self) -> bool {
        (self.inner.role_enabled)() && self.inner.state.lock().status == "ready"
    }

    pub fn status(&self) -> DetectorStatus {
        let off = |detail: &str| DetectorStatus {
            enabled: false,
            engine: String::new(),
            model: String::new(),
            status: "off".to_string(),
            percent: 0.0,
            detail: detail.to_string(),
            error: String::new(),
            classes: self.inner.source.classes.len(),
        };
        if !(self.inner.role_enabled)() {
            return off("analysis role disabled");
        }
        let (enabled, node) = {
            let config = self.inner.config.read();
            (config.detection.enabled, config.detection.node.trim().to_string())
        };
        if !enabled {
            return off("");
        }
        if !node.is_empty() {
            return DetectorStatus { enabled: true, status: "remote".to_string(), ..off(&node) };
        }
        let state = self.inner.state.lock();
        DetectorStatus {
            enabled: true,
            engine: ENGINE.to_string(),
            model: self.inner.source.name.clone(),
            status: state.status.to_string(),
            percent: state.percent,
            detail: state.detail.clone(),
            error: state.error.clone(),
            classes: self.inner.source.classes.len(),
        }
    }

    /// Start downloading and loading the model in the background, if needed.
    pub fn ensure_ready(&self) {
        if !self.enabled() {
            return;
        }
        {
            let mut state = self.inner.state.lock();
            if matches!(state.status, "ready" | "downloading") || state.provisioning {
                return;
            }
            let now = Instant::now();
            let recently =
                state.last_attempt.is_some_and(|at| now.duration_since(at) < RETRY_BACKOFF);
            if state.status == "error" && recently {
                return;
            }
            state.last_attempt = Some(now);
            state.status = "downloading";
            state.percent = 0.0;
            state.error.clear();
            state.detail = "preparing model".to_string();
            state.provisioning = true;
        }
        let inner = self.inner.clone();
        let spawned = std::thread::Builder::new().name("detector-provision".into()).spawn({
            let inner = inner.clone();
            move || inner.provision()
        });
        if let Err(error) = spawned {
            let mut state = inner.state.lock();
            state.status = "error";
            state.error = error.to_string();
            state.provisioning = false;
        }
    }

    /// Boxes for one frame with the node-wide confidence and class filter.
    /// Empty while disabled, downloading, or on error.
    pub fn detect(&self, image: &RgbImage) -> Vec<Detection> {
        self.detect_with(image, None, None)
    }

    /// Boxes for one frame. `confidence` and `classes` replace the node-wide
    /// settings where given: one camera can be stricter or looser than the
    /// rest.
    pub fn detect_with(
        &self,
        image: &RgbImage,
        confidence: Option<f64>,
        classes: Option<&[String]>,
    ) -> Vec<Detection> {
        let (enabled, confidence, classes) = {
            let config = self.inner.config.read();
            let detection = &config.detection;
            (
                detection.enabled,
                confidence.unwrap_or(detection.confidence),
                classes.map_or_else(|| detection.classes.clone(), <[String]>::to_vec),
            )
        };
        if !enabled {
            return Vec::new();
        }
        self.ensure_ready();
        if self.inner.state.lock().status != "ready" {
            return Vec::new();
        }
        let Some(engine) = self.inner.engine.read().clone() else { return Vec::new() };
        let found = {
            let _one_at_a_time = self.inner.inference.lock();
            engine.detect(image, confidence.max(0.05) as f32)
        };
        let mut found = match found {
            Ok(found) => found,
            Err(error) => {
                tracing::warn!("builtin detection failed: {error}");
                return Vec::new();
            }
        };
        let allowed: Vec<String> =
            classes.iter().map(|c| c.trim().to_lowercase()).filter(|c| !c.is_empty()).collect();
        if !allowed.is_empty() {
            found.retain(|d| allowed.contains(&d.label.to_lowercase()));
        }
        found
    }

    /// Drop the loaded model. Called when detection is switched off or routed
    /// to another node, so an idle detector costs no memory. 1.x kept the
    /// model loaded until restart.
    pub fn release(&self) {
        let mut state = self.inner.state.lock();
        if state.provisioning {
            return;
        }
        if self.inner.engine.write().take().is_some() {
            state.status = "idle";
            state.percent = 0.0;
        }
    }
}

impl Inner {
    fn set(&self, update: impl FnOnce(&mut State)) {
        update(&mut self.state.lock());
    }

    fn provision(&self) {
        let wanted = self.config.read().detection.engine.trim().to_lowercase();
        if wanted == "ultralytics" {
            // 1.x could run an Ultralytics model in-process when its training
            // extra was installed. This build has one engine; say so once
            // rather than refuse to detect.
            tracing::warn!(
                "[detection] engine = \"ultralytics\" is not part of this build; \
                 using the built-in {ENGINE} engine"
            );
        }
        match self.load() {
            Ok(engine) => {
                *self.engine.write() = Some(Arc::new(engine));
                self.set(|state| {
                    state.status = "ready";
                    state.percent = 100.0;
                    state.detail.clear();
                    state.provisioning = false;
                });
                tracing::info!("builtin detector ready ({ENGINE}, {})", self.source.name);
            }
            Err(error) => {
                tracing::warn!("builtin detector provisioning failed: {error}");
                self.set(|state| {
                    state.status = "error";
                    state.error = error;
                    state.detail.clear();
                    state.provisioning = false;
                });
            }
        }
    }

    fn load(&self) -> Result<YoloEngine, String> {
        let weights = self.models_dir.join(&self.source.weights_file);
        self.download(&weights)?;
        self.set(|state| state.detail = "loading model".to_string());
        let bytes = fs::read(&weights).map_err(|error| error.to_string())?;
        // Loading doubles as validation: a file that passes the checksum but
        // cannot be loaded is deleted so the next attempt starts clean.
        YoloEngine::from_darknet(&self.source.cfg, &bytes, &self.source.classes).map_err(|error| {
            let _ = fs::remove_file(&weights);
            format!("downloaded model failed to load: {error}")
        })
    }

    /// Fetch the weights unless a verified copy is already on disk.
    fn download(&self, dest: &Path) -> Result<(), String> {
        if dest.is_file() {
            if sha256_file(dest).is_ok_and(|sum| sum == self.source.sha256) {
                return Ok(());
            }
            // Left by an interrupted download, or not the file we pinned.
            tracing::info!("{} failed its checksum; downloading it again", dest.display());
            let _ = fs::remove_file(dest);
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let mut part = dest.as_os_str().to_owned();
        part.push(".part");
        let part = PathBuf::from(part);
        let mut last_error = String::from("no download source");
        for url in &self.source.urls {
            self.set(|state| {
                state.detail = format!("downloading {}", self.source.label);
                state.percent = 0.0;
            });
            let fetched = self.http.block(self.fetch(url, &part)).and_then(|sum| {
                if sum != self.source.sha256 {
                    return Err("the file does not match its published checksum".to_string());
                }
                fs::rename(&part, dest).map_err(|error| error.to_string())
            });
            match fetched {
                Ok(()) => return Ok(()),
                Err(error) => {
                    tracing::info!(
                        "download of {} from {url} failed ({error}); trying next source",
                        self.source.label
                    );
                    let _ = fs::remove_file(&part);
                    last_error = error;
                }
            }
        }
        Err(format!("could not download {}: {last_error}", self.source.label))
    }

    /// Stream one source to `part`; the SHA-256 of what was written.
    async fn fetch(&self, url: &str, part: &Path) -> Result<String, String> {
        let text = |error: reqwest::Error| error.to_string();
        let request = self.http.downloads.get(url).timeout(DOWNLOAD_TIMEOUT);
        let mut response = request.send().await.map_err(text)?.error_for_status().map_err(text)?;
        let total = response.content_length().unwrap_or(0);
        let mut file = fs::File::create(part).map_err(|error| error.to_string())?;
        let mut hasher = Sha256::new();
        let mut done = 0u64;
        while let Some(chunk) = response.chunk().await.map_err(text)? {
            file.write_all(&chunk).map_err(|error| error.to_string())?;
            hasher.update(&chunk);
            done += chunk.len() as u64;
            if total > 0 {
                let percent = (1000.0 * done as f64 / total as f64).round() / 10.0;
                self.set(|state| state.percent = percent);
            }
        }
        file.sync_all().map_err(|error| error.to_string())?;
        Ok(hex(&hasher.finalize()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::darknet::tests::{tiny_weights, TINY};
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Serve `body` to every request; counts the requests answered.
    fn serve(body: Vec<u8>, status: &'static str) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/model.weights", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                    line.clear();
                }
                counter.fetch_add(1, Ordering::SeqCst);
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        (url, hits)
    }

    struct Fixture {
        _runtime: tokio::runtime::Runtime,
        config: Arc<RwLock<AppConfig>>,
        dir: PathBuf,
        http: Http,
    }

    impl Fixture {
        fn new() -> Self {
            let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
            let dir = std::env::temp_dir().join(format!("tailcam-ai-{}", uuid::Uuid::new_v4()));
            let http = Http::new(runtime.handle().clone());
            Self { _runtime: runtime, config: Arc::default(), dir, http }
        }

        fn detector(&self, urls: Vec<String>, sha256: &str) -> BuiltinDetector {
            let source = ModelSource {
                name: "tiny".to_string(),
                cfg: TINY.to_string(),
                weights_file: "tiny.weights".to_string(),
                urls,
                sha256: sha256.to_string(),
                label: "tiny.weights".to_string(),
                classes: vec!["thing"],
            };
            BuiltinDetector::with_source(
                self.config.clone(),
                self.dir.clone(),
                self.http.clone(),
                || true,
                source,
            )
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn wait_for(detector: &BuiltinDetector, status: &str) -> DetectorStatus {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let now = detector.status();
            if now.status == status {
                return now;
            }
            assert!(Instant::now() < deadline, "still {now:?}, wanted {status}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn frame() -> RgbImage {
        RgbImage { width: 32, height: 24, data: vec![120; 32 * 24 * 3] }
    }

    fn sum(bytes: &[u8]) -> String {
        hex(&Sha256::digest(bytes))
    }

    #[test]
    fn the_first_request_downloads_then_detection_works() {
        let fixture = Fixture::new();
        let weights = tiny_weights();
        let (url, hits) = serve(weights.clone(), "200 OK");
        let detector = fixture.detector(vec![url], &sum(&weights));
        assert_eq!(detector.status().status, "idle");

        // Never blocks: no boxes until the model has landed.
        assert!(detector.detect(&frame()).is_empty());
        let ready = wait_for(&detector, "ready");
        assert_eq!(
            (ready.engine.as_str(), ready.model.as_str(), ready.percent),
            (ENGINE, "tiny", 100.0)
        );
        assert!(detector.ready());
        detector.detect(&frame());
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // A second detector finds the verified file and downloads nothing.
        let again = fixture.detector(vec!["http://127.0.0.1:9/unused".to_string()], &sum(&weights));
        again.ensure_ready();
        wait_for(&again, "ready");
    }

    #[test]
    fn a_download_that_fails_its_checksum_is_never_loaded() {
        let fixture = Fixture::new();
        let weights = tiny_weights();
        let mut tampered = weights.clone();
        tampered[100] ^= 0xff;
        let (bad, bad_hits) = serve(tampered, "200 OK");
        let (good, good_hits) = serve(weights.clone(), "200 OK");
        let detector = fixture.detector(vec![bad, good], &sum(&weights));
        detector.ensure_ready();
        wait_for(&detector, "ready");
        // The mirror was used only because the first source was wrong.
        assert_eq!((bad_hits.load(Ordering::SeqCst), good_hits.load(Ordering::SeqCst)), (1, 1));
    }

    #[test]
    fn failures_are_reported_and_retried_sparingly() {
        let fixture = Fixture::new();
        let (url, hits) = serve(b"gone".to_vec(), "404 Not Found");
        let detector = fixture.detector(vec![url], &sum(&tiny_weights()));
        detector.ensure_ready();
        let failed = wait_for(&detector, "error");
        assert!(failed.error.starts_with("could not download tiny.weights"), "{}", failed.error);
        // Polled again straight away: no second attempt inside the backoff.
        assert!(detector.detect(&frame()).is_empty());
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(detector.status().status, "error");
        assert!(!fixture.dir.join("tiny.weights").exists());
        assert!(!fixture.dir.join("tiny.weights.part").exists());
    }

    #[test]
    fn a_stale_file_on_disk_is_replaced() {
        let fixture = Fixture::new();
        let weights = tiny_weights();
        fs::create_dir_all(&fixture.dir).unwrap();
        fs::write(fixture.dir.join("tiny.weights"), b"half a download").unwrap();
        let (url, hits) = serve(weights.clone(), "200 OK");
        let detector = fixture.detector(vec![url], &sum(&weights));
        detector.ensure_ready();
        wait_for(&detector, "ready");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(fs::read(fixture.dir.join("tiny.weights")).unwrap(), weights);
    }

    #[test]
    fn switched_off_or_routed_away_it_does_nothing() {
        let fixture = Fixture::new();
        let (url, hits) = serve(tiny_weights(), "200 OK");
        let detector = fixture.detector(vec![url], &sum(&tiny_weights()));

        fixture.config.write().detection.enabled = false;
        assert!(detector.detect(&frame()).is_empty());
        assert_eq!(detector.status().status, "off");
        assert!(!detector.enabled());

        {
            let mut config = fixture.config.write();
            config.detection.enabled = true;
            config.detection.node = "bigbox".to_string();
        }
        detector.ensure_ready();
        let status = detector.status();
        assert_eq!((status.status.as_str(), status.detail.as_str()), ("remote", "bigbox"));
        assert!(!detector.enabled());
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn class_filter_and_release() {
        let fixture = Fixture::new();
        let weights = tiny_weights();
        let (url, _) = serve(weights.clone(), "200 OK");
        let detector = fixture.detector(vec![url], &sum(&weights));
        detector.ensure_ready();
        wait_for(&detector, "ready");
        fixture.config.write().detection.classes = vec![" Cat ".to_string()];
        assert!(detector.detect(&frame()).iter().all(|d| d.label == "cat"));

        detector.release();
        assert_eq!(detector.status().status, "idle");
        assert!(!detector.ready());
    }

    #[test]
    fn the_shipped_description_is_the_pinned_one() {
        let source = ModelSource::builtin();
        assert_eq!(
            sum(source.cfg.as_bytes()),
            "f858e3724962eedf3ac44e3b6cb3f0c3d9ed067c306bb831f539c578b924c90e"
        );
        assert_eq!(source.classes.len(), 80);
    }
}
