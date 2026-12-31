//! The active-learning loop: capture, label, route, review, sync, train.
//!
//! Ported from `src/tailcam/activelearning/service.py` and the pure parts of
//! `labelstudio.py`. A background thread takes frames on an interval, from
//! the cameras or from a dataset, and asks the labelling model what is in
//! each. What happens next is the "active" in active learning:
//!
//! - every box at or above the confidence threshold: the frame is kept as a
//!   machine-labelled sample with its boxes;
//! - any box below it (or, if asked for, a frame with no box at all): the
//!   frame goes to Label Studio for a person to look at, with the model's
//!   boxes attached, so they correct instead of starting from nothing.
//!
//! The loop never holds up a request: start, stop, sync and train are all
//! safe to call from a handler.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use parking_lot::{Mutex, RwLock};
use serde_json::{json, Map, Value};
use tailcam_ai::addon::{FinetuneJob, LabelStudio, LabelStudioError, LabelStudioSettings, Vlm};
use tailcam_ai::annotations::{
    to_florence_od_string, to_label_studio_task, to_qwen_json, AnnotatedFrame, FrameAnnotation,
};
use tailcam_ai::Detection;
use tailcam_capture::{CameraManager, ONE_SHOT_TIMEOUT};
use tailcam_core::config::{ActiveLearningConfig, AppConfig};
use tailcam_core::pyjson;
use tailcam_imaging::{jpeg, RgbImage};
use tailcam_store::{
    NewAnnotation, NewModel, NewReviewItem, NewRun, NewSample, RunPatch, RunRecord, SampleRecord,
    Store,
};

use crate::backends::{Backend, BackendSources};
use crate::managed;
use crate::pytext::{minute_now, py_int, py_repr, truncated};
use crate::training::{labeling_pixels, sleep_unless, Picture, TrainingService};
use crate::{Result, StudioError};

/// A machine-labelled sample the model was sure about.
const SAMPLE_SOURCE_AUTO: &str = "active-auto";
/// A sample waiting for, or carrying, a person's labels.
const SAMPLE_SOURCE_REVIEW: &str = "active-review";
/// A frame file larger than this is not sent inline: as a data URI it would
/// be a third larger again.
const MAX_INLINE_BYTES: u64 = 20 * 1024 * 1024;
const ALL_SAMPLES: i64 = 1_000_000;

/// What happens to a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// A confident machine label.
    Auto,
    /// A person should look.
    Review,
    /// Nothing to learn from.
    Skip,
}

/// Decide what happens to a frame. Failed inference is a skip: a model that
/// is unwell must not flood Label Studio. An empty frame is only reviewed
/// when the user asked for that.
pub fn route_frame(detections: Option<&[Detection]>, threshold: f64, review_empty: bool) -> Route {
    match detections {
        None => Route::Skip,
        Some([]) if review_empty => Route::Review,
        Some([]) => Route::Skip,
        Some(found) if found.iter().all(|d| d.confidence >= threshold) => Route::Auto,
        Some(_) => Route::Review,
    }
}

/// Counters of the current session, or of the last one.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionStats {
    pub running: bool,
    pub started_ts: Option<f64>,
    pub frames_processed: i64,
    pub auto_labeled: i64,
    pub sent_for_review: i64,
    pub skipped: i64,
    pub errors: i64,
    pub last_error: String,
    pub labeling_model: String,
    pub dataset_id: i64,
    /// A session over a dataset: the samples it has already looked at.
    seen_sample_ids: HashSet<i64>,
}

struct Session {
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    done: Receiver<()>,
    backend: Arc<Backend>,
}

pub struct ActiveLearningService {
    manager: Arc<CameraManager>,
    store: Arc<Store>,
    config: Arc<RwLock<AppConfig>>,
    training: Arc<TrainingService>,
    host: String,
    sources: BackendSources,
    pub label_studio: Arc<dyn LabelStudio>,
    session: Mutex<Option<Session>>,
    stats: Mutex<SessionStats>,
    run_stops: Mutex<HashMap<i64, Arc<AtomicBool>>>,
}

/// The Label Studio part of the settings, as they are right now.
pub fn label_studio_settings(config: &ActiveLearningConfig) -> LabelStudioSettings {
    LabelStudioSettings {
        url: config.label_studio_url.clone(),
        token: config.label_studio_token.clone(),
        project_id: config.project_id,
        project_name: config.project_name.clone(),
    }
}

