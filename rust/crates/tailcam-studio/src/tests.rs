//! The two services end to end, on a node with one test camera and stand-ins
//! for everything the Python add-on will provide: an engine that "trains",
//! vision models that answer from a script, and a Label Studio that keeps
//! what it is sent.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use serde_json::{json, Map, Value};
use tailcam_ai::addon::{
    BackendInfo, Checkpoint, CompletedTask, EngineInfo, FinetuneInfo, FinetuneJob, Finetuner,
    LabelStudio, LabelStudioError, LabelStudioProject, LabelStudioSettings, Labeler, OnEpoch,
    ShouldStop, TrainJob, Trained, TrainingEngine, VisionModels, Vlm, ENGINE_NOT_INSTALLED,
};
use tailcam_ai::annotations::FrameAnnotation;
use tailcam_ai::{
    BuiltinDetector, Detection, Http, NoEngine, NoLabelStudio, NoLoader, NoVisionModels,
    OllamaAnalyzer,
};
use tailcam_capture::{enumerate, CameraDescriptor, CameraManager, Frame};
use tailcam_core::config::AppConfig;
use tailcam_core::paths::Paths;
use tailcam_imaging::{jpeg, RgbImage, StreamTransform};
use tailcam_storage::locations::Registration;
use tailcam_storage::models::ArtifactState;
use tailcam_storage::{ArtifactFilter, StorageService};
use tailcam_store::{NewAnnotation, NewSample, RunRecord, SampleRecord, Store};

use crate::backends::{list_finetune_backends, list_labeling_backends, BackendSources};
use crate::training::{RunNotifier, BASE_MODEL_NAME, SAMPLE_QUALITY};
use crate::{ActiveLearningService, Roles, StudioError, TrainingService};

const CAMERA: &str = "/dev/video9";
/// Generous: these wait on real threads, and CI machines are slow.
const PATIENCE: Duration = Duration::from_secs(60);

fn wait_for<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What the notifier was told: run, status, model.
type Notices = Arc<Mutex<Vec<(i64, String, Option<i64>)>>>;

struct Node {
    _runtime: tokio::runtime::Runtime,
    dir: PathBuf,
    paths: Arc<Paths>,
    config: Arc<RwLock<AppConfig>>,
    store: Arc<Store>,
    storage: Arc<StorageService>,
    manager: Arc<CameraManager>,
    analyzer: Arc<OllamaAnalyzer>,
    detector: BuiltinDetector,
    notices: Notices,
}

