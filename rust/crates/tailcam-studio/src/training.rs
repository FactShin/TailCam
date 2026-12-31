//! Training data and models.
//!
//! Ported from `src/tailcam/training/service.py`.
//!
//! - **Collection**: a background thread takes a frame from every camera on
//!   an interval and adds it to the active dataset, labelled by the vision
//!   model if one is on. "All my cameras train the model."
//! - **Datasets and samples**: create, list, relabel, annotate, delete, and
//!   import the frames motion events already kept.
//! - **Models**: the base model, the models trained here and the ones brought
//!   along as files, one of them active.
//! - **Runs**: one fine-tune at a time, on its own thread, recorded as a row
//!   that moves from `queued` through `preparing` and `training` to
//!   `complete`, `error` or `stopped`.
//!
//! The fine-tune itself is the [`TrainingEngine`]'s business.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use serde_json::{json, Map, Value};
use tailcam_ai::addon::{TrainJob, TrainingEngine, ENGINE_NOT_INSTALLED};
use tailcam_ai::annotations::clamp01;
use tailcam_ai::OllamaAnalyzer;
use tailcam_capture::{CameraManager, Frame, ONE_SHOT_TIMEOUT};
use tailcam_core::config::AppConfig;
use tailcam_core::node::RoleDisabledError;
use tailcam_core::paths::{expand_user, Paths};
use tailcam_core::pyjson;
use tailcam_imaging::{jpeg, ops, RgbImage, StreamTransform};
use tailcam_media::safe_filename;
use tailcam_storage::models::{Admission, Artifact, ArtifactState, ContentKind};
use tailcam_storage::{AdmitOptions, ArtifactOptions, StorageService};
use tailcam_store::{
    AnnotationRecord, DatasetRecord, ModelRecord, NewAnnotation, NewModel, NewRun, NewSample,
    RunPatch, RunRecord, SampleRecord, Store,
};

use crate::export::{
    export_classification_dataset, export_detection_dataset, PlainFiles, SampleFiles,
};
use crate::managed::{self, Details, ManagedModel, ProducerWorkspace};
use crate::pytext::{compact_ascii_json, minute_now, stamp_millis, truncated};
use crate::{Result, StudioError};

const THUMB_WIDTH: u32 = 240;
const THUMB_QUALITY: u8 = 72;
/// JPEG quality for a sample that has to be encoded. A camera that sends
/// JPEG is kept as it sent it, which is better than any re-encode.
pub(crate) const SAMPLE_QUALITY: u8 = 88;
pub const BASE_MODEL_NAME: &str = "TailCam base (YOLO11n-cls)";
/// Every sample of a dataset: no dataset is larger than this.
const ALL_SAMPLES: i64 = 1_000_000;
const RUN_IN_PROGRESS: &str =
    "a training run is already in progress — stop it or wait for it to finish";

/// The work roles this node was started with. They never change while it
/// runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Roles {
    pub training: bool,
    pub analysis: bool,
}

impl Roles {
    pub fn require_training(&self) -> std::result::Result<(), RoleDisabledError> {
        if self.training {
            Ok(())
        } else {
            Err(RoleDisabledError::new("training"))
        }
    }

    pub fn require_analysis(&self) -> std::result::Result<(), RoleDisabledError> {
        if self.analysis {
            Ok(())
        } else {
            Err(RoleDisabledError::new("analysis"))
        }
    }
}

/// How a finished run is announced.
pub struct RunNotice<'a> {
    pub run_id: i64,
    pub dataset_id: i64,
    /// `complete` or `error`.
    pub status: &'a str,
    pub model_id: Option<i64>,
    pub metrics: Option<&'a Map<String, Value>>,
}

