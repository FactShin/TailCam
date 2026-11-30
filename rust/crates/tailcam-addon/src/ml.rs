//! Training and running your own models, seen from the server.
//!
//! The libraries (Ultralytics, PyTorch) live in the add-on's `ml` service.
//! This is the server's end: is an engine there, train this, load that model
//! and run it on a frame. The service is heavy (PyTorch alone is hundreds of
//! megabytes of memory), so it only runs while a model is loaded or a
//! training run is in progress, and is stopped when the last of those ends.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use tailcam_ai::{Analysis, Detection};
use tailcam_imaging::{jpeg, RgbImage};

use crate::python;
use crate::service::{AddonError, Launcher, Service};

/// Importing PyTorch takes seconds, more on a small machine.
const INFO_TIMEOUT: Duration = Duration::from_secs(180);
/// Loading weights, and the first prediction, can be slow on a cold disk.
const LOAD_TIMEOUT: Duration = Duration::from_secs(300);
const PREDICT_TIMEOUT: Duration = Duration::from_secs(120);
/// A training run takes as long as it takes; this only bounds a hang.
const TRAIN_TIMEOUT: Duration = Duration::from_secs(30 * 24 * 3600);
/// How long what the engine said about itself is trusted. Installing or
/// removing it is rare; asking it means starting PyTorch.
const INFO_FOR: Duration = Duration::from_secs(600);
/// How often a running job is asked whether it should stop.
const STOP_POLL: Duration = Duration::from_millis(500);

/// What 1.x's `engine_info()` reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineInfo {
    pub available: bool,
    pub framework: String,
    pub version: Option<String>,
    /// `cuda`, `mps`, `cpu`, or `none` with no engine.
    pub device: String,
}

impl EngineInfo {
    pub fn missing() -> Self {
        Self {
            available: false,
            framework: "ultralytics".to_string(),
            version: None,
            device: "none".to_string(),
        }
    }
}

/// One fine-tuning run, as 1.x's `train_model` took it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrainJob {
    /// The run's id, which progress and stop requests are matched by.
    pub run: i64,
    pub base_model: String,
    /// The exported dataset.
    pub data_dir: PathBuf,
    pub epochs: u32,
    pub image_size: u32,
    /// Where the engine writes the run; the weights end up under it.
    pub project_dir: PathBuf,
    /// `classification` or `detection`.
    pub task: String,
    /// The run must not reach the network.
    pub offline: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Trained {
    pub model_path: PathBuf,
    /// `top1` for classification, `map50` for detection.
    pub metrics: Map<String, Value>,
    /// The run ended because it was asked to.
    pub stopped: bool,
}

type EpochFn = Arc<dyn Fn(u32) + Send + Sync>;

pub struct Ml {
    service: Arc<Service>,
    launcher: Launcher,
    /// Who to tell about each finished epoch, by run.
    epochs: Arc<Mutex<HashMap<i64, EpochFn>>>,
    info: Mutex<Option<(Instant, EngineInfo)>>,
    /// Loaded models and running jobs. The service stops when it reaches 0.
    in_use: AtomicUsize,
}

impl Ml {
    pub fn new(launcher: Launcher) -> Arc<Self> {
        let epochs: Arc<Mutex<HashMap<i64, EpochFn>>> = Arc::default();
        let listeners = epochs.clone();
        let service = Service::new(
            "ml",
            launcher.clone(),
            Arc::new(move |method, params| {
                if method != "train.epoch" {
                    return;
                }
                let run = params.get("run").and_then(Value::as_i64);
                let epoch = params.get("epoch").and_then(Value::as_u64);
                if let (Some(run), Some(epoch)) = (run, epoch) {
                    let listener = listeners.lock().get(&run).cloned();
                    if let Some(listener) = listener {
                        listener(u32::try_from(epoch).unwrap_or(u32::MAX));
                    }
                }
            }),
        );
        Arc::new(Self {
            service,
            launcher,
            epochs,
            info: Mutex::new(None),
            in_use: AtomicUsize::new(0),
        })
    }

    /// Whether the Python the service would be started with has the
    /// training libraries, asked of it without importing them.
    fn installed(&self) -> bool {
        (self.launcher)()
            .map(|launch| python::importable(&launch.python, &["ultralytics", "torch"]).len() == 2)
            .unwrap_or(false)
    }