/// A frame file as a data URI, which Label Studio shows with no shared
/// folder or served URL: it and this node need not see the same disk.
fn image_data_uri(image_path: &str) -> std::result::Result<String, LabelStudioError> {
    let path = Path::new(image_path);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let meta = std::fs::metadata(path)
        .map_err(|_| LabelStudioError(format!("frame file missing: {name}")))?;
    if meta.len() > MAX_INLINE_BYTES {
        return Err(LabelStudioError(format!("frame too large to inline: {name}")));
    }
    let suffix = path
        .extension()
        .map(|extension| extension.to_string_lossy().to_lowercase())
        .filter(|suffix| !suffix.is_empty())
        .unwrap_or_else(|| "jpeg".to_string());
    let mime = if suffix == "jpg" { "jpeg" } else { &suffix };
    let bytes =
        std::fs::read(path).map_err(|_| LabelStudioError(format!("frame file missing: {name}")))?;
    Ok(format!(
        "data:image/{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

/// The id of the dataset a `dataset:<id>` source names, if it is a number.
fn dataset_of(source: &str) -> Option<Option<i64>> {
    source.strip_prefix("dataset:").map(py_int)
}

impl ActiveLearningService {
    pub fn new(
        manager: Arc<CameraManager>,
        training: Arc<TrainingService>,
        sources: BackendSources,
        label_studio: Arc<dyn LabelStudio>,
    ) -> Self {
        Self {
            manager,
            store: training.store.clone(),
            config: training.config.clone(),
            host: training.host.clone(),
            training,
            sources,
            label_studio,
            session: Mutex::new(None),
            stats: Mutex::new(SessionStats::default()),
            run_stops: Mutex::new(HashMap::new()),
        }
    }

    pub fn sources(&self) -> &BackendSources {
        &self.sources
    }

    fn settings(&self) -> ActiveLearningConfig {
        self.config.read().active_learning.clone()
    }

    // -- lifecycle -----------------------------------------------------------
    /// Check the settings and start watching. Fails with a message for the
    /// user when something is in the way (an unknown model, Label Studio out
    /// of reach), and then nothing is left half-started.
    pub fn start(self: &Arc<Self>) -> Result<()> {
        let roles = self.training.roles;
        roles.require_training()?;
        roles.require_analysis()?;
        if self.is_running() {
            return Err(StudioError::Invalid("active learning is already running".to_string()));
        }
        let settings = self.settings();
        let storage = &self.sources.storage;
        if managed::enabled(storage)?
            && settings.source.starts_with("dataset:")
            && storage.get_policy()?.zero_local_media
        {
            return Err(StudioError::refused(
                "workspace_forbidden",
                "Dataset labeling requires a bounded local workspace",
            ));
        }
        let backend = Backend::build(&settings.labeling_model, &self.sources).ok_or_else(|| {
            StudioError::Invalid(format!("unknown labeling model '{}'", settings.labeling_model))
        })?;
        let info = backend.info()?;
        if !info.available {
            return Err(StudioError::Invalid(format!(
                "labeling model {} is not available: {}",
                info.name, info.detail
            )));
        }
        // Label Studio is checked now, connection and project both, so the
        // loop never finds out about a bad token in the middle of a session.
        let prepared = (|| -> Result<i64> {
            backend.prepare()?;
            let dataset_id = self.resolve_dataset()?;
            let labels = self.label_names()?;
            let settings = label_studio_settings(&self.settings());
            let project_id = self.label_studio.ensure_project(&settings, &labels)?;
            let mut config = self.config.write();
            // A project found by name or newly created is remembered.
            config.active_learning.project_id = project_id;
            config.save().map_err(|error| StudioError::Config(error.to_string()))?;
            Ok(dataset_id)
        })();
        let dataset_id = match prepared {
            Ok(dataset_id) => dataset_id,
            Err(error) => {
                backend.shutdown();
                return Err(error);
            }
        };
        let backend = Arc::new(backend);
        let stop = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let (finished, done) = mpsc::channel();
        *self.stats.lock() = SessionStats {
            running: true,
            started_ts: Some(tailcam_store::now()),
            labeling_model: settings.labeling_model.clone(),
            dataset_id,
            ..SessionStats::default()
        };
        let (service, thread_stop, thread_alive, thread_backend) =
            (self.clone(), stop.clone(), alive.clone(), backend.clone());
        std::thread::Builder::new().name("active-learning".to_string()).spawn(move || {
            service.run(&thread_backend, &thread_stop);
            thread_alive.store(false, Ordering::Release);
            let _ = finished.send(());
        })?;
        *self.session.lock() = Some(Session { stop, alive, done, backend });
        tracing::info!(
            "active learning started: model={} source={} threshold={:.2} dataset={dataset_id}",
            settings.labeling_model,
            settings.source,
            settings.confidence_threshold
        );
        Ok(())
    }

    pub fn stop(&self) {
        let session = self.session.lock().take();
        let Some(session) = session else {
            self.stats.lock().running = false;
            return;
        };
        session.stop.store(true, Ordering::Release);
        let _ = session.done.recv_timeout(Duration::from_secs(6));
        if session.alive.load(Ordering::Acquire) {
            // Still inside a frame: the model stays loaded, and its
            // workspace stays held, until the thread lets go of it.
            *self.session.lock() = Some(session);
            return;
        }
        session.backend.shutdown();
        self.stats.lock().running = false;
    }

    pub fn is_running(&self) -> bool {
        self.session.lock().as_ref().is_some_and(|session| session.alive.load(Ordering::Acquire))
    }

    pub fn shutdown(&self) {
        self.stop();
    }

    /// The counters as they are now.
    pub fn stats(&self) -> SessionStats {
        let mut stats = self.stats.lock().clone();
        stats.running = self.is_running();
        stats
    }

    // -- setup helpers ---------------------------------------------------------
    /// The dataset this session writes into. A session over a dataset labels
    /// that dataset in place; otherwise it is the configured dataset, made
    /// now if there is none.
    fn resolve_dataset(&self) -> Result<i64> {
        let settings = self.settings();
        if let Some(named) = dataset_of(&settings.source) {
            let dataset_id = named.ok_or_else(|| {
                StudioError::Invalid(format!("bad dataset source '{}'", settings.source))
            })?;
            if self.store.get_dataset(dataset_id)?.is_none() {
                return Err(StudioError::Invalid(format!(
                    "source dataset #{dataset_id} not found"
                )));
            }
            return Ok(dataset_id);
        }
        if settings.dataset_id != 0 && self.store.get_dataset(settings.dataset_id)?.is_some() {
            return Ok(settings.dataset_id);
        }
        let created = self.training.create_dataset("Active learning", "", "detection")?;
        self.config.write().active_learning.dataset_id = created.id;
        Ok(created.id)
    }

    /// The classes offered in the Label Studio project: the configured ones,
    /// and whatever the target dataset has already been annotated with.
    fn label_names(&self) -> Result<Vec<String>> {
        let (mut names, dataset_id) = {
            let config = self.config.read();
            (config.training.classes.clone(), config.active_learning.dataset_id)
        };
        if dataset_id != 0 {
            for (label, _) in self.store.dataset_annotation_label_counts(dataset_id)? {
                if !names.contains(&label) {
                    names.push(label);
                }
            }
        }
        names.retain(|name| !name.is_empty() && name != "nothing");
        if names.is_empty() {
            names.push("object".to_string());
        }
        Ok(names)
    }

    // -- the loop ---------------------------------------------------------------
    fn run(&self, backend: &Backend, stop: &AtomicBool) {
        while !stop.load(Ordering::Acquire) {
            let settings = self.settings();
            let pass = if settings.source.starts_with("dataset:") {
                self.process_dataset_batch(backend, stop, 8)
            } else {
                self.process_cameras(backend, stop, &settings).map(|()| false)
            };
            // Whatever goes wrong is shown, and the loop goes on.
            let pause = match pass {
                Ok(true) => settings.interval_seconds.max(5.0),
                Ok(false) => settings.interval_seconds.max(1.0),
                Err(error) => {
                    tracing::warn!("active learning loop error: {error}");
                    let mut stats = self.stats.lock();
                    stats.errors += 1;
                    stats.last_error = truncated(&error.to_string(), 300);
                    settings.interval_seconds.max(2.0)
                }
            };
            sleep_unless(stop, pause);
        }
    }

    fn process_cameras(
        &self,
        backend: &Backend,
        stop: &AtomicBool,
        settings: &ActiveLearningConfig,
    ) -> Result<()> {
        let camera_ids = match settings.source.strip_prefix("camera:") {
            Some(camera_id) => vec![camera_id.to_string()],
            None => self.manager.list().into_iter().map(|camera| camera.descriptor.id).collect(),
        };
        for camera_id in camera_ids {
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            let Some(buffer) = self.manager.get_buffer(&camera_id) else { continue };
            let Some(frame) = buffer.await_fresh(ONE_SHOT_TIMEOUT) else { continue };
            let Some(image) = labeling_pixels(&frame) else { continue };
            self.handle_frame(backend, &image, &Picture::Frame(&frame), &camera_id, None)?;
        }
        Ok(())
    }

    /// Label the samples of the source dataset nothing has looked at yet.
    /// True when there was nothing left to do.
    fn process_dataset_batch(
        &self,
        backend: &Backend,
        stop: &AtomicBool,
        batch: usize,
    ) -> Result<bool> {
        let (dataset_id, seen) = {
            let stats = self.stats.lock();
            (stats.dataset_id, stats.seen_sample_ids.clone())
        };
        // The query leaves out samples with boxes and samples under review.
        // The ones this session already looked at (frames the model saw
        // nothing in) are left out here, so ask for enough rows to still
        // have a full batch afterwards, and not for the whole table.
        let window =
            self.store.list_unprocessed_samples(dataset_id, (batch + seen.len()) as i64)?;
        let todo: Vec<SampleRecord> =
            window.into_iter().filter(|sample| !seen.contains(&sample.id)).collect();
        let storage = &self.sources.storage;
        for sample in todo.iter().take(batch) {
            if stop.load(Ordering::Acquire) {
                return Ok(false);
            }
            self.stats.lock().seen_sample_ids.insert(sample.id);
            let managed =
                storage.catalog.resolve_alias("sample", &sample.id.to_string(), "file")?;
            let lease = match &managed {
                Some(artifact) => Some(storage.workspace_for_artifact(
                    &artifact.artifact_id,
                    storage.get_policy()?.workspace_max_bytes / 4,
                )?),
                None => None,
            };
            let handled = (|| -> Result<()> {
                let source = match (&managed, &lease) {
                    (Some(artifact), Some(lease)) => {
                        storage.materialize(&artifact.artifact_id, lease)?
                    }
                    _ => PathBuf::from(&sample.path),
                };
                // A file that is gone or is not a picture is passed over.
                let Some(image) =
                    std::fs::read(&source).ok().and_then(|bytes| jpeg::decode(&bytes).ok())
                else {
                    return Ok(());
                };
                let picture = Picture::Image(&image);
                self.handle_frame(backend, &image, &picture, &sample.camera_id, Some(sample))
            })();
            if let Some(lease) = lease {
                lease.release(true)?;
            }
            handled?;
        }
        Ok(todo.is_empty())
    }

    // -- per-frame handling -------------------------------------------------------
    fn handle_frame(
        &self,
        backend: &Backend,
        image: &RgbImage,
        picture: &Picture<'_>,
        camera_id: &str,
        existing: Option<&SampleRecord>,
    ) -> Result<()> {
        let settings = self.settings();
        let detections = backend.predict(image)?;
        let route = route_frame(
            detections.as_deref(),
            settings.confidence_threshold,
            settings.review_empty_frames,
        );
        {
            let mut stats = self.stats.lock();
            stats.frames_processed += 1;
            if route == Route::Skip {
                stats.skipped += 1;
                return Ok(());
            }
            let cap = settings.max_review_per_session;
            if route == Route::Review && cap > 0 && stats.sent_for_review >= cap {
                stats.skipped += 1;
                stats.last_error =
                    "review cap reached for this session (max_review_per_session)".to_string();
                return Ok(());
            }
        }
        let annotations: Vec<FrameAnnotation> =
            detections.iter().flatten().map(FrameAnnotation::machine).collect();
        let sample = match existing {
            Some(sample) => sample.clone(),
            None => match self.save_sample(picture, camera_id, route, &annotations)? {
                Some(sample) => sample,
                None => return Ok(()),
            },
        };
        if route == Route::Auto {
            self.apply_machine_labels(sample.id, &annotations)?;
            self.stats.lock().auto_labeled += 1;
            return Ok(());
        }
        // A sample that was stored as an artifact keeps the name it is
        // reviewed under even if the policy is switched off meanwhile.
        let storage = &self.sources.storage;
        let managed =
            storage.catalog.resolve_alias("sample", &sample.id.to_string(), "file")?.is_some();
        let submitted = (|| -> std::result::Result<i64, LabelStudioError> {
            let frame = AnnotatedFrame {
                image_path: if managed {
                    format!("tailcam-sample:{}", sample.id)
                } else {
                    sample.path.clone()
                },
                annotations: annotations.clone(),
                camera_id: camera_id.to_string(),
                timestamp: sample.created_ts,
                labeling_model: settings.labeling_model.clone(),
                ..AnnotatedFrame::default()
            };
            let image_data = if managed {
                // The bytes may be on another node: send the frame itself.
                let bytes = picture.jpeg().unwrap_or_default();
                if bytes.len() > 16 * 1024 * 1024 {
                    return Err(LabelStudioError(
                        "Review image exceeds the 16 MiB limit".to_string(),
                    ));
                }
                format!(
                    "data:image/jpeg;base64,{}",
                    base64::engine::general_purpose::STANDARD.encode(bytes)
                )
            } else {
                image_data_uri(&frame.image_path)?
            };
            let task = to_label_studio_task(&frame, &image_data, &settings.labeling_model);
            self.label_studio.submit_frame(
                &label_studio_settings(&settings),
                settings.project_id,
                &task,
            )
        })();
        let task_id = match submitted {
            Ok(task_id) => task_id,
            Err(error) => {
                let mut stats = self.stats.lock();
                stats.errors += 1;
                stats.last_error = error.0;
                return Ok(());
            }
        };
        let dataset_id = self.stats.lock().dataset_id;
        self.store.add_review_item(&NewReviewItem {
            sample_id: sample.id,
            dataset_id,
            ls_project_id: settings.project_id,
            ls_task_id: task_id,
            status: "pending".to_string(),
            labeling_model: settings.labeling_model.clone(),
            confidence: annotations.iter().filter_map(|a| a.confidence).reduce(f64::min),
            created_ts: tailcam_store::now(),
        })?;
        self.stats.lock().sent_for_review += 1;
        Ok(())
    }

    fn apply_machine_labels(&self, sample_id: i64, annotations: &[FrameAnnotation]) -> Result<()> {
        self.training.roles.require_training()?;
        let created_ts = tailcam_store::now();
        let records: Vec<NewAnnotation> =
            annotations.iter().map(|a| boxed(a, created_ts)).collect();
        // The most confident box names the sample; the first of equals.
        let Some(top) = annotations.iter().reduce(|best, a| {
            if a.confidence.unwrap_or(0.0) > best.confidence.unwrap_or(0.0) {
                a
            } else {
                best
            }
        }) else {
            return Ok(());
        };
        let artifact =
            self.training.publish_annotation(sample_id, Some(&top.label), &records, None)?;
        self.store.replace_annotations(sample_id, &records)?;
        self.store.set_sample_machine_label(sample_id, &top.label, top.confidence)?;
        if let Some(artifact) = artifact {
            managed::alias(&self.sources.storage, "sample", sample_id, "annotation", &artifact)?;
        }
        Ok(())
    }

    /// Keep a frame as a sample of the session's dataset. `None` if its file
    /// could not be written, which costs this frame and nothing else.
    fn save_sample(
        &self,
        picture: &Picture<'_>,
        camera_id: &str,
        route: Route,
        annotations: &[FrameAnnotation],
    ) -> Result<Option<SampleRecord>> {
        self.training.roles.require_training()?;
        let dataset_id = self.stats.lock().dataset_id;
        let source = if route == Route::Auto { SAMPLE_SOURCE_AUTO } else { SAMPLE_SOURCE_REVIEW };
        let confidence = annotations.iter().filter_map(|a| a.confidence).reduce(f64::min);
        let storage = &self.sources.storage;
        let record = if managed::enabled(storage)? {
            let mut metadata = Map::new();
            metadata.insert("dataset_id".to_string(), dataset_id.into());
            let decision = if route == Route::Auto { "auto" } else { "review" };
            metadata.insert("decision".to_string(), decision.into());
            metadata.insert("host".to_string(), self.host.clone().into());
            let unreadable = || StudioError::Invalid("the frame could not be encoded".to_string());
            let (artifact, thumb) = managed::store_image(
                storage,
                picture.size(),
                &picture.jpeg().ok_or_else(unreadable)?,
                &picture.managed_thumbnail().ok_or_else(unreadable)?,
                camera_id,
                &metadata,
                None,
            )?;
            let thumb_path = managed::local_path(storage, &thumb)?;
            let record = NewSample {
                dataset_id,
                path: managed::local_path(storage, &artifact)?,
                thumb: Some(thumb_path).filter(|path| !path.is_empty()),
                label: None,
                source: source.to_string(),
                camera_id: camera_id.to_string(),
                host: self.host.clone(),
                created_ts: picture.taken_ts(),
                confidence,
            };
            let sample_id = self.store.add_sample(&record)?;
            managed::alias(storage, "sample", sample_id, "file", &artifact)?;
            managed::alias(storage, "sample", sample_id, "thumbnail", &thumb)?;
            (sample_id, record)
        } else {
            let camera_name = if camera_id.is_empty() { "frame" } else { camera_id };
            let written = match self.training.write_sample_files(
                dataset_id,
                "al_",
                camera_name,
                picture,
                picture.taken_ts(),
            ) {
                Ok(written) => written,
                Err(StudioError::Io(error)) => {
                    tracing::warn!("active learning: could not write frame: {error}");
                    return Ok(None);
                }
                Err(other) => return Err(other),
            };
            let record = NewSample {
                dataset_id,
                path: written.path.display().to_string(),
                thumb: written.thumb.map(|thumb| thumb.display().to_string()),
                label: None,
                source: source.to_string(),
                camera_id: camera_id.to_string(),
                host: self.host.clone(),
                created_ts: written.ts,
                confidence,
            };
            (self.store.add_sample(&record)?, record)
        };
        let (id, record) = record;
        Ok(Some(SampleRecord {
            id,
            dataset_id: record.dataset_id,
            path: record.path,
            thumb: record.thumb,
            label: record.label,
            source: record.source,
            camera_id: record.camera_id,
            host: record.host,
            created_ts: record.created_ts,
            confidence: record.confidence,
        }))
    }

    // -- syncing completed annotations ------------------------------------------
    /// Fetch the annotations people finished in Label Studio and write them
    /// onto their samples: `{"completed", "pending", "dataset_version"}`.
    pub fn sync(&self) -> Result<Value> {
        self.training.roles.require_training()?;
        let settings = self.settings();
        let pending = self.store.list_review_items(Some("pending"), 1000)?;
        let pending_now = |service: &Self| -> Result<i64> {
            Ok(service.store.review_counts()?.get("pending").copied().unwrap_or(0))
        };
        if pending.is_empty() {
            return Ok(
                json!({"completed": 0, "pending": pending_now(self)?, "dataset_version": 0}),
            );
        }
        // A completed task names its sample by the frame's path, or by the
        // sample's own name when the frame is an artifact.
        let mut by_path: HashMap<String, usize> = HashMap::new();
        for (index, item) in pending.iter().enumerate() {
            if let Some(sample) = self.store.get_sample(item.sample_id)? {
                by_path.insert(sample.path, index);
            }
        }
        for (index, item) in pending.iter().enumerate() {
            by_path.insert(format!("tailcam-sample:{}", item.sample_id), index);
        }
        let mut project_ids: BTreeSet<i64> =
            pending.iter().map(|item| item.ls_project_id).filter(|id| *id != 0).collect();
        if project_ids.is_empty() && settings.project_id != 0 {
            project_ids.insert(settings.project_id);
        }
        let mut completed = 0;
        let mut touched: BTreeSet<i64> = BTreeSet::new();
        let ts = tailcam_store::now();
        let ls_settings = label_studio_settings(&settings);
        for project_id in project_ids {
            for task in self.label_studio.pull_completed(&ls_settings, project_id)? {
                let Some(item) = by_path.get(&task.image_path).map(|index| &pending[*index]) else {
                    continue;
                };
                let records: Vec<NewAnnotation> =
                    task.annotations.iter().map(|a| boxed(a, ts)).collect();
                // The largest box names the sample; the first of equals.
                let Some(top) = task.annotations.iter().reduce(|best, a| {
                    if a.w * a.h > best.w * best.h {
                        a
                    } else {
                        best
                    }
                }) else {
                    continue;
                };
                let artifact = self.training.publish_annotation(
                    item.sample_id,
                    Some(&top.label),
                    &records,
                    None,
                )?;
                self.store.replace_annotations(item.sample_id, &records)?;
                self.store.set_sample_label(item.sample_id, Some(&top.label))?;
                if let Some(artifact) = artifact {
                    let storage = &self.sources.storage;
                    managed::alias(storage, "sample", item.sample_id, "annotation", &artifact)?;
                }
                let task_id = if task.task_id != 0 { task.task_id } else { item.ls_task_id };
                self.store.complete_review_item(item.id, ts, task_id)?;
                touched.insert(item.dataset_id);
                completed += 1;
            }
        }
        let mut version = 0;
        for dataset_id in touched {
            version = self.store.bump_dataset_version(dataset_id)?;
        }
        if completed > 0 {
            tracing::info!("active learning: synced {completed} human annotation(s)");
        }
        Ok(json!({
            "completed": completed,
            "pending": pending_now(self)?,
            "dataset_version": version,
        }))
    }

    // -- fine-tuning ----------------------------------------------------------------
    /// Fine-tune the configured target on what has been gathered. `yolo`
    /// goes to the training service: the same runs, the same registry. The
    /// vision models have their own trainers, and report through the same
    /// run row, so progress and errors show up in the same place.
    pub fn train(self: &Arc<Self>, epochs: Option<i64>) -> Result<Option<RunRecord>> {
        self.training.roles.require_training()?;
        let settings = self.settings();
        let mut dataset_id = settings.dataset_id;
        if let Some(named) = dataset_of(&settings.source) {
            let text = settings.source.split_once(':').map_or("", |(_, id)| id);
            dataset_id = named.ok_or_else(|| {
                StudioError::Invalid(format!(
                    "invalid literal for int() with base 10: {}",
                    py_repr(text)
                ))
            })?;
        }
        if dataset_id == 0 || self.store.get_dataset(dataset_id)?.is_none() {
            return Err(StudioError::Invalid(
                "no active-learning dataset yet — run a session first".to_string(),
            ));
        }
        let target = settings.finetune_model.as_str();
        if target == "yolo" {
            return self.training.train(dataset_id, None, epochs, None);
        }
        let Some(vlm) = Vlm::from_id(target) else {
            return Err(StudioError::Invalid(format!("unknown fine-tune target '{target}'")));
        };
        if managed::enabled(&self.sources.storage)? {
            return Err(StudioError::refused(
                "unsupported_cache_control",
                "Unified VLM fine-tuning requires an isolated worker to contain dependency and \
                 compiler caches. Use preprovisioned YOLO weights for local training.",
            ));
        }
        let support = self.sources.vision.finetuner(vlm).info();
        if !support.available {
            return Err(StudioError::Unavailable(format!(
                "{} fine-tuning unavailable: {}",
                support.name, support.detail
            )));
        }
        if self.training.has_active_run()? {
            return Err(StudioError::Unavailable(
                "a training run is already in progress — stop it or wait for it to finish"
                    .to_string(),
            ));
        }
        let default_epochs = if vlm == Vlm::Florence2 { 3 } else { 1 };
        let epochs = epochs.filter(|epochs| *epochs != 0).unwrap_or(default_epochs);
        let run_id = self.store.add_run(&NewRun {
            dataset_id,
            base_model: target.to_string(),
            status: "queued".to_string(),
            params_json: pyjson::dumps_ascii(
                &json!({"epochs": epochs, "task": "detection", "target": target}),
            ),
            epochs,
            created_ts: tailcam_store::now(),
        })?;
        let stop = Arc::new(AtomicBool::new(false));
        self.run_stops.lock().insert(run_id, stop.clone());
        let service = self.clone();
        std::thread::Builder::new().name(format!("al-train-{run_id}")).spawn(move || {
            service.vlm_train_job(run_id, dataset_id, vlm, epochs, &stop);
        })?;
        Ok(self.store.get_run(run_id)?)
    }

    /// Ask a vision-model fine-tune to stop. False if it is not running here.
    pub fn stop_run(&self, run_id: i64) -> bool {
        match self.run_stops.lock().get(&run_id) {
            Some(stop) => {
                stop.store(true, Ordering::Release);
                true
            }
            None => false,
        }
    }

    /// Each annotated image with the text the model should learn to answer.
    fn export_pairs(&self, dataset_id: i64, vlm: Vlm) -> Result<Vec<(PathBuf, String)>> {
        let mut pairs = Vec::new();
        for sample in self.store.list_samples(dataset_id, None, ALL_SAMPLES, 0)? {
            let source = PathBuf::from(&sample.path);
            if !source.is_file() {
                continue;
            }
            let boxes: Vec<FrameAnnotation> = self
                .store
                .list_annotations(sample.id)?
                .iter()
                .map(|b| FrameAnnotation::human(&b.label, b.cx, b.cy, b.w, b.h))
                .collect();
            if boxes.is_empty() {
                continue;
            }
            match vlm {
                Vlm::Florence2 => pairs.push((source, to_florence_od_string(&boxes))),
                Vlm::Qwen => {
                    // Its boxes are in pixels, so the picture's size matters.
                    let size = std::fs::read(&source).ok().and_then(|b| jpeg::dimensions(&b));
                    let Some((width, height)) = size else { continue };
                    pairs.push((source, to_qwen_json(&boxes, width, height)));
                }
            }
        }
        Ok(pairs)
    }

    fn vlm_train_job(
        &self,
        run_id: i64,
        dataset_id: i64,
        vlm: Vlm,
        epochs: i64,
        stop: &AtomicBool,
    ) {
        let ended = self.run_vlm_training(run_id, dataset_id, vlm, epochs, stop);
        if let Err(error) = ended {
            tracing::error!("active learning: fine-tune run {run_id} failed: {error}");
            let failed = self.store.update_run(
                run_id,
                &RunPatch {
                    status: Some("error"),
                    log: Some(truncated(&error.to_string(), 500)),
                    ended_ts: Some(tailcam_store::now()),
                    ..RunPatch::default()
                },
            );
            if let Err(error) = failed {
                tracing::error!("active learning: fine-tune run {run_id}: {error}");
            }
        }
        self.run_stops.lock().remove(&run_id);
    }

    fn run_vlm_training(
        &self,
        run_id: i64,
        dataset_id: i64,
        vlm: Vlm,
        epochs: i64,
        stop: &AtomicBool,
    ) -> Result<()> {
        self.store.update_run(
            run_id,
            &RunPatch {
                status: Some("preparing"),
                started_ts: Some(tailcam_store::now()),
                ..RunPatch::default()
            },
        )?;
        let samples = self.export_pairs(dataset_id, vlm)?;
        if samples.is_empty() {
            return Err(StudioError::Invalid(
                "no annotated samples — label some frames first".to_string(),
            ));
        }
        self.store.update_run(
            run_id,
            &RunPatch {
                status: Some("training"),
                log: Some(format!("{} annotated sample(s)", samples.len())),
                ..RunPatch::default()
            },
        )?;
        let out_dir = self.training.paths.models_dir().join(format!("run-{run_id}")).join(vlm.id());
        let trained = self
            .sources
            .vision
            .finetuner(vlm)
            .finetune(
                &FinetuneJob { samples, out_dir, epochs },
                &mut |epoch| self.training.training_epoch(run_id, epoch, None),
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
            return Ok(());
        }
        let mut classes: Vec<String> = self
            .store
            .dataset_annotation_label_counts(dataset_id)?
            .into_iter()
            .map(|(label, _)| label)
            .collect();
        classes.sort();
        let metrics_json = pyjson::dumps_ascii(&trained.metrics);
        let model_id = self.store.add_model(&NewModel {
            name: format!("{} fine-tune {}", vlm.name(), minute_now()),
            kind: "trained".to_string(),
            path: trained.model_path.display().to_string(),
            classes_json: pyjson::dumps_ascii(&classes),
            base_model: vlm.id().to_string(),
            metrics_json: metrics_json.clone(),
            created_ts: tailcam_store::now(),
            task: "detection".to_string(),
        })?;
        self.store.update_run(
            run_id,
            &RunPatch {
                status: Some("complete"),
                model_id: Some(model_id),
                epoch: Some(epochs),
                metrics_json: Some(metrics_json),
                ended_ts: Some(tailcam_store::now()),
                ..RunPatch::default()
            },
        )?;
        tracing::info!(
            "active learning: {} fine-tune run {run_id} complete -> model {model_id}",
            vlm.id()
        );
        Ok(())
    }
}

fn boxed(annotation: &FrameAnnotation, created_ts: f64) -> NewAnnotation {
    NewAnnotation {
        label: annotation.label.clone(),
        cx: annotation.cx,
        cy: annotation.cy,
        w: annotation.w,
        h: annotation.h,
        created_ts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(confidence: f64) -> Detection {
        Detection { label: "cat".to_string(), confidence, cx: 0.5, cy: 0.5, w: 0.2, h: 0.2 }
    }

    #[test]
    fn frames_are_routed_by_how_sure_the_model_is() {
        assert_eq!(route_frame(None, 0.6, true), Route::Skip);
        assert_eq!(route_frame(Some(&[]), 0.6, false), Route::Skip);
        assert_eq!(route_frame(Some(&[]), 0.6, true), Route::Review);
        assert_eq!(route_frame(Some(&[found(0.6), found(0.9)]), 0.6, false), Route::Auto);
        assert_eq!(route_frame(Some(&[found(0.59), found(0.9)]), 0.6, false), Route::Review);
    }

    #[test]
    fn a_dataset_source_names_its_dataset() {
        assert_eq!(dataset_of("cameras"), None);
        assert_eq!(dataset_of("camera:1"), None);
        assert_eq!(dataset_of("dataset:7"), Some(Some(7)));
        assert_eq!(dataset_of("dataset: 7"), Some(Some(7)));
        assert_eq!(dataset_of("dataset:abc"), Some(None));
        assert_eq!(dataset_of("dataset:"), Some(None));
    }

    #[test]
    fn a_frame_file_becomes_a_data_uri() {
        let dir = std::env::temp_dir().join(format!("tailcam-uri-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let jpg = dir.join("frame.JPG");
        std::fs::write(&jpg, b"abc").unwrap();
        assert_eq!(
            image_data_uri(&jpg.display().to_string()).unwrap(),
            "data:image/jpeg;base64,YWJj"
        );
        let png = dir.join("frame.png");
        std::fs::write(&png, b"abc").unwrap();
        assert_eq!(
            image_data_uri(&png.display().to_string()).unwrap(),
            "data:image/png;base64,YWJj"
        );
        let bare = dir.join("frame");
        std::fs::write(&bare, b"abc").unwrap();
        assert!(image_data_uri(&bare.display().to_string())
            .unwrap()
            .starts_with("data:image/jpeg;"));
        let missing = image_data_uri(&dir.join("gone.jpg").display().to_string()).unwrap_err();
        assert_eq!(missing.0, "frame file missing: gone.jpg");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