impl Node {
    fn new() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let dir = std::env::temp_dir().join(format!("tailcam-studio-{}", uuid::Uuid::new_v4()));
        let paths = Arc::new(Paths::at(dir.join("config"), dir.join("data")));
        paths.ensure_dirs().unwrap();
        let mut config = AppConfig::defaults(paths.config_file());
        // Nothing in these tests may reach the network.
        config.detection.enabled = false;
        config.ai.enabled = false;
        let config = Arc::new(RwLock::new(config));
        let store = Arc::new(Store::open(paths.database_file()).unwrap());
        let node_id = store.node_id().unwrap();
        let storage =
            Arc::new(StorageService::new(config.clone(), &store, &node_id, None).unwrap());
        let camera = CameraDescriptor {
            id: CAMERA.to_string(),
            name: "Test pattern".to_string(),
            backend: "synthetic".to_string(),
        };
        let manager = Arc::new(CameraManager::with_sources(
            store.clone(),
            true,
            Arc::new(move || vec![camera.clone()]),
            Arc::new(|descriptor, props| enumerate::create_source(descriptor, props)),
        ));
        manager.discover(&[]);
        manager.start_all();
        wait_for("the camera's first frame", || {
            manager.get_buffer(CAMERA)?.await_latest(None, Duration::from_millis(200))
        });
        let http = Http::new(runtime.handle().clone());
        let analyzer = Arc::new(OllamaAnalyzer::new(config.clone(), http.clone()));
        let detector =
            BuiltinDetector::new(config.clone(), paths.models_dir().join("builtin"), http, || true);
        Self {
            _runtime: runtime,
            dir,
            paths,
            config,
            store,
            storage,
            manager,
            analyzer,
            detector,
            notices: Notices::default(),
        }
    }

    fn training(&self, engine: Arc<dyn TrainingEngine>, roles: Roles) -> Arc<TrainingService> {
        let notices = self.notices.clone();
        let notifier: RunNotifier = Arc::new(move |notice| {
            notices.lock().push((notice.run_id, notice.status.to_string(), notice.model_id));
        });
        Arc::new(TrainingService::new(
            self.manager.clone(),
            self.store.clone(),
            self.config.clone(),
            self.paths.clone(),
            self.analyzer.clone(),
            "node-a",
            Some(notifier),
            self.storage.clone(),
            engine,
            roles,
        ))
    }

    fn active(
        &self,
        training: &Arc<TrainingService>,
        vision: Arc<dyn VisionModels>,
        label_studio: Arc<dyn LabelStudio>,
        roles: Roles,
    ) -> Arc<ActiveLearningService> {
        let sources = BackendSources {
            store: self.store.clone(),
            config: self.config.clone(),
            detector: self.detector.clone(),
            analyzer: self.analyzer.clone(),
            storage: self.storage.clone(),
            vision,
            loader: Arc::new(NoLoader),
            roles,
        };
        Arc::new(ActiveLearningService::new(
            self.manager.clone(),
            training.clone(),
            sources,
            label_studio,
        ))
    }

    /// A sample whose image is a real JPEG of the given size.
    fn sample(&self, dataset_id: i64, name: &str, label: Option<&str>, size: (u32, u32)) -> i64 {
        let frames = self.paths.datasets_dir().join(dataset_id.to_string()).join("frames");
        std::fs::create_dir_all(&frames).unwrap();
        let path = frames.join(format!("{name}.jpg"));
        std::fs::write(&path, jpeg::encode(&RgbImage::new(size.0, size.1), 80).unwrap()).unwrap();
        self.store
            .add_sample(&NewSample {
                dataset_id,
                path: path.display().to_string(),
                thumb: None,
                label: label.map(str::to_string),
                source: "collect".to_string(),
                camera_id: CAMERA.to_string(),
                host: "node-a".to_string(),
                created_ts: tailcam_store::now(),
                confidence: None,
            })
            .unwrap()
    }

    fn boxes(&self, sample_id: i64, labels: &[&str]) {
        let boxes: Vec<NewAnnotation> =
            labels.iter().map(|label| new_box(label, 0.5, 0.5, 0.25, 0.5)).collect();
        self.store.replace_annotations(sample_id, &boxes).unwrap();
    }

    fn finished_run(&self, run_id: i64) -> RunRecord {
        wait_for("the run to end", || {
            let run = self.store.get_run(run_id).unwrap().unwrap();
            matches!(run.status.as_str(), "complete" | "error" | "stopped").then_some(run)
        })
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.manager.stop_all();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const ALL_ROLES: Roles = Roles { training: true, analysis: true };

fn new_box(label: &str, cx: f64, cy: f64, w: f64, h: f64) -> NewAnnotation {
    NewAnnotation { label: label.to_string(), cx, cy, w, h, created_ts: 0.0 }
}

fn found(label: &str, confidence: f64) -> Detection {
    Detection { label: label.to_string(), confidence, cx: 0.5, cy: 0.5, w: 0.2, h: 0.4 }
}

// -- stand-ins for the add-on --------------------------------------------------

/// An engine that reports its epochs and leaves a weights file behind. With
/// `hold`, it then waits to be told to stop, as a long run would.
#[derive(Default)]
struct FakeEngine {
    hold: bool,
    jobs: Mutex<Vec<TrainJob>>,
}

impl TrainingEngine for FakeEngine {
    fn info(&self) -> EngineInfo {
        EngineInfo {
            available: true,
            framework: "ultralytics".to_string(),
            version: Some("8.3.0".to_string()),
            device: "cpu".to_string(),
        }
    }

    fn device(&self) -> String {
        "cpu".to_string()
    }

    fn train(
        &self,
        job: &TrainJob,
        on_epoch: OnEpoch<'_>,
        should_stop: ShouldStop<'_>,
    ) -> Result<Trained, String> {
        self.jobs.lock().push(job.clone());
        // The dataset must be laid out before the engine is asked to train.
        let ready = if job.task == "detection" {
            job.data_dir.join("data.yaml").is_file()
        } else {
            job.data_dir.join("train").is_dir()
        };
        if !ready {
            return Err("the dataset was not exported".to_string());
        }
        for epoch in 1..=job.epochs {
            if should_stop() {
                break;
            }
            on_epoch(epoch)?;
        }
        let deadline = Instant::now() + PATIENCE;
        while self.hold && !should_stop() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let weights = job.project_dir.join("train").join("weights");
        std::fs::create_dir_all(&weights).map_err(|error| error.to_string())?;
        std::fs::write(weights.join("best.pt"), b"weights").map_err(|error| error.to_string())?;
        let mut metrics = Map::new();
        metrics.insert("map50".to_string(), json!(0.5));
        Ok(Trained { model_path: weights.join("best.pt"), metrics })
    }
}

/// What each frame "contains", in order; nothing once the script runs out.
type Script = Arc<Mutex<VecDeque<Option<Vec<Detection>>>>>;

struct ScriptedLabeler {
    model: Vlm,
    script: Script,
}

impl Labeler for ScriptedLabeler {
    fn info(&self) -> BackendInfo {
        BackendInfo {
            id: self.model.id().to_string(),
            name: self.model.name().to_string(),
            kind: "vlm",
            available: true,
            detail: "ready (loads on first frame)".to_string(),
            boxes: true,
        }
    }

    fn predict(&self, _image: &RgbImage) -> Option<Vec<Detection>> {
        self.script.lock().pop_front().flatten()
    }
}

struct FakeFinetuner {
    model: Vlm,
    jobs: Arc<Mutex<Vec<FinetuneJob>>>,
}

impl Finetuner for FakeFinetuner {
    fn info(&self) -> FinetuneInfo {
        FinetuneInfo {
            id: self.model.id().to_string(),
            name: self.model.name().to_string(),
            available: true,
            detail: "ready · CUDA GPU".to_string(),
        }
    }

    fn finetune(
        &self,
        job: &FinetuneJob,
        on_epoch: OnEpoch<'_>,
        _should_stop: ShouldStop<'_>,
    ) -> Result<Trained, String> {
        self.jobs.lock().push(job.clone());
        for epoch in 1..=job.epochs {
            on_epoch(epoch)?;
        }
        std::fs::create_dir_all(&job.out_dir).map_err(|error| error.to_string())?;
        let mut metrics = Map::new();
        metrics.insert("loss".to_string(), json!(0.25));
        Ok(Trained { model_path: job.out_dir.clone(), metrics })
    }
}

#[derive(Default)]
struct FakeVision {
    script: Script,
    finetunes: Arc<Mutex<Vec<FinetuneJob>>>,
    checkpoints: Mutex<Vec<Option<Checkpoint>>>,
}

impl VisionModels for FakeVision {
    fn labeler(&self, model: Vlm, checkpoint: Option<&Checkpoint>) -> Box<dyn Labeler> {
        self.checkpoints.lock().push(checkpoint.cloned());
        Box::new(ScriptedLabeler { model, script: self.script.clone() })
    }

    fn finetuner(&self, model: Vlm) -> Box<dyn Finetuner> {
        Box::new(FakeFinetuner { model, jobs: self.finetunes.clone() })
    }
}

/// A Label Studio that keeps what it is sent and hands back what it is told.
#[derive(Default)]
struct FakeLabelStudio {
    labels: Mutex<Vec<String>>,
    submitted: Mutex<Vec<(i64, Value)>>,
    completed: Mutex<Vec<CompletedTask>>,
}

impl LabelStudio for FakeLabelStudio {
    fn sdk_installed(&self) -> bool {
        true
    }

    fn check_connection(&self, _: &LabelStudioSettings) -> Result<(), LabelStudioError> {
        Ok(())
    }

    fn list_projects(
        &self,
        _: &LabelStudioSettings,
    ) -> Result<Vec<LabelStudioProject>, LabelStudioError> {
        Ok(Vec::new())
    }

    fn ensure_project(
        &self,
        settings: &LabelStudioSettings,
        labels: &[String],
    ) -> Result<i64, LabelStudioError> {
        settings.connection()?;
        *self.labels.lock() = labels.to_vec();
        Ok(41)
    }

    fn submit_frame(
        &self,
        _: &LabelStudioSettings,
        project_id: i64,
        task: &Value,
    ) -> Result<i64, LabelStudioError> {
        let mut submitted = self.submitted.lock();
        submitted.push((project_id, task.clone()));
        Ok(99 + submitted.len() as i64)
    }

    fn pull_completed(
        &self,
        _: &LabelStudioSettings,
        _project_id: i64,
    ) -> Result<Vec<CompletedTask>, LabelStudioError> {
        Ok(self.completed.lock().clone())
    }
}

fn message(error: StudioError) -> String {
    error.to_string()
}

// -- the training service --------------------------------------------------------

#[test]
fn collection_fills_the_active_dataset_from_the_cameras() {
    let node = Node::new();
    let training = node.training(Arc::new(NoEngine), ALL_ROLES);
    training.startup().unwrap();
    // Starting seeds the base model, once.
    training.startup().unwrap();
    let models = node.store.list_models().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!((models[0].name.as_str(), models[0].kind.as_str()), (BASE_MODEL_NAME, "base"));
    assert_eq!(models[0].base_model, "yolo11n-cls.pt");

    let dataset = training.create_dataset("  Yard  ", "note", "classification").unwrap();
    assert_eq!(dataset.name, "Yard");
    node.config.write().training.collect_interval_seconds = 2.0;
    assert_eq!(node.config.read().training.active_dataset_id, dataset.id);
    assert!(!training.is_collecting());
    training.start_collection().unwrap();
    training.start_collection().unwrap(); // already running: nothing more
    assert!(training.is_collecting());
    let sample = wait_for("a collected sample", || {
        node.store.list_samples(dataset.id, None, 10, 0).unwrap().into_iter().next()
    });
    training.stop_collection();
    assert!(!training.is_collecting());
    assert!(training.collected_this_session() >= 1);

    assert_eq!((sample.source.as_str(), sample.camera_id.as_str()), ("collect", CAMERA));
    assert_eq!((sample.host.as_str(), sample.label, sample.confidence), ("node-a", None, None));
    let frames = node.paths.datasets_dir().join(dataset.id.to_string()).join("frames");
    let path = PathBuf::from(&sample.path);
    assert_eq!(path.parent(), Some(frames.as_path()));
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    // <safe camera id>_<YYYYmmdd-HHMMSS-mmm>.jpg
    assert!(name.starts_with("dev_video9_") && name.ends_with(".jpg"), "{name}");
    assert_eq!(name.len(), "dev_video9_".len() + 19 + 4, "{name}");
    let image = jpeg::dimensions(&std::fs::read(&path).unwrap()).unwrap();
    let thumb = PathBuf::from(sample.thumb.unwrap());
    let thumbs = node.paths.datasets_dir().join(dataset.id.to_string()).join("thumbs");
    assert_eq!(thumb, thumbs.join(&name));
    let small = jpeg::dimensions(&std::fs::read(&thumb).unwrap()).unwrap();
    assert_eq!(small, (240, (image.1 * 240 / image.0).max(1)));
}

/// Leave the test camera alone until capture has stopped publishing, and
/// return the frame that leaves in its buffer. Every frame of the test
/// pattern differs from the ones before it.
fn left_idle(node: &Node) -> Arc<Frame> {
    let buffer = node.manager.get_buffer(CAMERA).unwrap();
    let mut last = buffer.latest().unwrap();
    let mut since = Instant::now();
    wait_for("the camera to go idle", || {
        let now = buffer.latest().unwrap();
        if now.seq != last.seq {
            (last, since) = (now, Instant::now());
        }
        (since.elapsed() > Duration::from_millis(500)).then_some(())
    });
    last
}

/// Whether a sample is a picture taken after `asked`, and not the frame an
/// idle camera left behind.
fn assert_fresh(sample: &SampleRecord, asked: f64, left_behind: &Frame) {
    let old = left_behind.jpeg(&StreamTransform::default(), SAMPLE_QUALITY, true).unwrap();
    assert!(std::fs::read(&sample.path).unwrap() != old, "the sample is the old frame");
    assert!(sample.created_ts > asked, "{} is before {asked}", sample.created_ts);
}

#[test]
fn a_collected_sample_is_captured_after_collection_asks() {
    let node = Node::new();
    let training = node.training(Arc::new(NoEngine), ALL_ROLES);
    let dataset = training.create_dataset("Yard", "", "classification").unwrap();
    let left_behind = left_idle(&node);
    let asked = tailcam_store::now();
    training.start_collection().unwrap();
    let sample = wait_for("a collected sample", || {
        node.store.list_samples(dataset.id, None, 10, 0).unwrap().pop()
    });
    training.stop_collection();
    assert_fresh(&sample, asked, &left_behind);
}

#[test]
fn an_active_learning_sample_is_captured_after_the_session_asks() {
    let node = Node::new();
    let training = node.training(Arc::new(NoEngine), ALL_ROLES);
    let vision = Arc::new(FakeVision::default());
    let active =
        node.active(&training, vision.clone(), Arc::new(FakeLabelStudio::default()), ALL_ROLES);
    configure(&node, |config| {
        config.active_learning.labeling_model = "florence2".to_string();
    });
    *vision.script.lock() = VecDeque::from([Some(vec![found("cat", 0.9)])]);
    let left_behind = left_idle(&node);
    let asked = tailcam_store::now();
    active.start().unwrap();
    let sample = wait_for("a labeled sample", || {
        let dataset = node.store.list_datasets().unwrap().pop()?;
        node.store.list_samples(dataset.id, None, 10, 0).unwrap().pop()
    });
    active.stop();
    assert_fresh(&sample, asked, &left_behind);
}

#[test]
fn datasets_samples_and_boxes() {
    let node = Node::new();
    let training = node.training(Arc::new(NoEngine), ALL_ROLES);
    let first = training.create_dataset("   ", "", "nope").unwrap();
    assert_eq!((first.name.as_str(), first.task.as_str()), ("Dataset", "classification"));
    let second = training.create_dataset("Boxes", "", "detection").unwrap();
    assert_eq!(node.config.read().training.active_dataset_id, first.id);
    let frames = node.paths.datasets_dir().join(second.id.to_string()).join("frames");
    assert!(frames.is_dir());

    let sample = node.sample(second.id, "one", None, (64, 48));
    let relabelled = training.relabel_sample(sample, Some("cat")).unwrap().unwrap();
    assert_eq!(relabelled.label.as_deref(), Some("cat"));
    assert!(training.relabel_sample(999, Some("cat")).unwrap().is_none());
    let refused = training.relabel_sample(sample, Some("../etc")).unwrap_err();
    assert_eq!(message(refused), "Class labels must be safe names of at most 64 characters");

    // Boxes are trimmed and clamped once more, and the useless ones dropped.
    let stored = training
        .set_annotations(
            sample,
            &[
                new_box("  cat  ", 1.5, -0.5, 0.25, 2.0),
                new_box("   ", 0.5, 0.5, 0.25, 0.5),
                new_box("flat", 0.5, 0.5, 0.0, 0.5),
            ],
        )
        .unwrap()
        .unwrap();
    assert_eq!(stored.len(), 1);
    let kept = &stored[0];
    assert_eq!(kept.label, "cat");
    assert_eq!((kept.cx, kept.cy, kept.w, kept.h), (1.0, 0.0, 0.25, 1.0));
    assert!(training.set_annotations(999, &[]).unwrap().is_none());

    // Deleting removes the files; deleting the active dataset passes the
    // role to the newest one left, or to none.
    let path = node.store.get_sample(sample).unwrap().unwrap().path;
    assert!(training.delete_sample(sample).unwrap());
    assert!(!Path::new(&path).exists());
    assert!(!training.delete_sample(sample).unwrap());
    node.sample(first.id, "two", None, (64, 48));
    assert!(training.delete_dataset(first.id).unwrap());
    assert!(!node.paths.datasets_dir().join(first.id.to_string()).exists());
    assert_eq!(node.store.total_sample_count().unwrap(), 0);
    assert_eq!(node.config.read().training.active_dataset_id, second.id);
    assert!(training.delete_dataset(second.id).unwrap());
    assert_eq!(node.config.read().training.active_dataset_id, 0);
    assert!(!training.delete_dataset(second.id).unwrap());
}

#[test]
fn motion_events_are_imported_once() {
    let node = Node::new();
    let training = node.training(Arc::new(NoEngine), ALL_ROLES);
    let dataset = training.create_dataset("Events", "", "detection").unwrap();
    let thumbs = node.dir.join("thumbs");
    std::fs::create_dir_all(&thumbs).unwrap();
    let start = 1_790_000_000.25;
    let with_frame = node.store.add_motion_event(CAMERA, start, 0.4).unwrap();
    let frame = thumbs.join("event.jpg");
    std::fs::write(&frame, b"jpeg").unwrap();
    node.store.set_event_thumb(with_frame, &frame.display().to_string()).unwrap();
    node.store.set_event_analysis(with_frame, "person", Some("at the door"), Some(0.9)).unwrap();
    // An event with no frame, and one whose frame is gone.
    node.store.add_motion_event(CAMERA, start + 1.0, 0.4).unwrap();
    let gone = node.store.add_motion_event(CAMERA, start + 2.0, 0.4).unwrap();
    node.store.set_event_thumb(gone, &thumbs.join("gone.jpg").display().to_string()).unwrap();

    assert_eq!(training.import_from_events(dataset.id, 1000).unwrap(), 1);
    assert_eq!(training.import_from_events(dataset.id, 1000).unwrap(), 0);
    assert_eq!(training.import_from_events(999, 1000).unwrap(), 0);
    let samples = node.store.list_samples(dataset.id, None, 10, 0).unwrap();
    assert_eq!(samples.len(), 1);
    let sample = &samples[0];
    assert_eq!((sample.source.as_str(), sample.label.as_deref()), ("motion", Some("person")));
    assert_eq!((sample.created_ts, sample.confidence), (start, Some(0.9)));
    // The event's small frame is the sample, and its own thumbnail.
    assert_eq!(sample.thumb.as_deref(), Some(sample.path.as_str()));
    let name = Path::new(&sample.path).file_name().unwrap().to_string_lossy().into_owned();
    assert!(name.starts_with("evt_dev_video9_") && name.ends_with("-250.jpg"), "{name}");
    assert_eq!(std::fs::read(&sample.path).unwrap(), b"jpeg");
}

#[test]
fn the_model_registry() {
    let node = Node::new();
    let training = node.training(Arc::new(NoEngine), ALL_ROLES);
    training.startup().unwrap();
    let base = node.store.list_models().unwrap()[0].id;
    let weights = node.dir.join("mine.pt");
    std::fs::write(&weights, b"weights").unwrap();
    let place = weights.display().to_string();
    assert!(training.register_byo("x", "/nope/model.pt", "detection").unwrap().is_none());
    let unnamed = training.register_byo("   ", &place, "segmentation").unwrap().unwrap();
    assert_eq!((unnamed.name.as_str(), unnamed.task.as_str()), ("mine", "classification"));
    assert_eq!((unnamed.kind.as_str(), unnamed.path.as_str()), ("byo", place.as_str()));
    let named = training.register_byo(" Mine ", &place, "detection").unwrap().unwrap();
    assert_eq!((named.name.as_str(), named.task.as_str()), ("Mine", "detection"));

    training.activate_model(Some(named.id)).unwrap();
    assert_eq!(node.store.active_model().unwrap().unwrap().id, named.id);
    assert_eq!(node.config.read().training.active_model_id, named.id);
    // Deleting the active model deselects it, and leaves the user's file.
    assert!(training.delete_model(named.id).unwrap());
    assert_eq!(node.config.read().training.active_model_id, 0);
    assert!(weights.is_file());
    training.activate_model(Some(unnamed.id)).unwrap();
    training.activate_model(None).unwrap();
    assert!(node.store.active_model().unwrap().is_none());
    assert_eq!(node.config.read().training.active_model_id, 0);
    // The base entry stays, and so does a model that is not there.
    assert!(!training.delete_model(base).unwrap());
    assert!(!training.delete_model(999).unwrap());

    // The listings of a node with no add-on, as 1.x gives them.
    let sources =
        node.active(&training, Arc::new(NoVisionModels), Arc::new(NoLabelStudio), ALL_ROLES);
    let offered: Vec<(String, bool, String)> = list_labeling_backends(sources.sources())
        .unwrap()
        .into_iter()
        .map(|info| (info.id, info.available, info.detail))
        .collect();
    let missing = |hint: &str| (false, hint.to_string());
    let florence = missing(
        "install torch, transformers, timm, einops \u{2014} pip install 'tailcam[florence2]'",
    );
    let qwen = missing(
        "install torch, transformers, qwen-vl-utils \u{2014} pip install 'tailcam[qwen-vl]'",
    );
    assert_eq!(
        offered,
        [
            ("builtin".to_string(), true, "off".to_string()),
            ("ollama".to_string(), false, "enable AI analysis and start Ollama first".to_string()),
            ("florence2".to_string(), florence.0, florence.1),
            ("qwen2.5-vl".to_string(), qwen.0, qwen.1),
        ]
    );
    let targets = list_finetune_backends(&NoEngine, &NoVisionModels);
    assert_eq!(targets[0].name, "TailCam YOLO (Ultralytics)");
    assert_eq!(targets[0].detail, "install the training engine: pip install 'tailcam[training]'");
    let ready = list_finetune_backends(&FakeEngine::default(), &NoVisionModels);
    assert_eq!((ready[0].available, ready[0].detail.as_str()), (true, "ready \u{b7} device: cpu"));
}

#[test]
fn work_is_refused_without_its_role() {
    let node = Node::new();
    let roles = Roles { training: false, analysis: false };
    let training = node.training(Arc::new(NoEngine), roles);
    let disabled = |error: StudioError| match error {
        StudioError::RoleDisabled(disabled) => disabled.role,
        other => panic!("{other}"),
    };
    assert_eq!(disabled(training.startup().unwrap_err()), "training");
    assert_eq!(disabled(training.create_dataset("x", "", "").unwrap_err()), "training");
    assert_eq!(disabled(training.delete_dataset(1).unwrap_err()), "training");
    assert_eq!(disabled(training.delete_sample(1).unwrap_err()), "training");
    assert_eq!(disabled(training.delete_model(1).unwrap_err()), "training");
    assert_eq!(disabled(training.train(1, None, None, None).unwrap_err()), "training");
    assert_eq!(disabled(training.register_byo("x", "/x", "").unwrap_err()), "analysis");
    assert_eq!(disabled(training.activate_model(None).unwrap_err()), "analysis");
    let active = node.active(&training, Arc::new(NoVisionModels), Arc::new(NoLabelStudio), roles);
    assert_eq!(disabled(active.start().unwrap_err()), "training");
    assert_eq!(disabled(active.sync().unwrap_err()), "training");
    assert_eq!(disabled(active.train(None).unwrap_err()), "training");
    // Training alone is not enough to label frames.
    let roles = Roles { training: true, analysis: false };
    let training = node.training(Arc::new(NoEngine), roles);
    let active = node.active(&training, Arc::new(NoVisionModels), Arc::new(NoLabelStudio), roles);
    assert_eq!(disabled(active.start().unwrap_err()), "analysis");
}

#[test]
fn without_an_engine_a_run_ends_with_what_to_install() {
    let node = Node::new();
    let training = node.training(Arc::new(NoEngine), ALL_ROLES);
    let dataset = training.create_dataset("Boxes", "", "detection").unwrap();
    assert!(training.train(999, None, None, None).unwrap().is_none());
    let queued = training.train(dataset.id, None, Some(4), None).unwrap().unwrap();
    assert_eq!((queued.base_model.as_str(), queued.epochs), ("yolo11n.pt", 4));
    assert_eq!(queued.params_json, r#"{"epochs": 4, "image_size": 640, "task": "detection"}"#);
    let run = node.finished_run(queued.id);
    assert_eq!((run.status.as_str(), run.log.as_str()), ("error", ENGINE_NOT_INSTALLED));
    assert!(run.started_ts.is_none() && run.ended_ts.is_some());
    // Nobody is told about a run that never started, and nothing is written.
    assert!(node.notices.lock().is_empty());
    assert!(!node.paths.models_dir().join(format!("run-{}", run.id)).exists());
    wait_for("the run to be forgotten", || (!training.stop_run(run.id)).then_some(()));
}

#[test]
fn a_run_exports_trains_registers_the_model_and_says_so() {
    let node = Node::new();
    let engine = Arc::new(FakeEngine::default());
    let training = node.training(engine.clone(), ALL_ROLES);
    let dataset = training.create_dataset("Boxes", "", "detection").unwrap();
    for (index, labels) in [&["cat"][..], &["dog", "cat"], &["dog"]].into_iter().enumerate() {
        let sample = node.sample(dataset.id, &format!("frame{index}"), None, (64, 48));
        node.boxes(sample, labels);
    }
    let queued = training.train(dataset.id, Some(""), Some(0), Some(320)).unwrap().unwrap();
    let run = node.finished_run(queued.id);
    assert_eq!(run.status, "complete", "{}", run.log);
    // Blank and zero arguments took their values from the settings.
    assert_eq!((run.base_model.as_str(), run.epochs, run.epoch), ("yolo11n.pt", 30, 30));
    assert_eq!(run.params_json, r#"{"epochs": 30, "image_size": 320, "task": "detection"}"#);
    assert_eq!(run.log, "2 train / 1 val \u{b7} classes: cat, dog");
    assert_eq!(run.metrics_json, r#"{"map50": 0.5}"#);
    assert!(run.started_ts.is_some() && run.ended_ts.is_some());

    let run_dir = node.paths.models_dir().join(format!("run-{}", run.id));
    let job = engine.jobs.lock()[0].clone();
    assert_eq!((job.data_dir, job.project_dir), (run_dir.join("dataset"), run_dir.clone()));
    assert_eq!((job.task.as_str(), job.image_size, job.offline), ("detection", 320, false));
    let model = node.store.get_model(run.model_id.unwrap()).unwrap().unwrap();
    assert_eq!((model.kind.as_str(), model.task.as_str()), ("trained", "detection"));
    assert_eq!(PathBuf::from(&model.path), run_dir.join("train").join("weights").join("best.pt"));
    assert_eq!(
        (model.classes_json.as_str(), model.base_model.as_str()),
        (r#"["cat", "dog"]"#, "yolo11n.pt")
    );
    assert_eq!(model.metrics_json, r#"{"map50": 0.5}"#);
    assert!(model.name.starts_with("Trained 20") && model.name.len() == "Trained ".len() + 16);
    wait_for("the notice", || (!node.notices.lock().is_empty()).then_some(()));
    assert_eq!(*node.notices.lock(), [(run.id, "complete".to_string(), run.model_id)]);

    // Weights this node made go with the registry entry.
    assert!(training.delete_model(model.id).unwrap());
    assert!(!run_dir.join("train").join("weights").exists());
}

#[test]
fn one_run_at_a_time_and_a_run_can_be_stopped() {
    let node = Node::new();
    let training =
        node.training(Arc::new(FakeEngine { hold: true, ..FakeEngine::default() }), ALL_ROLES);
    let dataset = training.create_dataset("Boxes", "", "detection").unwrap();
    let sample = node.sample(dataset.id, "frame", None, (64, 48));
    node.boxes(sample, &["cat"]);
    let first = training.train(dataset.id, None, Some(2), None).unwrap().unwrap();
    assert!(training.has_active_run().unwrap());
    let refused = training.train(dataset.id, None, None, None).unwrap_err();
    assert!(matches!(refused, StudioError::Unavailable(_)));
    assert_eq!(
        message(refused),
        "a training run is already in progress \u{2014} stop it or wait for it to finish"
    );
    wait_for("the last epoch", || {
        (node.store.get_run(first.id).unwrap().unwrap().epoch == 2).then_some(())
    });
    assert_eq!(node.store.get_run(first.id).unwrap().unwrap().status, "training");
    assert!(training.stop_run(first.id));
    let run = node.finished_run(first.id);
    assert_eq!((run.status.as_str(), run.model_id), ("stopped", None));
    assert!(run.ended_ts.is_some());
    wait_for("the run to be forgotten", || (!training.stop_run(first.id)).then_some(()));
    assert!(!training.has_active_run().unwrap());
    // A stopped run registers no model and tells nobody.
    assert!(node.store.list_models().unwrap().is_empty());
    assert!(node.notices.lock().is_empty());
}

#[test]
fn a_dataset_that_cannot_be_exported_fails_the_run() {
    let node = Node::new();
    let training = node.training(Arc::new(FakeEngine::default()), ALL_ROLES);
    let dataset = training.create_dataset("Labels", "", "classification").unwrap();
    node.sample(dataset.id, "a", Some("cat"), (64, 48));
    let queued = training.train(dataset.id, None, None, None).unwrap().unwrap();
    assert_eq!(queued.base_model, "yolo11n-cls.pt");
    let run = node.finished_run(queued.id);
    assert_eq!(run.status, "error");
    assert_eq!(run.log, "need at least 2 labeled classes with 2+ samples each (have: cat=1)");
    wait_for("the notice", || (!node.notices.lock().is_empty()).then_some(()));
    assert_eq!(*node.notices.lock(), [(run.id, "error".to_string(), None)]);
}

// -- active learning ---------------------------------------------------------------

fn configure(node: &Node, change: impl FnOnce(&mut AppConfig)) {
    let mut config = node.config.write();
    config.active_learning.label_studio_token = "token".to_string();
    config.active_learning.interval_seconds = 1.0;
    change(&mut config);
}

#[test]
fn a_session_does_not_start_on_settings_that_cannot_work() {
    let node = Node::new();
    let training = node.training(Arc::new(NoEngine), ALL_ROLES);
    training.startup().unwrap();
    let active =
        node.active(&training, Arc::new(NoVisionModels), Arc::new(NoLabelStudio), ALL_ROLES);
    let base = node.store.list_models().unwrap()[0].id;
    let refusal = |model: &str, source: &str| -> String {
        configure(&node, |config| {
            config.active_learning.labeling_model = model.to_string();
            config.active_learning.source = source.to_string();
        });
        let refused = active.start().unwrap_err();
        assert!(matches!(refused, StudioError::Invalid(_)), "{refused:?}");
        message(refused)
    };
    assert_eq!(refusal("bogus", "cameras"), "unknown labeling model 'bogus'");
    assert_eq!(refusal("model:abc", "cameras"), "unknown labeling model 'model:abc'");
    assert_eq!(
        refusal("florence2", "cameras"),
        "labeling model Florence-2 is not available: install torch, transformers, timm, einops \
         \u{2014} pip install 'tailcam[florence2]'"
    );
    assert_eq!(
        refusal("ollama", "cameras"),
        "labeling model Ollama (moondream) is not available: enable AI analysis and start \
         Ollama first"
    );
    assert_eq!(
        refusal("model:999", "cameras"),
        "labeling model model #999 is not available: model no longer exists"
    );
    assert_eq!(
        refusal(&format!("model: {base}"), "cameras"),
        "labeling model TailCam base (YOLO11n-cls) is not available: classification model \
         \u{2014} pick a detection model for boxes"
    );
    assert_eq!(refusal("builtin", "dataset:999"), "source dataset #999 not found");
    assert_eq!(refusal("builtin", "dataset:abc"), "bad dataset source 'dataset:abc'");
    assert!(node.store.list_datasets().unwrap().is_empty());

    // Label Studio is asked last. By then the session's dataset exists, and
    // stays: 1.x made it before finding out, and so does this.
    configure(&node, |config| {
        config.active_learning.source = "cameras".to_string();
        config.active_learning.label_studio_token.clear();
    });
    let refused = active.start().unwrap_err();
    assert!(matches!(refused, StudioError::LabelStudio(_)), "{refused:?}");
    assert!(message(refused).starts_with("Label Studio API token is not set"));
    let datasets = node.store.list_datasets().unwrap();
    assert_eq!(datasets.len(), 1);
    assert_eq!(
        (datasets[0].name.as_str(), datasets[0].task.as_str()),
        ("Active learning", "detection")
    );
    assert_eq!(node.config.read().active_learning.dataset_id, datasets[0].id);
    assert!(!active.is_running() && !active.stats().running);
    active.stop(); // nothing to stop
}

#[test]
fn a_session_keeps_what_the_model_is_sure_of_and_asks_about_the_rest() {
    let node = Node::new();
    let training = node.training(Arc::new(NoEngine), ALL_ROLES);
    let vision = Arc::new(FakeVision::default());
    let label_studio = Arc::new(FakeLabelStudio::default());
    let active = node.active(&training, vision.clone(), label_studio.clone(), ALL_ROLES);
    configure(&node, |config| {
        config.active_learning.labeling_model = "florence2".to_string();
        config.active_learning.max_review_per_session = 1;
        config.training.classes = vec!["person".to_string(), "nothing".to_string()];
    });
    *vision.script.lock() = VecDeque::from([
        Some(vec![found("cat", 0.9), found("dog", 0.8)]), // sure of both
        Some(vec![found("cat", 0.9), found("dog", 0.3)]), // unsure of one
        Some(vec![found("bird", 0.2)]),                   // over the review cap
        Some(Vec::new()),                                 // nothing there
    ]);
    active.start().unwrap();
    assert!(active.is_running());
    let already = active.start().unwrap_err();
    assert_eq!(message(already), "active learning is already running");
    wait_for("the script to be played", || (active.stats().frames_processed >= 4).then_some(()));
    active.stop();
    assert!(!active.is_running());

    // The project was asked for with the classes people chose, and kept.
    assert_eq!(*label_studio.labels.lock(), ["person"]);
    let saved = AppConfig::load(node.paths.config_file()).unwrap();
    assert_eq!(saved.active_learning.project_id, 41);
    let dataset = node.store.list_datasets().unwrap().remove(0);
    assert_eq!(saved.active_learning.dataset_id, dataset.id);

    let stats = active.stats();
    assert_eq!((stats.auto_labeled, stats.sent_for_review, stats.errors), (1, 1, 0));
    assert!(stats.skipped >= 2, "{stats:?}");
    assert_eq!(stats.last_error, "review cap reached for this session (max_review_per_session)");
    assert_eq!((stats.dataset_id, stats.labeling_model.as_str()), (dataset.id, "florence2"));
    assert!(!stats.running && stats.started_ts.is_some());

    let samples = node.store.list_samples(dataset.id, None, 10, 0).unwrap();
    assert_eq!(samples.len(), 2);
    let (review, auto) = (&samples[0], &samples[1]);
    // Sure: the boxes are kept, and the surest one names the sample.
    assert_eq!((auto.source.as_str(), auto.label.as_deref()), ("active-auto", Some("cat")));
    assert_eq!(auto.confidence, Some(0.9));
    assert_eq!(node.store.list_annotations(auto.id).unwrap().len(), 2);
    let name = Path::new(&auto.path).file_name().unwrap().to_string_lossy().into_owned();
    assert!(name.starts_with("al_dev_video9_"), "{name}");
    assert!(Path::new(auto.thumb.as_deref().unwrap()).is_file());
    // Unsure: nothing is kept but the frame, and a person is asked.
    assert_eq!((review.source.as_str(), review.label.as_deref()), ("active-review", None));
    assert_eq!(review.confidence, Some(0.3));
    assert!(node.store.list_annotations(review.id).unwrap().is_empty());
    let pending = node.store.list_review_items(Some("pending"), 10).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!((pending[0].sample_id, pending[0].dataset_id), (review.id, dataset.id));
    assert_eq!((pending[0].ls_project_id, pending[0].ls_task_id), (41, 100));
    assert_eq!(
        (pending[0].labeling_model.as_str(), pending[0].confidence),
        ("florence2", Some(0.3))
    );
    let (project, task) = label_studio.submitted.lock()[0].clone();
    assert_eq!(project, 41);
    assert_eq!(task["data"]["meta"]["tailcam_image_path"], review.path);
    assert_eq!(task["data"]["meta"]["camera_id"], CAMERA);
    assert!(task["data"]["image"].as_str().unwrap().starts_with("data:image/jpeg;base64,/9j/"));
    assert_eq!(task["predictions"][0]["model_version"], "florence2");
    assert_eq!(task["predictions"][0]["result"].as_array().unwrap().len(), 2);

    // A person answers: two boxes, and the larger one names the sample.
    *label_studio.completed.lock() = vec![CompletedTask {
        task_id: 0,
        image_path: review.path.clone(),
        annotations: vec![
            FrameAnnotation::human("cat", 0.5, 0.5, 0.1, 0.1),
            FrameAnnotation::human("dog", 0.5, 0.5, 0.4, 0.4),
        ],
    }];
    assert_eq!(active.sync().unwrap(), json!({"completed": 1, "pending": 0, "dataset_version": 2}));
    let reviewed = node.store.get_sample(review.id).unwrap().unwrap();
    assert_eq!((reviewed.label.as_deref(), reviewed.confidence), (Some("dog"), None));
    assert_eq!(node.store.list_annotations(review.id).unwrap().len(), 2);
    let done = &node.store.list_review_items(Some("completed"), 10).unwrap()[0];
    // The server gave no task id back, so the one from submitting stays.
    assert_eq!((done.ls_task_id, done.completed_ts.is_some()), (100, true));
    assert_eq!(active.sync().unwrap(), json!({"completed": 0, "pending": 0, "dataset_version": 0}));
}

#[test]
fn a_session_over_a_dataset_labels_it_in_place() {
    let node = Node::new();
    let training = node.training(Arc::new(NoEngine), ALL_ROLES);
    let vision = Arc::new(FakeVision::default());
    let active =
        node.active(&training, vision.clone(), Arc::new(FakeLabelStudio::default()), ALL_ROLES);
    let dataset = training.create_dataset("Gathered", "", "detection").unwrap();
    let first = node.sample(dataset.id, "first", None, (64, 48));
    let second = node.sample(dataset.id, "second", None, (64, 48));
    // A sample whose file is not a picture is passed over.
    let broken = node.sample(dataset.id, "broken", None, (64, 48));
    std::fs::write(node.store.get_sample(broken).unwrap().unwrap().path, b"not a jpeg").unwrap();
    configure(&node, |config| {
        config.active_learning.labeling_model = "qwen2.5-vl".to_string();
        config.active_learning.source = format!("dataset:{}", dataset.id);
    });
    *vision.script.lock() =
        VecDeque::from([Some(vec![found("cat", 0.9)]), Some(vec![found("dog", 0.7)])]);
    active.start().unwrap();
    wait_for("both samples to be labelled", || (active.stats().auto_labeled == 2).then_some(()));
    active.stop();
    assert_eq!(node.store.total_sample_count().unwrap(), 3);
    let mut labels: Vec<Option<String>> = [first, second, broken]
        .iter()
        .map(|id| node.store.get_sample(*id).unwrap().unwrap().label)
        .collect();
    labels.sort();
    assert_eq!(labels, [None, Some("cat".to_string()), Some("dog".to_string())]);
    assert_eq!(node.store.annotation_counts(dataset.id).unwrap().len(), 2);
    // The session wrote into its source, not into a dataset of its own.
    assert_eq!(active.stats().dataset_id, dataset.id);
    assert_eq!(node.config.read().active_learning.dataset_id, 0);
    assert_eq!(node.store.list_datasets().unwrap().len(), 1);
}

#[test]
fn fine_tuning_goes_to_whichever_trainer_the_target_names() {
    let node = Node::new();
    let training = node.training(Arc::new(NoEngine), ALL_ROLES);
    let active =
        node.active(&training, Arc::new(NoVisionModels), Arc::new(NoLabelStudio), ALL_ROLES);
    let attempt = |target: &str, source: &str| -> StudioError {
        configure(&node, |config| {
            config.active_learning.finetune_model = target.to_string();
            config.active_learning.source = source.to_string();
        });
        active.train(None).unwrap_err()
    };
    let nothing_yet = "no active-learning dataset yet \u{2014} run a session first";
    assert_eq!(message(attempt("yolo", "cameras")), nothing_yet);
    assert_eq!(message(attempt("yolo", "dataset:999")), nothing_yet);
    assert_eq!(
        message(attempt("yolo", "dataset:abc")),
        "invalid literal for int() with base 10: 'abc'"
    );
    let dataset = training.create_dataset("Gathered", "", "detection").unwrap();
    let source = format!("dataset:{}", dataset.id);
    let refused = attempt("bogus", &source);
    assert!(matches!(refused, StudioError::Invalid(_)));
    assert_eq!(message(refused), "unknown fine-tune target 'bogus'");
    let refused = attempt("florence2", &source);
    assert!(matches!(refused, StudioError::Unavailable(_)));
    assert_eq!(
        message(refused),
        "Florence-2 fine-tuning unavailable: install torch, transformers, timm, einops \
         \u{2014} pip install 'tailcam[florence2]'"
    );
    assert!(message(attempt("qwen2.5-vl", &source))
        .starts_with("Qwen2.5-VL (Unsloth) fine-tuning unavailable: "));
    assert!(node.store.list_runs(50).unwrap().is_empty());

    // YOLO is the training service's: the same run, the same ending.
    configure(&node, |config| config.active_learning.finetune_model = "yolo".to_string());
    let queued = active.train(Some(4)).unwrap().unwrap();
    assert_eq!((queued.dataset_id, queued.epochs), (dataset.id, 4));
    let run = node.finished_run(queued.id);
    assert_eq!((run.status.as_str(), run.log.as_str()), ("error", ENGINE_NOT_INSTALLED));
    wait_for("the run to be forgotten", || (!training.stop_run(run.id)).then_some(()));
    assert!(!active.stop_run(run.id));
}

#[test]
fn a_vision_model_is_fine_tuned_on_what_people_annotated() {
    let node = Node::new();
    let training = node.training(Arc::new(NoEngine), ALL_ROLES);
    let vision = Arc::new(FakeVision::default());
    let active = node.active(&training, vision.clone(), Arc::new(NoLabelStudio), ALL_ROLES);
    let dataset = training.create_dataset("Gathered", "", "detection").unwrap();
    configure(&node, |config| {
        config.active_learning.finetune_model = "florence2".to_string();
        config.active_learning.dataset_id = dataset.id;
    });
    // Nothing annotated yet: the run says so.
    let empty = active.train(None).unwrap().unwrap();
    assert_eq!(empty.params_json, r#"{"epochs": 3, "task": "detection", "target": "florence2"}"#);
    let run = node.finished_run(empty.id);
    assert_eq!(
        (run.status.as_str(), run.log.as_str()),
        ("error", "no annotated samples \u{2014} label some frames first")
    );

    let sample = node.sample(dataset.id, "frame", None, (640, 480));
    node.boxes(sample, &["dog", "cat"]);
    node.sample(dataset.id, "bare", None, (640, 480));
    let queued = active.train(None).unwrap().unwrap();
    let run = node.finished_run(queued.id);
    assert_eq!(run.status, "complete", "{}", run.log);
    assert_eq!((run.base_model.as_str(), run.epochs, run.epoch), ("florence2", 3, 3));
    assert_eq!(run.metrics_json, r#"{"loss": 0.25}"#);
    let out_dir = node.paths.models_dir().join(format!("run-{}", run.id)).join("florence2");
    let job = vision.finetunes.lock()[0].clone();
    assert_eq!((job.out_dir.clone(), job.epochs), (out_dir.clone(), 3));
    assert_eq!(job.samples.len(), 1);
    assert_eq!(
        job.samples[0].1,
        "dog<loc_374><loc_249><loc_624><loc_749>cat<loc_374><loc_249><loc_624><loc_749>"
    );
    let model = node.store.get_model(run.model_id.unwrap()).unwrap().unwrap();
    assert!(model.name.starts_with("Florence-2 fine-tune 20"), "{}", model.name);
    assert_eq!((model.kind.as_str(), model.task.as_str()), ("trained", "detection"));
    assert_eq!(
        (model.base_model.as_str(), model.classes_json.as_str()),
        ("florence2", r#"["cat", "dog"]"#)
    );
    assert_eq!(PathBuf::from(&model.path), out_dir);

    // Qwen learns boxes in pixels of the picture it is shown.
    configure(&node, |config| config.active_learning.finetune_model = "qwen2.5-vl".to_string());
    let queued = active.train(Some(2)).unwrap().unwrap();
    assert_eq!(node.finished_run(queued.id).status, "complete");
    let job = vision.finetunes.lock()[1].clone();
    assert_eq!(job.epochs, 2);
    assert_eq!(
        job.samples[0].1,
        r#"[{"bbox_2d": [240, 120, 400, 360], "label": "dog"}, {"bbox_2d": [240, 120, 400, 360], "label": "cat"}]"#
    );

    // The fine-tuned model can label the next session, from its checkpoint.
    configure(&node, |config| {
        config.active_learning.labeling_model = format!("model:{}", model.id);
        config.active_learning.source = format!("dataset:{}", dataset.id);
    });
    let label_studio = Arc::new(FakeLabelStudio::default());
    let active = node.active(&training, vision.clone(), label_studio, ALL_ROLES);
    *vision.script.lock() = VecDeque::from([Some(vec![found("cat", 0.9)])]);
    active.start().unwrap();
    wait_for("the bare sample to be labelled", || (active.stats().auto_labeled == 1).then_some(()));
    active.stop();
    let checkpoint = vision.checkpoints.lock().last().cloned().flatten().unwrap();
    assert_eq!(checkpoint.path, out_dir);
    assert_eq!(checkpoint.cache_dir, out_dir.parent().unwrap().join("cache"));
    assert!(!checkpoint.local_files_only);
}

// -- under unified storage -----------------------------------------------------------

/// Apply a storage policy that keeps everything in one location on this node.
fn apply_policy(node: &Node) -> PathBuf {
    let root = node.dir.join("artifacts");
    std::fs::create_dir_all(&root).unwrap();
    node.storage.register_location(&root.display().to_string(), &Registration::default()).unwrap();
    let policy = node.storage.get_policy().unwrap();
    node.storage.set_policy(&policy, None).unwrap();
    assert!(node.storage.enabled().unwrap());
    root
}

/// Whether a file is inside a folder, whatever links or prefixes the
/// operating system puts in front of either (macOS keeps its temporary
/// folder behind a link; Windows has two spellings of one path).
fn within(file: &str, folder: &Path) -> bool {
    let (file, folder) = (std::fs::canonicalize(file), std::fs::canonicalize(folder));
    matches!((file, folder), (Ok(file), Ok(folder)) if file.starts_with(&folder))
}

fn artifact_kinds(node: &Node) -> Vec<&'static str> {
    let filter = ArtifactFilter { limit: 100, ..ArtifactFilter::default() };
    let mut kinds: Vec<&str> = node
        .storage
        .catalog
        .list(&filter)
        .unwrap()
        .iter()
        .filter(|artifact| artifact.state != ArtifactState::Deleted)
        .map(|artifact| artifact.kind.as_str())
        .collect();
    kinds.sort_unstable();
    kinds
}

#[test]
fn under_a_storage_policy_samples_and_labels_are_artifacts() {
    let node = Node::new();
    let training = node.training(Arc::new(NoEngine), ALL_ROLES);
    let location = apply_policy(&node);
    let dataset = training.create_dataset("Yard", "", "detection").unwrap();
    // Nothing is laid out under the data folder any more.
    assert!(!node.paths.datasets_dir().join(dataset.id.to_string()).exists());
    node.config.write().training.collect_interval_seconds = 2.0;
    training.start_collection().unwrap();
    let sample = wait_for("a collected sample", || {
        node.store.list_samples(dataset.id, None, 10, 0).unwrap().into_iter().next()
    });
    training.stop_collection();
    // The row names the artifact's own file, which lives in the location.
    assert!(within(&sample.path, &location), "{}", sample.path);
    assert!(within(sample.thumb.as_deref().unwrap(), &location));
    let id = sample.id.to_string();
    let variants = |node: &Node| -> Vec<String> {
        node.storage
            .catalog
            .aliases("sample", &id)
            .unwrap()
            .into_iter()
            .map(|a| a.variant)
            .collect()
    };
    assert_eq!(variants(&node), ["file", "thumbnail"]);

    training.relabel_sample(sample.id, Some("caf\u{e9}")).unwrap().unwrap();
    training.set_annotations(sample.id, &[new_box("cat", 0.5, 0.5, 0.2, 0.2)]).unwrap().unwrap();
    assert_eq!(variants(&node), ["annotation", "file", "thumbnail"]);
    let annotation =
        node.storage.catalog.resolve_alias("sample", &id, "annotation").unwrap().unwrap();
    assert_eq!(annotation.mime_type, "application/json");
    let image = node.storage.catalog.resolve_alias("sample", &id, "file").unwrap().unwrap();
    assert_eq!(annotation.parent_id.as_deref(), Some(image.artifact_id.as_str()));
    let text =
        std::fs::read_to_string(node.storage.resolve(&annotation.artifact_id).unwrap()).unwrap();
    // Compact, and ASCII: the label's accent is escaped.
    assert!(
        text.starts_with(&format!("{{\"sample_id\":{},\"label\":\"caf\\u00e9\",", sample.id)),
        "{text}"
    );
    let payload: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(payload["label"], "caf\u{e9}");
    assert_eq!(
        payload["boxes"],
        json!([{"label": "cat", "cx": 0.5, "cy": 0.5, "w": 0.2, "h": 0.2}])
    );

    // Deleting goes through the catalog: the files go with the sample.
    assert!(training.delete_sample(sample.id).unwrap());
    assert!(!Path::new(&sample.path).exists());
    assert!(node.store.get_sample(sample.id).unwrap().is_none());
}

#[test]
fn under_a_storage_policy_a_run_works_in_a_budgeted_workspace() {
    let node = Node::new();
    let engine = Arc::new(FakeEngine::default());
    let training = node.training(engine.clone(), ALL_ROLES);
    let location = apply_policy(&node);
    let dataset = training.create_dataset("Boxes", "", "detection").unwrap();
    for name in ["one", "two"] {
        let sample = node.sample(dataset.id, name, None, (64, 48));
        node.boxes(sample, &["cat"]);
    }
    // Such a run may not download anything: its base must already be here.
    let refused = training.train(dataset.id, None, Some(2), None).unwrap_err();
    assert!(message(refused).starts_with("Unified training requires preprovisioned .pt weights"),);
    let weights = node.dir.join("base.pt");
    std::fs::write(&weights, b"base weights").unwrap();
    let base = weights.display().to_string();
    let queued = training.train(dataset.id, Some(&base), Some(2), None).unwrap().unwrap();
    assert_eq!(queued.base_model, base);
    let run = node.finished_run(queued.id);
    assert_eq!(run.status, "complete", "{}", run.log);

    // The engine worked offline, on a copy of the base, inside the workspace.
    let job = engine.jobs.lock()[0].clone();
    assert!(job.offline);
    assert_eq!(job.base_model, job.project_dir.join("base.pt").display().to_string());
    assert_eq!(job.data_dir, job.project_dir.join("dataset"));
    // What it left is kept as artifacts, and the workspace is given back.
    assert!(!job.project_dir.exists());
    assert_eq!(artifact_kinds(&node), ["export", "model_output"]);
    let run_id = run.id.to_string();
    let export =
        node.storage.catalog.resolve_alias("training_run", &run_id, "export").unwrap().unwrap();
    assert_eq!(export.mime_type, "application/zip");
    assert_eq!(export.metadata["filename"], "dataset.zip");
    let archive = std::fs::read(node.storage.resolve(&export.artifact_id).unwrap()).unwrap();
    assert!(archive.starts_with(b"PK\x03\x04") && archive.windows(9).any(|w| w == b"data.yaml"));
    let model = node.store.get_model(run.model_id.unwrap()).unwrap().unwrap();
    let stored = node
        .storage
        .catalog
        .resolve_alias("model", &model.id.to_string(), "file")
        .unwrap()
        .unwrap();
    assert_eq!(stored.metadata["filename"], "best.pt");
    assert!(within(&model.path, &location), "{}", model.path);
    assert_eq!(std::fs::read(&model.path).unwrap(), b"weights");
    // The registry remembers the base that was asked for, not the copy.
    assert_eq!(model.base_model, base);

    // The model can be chosen (it is fetched once to prove it can be), used
    // as the base of the next run, and deleted through the catalog.
    training.activate_model(Some(model.id)).unwrap();
    let next = training.train(dataset.id, Some(&format!("model:{}", model.id)), Some(1), None);
    let next = node.finished_run(next.unwrap().unwrap().id);
    assert_eq!(next.status, "complete", "{}", next.log);
    assert!(training.delete_model(model.id).unwrap());
    assert!(!Path::new(&model.path).exists());
    assert_eq!(node.config.read().training.active_model_id, 0);
}