    /// What engine there is. Remembered for ten minutes; the first answer
    /// after that starts PyTorch to ask which device it would use.
    pub fn info(&self) -> EngineInfo {
        let mut cached = self.info.lock();
        if let Some((at, info)) = cached.as_ref() {
            if at.elapsed() < INFO_FOR {
                return info.clone();
            }
        }
        let info = if self.installed() {
            let asked = self.service.call("engine.info", json!({}), INFO_TIMEOUT);
            self.rest();
            match asked {
                Ok(reply) => EngineInfo {
                    available: reply.get("available").and_then(Value::as_bool).unwrap_or(false),
                    framework: reply
                        .get("framework")
                        .and_then(Value::as_str)
                        .unwrap_or("ultralytics")
                        .to_string(),
                    version: reply.get("version").and_then(Value::as_str).map(str::to_string),
                    device: reply
                        .get("device")
                        .and_then(Value::as_str)
                        .unwrap_or("none")
                        .to_string(),
                },
                Err(error) => {
                    tracing::warn!("could not ask the training engine about itself: {error}");
                    EngineInfo::missing()
                }
            }
        } else {
            EngineInfo::missing()
        };
        *cached = Some((Instant::now(), info.clone()));
        info
    }

    /// Forget what the engine said, after something that may have changed it.
    pub fn recheck(&self) {
        *self.info.lock() = None;
    }

    /// Stop the service if nothing is using it.
    fn rest(&self) {
        if self.in_use.load(Ordering::SeqCst) == 0 {
            self.service.stop();
        }
    }

    fn enter(&self) {
        self.in_use.fetch_add(1, Ordering::SeqCst);
    }

    fn leave(&self) {
        self.in_use.fetch_sub(1, Ordering::SeqCst);
        self.rest();
    }

    /// Fine-tune a model. Blocks until the run ends. `on_epoch` hears each
    /// finished epoch (counted from 1); `should_stop` is asked twice a second
    /// and, once true, the run ends after the epoch it is on.
    pub fn train(
        self: &Arc<Self>,
        job: &TrainJob,
        on_epoch: EpochFn,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<Trained, String> {
        self.enter();
        self.epochs.lock().insert(job.run, on_epoch);
        let done = AtomicBool::new(false);
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                // Watches for a stop request while the call below blocks.
                let mut asked = false;
                while !done.load(Ordering::SeqCst) {
                    if !asked && should_stop() {
                        asked = true;
                        let stop = json!({"run": job.run});
                        if let Err(error) = self.service.call("train.stop", stop, PREDICT_TIMEOUT) {
                            tracing::warn!("could not ask run {} to stop: {error}", job.run);
                        }
                    }
                    std::thread::sleep(STOP_POLL);
                }
            });
            let reply = self.service.call(
                "train",
                json!({
                    "run": job.run,
                    "base_model": job.base_model,
                    "data_dir": job.data_dir.to_string_lossy(),
                    "epochs": job.epochs,
                    "image_size": job.image_size,
                    "project_dir": job.project_dir.to_string_lossy(),
                    "task": job.task,
                    "offline": job.offline,
                }),
                TRAIN_TIMEOUT,
            );
            done.store(true, Ordering::SeqCst);
            reply
        });
        self.epochs.lock().remove(&job.run);
        self.leave();
        let reply = result.map_err(|error| error.to_string())?;
        let model_path = reply
            .get("model_path")
            .and_then(Value::as_str)
            .ok_or_else(|| "the training engine did not say where the model is".to_string())?;
        Ok(Trained {
            model_path: PathBuf::from(model_path),
            metrics: reply.get("metrics").and_then(Value::as_object).cloned().unwrap_or_default(),
            stopped: reply.get("stopped").and_then(Value::as_bool).unwrap_or(false),
        })
    }

    /// Load a model for running on frames. `kind` is `classifier` or
    /// `detector`. The model stays loaded until the returned handle is
    /// dropped.
    pub fn load(
        self: &Arc<Self>,
        kind: &str,
        path: &Path,
        classes: &[String],
        confidence: f64,
    ) -> Result<Model, String> {
        self.enter();
        let model = Model {
            ml: self.clone(),
            spec: json!({
                "kind": kind,
                "path": path.to_string_lossy(),
                "classes": classes,
                "conf": confidence,
            }),
            loaded: Mutex::new((0, 0)),
            last: AtomicU64::new(0),
        };
        // Loaded now, so a model that cannot be loaded is refused here and
        // not on the first frame. Dropping `model` gives the slot back.
        model.handle().map_err(|error| error.to_string())?;
        Ok(model)
    }
}

