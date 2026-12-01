//! Route analysis to whichever model should answer.
//!
//! Ported from the routing half of `src/tailcam/training/inference.py`.
//! Priority: the user's own trained or imported model, then Ollama if they
//! enabled it, then a detection node, then the built-in detector. So labels
//! and boxes work out of the box and get better as the user opts into more.
//!
//! Two kinds of model are understood:
//!
//! - **classification**: one label for the whole frame ([`analyze`]).
//! - **detection**: boxes, where and what ([`detect`]). For motion events the
//!   best box is collapsed into a single label, so a detection model also
//!   drives the event log.
//!
//! [`analyze`]: InferenceRouter::analyze
//! [`detect`]: InferenceRouter::detect

use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use tailcam_core::config::AppConfig;
use tailcam_imaging::RgbImage;
use tailcam_store::{ModelRecord, Store};

use crate::analyzer::OllamaAnalyzer;
use crate::detector::BuiltinDetector;
use crate::remote::RemoteDetector;
use crate::{Analysis, Detection};

/// A trained or imported model, loaded and ready to run.
pub trait LocalModel: Send + Sync {
    /// One label for the frame; nothing if inference failed.
    fn analyze(&self, _image: &RgbImage) -> Option<Analysis> {
        None
    }

    /// Boxes for the frame; nothing if inference failed.
    fn detect(&self, _image: &RgbImage) -> Option<Vec<Detection>> {
        None
    }
}

type Model = Arc<dyn LocalModel>;

/// A loaded model, by what it produces.
pub enum Loaded {
    Classifier(Model),
    Detector(Model),
}

/// Loads a registered model. `detect_conf` is the minimum box confidence for
/// detection models.
pub trait ModelLoader: Send + Sync {
    fn load(&self, record: &ModelRecord, detect_conf: f64) -> Option<Loaded>;

    /// Whether the model has weights to load at all. A model whose training
    /// has not finished has none. A loader that can fetch weights the
    /// catalog keeps elsewhere knows of more than the path in the row.
    fn has_weights(&self, record: &ModelRecord) -> bool {
        !record.path.is_empty()
    }
}

/// The loader of a build with no training engine: nothing loads.
pub struct NoLoader;

impl ModelLoader for NoLoader {
    fn load(&self, _record: &ModelRecord, _detect_conf: f64) -> Option<Loaded> {
        None
    }
}

/// What analyzes frames right now, for `/api/ai`.
#[derive(Debug, Clone, PartialEq)]
pub struct Pipeline {
    /// `local`, `ollama`, `remote`, `builtin` or `off`.
    pub mode: &'static str,
    pub model_name: String,
    /// `classification`, `detection` or blank.
    pub task: &'static str,
    /// Why a selected model is not the one running, if it is not.
    pub error: String,
}

#[derive(Default)]
struct Active {
    /// The model id the fields below were resolved for.
    cached_id: Option<i64>,
    classifier: Option<Model>,
    detector: Option<Model>,
    name: String,
    load_error: String,
}

impl Active {
    fn unload(&mut self) {
        self.classifier = None;
        self.detector = None;
        self.cached_id = None;
        self.name.clear();
    }
}

type RemoteSource = Box<dyn Fn() -> Option<Arc<RemoteDetector>> + Send + Sync>;

pub struct InferenceRouter {
    store: Arc<Store>,
    config: Arc<RwLock<AppConfig>>,
    ollama: Arc<OllamaAnalyzer>,
    builtin: BuiltinDetector,
    /// The detection node's client while `[detection] node` routes elsewhere.
    remote: RemoteSource,
    role_enabled: Box<dyn Fn() -> bool + Send + Sync>,
    loader: Box<dyn ModelLoader>,
    active: Mutex<Active>,
}

fn percent(confidence: f64) -> String {
    format!("{:.0}%", confidence * 100.0)
}

fn best(detections: &[Detection]) -> Option<&Detection> {
    // The first of equals, as Python's `max` picks.
    detections.iter().reduce(|best, d| if d.confidence > best.confidence { d } else { best })
}