pub type RunNotifier = Arc<dyn Fn(&RunNotice<'_>) + Send + Sync>;

/// A picture to keep as a sample: a camera's frame, or pixels read from a
/// file.
pub(crate) enum Picture<'a> {
    Frame(&'a Frame),
    Image(&'a RgbImage),
}

impl Picture<'_> {
    /// When it was taken: a camera's frame knows, a file's pixels do not, so
    /// those are dated now.
    pub(crate) fn taken_ts(&self) -> f64 {
        match self {
            Picture::Frame(frame) => frame.timestamp,
            Picture::Image(_) => tailcam_store::now(),
        }
    }

    pub(crate) fn size(&self) -> (u32, u32) {
        match self {
            Picture::Frame(frame) => (frame.width, frame.height),
            Picture::Image(image) => (image.width, image.height),
        }
    }

    pub(crate) fn jpeg(&self) -> Option<Vec<u8>> {
        match self {
            Picture::Frame(frame) => frame
                .jpeg(&StreamTransform::default(), SAMPLE_QUALITY, true)
                .map(|bytes| bytes.to_vec()),
            Picture::Image(image) => jpeg::encode(image, SAMPLE_QUALITY).ok(),
        }
    }

    /// Run `work` on pixels at least `width` wide, or on all there are.
    fn with_pixels<T>(&self, width: u32, work: impl FnOnce(&RgbImage) -> Option<T>) -> Option<T> {
        match self {
            Picture::Frame(frame) => work(&*frame.rgb_at_least(width)?),
            Picture::Image(image) => work(image),
        }
    }

    /// The thumbnail kept beside a sample's file: always 240 wide.
    fn thumbnail(&self) -> Option<Vec<u8>> {
        let (width, height) = self.size();
        let scale = f64::from(THUMB_WIDTH) / f64::from(width.max(1));
        let thumb_height = ((f64::from(height) * scale) as u32).max(1);
        self.with_pixels(THUMB_WIDTH, |image| {
            let small = ops::resize_exact(image, THUMB_WIDTH, thumb_height).ok()?;
            jpeg::encode(&small, THUMB_QUALITY).ok()
        })
    }

    /// The thumbnail stored as an artifact: at most 240 wide.
    pub(crate) fn managed_thumbnail(&self) -> Option<Vec<u8>> {
        let (width, height) = self.size();
        let size = managed::thumbnail_size(width, height, THUMB_WIDTH);
        self.with_pixels(THUMB_WIDTH, |image| managed::thumbnail_bytes(image, size, 75))
    }
}

/// A sample's files under the data folder, as written without unified
/// storage.
pub(crate) struct SampleFilesWritten {
    pub path: PathBuf,
    pub thumb: Option<PathBuf>,
    pub ts: f64,
}

struct Collector {
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    done: Receiver<()>,
}

pub struct TrainingService {
    manager: Arc<CameraManager>,
    pub(crate) store: Arc<Store>,
    pub(crate) config: Arc<RwLock<AppConfig>>,
    pub(crate) paths: Arc<Paths>,
    analyzer: Arc<OllamaAnalyzer>,
    pub(crate) host: String,
    notifier: Option<RunNotifier>,
    pub(crate) storage: Arc<StorageService>,
    pub(crate) engine: Arc<dyn TrainingEngine>,
    pub(crate) roles: Roles,
    collector: Mutex<Option<Collector>>,
    collected: AtomicU64,
    run_stops: Mutex<HashMap<i64, Arc<AtomicBool>>>,
    storage_jobs: Mutex<HashMap<i64, Arc<ProducerWorkspace>>>,
}

/// What one fine-tune run needs to know.
struct RunPlan {
    run_id: i64,
    dataset_id: i64,
    base: String,
    epochs: i64,
    image_size: i64,
    task: &'static str,
}

enum RunEnd {
    /// No engine: recorded, and nobody is told.
    NoEngine,
    Stopped,
    Complete {
        model_id: i64,
        metrics: Map<String, Value>,
    },
}

/// A workspace's samples: fetched into it, and every copied byte counted.
struct JobFiles<'a>(&'a ProducerWorkspace);

impl SampleFiles for JobFiles<'_> {
    fn locate(&self, sample: &SampleRecord) -> Result<PathBuf> {
        managed::sample_path(self.0, sample)
    }

    fn copy(&self, source: &Path, target: &Path) -> Result<()> {
        managed::bounded_copy(self.0, source, target)
    }
}