/// A model loaded in the add-on. Dropping it unloads it.
pub struct Model {
    ml: Arc<Ml>,
    spec: Value,
    /// Which start of the service the model was loaded into, and its handle
    /// there. A restarted service has forgotten it; it is loaded again.
    loaded: Mutex<(u64, u64)>,
    last: AtomicU64,
}

fn encoded(image: &RgbImage) -> Option<String> {
    match jpeg::encode(image, 90) {
        Ok(bytes) => Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
        Err(error) => {
            tracing::debug!("could not encode a frame for the model: {error}");
            None
        }
    }
}

impl Model {
    fn handle(&self) -> Result<u64, AddonError> {
        let mut loaded = self.loaded.lock();
        let generation = self.ml.service.start()?;
        if loaded.0 != generation || loaded.1 == 0 {
            let reply = self.ml.service.call("model.load", self.spec.clone(), LOAD_TIMEOUT)?;
            let handle = reply.get("handle").and_then(Value::as_u64).unwrap_or(0);
            *loaded = (generation, handle);
        }
        Ok(loaded.1)
    }

    fn predict(&self, method: &str, mut params: Value) -> Option<Value> {
        let handle = match self.handle() {
            Ok(handle) => handle,
            Err(error) => {
                tracing::warn!("the model could not be loaded: {error}");
                return None;
            }
        };
        params["handle"] = json!(handle);
        self.last.store(handle, Ordering::SeqCst);
        match self.ml.service.call(method, params, PREDICT_TIMEOUT) {
            Ok(Value::Null) => None,
            Ok(reply) => Some(reply),
            Err(error) => {
                tracing::warn!("the model did not answer: {error}");
                None
            }
        }
    }

    /// One label for the whole frame (a classification model).
    pub fn analyze(&self, image: &RgbImage) -> Option<Analysis> {
        let reply = self.predict("model.analyze", json!({"image": encoded(image)?}))?;
        Some(Analysis {
            label: reply.get("label")?.as_str()?.to_string(),
            description: reply.get("description").and_then(Value::as_str).unwrap_or("").to_string(),
            confidence: reply.get("confidence").and_then(Value::as_f64).unwrap_or(0.0),
        })
    }

    /// Boxes (a detection model).
    pub fn detect(&self, image: &RgbImage) -> Option<Vec<Detection>> {
        let reply = self.predict("model.detect", json!({"image": encoded(image)?}))?;
        let number =
            |entry: &Value, key: &str| entry.get(key).and_then(Value::as_f64).unwrap_or(0.0);
        Some(
            reply
                .as_array()?
                .iter()
                .filter_map(|entry| {
                    Some(Detection {
                        label: entry.get("label")?.as_str()?.to_string(),
                        confidence: number(entry, "confidence"),
                        cx: number(entry, "cx"),
                        cy: number(entry, "cy"),
                        w: number(entry, "w"),
                        h: number(entry, "h"),
                    })
                })
                .collect(),
        )
    }
}