impl InferenceRouter {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Arc<Store>,
        config: Arc<RwLock<AppConfig>>,
        ollama: Arc<OllamaAnalyzer>,
        builtin: BuiltinDetector,
        remote: impl Fn() -> Option<Arc<RemoteDetector>> + Send + Sync + 'static,
        role_enabled: impl Fn() -> bool + Send + Sync + 'static,
        loader: Box<dyn ModelLoader>,
    ) -> Self {
        Self {
            store,
            config,
            ollama,
            builtin,
            remote: Box::new(remote),
            role_enabled: Box::new(role_enabled),
            loader,
            active: Mutex::default(),
        }
    }

    fn analysis(&self) -> bool {
        (self.role_enabled)()
    }

    fn builtin_enabled(&self) -> bool {
        self.analysis() && self.builtin.enabled()
    }

    /// Load (and remember) the active model. Why a model is *not* running is
    /// recorded so the dashboard can say so instead of silently falling back.
    fn refresh(&self, active: &mut Active) {
        // Status endpoints come through here too. With analysis disabled, an
        // old selection must not be loaded just because someone opened the
        // dashboard.
        if !self.analysis() {
            active.unload();
            active.load_error = "analysis role disabled".to_string();
            return;
        }
        let (model_id, detect_conf) = {
            let config = self.config.read();
            (config.training.active_model_id, config.training.detect_conf)
        };
        if active.cached_id == Some(model_id) {
            return;
        }
        if model_id == 0 {
            active.unload();
            active.cached_id = Some(model_id);
            // 1.x kept showing the last failure after the model was
            // deselected; with nothing selected there is nothing to explain.
            active.load_error.clear();
            return;
        }
        let record = match self.store.get_model(model_id) {
            Ok(Some(record)) => record,
            Ok(None) => {
                active.load_error = format!("active model #{model_id} no longer exists");
                return;
            }
            Err(error) => {
                active.load_error = error.to_string();
                return;
            }
        };
        if !self.loader.has_weights(&record) {
            active.load_error = "this model has no weights yet — train it first".to_string();
            return;
        }
        // A failed load keeps whatever was running before.
        let Some(loaded) = self.loader.load(&record, detect_conf) else {
            active.load_error =
                "model failed to load (is the training engine installed?)".to_string();
            return;
        };
        active.cached_id = Some(model_id);
        (active.classifier, active.detector) = match loaded {
            Loaded::Classifier(model) => (Some(model), None),
            Loaded::Detector(model) => (None, Some(model)),
        };
        active.name = record.name;
        active.load_error.clear();
    }

    /// The loaded classifier and detector; at most one of them is set.
    fn local(&self) -> (Option<Model>, Option<Model>) {
        let mut active = self.active.lock();
        self.refresh(&mut active);
        (active.classifier.clone(), active.detector.clone())
    }

    /// Forget the loaded model.
    pub fn shutdown(&self) {
        self.active.lock().unload();
    }

    /// Whether anything at all labels frames.
    pub fn enabled(&self) -> bool {
        let (classifier, detector) = self.local();
        classifier.is_some()
            || detector.is_some()
            || (self.analysis() && self.ollama.enabled())
            || (self.remote)().is_some()
            || self.builtin_enabled()
    }

    /// Whether something produces boxes for the live overlay: a trained
    /// detection model, a detection node, or the built-in detector.
    pub fn detection_active(&self) -> bool {
        self.local().1.is_some() || (self.remote)().is_some() || self.builtin_enabled()
    }

    /// The overlay badge's status line while the built-in detector is
    /// provisioning itself ("downloading model 42%") or failing.
    pub fn detection_note(&self) -> String {
        if self.local().1.is_some() {
            return String::new();
        }
        if let Some(remote) = (self.remote)() {
            if remote.available() {
                return String::new();
            }
            let error = remote.last_error();
            let why = if error.is_empty() { remote.label().to_string() } else { error };
            return format!("detection node unreachable: {why}");
        }
        if !self.analysis() {
            return String::new();
        }
        let status = self.builtin.status();
        match status.status.as_str() {
            "downloading" => {
                let detail =
                    if status.detail.is_empty() { "downloading model" } else { &status.detail };
                if status.percent == 0.0 {
                    detail.to_string()
                } else {
                    format!("{detail} {:.0}%", status.percent)
                }
            }
            "error" => format!("detector error: {}", status.error),
            _ => String::new(),
        }
    }

    /// The truth about what analyzes frames right now.
    pub fn describe(&self) -> Pipeline {
        let (classifier, detector, name, error) = {
            let mut active = self.active.lock();
            self.refresh(&mut active);
            (
                active.classifier.is_some(),
                active.detector.is_some(),
                active.name.clone(),
                active.load_error.clone(),
            )
        };
        if classifier || detector {
            return Pipeline {
                mode: "local",
                model_name: name,
                task: if detector { "detection" } else { "classification" },
                error: String::new(),
            };
        }
        if self.analysis() && self.ollama.enabled() {
            // A selected local model that failed still explains itself here.
            return Pipeline {
                mode: "ollama",
                model_name: self.ollama.model(),
                task: "classification",
                error,
            };
        }
        if let Some(remote) = (self.remote)() {
            let own = if self.analysis() { error } else { String::new() };
            let error = if !own.is_empty() {
                own
            } else if remote.available() {
                String::new()
            } else {
                remote.last_error()
            };
            return Pipeline {
                mode: "remote",
                model_name: remote.model_name(),
                task: "detection",
                error,
            };
        }
        if self.builtin_enabled() {
            let status = self.builtin.status();
            return Pipeline {
                mode: "builtin",
                model_name: status.model,
                task: "detection",
                error: if error.is_empty() { status.error } else { error },
            };
        }
        Pipeline { mode: "off", model_name: String::new(), task: "", error }
    }

    /// One label for the frame. Blocking; call from a worker thread.
    pub fn analyze(&self, image: &RgbImage) -> Option<Analysis> {
        let (classifier, detector) = self.local();
        if let Some(classifier) = classifier {
            if let Some(result) = classifier.analyze(image) {
                return Some(result);
            }
            // The local model failed mid-run: fall through to the others.
        } else if let Some(found) = detector.and_then(|detector| detector.detect(image)) {
            return Some(match best(&found) {
                Some(top) => Analysis {
                    label: top.label.clone(),
                    description: format!("{} ({})", top.label, percent(top.confidence)),
                    confidence: top.confidence,
                },
                // Ran cleanly and saw nothing.
                None => nothing(),
            });
        }
        if self.analysis() && self.ollama.enabled() {
            return self.ollama.analyze(image);
        }
        // A detection node labels for us; its own full pipeline runs there.
        if let Some(remote) = (self.remote)() {
            if let Some(result) = remote.analyze(image) {
                return Some(result);
            }
        }
        // Zero-config fallback: label motion events with the built-in
        // detector's best box, so event badges work with no setup.
        if self.builtin_enabled() {
            let found = self.builtin.detect(image);
            if let Some(top) = best(&found) {
                let mut others: Vec<&str> = found
                    .iter()
                    .map(|d| d.label.as_str())
                    .filter(|label| *label != top.label)
                    .collect();
                others.sort_unstable();
                others.dedup();
                let extra = if others.is_empty() {
                    String::new()
                } else {
                    format!(" (+ {})", others.join(", "))
                };
                return Some(Analysis {
                    label: top.label.clone(),
                    description: format!("{} ({}){extra}", top.label, percent(top.confidence)),
                    confidence: top.confidence,
                });
            }
            if self.builtin.ready() {
                return Some(nothing());
            }
        }
        None
    }

    /// Where boxes come from right now: `model` (a trained one), `node`
    /// (the detection node), `builtin`, or empty when no source of boxes
    /// exists. The same order `detect_with` tries them in.
    pub fn box_source(&self) -> &'static str {
        if self.local().1.is_some() {
            "model"
        } else if (self.remote)().is_some() {
            "node"
        } else if self.builtin_enabled() {
            "builtin"
        } else {
            ""
        }
    }

    /// Boxes from the active detection model, else the detection node, else
    /// the built-in detector. Nothing only when no box source exists at all,
    /// which the live overlay shows as "detection unavailable".
    pub fn detect(&self, image: &RgbImage) -> Option<Vec<Detection>> {
        self.detect_with(image, &DetectOptions::default())
    }

    /// As [`detect`](Self::detect), narrowed for one camera.
    ///
    /// The built-in detector runs with the camera's own settings. A trained
    /// model or a detection node has already applied its own, so the
    /// camera's are applied to what comes back, and only where the camera
    /// has some: with none, their answer is passed on as it is.
    pub fn detect_with(
        &self,
        image: &RgbImage,
        options: &DetectOptions<'_>,
    ) -> Option<Vec<Detection>> {
        if let Some(detector) = self.local().1 {
            return detector.detect(image).map(|found| options.narrow(found));
        }
        if let Some(remote) = (self.remote)() {
            return Some(options.narrow(remote.detect(image).unwrap_or_default()));
        }
        self.builtin_enabled()
            .then(|| self.builtin.detect_with(image, options.confidence, options.classes))
    }
}