impl TrainingService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        manager: Arc<CameraManager>,
        store: Arc<Store>,
        config: Arc<RwLock<AppConfig>>,
        paths: Arc<Paths>,
        analyzer: Arc<OllamaAnalyzer>,
        host: &str,
        notifier: Option<RunNotifier>,
        storage: Arc<StorageService>,
        engine: Arc<dyn TrainingEngine>,
        roles: Roles,
    ) -> Self {
        Self {
            manager,
            store,
            config,
            paths,
            analyzer,
            host: host.to_string(),
            notifier,
            storage,
            engine,
            roles,
            collector: Mutex::new(None),
            collected: AtomicU64::new(0),
            run_stops: Mutex::new(HashMap::new()),
            storage_jobs: Mutex::new(HashMap::new()),
        }
    }

    pub fn engine(&self) -> &Arc<dyn TrainingEngine> {
        &self.engine
    }

    /// Whether the vision model labels frames on this node right now.
    fn analyzer_enabled(&self) -> bool {
        self.roles.analysis && self.analyzer.enabled()
    }

    // -- startup -----------------------------------------------------------
    pub fn startup(self: &Arc<Self>) -> Result<()> {
        self.roles.require_training()?;
        self.seed_base_model()?;
        if self.config.read().training.collect_enabled {
            self.start_collection()?;
        }
        Ok(())
    }

    /// Make sure the "use our model" entry is in the registry.
    fn seed_base_model(&self) -> Result<()> {
        if self.store.list_models()?.iter().any(|model| model.kind == "base") {
            return Ok(());
        }
        self.store.add_model(&NewModel {
            name: BASE_MODEL_NAME.to_string(),
            kind: "base".to_string(),
            // The engine downloads it on the first run.
            path: String::new(),
            classes_json: "[]".to_string(),
            base_model: self.config.read().training.base_model.clone(),
            metrics_json: "{}".to_string(),
            created_ts: tailcam_store::now(),
            task: "classification".to_string(),
        })?;
        Ok(())
    }

    // -- collection --------------------------------------------------------
    pub fn start_collection(self: &Arc<Self>) -> Result<()> {
        self.roles.require_training()?;
        let mut collector = self.collector.lock();
        if collector.as_ref().is_some_and(|running| running.alive.load(Ordering::Acquire)) {
            return Ok(());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let (finished, done) = mpsc::channel();
        let (service, thread_stop, thread_alive) = (self.clone(), stop.clone(), alive.clone());
        std::thread::Builder::new().name("training-collect".to_string()).spawn(move || {
            service.collect(&thread_stop);
            thread_alive.store(false, Ordering::Release);
            let _ = finished.send(());
        })?;
        *collector = Some(Collector { stop, alive, done });
        tracing::info!("training: dataset collection started");
        Ok(())
    }

    pub fn stop_collection(&self) {
        let collector = self.collector.lock().take();
        if let Some(collector) = collector {
            collector.stop.store(true, Ordering::Release);
            let _ = collector.done.recv_timeout(Duration::from_secs(6));
        }
    }

    pub fn is_collecting(&self) -> bool {
        self.collector.lock().as_ref().is_some_and(|running| running.alive.load(Ordering::Acquire))
    }

    /// Samples added by collection and imports since this node started.
    pub fn collected_this_session(&self) -> u64 {
        self.collected.load(Ordering::Relaxed)
    }

    pub fn shutdown(&self) {
        self.stop_collection();
    }

    fn collect(&self, stop: &AtomicBool) {
        while !stop.load(Ordering::Acquire) {
            let (dataset_id, interval) = {
                let config = self.config.read();
                (config.training.active_dataset_id, config.training.collect_interval_seconds)
            };
            if dataset_id != 0 && matches!(self.store.get_dataset(dataset_id), Ok(Some(_))) {
                for camera in self.manager.list() {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    // One camera failing must not end collection.
                    if let Err(error) = self.capture_sample(dataset_id, &camera.descriptor.id) {
                        tracing::warn!("training: sample capture failed: {error}");
                    }
                }
            }
            sleep_unless(stop, interval.max(2.0));
        }
    }

    fn capture_sample(&self, dataset_id: i64, camera_id: &str) -> Result<()> {
        let Some(buffer) = self.manager.get_buffer(camera_id) else { return Ok(()) };
        let Some(frame) = buffer.await_fresh(ONE_SHOT_TIMEOUT) else { return Ok(()) };
        let mut label = None;
        let mut confidence = None;
        if self.config.read().training.auto_label && self.analyzer_enabled() {
            let analysis = labeling_pixels(&frame).and_then(|image| self.analyzer.analyze(&image));
            if let Some(analysis) = analysis {
                label = Some(analysis.label);
                confidence = Some(analysis.confidence);
            }
        }
        self.save_sample(
            dataset_id,
            camera_id,
            &Picture::Frame(&frame),
            "collect",
            label.as_deref(),
            confidence,
        )?;
        Ok(())
    }

    /// Write a sample's image and thumbnail under the data folder. `prefix`
    /// starts the file name; `ts` names the file and dates the row.
    pub(crate) fn write_sample_files(
        &self,
        dataset_id: i64,
        prefix: &str,
        camera_name: &str,
        picture: &Picture<'_>,
        ts: f64,
    ) -> Result<SampleFilesWritten> {
        let dataset_dir = self.paths.datasets_dir().join(dataset_id.to_string());
        let frames_dir = dataset_dir.join("frames");
        std::fs::create_dir_all(&frames_dir)?;
        let stem = format!("{prefix}{}_{}", safe_filename(camera_name), stamp_millis(ts));
        let path = frames_dir.join(format!("{stem}.jpg"));
        let encoded = picture
            .jpeg()
            .ok_or_else(|| StudioError::Invalid("the frame could not be encoded".to_string()))?;
        std::fs::write(&path, encoded)?;
        // A thumbnail that cannot be written costs only the thumbnail.
        let thumb = picture.thumbnail().and_then(|bytes| {
            let thumbs = dataset_dir.join("thumbs");
            std::fs::create_dir_all(&thumbs).ok()?;
            let thumb = thumbs.join(format!("{stem}.jpg"));
            std::fs::write(&thumb, bytes).ok()?;
            Some(thumb)
        });
        Ok(SampleFilesWritten { path, thumb, ts })
    }

    fn save_sample(
        &self,
        dataset_id: i64,
        camera_id: &str,
        picture: &Picture<'_>,
        source: &str,
        label: Option<&str>,
        confidence: Option<f64>,
    ) -> Result<i64> {
        self.roles.require_training()?;
        if managed::enabled(&self.storage)? {
            let service = &self.storage;
            // One policy for the sample, its thumbnail and its label, so a
            // policy change in between cannot split them up.
            let policy = service.get_policy()?;
            let annotation_plan = match label {
                Some(label) => Some(service.admit(
                    ContentKind::Annotation,
                    &AdmitOptions {
                        camera_id,
                        expected_bytes: pyjson::dumps_ascii(&json!({ "label": label })).len()
                            as i64
                            + 512,
                        policy_snapshot: Some(&policy),
                        ..AdmitOptions::default()
                    },
                )?),
                None => None,
            };
            let mut metadata = Map::new();
            metadata.insert("dataset_id".to_string(), dataset_id.into());
            metadata.insert("source".to_string(), source.into());
            metadata.insert("host".to_string(), self.host.clone().into());
            let unreadable = || StudioError::Invalid("the frame could not be encoded".to_string());
            let (artifact, thumb) = managed::store_image(
                service,
                picture.size(),
                &picture.jpeg().ok_or_else(unreadable)?,
                &picture.managed_thumbnail().ok_or_else(unreadable)?,
                camera_id,
                &metadata,
                Some(&policy),
            )?;
            let thumb_path = managed::local_path(service, &thumb)?;
            let sample_id = self.store.add_sample(&NewSample {
                dataset_id,
                path: managed::local_path(service, &artifact)?,
                thumb: Some(thumb_path).filter(|path| !path.is_empty()),
                label: None,
                source: source.to_string(),
                camera_id: camera_id.to_string(),
                host: self.host.clone(),
                created_ts: picture.taken_ts(),
                confidence,
            })?;
            managed::alias(service, "sample", sample_id, "file", &artifact)?;
            managed::alias(service, "sample", sample_id, "thumbnail", &thumb)?;
            if let (Some(plan), Some(label)) = (annotation_plan, label) {
                let annotation =
                    self.publish_annotation(sample_id, Some(label), &[], Some(plan))?;
                self.store.set_sample_label(sample_id, Some(label))?;
                if let Some(annotation) = annotation {
                    managed::alias(service, "sample", sample_id, "annotation", &annotation)?;
                }
            }
            self.collected.fetch_add(1, Ordering::Relaxed);
            return Ok(sample_id);
        }
        let written =
            self.write_sample_files(dataset_id, "", camera_id, picture, picture.taken_ts())?;
        let sample_id = self.store.add_sample(&NewSample {
            dataset_id,
            path: written.path.display().to_string(),
            thumb: written.thumb.map(|thumb| thumb.display().to_string()),
            label: label.map(str::to_string),
            source: source.to_string(),
            camera_id: camera_id.to_string(),
            host: self.host.clone(),
            created_ts: written.ts,
            confidence,
        })?;
        self.collected.fetch_add(1, Ordering::Relaxed);
        Ok(sample_id)
    }

    // -- datasets ----------------------------------------------------------
    pub fn create_dataset(&self, name: &str, note: &str, task: &str) -> Result<DatasetRecord> {
        self.roles.require_training()?;
        let task = if task == "detection" { "detection" } else { "classification" };
        let name = Some(name.trim()).filter(|name| !name.is_empty()).unwrap_or("Dataset");
        let created_ts = tailcam_store::now();
        let id = self.store.add_dataset(name, task, created_ts, note)?;
        if !managed::enabled(&self.storage)? {
            std::fs::create_dir_all(self.paths.datasets_dir().join(id.to_string()).join("frames"))?;
        }
        // The first dataset there is becomes the one collection fills.
        let mut config = self.config.write();
        if config.training.active_dataset_id == 0 {
            config.training.active_dataset_id = id;
        }
        Ok(DatasetRecord {
            id,
            name: name.to_string(),
            task: task.to_string(),
            created_ts,
            note: note.to_string(),
            version: 1,
        })
    }

    /// Delete a dataset with its samples and files. False if there is no
    /// such dataset, or something of it could not be removed.
    pub fn delete_dataset(&self, dataset_id: i64) -> Result<bool> {
        self.roles.require_training()?;
        if self.store.get_dataset(dataset_id)?.is_none() {
            return Ok(false);
        }
        for sample in self.store.list_samples(dataset_id, None, ALL_SAMPLES, 0)? {
            if !self.delete_sample(sample.id)? {
                return Ok(false);
            }
        }
        let directory = self.paths.datasets_dir().join(dataset_id.to_string());
        if directory.exists() && std::fs::remove_dir_all(&directory).is_err() {
            return Ok(false);
        }
        self.store.delete_dataset(dataset_id)?;
        if self.config.read().training.active_dataset_id == dataset_id {
            let next = self.store.list_datasets()?.first().map_or(0, |dataset| dataset.id);
            self.config.write().training.active_dataset_id = next;
        }
        Ok(true)
    }

    /// Delete a sample and its files. False if there is no such sample, or
    /// its files could not be removed.
    pub fn delete_sample(&self, sample_id: i64) -> Result<bool> {
        self.roles.require_training()?;
        let Some(record) = self.store.get_sample(sample_id)? else { return Ok(false) };
        // A sample the catalog manages is deleted through it, wherever its
        // bytes are; the paths on the row are not what decides.
        if !self.storage.catalog.aliases("sample", &sample_id.to_string())?.is_empty() {
            match self.storage.delete_family("sample", &sample_id.to_string()) {
                Ok(_) => {}
                Err(tailcam_storage::Error::Storage(_)) => return Ok(false),
                Err(other) => return Err(other.into()),
            }
            self.store.delete_sample(sample_id)?;
            return Ok(true);
        }
        for path in [Some(record.path.as_str()), record.thumb.as_deref()].into_iter().flatten() {
            if path.is_empty() {
                continue;
            }
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Ok(false),
            }
        }
        self.store.delete_sample(sample_id)?;
        Ok(true)
    }

    /// Replace a sample's boxes. Each box is centre and size as fractions of
    /// the frame; they are clamped once more here, so a bad drag cannot
    /// store geometry outside the picture. `None` if there is no such sample.
    pub fn set_annotations(
        &self,
        sample_id: i64,
        boxes: &[NewAnnotation],
    ) -> Result<Option<Vec<AnnotationRecord>>> {
        self.roles.require_training()?;
        let Some(sample) = self.store.get_sample(sample_id)? else { return Ok(None) };
        let created_ts = tailcam_store::now();
        let records: Vec<NewAnnotation> = boxes
            .iter()
            .filter_map(|b| {
                let label = b.label.trim();
                let (w, h) = (clamp01(b.w), clamp01(b.h));
                (!label.is_empty() && w > 0.0 && h > 0.0).then(|| NewAnnotation {
                    label: label.to_string(),
                    cx: clamp01(b.cx),
                    cy: clamp01(b.cy),
                    w,
                    h,
                    created_ts,
                })
            })
            .collect();
        let artifact =
            self.publish_annotation(sample_id, sample.label.as_deref(), &records, None)?;
        self.store.replace_annotations(sample_id, &records)?;
        if let Some(artifact) = artifact {
            managed::alias(&self.storage, "sample", sample_id, "annotation", &artifact)?;
        }
        Ok(Some(self.store.list_annotations(sample_id)?))
    }

    /// Under unified storage a sample's label and boxes are also kept as an
    /// artifact beside its image, so they travel with it. Nothing otherwise.
    pub(crate) fn publish_annotation(
        &self,
        sample_id: i64,
        label: Option<&str>,
        boxes: &[NewAnnotation],
        admission: Option<Admission>,
    ) -> Result<Option<Artifact>> {
        if admission.is_none() && !managed::enabled(&self.storage)? {
            return Ok(None);
        }
        let service = &self.storage;
        let legacy_id = sample_id.to_string();
        let mut parent = service.catalog.resolve_alias("sample", &legacy_id, "file")?;
        let Some(sample) = self.store.get_sample(sample_id)? else { return Ok(None) };
        if parent.is_none() && !sample.path.is_empty() {
            // A sample from before the policy was applied joins the catalog
            // where its file lies.
            let mut metadata = Map::new();
            metadata.insert("dataset_id".to_string(), sample.dataset_id.into());
            parent = Some(service.adopt_existing(
                Path::new(&sample.path),
                ContentKind::TrainingSample,
                "sample",
                &legacy_id,
                "file",
                &ArtifactOptions {
                    camera_id: sample.camera_id.clone(),
                    metadata,
                    ..ArtifactOptions::default()
                },
            )?);
        }
        let boxes: Vec<Value> = boxes
            .iter()
            .map(|b| json!({"label": b.label, "cx": b.cx, "cy": b.cy, "w": b.w, "h": b.h}))
            .collect();
        let payload = compact_ascii_json(&json!({
            "sample_id": sample_id,
            "label": label,
            "boxes": boxes,
            "updated_at": tailcam_store::now(),
        }));
        if payload.len() > 65536 {
            return Err(StudioError::Storage(tailcam_storage::Error::Storage(
                tailcam_storage::StorageError::with_status(
                    "annotation_too_large",
                    "Annotation exceeds the 64 KiB limit",
                    413,
                ),
            )));
        }
        let plan = match admission {
            Some(plan) => plan,
            None => service.admit(
                ContentKind::Annotation,
                &AdmitOptions {
                    camera_id: &sample.camera_id,
                    expected_bytes: payload.len() as i64,
                    ..AdmitOptions::default()
                },
            )?,
        };
        let mut metadata = Map::new();
        metadata.insert("sample_id".to_string(), sample_id.into());
        metadata.insert("dataset_id".to_string(), sample.dataset_id.into());
        Ok(Some(service.put_bytes(
            ContentKind::Annotation,
            payload.as_bytes(),
            Some(&plan),
            &ArtifactOptions {
                camera_id: sample.camera_id.clone(),
                parent_id: parent.map(|parent| parent.artifact_id),
                metadata,
                mime_type: "application/json".to_string(),
                ..ArtifactOptions::default()
            },
        )?))
    }

    /// Give a sample a label, or take it away. `None` if there is no such
    /// sample.
    pub fn relabel_sample(
        &self,
        sample_id: i64,
        label: Option<&str>,
    ) -> Result<Option<SampleRecord>> {
        self.roles.require_training()?;
        if self.store.get_sample(sample_id)?.is_none() {
            return Ok(None);
        }
        let boxes: Vec<NewAnnotation> =
            self.store.list_annotations(sample_id)?.into_iter().map(kept).collect();
        let artifact = self.publish_annotation(sample_id, label, &boxes, None)?;
        self.store.set_sample_label(sample_id, label)?;
        if let Some(artifact) = artifact {
            managed::alias(&self.storage, "sample", sample_id, "annotation", &artifact)?;
        }
        Ok(self.store.get_sample(sample_id)?)
    }

    /// Add the frames motion events kept to a dataset, with the labels the
    /// events were given. An event already imported is skipped, so asking
    /// again never duplicates samples. Returns how many were added.
    pub fn import_from_events(&self, dataset_id: i64, limit: i64) -> Result<usize> {
        self.roles.require_training()?;
        if self.store.get_dataset(dataset_id)?.is_none() {
            return Ok(0);
        }
        if managed::enabled(&self.storage)? {
            return self.import_managed_events(dataset_id, limit);
        }
        let frames_dir = self.paths.datasets_dir().join(dataset_id.to_string()).join("frames");
        std::fs::create_dir_all(&frames_dir)?;
        let mut added = 0;
        for event in self.store.list_motion_events(None, limit, 0)? {
            let Some(source) = event.thumb_path.filter(|path| !path.is_empty()) else {
                continue;
            };
            if !Path::new(&source).exists() {
                continue;
            }
            let destination = frames_dir.join(format!(
                "evt_{}_{}.jpg",
                safe_filename(&event.camera_id),
                stamp_millis(event.start_ts)
            ));
            if destination.exists() {
                continue; // imported on an earlier request
            }
            if std::fs::copy(&source, &destination).is_err() {
                continue;
            }
            let path = destination.display().to_string();
            self.store.add_sample(&NewSample {
                dataset_id,
                // The event's frame is small already: it is its own thumbnail.
                thumb: Some(path.clone()),
                path,
                label: event.label,
                source: "motion".to_string(),
                camera_id: event.camera_id,
                host: self.host.clone(),
                created_ts: event.start_ts,
                confidence: event.confidence,
            })?;
            added += 1;
        }
        Ok(added)
    }

    fn import_managed_events(&self, dataset_id: i64, limit: i64) -> Result<usize> {
        let service = &self.storage;
        let mut added = 0;
        for event in self.store.list_motion_events(None, limit, 0)? {
            let import_id = format!("{dataset_id}:{}", event.id);
            let imported = service.catalog.resolve_alias("event_import", &import_id, "file")?;
            if imported.is_some_and(|artifact| artifact.state != ArtifactState::Deleted) {
                continue;
            }
            let artifact =
                service.catalog.resolve_alias("motion", &event.id.to_string(), "thumbnail")?;
            let policy = service.get_policy()?;
            let lease = match &artifact {
                Some(artifact) => Some(service.workspace_for_artifact(
                    &artifact.artifact_id,
                    policy.workspace_max_bytes / 4,
                )?),
                None => None,
            };
            let outcome = (|| -> Result<bool> {
                let source = match (&artifact, &lease) {
                    (Some(artifact), Some(lease)) => {
                        service.materialize(&artifact.artifact_id, lease)?
                    }
                    _ => match event.thumb_path.as_deref().map(PathBuf::from) {
                        Some(path) if path.is_file() => path,
                        _ => return Ok(false),
                    },
                };
                let limit = policy.artifact_max_bytes.min(16 * 1024 * 1024);
                if std::fs::metadata(&source)?.len() as i64 > limit {
                    return Err(StudioError::refused(
                        "image_too_large",
                        "Motion evidence exceeds the image import limit",
                    ));
                }
                let Ok(image) = jpeg::decode(&std::fs::read(&source)?) else { return Ok(false) };
                let sample_id = self.save_sample(
                    dataset_id,
                    &event.camera_id,
                    &Picture::Image(&image),
                    "motion",
                    event.label.as_deref(),
                    event.confidence,
                )?;
                let stored =
                    service.catalog.resolve_alias("sample", &sample_id.to_string(), "file")?;
                if let Some(stored) = stored {
                    service.catalog.alias(
                        "event_import",
                        &import_id,
                        "file",
                        &stored.artifact_id,
                    )?;
                }
                Ok(true)
            })();
            if let Some(lease) = lease {
                lease.release(true)?;
            }
            added += usize::from(outcome?);
        }
        Ok(added)
    }

    // -- models ------------------------------------------------------------
    /// Register a model file the user brought. `None` if there is nothing at
    /// that path.
    pub fn register_byo(&self, name: &str, path: &str, task: &str) -> Result<Option<ModelRecord>> {
        self.roles.require_analysis()?;
        let path = expand_user(path);
        if !path.exists() {
            return Ok(None);
        }
        let stem = path.file_stem().map(|stem| stem.to_string_lossy().into_owned());
        let name = Some(name.trim().to_string())
            .filter(|name| !name.is_empty())
            .or(stem)
            .unwrap_or_default();
        let id = self.store.add_model(&NewModel {
            name,
            kind: "byo".to_string(),
            path: path.display().to_string(),
            classes_json: "[]".to_string(),
            base_model: String::new(),
            metrics_json: "{}".to_string(),
            created_ts: tailcam_store::now(),
            task: if task == "detection" { "detection" } else { "classification" }.to_string(),
        })?;
        Ok(self.store.get_model(id)?)
    }

    /// Make a model the one that analyzes frames, or none of them.
    pub fn activate_model(&self, model_id: Option<i64>) -> Result<()> {
        self.roles.require_analysis()?;
        if let Some(record) = model_id.map(|id| self.store.get_model(id)).transpose()?.flatten() {
            // A model the catalog manages must be fetchable before it is
            // chosen: better refused now than silently not running.
            ManagedModel::resolve(&self.storage, &record)?.close();
        }
        self.store.set_active_model(model_id)?;
        self.config.write().training.active_model_id = model_id.unwrap_or(0);
        Ok(())
    }

    /// Delete a model. False if there is no such model, or it is the base
    /// one, which is never deleted.
    pub fn delete_model(&self, model_id: i64) -> Result<bool> {
        self.roles.require_training()?;
        let Some(record) = self.store.get_model(model_id)?.filter(|model| model.kind != "base")
        else {
            return Ok(false);
        };
        if !self.storage.catalog.aliases("model", &model_id.to_string())?.is_empty() {
            match self.storage.delete_family("model", &model_id.to_string()) {
                Ok(_) => {}
                Err(tailcam_storage::Error::Storage(_)) => return Ok(false),
                Err(other) => return Err(other.into()),
            }
        } else if !record.path.is_empty() {
            // Only weights this node made are removed with the entry: a file
            // the user registered stays where they keep it.
            let path = Path::new(&record.path);
            let models_dir = self.paths.models_dir();
            if path.ancestors().skip(1).any(|ancestor| ancestor == models_dir) {
                if let Some(parent) = path.parent() {
                    let _ = std::fs::remove_dir_all(parent);
                }
            }
        }
        self.store.delete_model(model_id)?;
        let mut config = self.config.write();
        if config.training.active_model_id == model_id {
            config.training.active_model_id = 0;
        }
        Ok(true)
    }

    // -- training runs -----------------------------------------------------
    /// Start fine-tuning on a dataset. `None` if there is no such dataset.
    /// A zero or blank argument takes its value from the settings.
    pub fn train(
        self: &Arc<Self>,
        dataset_id: i64,
        base_model: Option<&str>,
        epochs: Option<i64>,
        image_size: Option<i64>,
    ) -> Result<Option<RunRecord>> {
        self.roles.require_training()?;
        let Some(dataset) = self.store.get_dataset(dataset_id)? else { return Ok(None) };
        if self.has_active_run()? {
            return Err(StudioError::Unavailable(RUN_IN_PROGRESS.to_string()));
        }
        let task = if dataset.task == "detection" { "detection" } else { "classification" };
        let (base, image_size, epochs) = {
            let config = self.config.read();
            let training = &config.training;
            let (default_base, default_size) = if task == "detection" {
                (&training.detect_base_model, training.detect_image_size)
            } else {
                (&training.base_model, training.image_size)
            };
            (
                base_model.filter(|base| !base.is_empty()).unwrap_or(default_base).to_string(),
                image_size.filter(|size| *size != 0).unwrap_or(default_size),
                epochs.filter(|epochs| *epochs != 0).unwrap_or(training.epochs),
            )
        };
        let job = if managed::enabled(&self.storage)? {
            Some(Arc::new(ProducerWorkspace::new(
                &self.storage,
                &[ContentKind::ModelOutput, ContentKind::Export],
                "",
                None,
            )?))
        } else {
            None
        };
        let mut resolved_base = base.clone();
        if let Some(job) = &job {
            match self.bounded_training_base(job, &base) {
                Ok(path) => resolved_base = path,
                Err(error) => {
                    let _ = job.release();
                    return Err(error);
                }
            }
        }
        let run_id = self.store.add_run(&NewRun {
            dataset_id,
            base_model: base,
            status: "queued".to_string(),
            params_json: pyjson::dumps_ascii(
                &json!({"epochs": epochs, "image_size": image_size, "task": task}),
            ),
            epochs,
            created_ts: tailcam_store::now(),
        })?;
        let stop = Arc::new(AtomicBool::new(false));
        if let Some(job) = job {
            self.storage_jobs.lock().insert(run_id, job);
        }
        self.run_stops.lock().insert(run_id, stop.clone());
        let plan = RunPlan { run_id, dataset_id, base: resolved_base, epochs, image_size, task };
        let service = self.clone();
        std::thread::Builder::new()
            .name(format!("training-run-{run_id}"))
            .spawn(move || service.train_job(&plan, &stop))?;
        Ok(self.store.get_run(run_id)?)
    }

    /// The weights a job under unified storage starts from, inside its
    /// workspace. Such a job may not download anything, so the base must be
    /// a weights file that is already here, or a model in the registry.
    fn bounded_training_base(&self, job: &ProducerWorkspace, base: &str) -> Result<String> {
        let registered = base
            .strip_prefix("model:")
            .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()));
        if let Some(model_id) = registered {
            let model_id = model_id.trim_start_matches('0');
            let model_id = if model_id.is_empty() { "0" } else { model_id };
            let artifact = job.service.catalog.resolve_alias("model", model_id, "file")?;
            let weights = artifact.filter(|artifact| {
                artifact.metadata.get("format").and_then(Value::as_str) != Some("directory-zip")
            });
            let Some(artifact) = weights else {
                return Err(StudioError::refused(
                    "unsupported_cache_control",
                    "Select an existing YOLO weights artifact",
                ));
            };
            let path = job.service.materialize(&artifact.artifact_id, &job.lease)?;
            return Ok(path.display().to_string());
        }
        let source = expand_user(base);
        let is_link =
            std::fs::symlink_metadata(&source).is_ok_and(|meta| meta.file_type().is_symlink());
        let is_weights = source
            .extension()
            .is_some_and(|extension| extension.to_string_lossy().eq_ignore_ascii_case("pt"));
        if is_link || !source.is_file() || !is_weights {
            return Err(StudioError::refused(
                "unsupported_cache_control",
                "Unified training requires preprovisioned .pt weights: use an existing file \
                 or model:<id>. Automatic dependency downloads need an isolated worker.",
            ));
        }
        let target = job.path().join("base.pt");
        managed::bounded_copy(job, &source, &target)?;
        Ok(target.display().to_string())
    }

    /// True while a run is queued, preparing or training: one accelerator,
    /// one run.
    pub fn has_active_run(&self) -> Result<bool> {
        Ok(self
            .store
            .list_runs(50)?
            .iter()
            .any(|run| matches!(run.status.as_str(), "queued" | "preparing" | "training")))
    }

    /// Ask a run to stop. False if it is not running here.
    pub fn stop_run(&self, run_id: i64) -> bool {
        match self.run_stops.lock().get(&run_id) {
            Some(stop) => {
                stop.store(true, Ordering::Release);
                true
            }
            None => false,
        }
    }

    fn train_job(&self, plan: &RunPlan, stop: &AtomicBool) {
        let ended = self.run_training(plan, stop);
        match ended {
            Ok(RunEnd::NoEngine | RunEnd::Stopped) => {}
            Ok(RunEnd::Complete { model_id, metrics }) => {
                tracing::info!("training run {} complete -> model {model_id}", plan.run_id);
                self.notify_run(plan, "complete", Some(model_id), Some(&metrics));
            }
            Err(error) => {
                tracing::error!("training run {} failed: {error}", plan.run_id);
                let failed = self.store.update_run(
                    plan.run_id,
                    &RunPatch {
                        status: Some("error"),
                        log: Some(truncated(&error.to_string(), 500)),
                        ended_ts: Some(tailcam_store::now()),
                        ..RunPatch::default()
                    },
                );
                if let Err(error) = failed {
                    tracing::error!("training run {}: {error}", plan.run_id);
                }
                self.notify_run(plan, "error", None, None);
            }
        }
        self.run_stops.lock().remove(&plan.run_id);
    }

    fn run_training(&self, plan: &RunPlan, stop: &AtomicBool) -> Result<RunEnd> {
        let run_id = plan.run_id;
        if !self.engine.info().available {
            self.store.update_run(
                run_id,
                &RunPatch {
                    status: Some("error"),
                    ended_ts: Some(tailcam_store::now()),
                    log: Some(ENGINE_NOT_INSTALLED.to_string()),
                    ..RunPatch::default()
                },
            )?;
            return Ok(RunEnd::NoEngine);
        }
        self.store.update_run(
            run_id,
            &RunPatch {
                status: Some("preparing"),
                started_ts: Some(tailcam_store::now()),
                ..RunPatch::default()
            },
        )?;
        let job = self.storage_jobs.lock().get(&run_id).cloned();
        let run_dir = match &job {
            Some(job) => job.path().to_path_buf(),
            None => self.paths.models_dir().join(format!("run-{run_id}")),
        };
        let data_dir = run_dir.join("dataset");
        let job_files = job.as_deref().map(JobFiles);
        let files: &dyn SampleFiles = match &job_files {
            Some(files) => files,
            None => &PlainFiles,
        };
        let exported = if plan.task == "detection" {
            export_detection_dataset(&self.store, plan.dataset_id, &data_dir, files)?
        } else {
            export_classification_dataset(&self.store, plan.dataset_id, &data_dir, files)?
        };
        if let Some(job) = &job {
            // The exported dataset is kept too, as one archive.
            let archive = managed::archive_tree(job, &data_dir, &job.path().join("dataset.zip"))?;
            let mut metadata = Map::new();
            metadata.insert("run_id".to_string(), run_id.into());
            metadata.insert("dataset_id".to_string(), plan.dataset_id.into());
            metadata.insert("filename".to_string(), "dataset.zip".into());
            let details =
                Details { mime_type: Some("application/zip"), metadata, ..Details::default() };
            let artifact = job.finish(&archive, ContentKind::Export, details)?;
            managed::alias(&job.service, "training_run", run_id, "export", &artifact)?;
        }
        self.store.update_run(
            run_id,
            &RunPatch {
                status: Some("training"),
                log: Some(format!(
                    "{} train / {} val · classes: {}",
                    exported.train,
                    exported.validation,
                    exported.classes.join(", ")
                )),
                ..RunPatch::default()
            },
        )?;
        let trained = self
            .engine
            .train(
                &TrainJob {
                    base_model: plan.base.clone(),
                    data_dir,
                    epochs: plan.epochs,
                    image_size: plan.image_size,
                    project_dir: run_dir,
                    task: plan.task.to_string(),
                    offline: job.is_some(),
                },
                &mut |epoch| self.training_epoch(run_id, epoch, job.as_deref()),
                &|| stop.load(Ordering::Acquire),
            )
            .map_err(StudioError::Unavailable)?;
        if stop.load(Ordering::Acquire) {
            self.store.update_run(
                run_id,
                &RunPatch {
                    status: Some("stopped"),
                    ended_ts: Some(tailcam_store::now()),
                    ..RunPatch::default()
                },
            )?;
            return Ok(RunEnd::Stopped);
        }
        let mut model_path = trained.model_path.display().to_string();
        let mut artifact = None;
        if let Some(job) = &job {
            let mut metadata = Map::new();
            metadata.insert("run_id".to_string(), run_id.into());
            let filename = trained.model_path.file_name().unwrap_or_default().to_string_lossy();
            metadata.insert("filename".to_string(), filename.into_owned().into());
            let details = Details { metadata, ..Details::default() };
            let stored = job.finish(&trained.model_path, ContentKind::ModelOutput, details)?;
            model_path = managed::local_path(&job.service, &stored)?;
            artifact = Some(stored);
        }
        // The base the run was asked for, not the copy made for the job.
        let base_model =
            self.store.get_run(run_id)?.map_or_else(|| plan.base.clone(), |run| run.base_model);
        let metrics_json = pyjson::dumps_ascii(&trained.metrics);
        let model_id = self.store.add_model(&NewModel {
            name: format!("Trained {}", minute_now()),
            kind: "trained".to_string(),
            path: model_path,
            classes_json: pyjson::dumps_ascii(&exported.classes),
            base_model,
            metrics_json: metrics_json.clone(),
            created_ts: tailcam_store::now(),
            task: plan.task.to_string(),
        })?;
        if let (Some(job), Some(artifact)) = (&job, &artifact) {
            managed::alias(&job.service, "model", model_id, "file", artifact)?;
            job.release()?;
            self.storage_jobs.lock().remove(&run_id);
        }
        self.store.update_run(
            run_id,
            &RunPatch {
                status: Some("complete"),
                model_id: Some(model_id),
                epoch: Some(plan.epochs),
                metrics_json: Some(metrics_json),
                ended_ts: Some(tailcam_store::now()),
                ..RunPatch::default()
            },
        )?;
        Ok(RunEnd::Complete { model_id, metrics: trained.metrics })
    }

    /// Record a finished epoch. A job under unified storage is also checked
    /// against its budget, and stopped if it has outgrown it.
    pub(crate) fn training_epoch(
        &self,
        run_id: i64,
        epoch: i64,
        job: Option<&ProducerWorkspace>,
    ) -> std::result::Result<(), String> {
        if let Some(job) = job {
            job.check(0).map_err(|error| error.to_string())?;
        }
        // A row that cannot be updated is no reason to stop training.
        let _ =
            self.store.update_run(run_id, &RunPatch { epoch: Some(epoch), ..RunPatch::default() });
        Ok(())
    }

    fn notify_run(
        &self,
        plan: &RunPlan,
        status: &str,
        model_id: Option<i64>,
        metrics: Option<&Map<String, Value>>,
    ) {
        if let Some(notifier) = &self.notifier {
            notifier(&RunNotice {
                run_id: plan.run_id,
                dataset_id: plan.dataset_id,
                status,
                model_id,
                metrics,
            });
        }
    }
}

/// Pixels for a model to look at: large enough that neither the detector
/// (416 pixels on both axes) nor a vision model (768 wide) is starved, and
/// no larger than is cheap to decode. Boxes are fractions of the frame, so
/// they mean the same at any size.
pub(crate) fn labeling_pixels(frame: &Frame) -> Option<Arc<RgbImage>> {
    let for_detector = (416 * u64::from(frame.width)).div_ceil(u64::from(frame.height.max(1)));
    frame.rgb_at_least(for_detector.clamp(768, 4096) as u32)
}

/// A stored box, to be written again unchanged.
fn kept(record: AnnotationRecord) -> NewAnnotation {
    NewAnnotation {
        label: record.label,
        cx: record.cx,
        cy: record.cy,
        w: record.w,
        h: record.h,
        created_ts: record.created_ts,
    }
}

/// Sleep for `seconds` unless `stop` is set first. Checked four times a
/// second, so stopping never waits for a whole interval.
pub(crate) fn sleep_unless(stop: &AtomicBool, seconds: f64) {
    let deadline = Instant::now() + Duration::from_secs_f64(seconds.max(0.0));
    while Instant::now() < deadline && !stop.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(250));
    }
}