impl Drop for Model {
    fn drop(&mut self) {
        let (_, handle) = *self.loaded.lock();
        if handle != 0 && self.ml.service.running() {
            let _ =
                self.ml.service.call("model.unload", json!({"handle": handle}), PREDICT_TIMEOUT);
        }
        self.ml.leave();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::tests::{launch, scratch};

    /// A red or green square, with a little texture so no two are identical.
    fn square(red: bool, seed: u32) -> RgbImage {
        let mut data = Vec::with_capacity(64 * 64 * 3);
        for index in 0..64 * 64u32 {
            let wobble = ((index.wrapping_mul(2_654_435_761).wrapping_add(seed * 97)) >> 27) as u8;
            let (r, g) =
                if red { (200 + wobble, 30 + wobble) } else { (30 + wobble, 200 + wobble) };
            data.extend_from_slice(&[r, g, 30 + wobble]);
        }
        RgbImage { width: 64, height: 64, data }
    }

    fn dataset(dir: &Path) -> PathBuf {
        let data = dir.join("dataset");
        for (split, count) in [("train", 16), ("val", 6)] {
            for (label, red) in [("red", true), ("green", false)] {
                let folder = data.join(split).join(label);
                std::fs::create_dir_all(&folder).unwrap();
                for index in 0..count {
                    let bytes = jpeg::encode(&square(red, index), 90).unwrap();
                    std::fs::write(folder.join(format!("{index}.jpg")), bytes).unwrap();
                }
            }
        }
        data
    }

    /// With no engine in the add-on's Python, everything says so and no
    /// process is left running. With one (set `TAILCAM_PYTHON` to an
    /// environment that has Ultralytics), a small model is really trained,
    /// loaded and run, and a long run is really stopped.
    #[test]
    fn the_engine_trains_and_runs_a_model_or_says_it_is_not_installed() {
        let dir = scratch("ml");
        let Some(launch) = launch(&dir) else { return };
        let python = launch.python.clone();
        let ml = Ml::new(Arc::new(move || Ok(launch.clone())));
        let real = python::importable(&python, &["ultralytics", "torch"]).len() == 2;
        if !real {
            assert_eq!(ml.info(), EngineInfo::missing());
            assert!(!ml.service.running(), "asking must not leave a Python process behind");
            let job = TrainJob {
                run: 1,
                base_model: "yolov8n-cls.pt".to_string(),
                data_dir: dir.join("dataset"),
                epochs: 1,
                image_size: 64,
                project_dir: dir.join("run-1"),
                task: "classification".to_string(),
                offline: false,
            };
            let refused = ml.train(&job, Arc::new(|_| {}), &|| false).unwrap_err();
            assert_eq!(
                refused,
                "Training engine not installed. Run: tailcam addon install training"
            );
            let refused = ml.load("classifier", &dir.join("none.pt"), &[], 0.35).err().unwrap();
            assert_eq!(
                refused,
                "Training engine not installed. Run: tailcam addon install training"
            );
            assert!(!ml.service.running());
            let _ = std::fs::remove_dir_all(dir);
            return;
        }

        let info = ml.info();
        assert!(info.available && info.version.is_some(), "{info:?}");
        assert!(["cuda", "mps", "cpu"].contains(&info.device.as_str()), "{info:?}");
        assert!(!ml.service.running(), "the engine is not kept running just to be asked");

        let data = dataset(&dir);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let heard = seen.clone();
        let job = TrainJob {
            run: 7,
            base_model: "yolov8n-cls.pt".to_string(),
            data_dir: data.clone(),
            epochs: 2,
            image_size: 64,
            project_dir: dir.join("run-7"),
            task: "classification".to_string(),
            offline: false,
        };
        let trained =
            ml.train(&job, Arc::new(move |epoch| heard.lock().push(epoch)), &|| false).unwrap();
        assert!(trained.model_path.is_file(), "{trained:?}");
        assert!(!trained.stopped);
        assert!(trained.metrics.contains_key("top1"), "{trained:?}");
        assert_eq!(*seen.lock(), [1, 2]);
        assert!(!ml.service.running(), "a finished run leaves nothing running");

        let classes = vec!["green".to_string(), "red".to_string()];
        let model = ml.load("classifier", &trained.model_path, &classes, 0.35).unwrap();
        assert_eq!(model.analyze(&square(true, 99)).unwrap().label, "red");
        assert_eq!(model.analyze(&square(false, 99)).unwrap().label, "green");
        // The service forgets the model if it is restarted; the handle
        // loads it again without being asked.
        ml.service.stop();
        assert_eq!(model.analyze(&square(true, 5)).unwrap().label, "red");
        drop(model);
        assert!(!ml.service.running(), "the last model unloaded stops the service");

        // A long run, stopped as soon as its first epoch is in.
        let epochs = Arc::new(AtomicUsize::new(0));
        let count = epochs.clone();
        let long = TrainJob { run: 8, epochs: 60, project_dir: dir.join("run-8"), ..job };
        let stopped = ml
            .train(
                &long,
                Arc::new(move |_| {
                    count.fetch_add(1, Ordering::SeqCst);
                }),
                &|| epochs.load(Ordering::SeqCst) >= 1,
            )
            .unwrap();
        assert!(stopped.stopped);
        assert!(epochs.load(Ordering::SeqCst) < 60);
        let _ = std::fs::remove_dir_all(dir);
    }
}