/// One camera's own detection settings; `None` leaves the source's alone.
#[derive(Debug, Clone, Copy, Default)]
pub struct DetectOptions<'a> {
    pub confidence: Option<f64>,
    /// Labels to keep. An empty list keeps every label.
    pub classes: Option<&'a [String]>,
}

impl DetectOptions<'_> {
    fn narrow(&self, mut found: Vec<Detection>) -> Vec<Detection> {
        if let Some(confidence) = self.confidence {
            found.retain(|d| d.confidence >= confidence);
        }
        if let Some(classes) = self.classes.filter(|classes| !classes.is_empty()) {
            found.retain(|d| classes.iter().any(|class| class.eq_ignore_ascii_case(&d.label)));
        }
        found
    }
}

fn nothing() -> Analysis {
    Analysis {
        label: "nothing".to_string(),
        description: "no objects".to_string(),
        confidence: 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::Http;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FixedDetector(Vec<Detection>);

    impl LocalModel for FixedDetector {
        fn detect(&self, _image: &RgbImage) -> Option<Vec<Detection>> {
            Some(self.0.clone())
        }
    }

    struct FixedLoader(Vec<Detection>);

    impl ModelLoader for FixedLoader {
        fn load(&self, _record: &ModelRecord, _detect_conf: f64) -> Option<Loaded> {
            Some(Loaded::Detector(Arc::new(FixedDetector(self.0.clone()))))
        }
    }

    fn found(label: &str, confidence: f64) -> Detection {
        Detection { label: label.to_string(), confidence, cx: 0.5, cy: 0.5, w: 0.2, h: 0.2 }
    }

    struct Fixture {
        _runtime: tokio::runtime::Runtime,
        dir: std::path::PathBuf,
        config: Arc<RwLock<AppConfig>>,
        store: Arc<Store>,
        role: Arc<AtomicBool>,
        http: Http,
    }

    impl Fixture {
        fn new() -> Self {
            let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
            let dir = std::env::temp_dir().join(format!("tailcam-router-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let store = Arc::new(Store::open(dir.join("tailcam.db")).unwrap());
            let http = Http::new(runtime.handle().clone());
            let config: Arc<RwLock<AppConfig>> = Arc::default();
            // Nothing in these tests may reach the network.
            config.write().detection.enabled = false;
            Self {
                _runtime: runtime,
                dir,
                config,
                store,
                role: Arc::new(AtomicBool::new(true)),
                http,
            }
        }

        fn router(&self, loader: Box<dyn ModelLoader>) -> InferenceRouter {
            let role = self.role.clone();
            let builtin = BuiltinDetector::new(
                self.config.clone(),
                self.dir.join("models"),
                self.http.clone(),
                move || role.load(Ordering::SeqCst),
            );
            let role = self.role.clone();
            InferenceRouter::new(
                self.store.clone(),
                self.config.clone(),
                Arc::new(OllamaAnalyzer::new(self.config.clone(), self.http.clone())),
                builtin,
                || None,
                move || role.load(Ordering::SeqCst),
                loader,
            )
        }

        fn add_model(&self, path: &str) -> i64 {
            self.store
                .with_connection(|conn| {
                    conn.execute(
                        "INSERT INTO models (name, kind, path, created_ts, task)
                         VALUES ('Mine', 'byo', ?1, 1.0, 'detection')",
                        [path],
                    )?;
                    Ok(conn.last_insert_rowid())
                })
                .unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn frame() -> RgbImage {
        RgbImage { width: 8, height: 8, data: vec![0; 8 * 8 * 3] }
    }

    #[test]
    fn with_nothing_configured_the_pipeline_is_off() {
        let fixture = Fixture::new();
        let router = fixture.router(Box::new(NoLoader));
        assert_eq!(
            router.describe(),
            Pipeline { mode: "off", model_name: String::new(), task: "", error: String::new() }
        );
        assert!(!router.enabled() && !router.detection_active());
        assert_eq!(router.analyze(&frame()), None);
        assert_eq!(router.detect(&frame()), None);
        assert_eq!(router.detection_note(), "");
    }

    #[test]
    fn the_users_detection_model_wins_and_labels_events() {
        let fixture = Fixture::new();
        let id = fixture.add_model("/models/mine.onnx");
        fixture.config.write().training.active_model_id = id;
        let loader = FixedLoader(vec![found("cup", 0.6), found("cat", 0.875)]);
        let router = fixture.router(Box::new(loader));

        let pipeline = router.describe();
        assert_eq!(
            (pipeline.mode, pipeline.model_name.as_str(), pipeline.task),
            ("local", "Mine", "detection")
        );
        assert!(router.enabled() && router.detection_active());
        assert_eq!(router.detect(&frame()).unwrap().len(), 2);
        let label = router.analyze(&frame()).unwrap();
        assert_eq!((label.label.as_str(), label.description.as_str()), ("cat", "cat (88%)"));

        // Deselected: back to off, with nothing left loaded.
        fixture.config.write().training.active_model_id = 0;
        assert_eq!(router.describe().mode, "off");
    }

    #[test]
    fn a_camera_can_narrow_what_another_source_found() {
        let fixture = Fixture::new();
        fixture.config.write().training.active_model_id = fixture.add_model("/models/mine.onnx");
        let loader = FixedLoader(vec![found("cup", 0.6), found("Cat", 0.875), found("dog", 0.3)]);
        let router = fixture.router(Box::new(loader));
        let labels = |options: DetectOptions<'_>| -> Vec<String> {
            let found = router.detect_with(&frame(), &options).unwrap();
            found.into_iter().map(|d| d.label).collect()
        };
        // With nothing of its own, the model's answer is passed on whole.
        assert_eq!(labels(DetectOptions::default()), ["cup", "Cat", "dog"]);
        assert_eq!(labels(DetectOptions { confidence: Some(0.5), classes: None }), ["cup", "Cat"]);
        let wanted = ["cat".to_string(), "dog".to_string()];
        assert_eq!(
            labels(DetectOptions { confidence: None, classes: Some(&wanted) }),
            ["Cat", "dog"]
        );
        assert_eq!(labels(DetectOptions { confidence: None, classes: Some(&[]) }).len(), 3);
    }

    #[test]
    fn a_detection_model_that_sees_nothing_says_nothing() {
        let fixture = Fixture::new();
        fixture.config.write().training.active_model_id = fixture.add_model("/models/mine.onnx");
        let router = fixture.router(Box::new(FixedLoader(Vec::new())));
        assert_eq!(router.analyze(&frame()), Some(nothing()));
    }

    #[test]
    fn a_model_that_cannot_run_explains_itself() {
        let fixture = Fixture::new();
        let router = fixture.router(Box::new(NoLoader));

        fixture.config.write().training.active_model_id = 41;
        assert_eq!(router.describe().error, "active model #41 no longer exists");

        fixture.config.write().training.active_model_id = fixture.add_model("");
        assert_eq!(router.describe().error, "this model has no weights yet — train it first");

        fixture.config.write().training.active_model_id = fixture.add_model("/models/mine.pt");
        assert_eq!(
            router.describe().error,
            "model failed to load (is the training engine installed?)"
        );

        // With Ollama on, it answers and the failure is still shown.
        fixture.config.write().ai.enabled = true;
        let pipeline = router.describe();
        assert_eq!((pipeline.mode, pipeline.task), ("ollama", "classification"));
        assert!(pipeline.error.starts_with("model failed to load"));
    }

    #[test]
    fn without_the_analysis_role_nothing_is_loaded() {
        let fixture = Fixture::new();
        fixture.config.write().training.active_model_id = fixture.add_model("/models/mine.onnx");
        fixture.config.write().ai.enabled = true;
        let router = fixture.router(Box::new(FixedLoader(vec![found("cat", 0.9)])));
        assert_eq!(router.describe().mode, "local");

        fixture.role.store(false, Ordering::SeqCst);
        let pipeline = router.describe();
        assert_eq!((pipeline.mode, pipeline.error.as_str()), ("off", "analysis role disabled"));
        assert!(!router.enabled());
        assert_eq!(router.detect(&frame()), None);
    }

    #[test]
    fn percentages_round_like_python() {
        assert_eq!(percent(0.875), "88%");
        assert_eq!(percent(0.5), "50%");
        assert_eq!(percent(0.004), "0%");
    }
}
