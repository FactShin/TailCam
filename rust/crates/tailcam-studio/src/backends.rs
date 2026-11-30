//! The models that can label frames for an active-learning session.
//!
//! Ported from `src/tailcam/activelearning/backends.py`. Every model that can
//! watch frames is wrapped the same way, so the session loop never cares
//! which one runs, and each reports for itself whether it can run here and,
//! if not, what is missing: text for a person, never an error.
//!
//! The ids are what the settings file holds:
//!
//! - `builtin`: the built-in object detector.
//! - `model:<id>`: a trained or imported *detection* model of the registry.
//! - `ollama`: the vision model, which labels the whole frame, no boxes.
//! - `florence2`, `qwen2.5-vl`: vision-language models from the add-on.

use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use serde_json::{json, Value};
use tailcam_ai::addon::{
    BackendInfo, Checkpoint, FinetuneInfo, Labeler, TrainingEngine, VisionModels, Vlm,
};
use tailcam_ai::{BuiltinDetector, Detection, Loaded, LocalModel, ModelLoader, OllamaAnalyzer};
use tailcam_core::config::AppConfig;
use tailcam_imaging::RgbImage;
use tailcam_storage::StorageService;
use tailcam_store::Store;

use crate::managed::ManagedModel;
use crate::pytext::py_int;
use crate::training::Roles;
use crate::{Result, StudioError};

/// A labelling model that asks for boxes down to this confidence: the
/// session, not the model, decides what is certain enough to keep.
const REGISTRY_MIN_CONFIDENCE: f64 = 0.05;

/// Everything a labelling backend can be built from.
#[derive(Clone)]
pub struct BackendSources {
    pub store: Arc<Store>,
    pub config: Arc<RwLock<AppConfig>>,
    pub detector: BuiltinDetector,
    pub analyzer: Arc<OllamaAnalyzer>,
    pub storage: Arc<StorageService>,
    pub vision: Arc<dyn VisionModels>,
    pub loader: Arc<dyn ModelLoader>,
    pub roles: Roles,
}

/// A detection model of the registry, loaded on the first frame.
pub struct RegistryModel {
    sources: BackendSources,
    model_id: i64,
    weights: Mutex<Option<ManagedModel>>,
    loaded: Mutex<Option<RegistryLoaded>>,
}

enum RegistryLoaded {
    Yolo(Arc<dyn LocalModel>),
    Vision(Box<dyn Labeler>),
}

/// One model an active-learning session can label with.
pub enum Backend {
    Builtin(BuiltinDetector),
    Ollama(BackendSources),
    Registry(Box<RegistryModel>),
    Vision(Box<dyn Labeler>),
}

fn builtin_info(detector: &BuiltinDetector) -> BackendInfo {
    let status = detector.status();
    let detail = if status.status == "ready" {
        "ready".to_string()
    } else {
        [&status.detail, &status.error, &status.status]
            .into_iter()
            .find(|text| !text.is_empty())
            .cloned()
            .unwrap_or_default()
    };
    let model = if status.model.is_empty() { "YOLO" } else { &status.model };
    BackendInfo {
        id: "builtin".to_string(),
        name: format!("Built-in detector ({model})"),
        kind: "detector",
        available: status.status != "error",
        detail,
        boxes: true,
    }
}

fn ollama_info(sources: &BackendSources) -> BackendInfo {
    let enabled = sources.roles.analysis && sources.analyzer.enabled();
    BackendInfo {
        id: "ollama".to_string(),
        name: format!("Ollama ({})", sources.config.read().ai.model),
        kind: "classifier",
        available: enabled,
        detail: if enabled { "ready" } else { "enable AI analysis and start Ollama first" }
            .to_string(),
        boxes: false,
    }
}

impl RegistryModel {
    fn new(sources: &BackendSources, model_id: i64) -> Self {
        Self {
            sources: sources.clone(),
            model_id,
            weights: Mutex::new(None),
            loaded: Mutex::new(None),
        }
    }

    fn info(&self) -> Result<BackendInfo> {
        let id = format!("model:{}", self.model_id);
        let unavailable = |name: String, detail: &str| BackendInfo {
            id: id.clone(),
            name,
            kind: "detector",
            available: false,
            detail: detail.to_string(),
            boxes: true,
        };
        let Some(record) = self.sources.store.get_model(self.model_id)? else {
            return Ok(unavailable(format!("model #{}", self.model_id), "model no longer exists"));
        };
        if record.task != "detection" {
            return Ok(unavailable(
                record.name,
                "classification model — pick a detection model for boxes",
            ));
        }
        let managed =
            self.sources.storage.catalog.resolve_alias("model", &self.model_id.to_string(), "file");
        if record.path.is_empty() && managed?.is_none() {
            return Ok(unavailable(record.name, "no weights yet — train it first"));
        }
        Ok(BackendInfo {
            id,
            name: record.name,
            kind: "detector",
            available: true,
            detail: "ready".to_string(),
            boxes: true,
        })
    }

    /// Fetch the weights to where they can be loaded from.
    fn prepare(&self) -> Result<()> {
        let record = self.sources.store.get_model(self.model_id)?.ok_or_else(|| {
            StudioError::Invalid("Selected labeling model no longer exists".to_string())
        })?;
        let fetched = ManagedModel::resolve(&self.sources.storage, &record)?;
        if let Some(previous) = self.weights.lock().replace(fetched) {
            previous.close();
        }
        Ok(())
    }

    fn shutdown(&self) {
        if let Some(RegistryLoaded::Vision(labeler)) = self.loaded.lock().take() {
            labeler.shutdown();
        }
        if let Some(weights) = self.weights.lock().take() {
            weights.close();
        }
    }

    fn predict(&self, image: &RgbImage) -> Result<Option<Vec<Detection>>> {
        let mut loaded = self.loaded.lock();
        if loaded.is_none() {
            let Some(mut record) = self.sources.store.get_model(self.model_id)? else {
                return Ok(None);
            };
            if self.weights.lock().as_ref().is_none_or(|weights| weights.path.is_empty()) {
                self.prepare()?;
            }
            let (path, managed) = match self.weights.lock().as_ref() {
                Some(weights) => (weights.path.clone(), weights.managed()),
                None => return Ok(None),
            };
            *loaded = match Vlm::from_id(&record.base_model) {
                Some(vlm) => {
                    let folder = PathBuf::from(&path);
                    let cache_dir = folder.parent().unwrap_or(&folder).join("cache");
                    let checkpoint =
                        Checkpoint { path: folder, cache_dir, local_files_only: managed };
                    Some(RegistryLoaded::Vision(
                        self.sources.vision.labeler(vlm, Some(&checkpoint)),
                    ))
                }
                None => {
                    record.path = path;
                    match self.sources.loader.load(&record, REGISTRY_MIN_CONFIDENCE) {
                        Some(Loaded::Detector(model)) => Some(RegistryLoaded::Yolo(model)),
                        // Weights that do not load answer nothing, frame
                        // after frame, as a model that fails to load does.
                        _ => return Ok(None),
                    }
                }
            };
        }
        Ok(match loaded.as_ref() {
            Some(RegistryLoaded::Yolo(model)) => model.detect(image),
            Some(RegistryLoaded::Vision(labeler)) => labeler.predict(image),
            None => None,
        })
    }
}

impl Backend {
    /// The backend a settings value names; `None` if it names nothing.
    pub fn build(id: &str, sources: &BackendSources) -> Option<Self> {
        match id {
            "builtin" => Some(Backend::Builtin(sources.detector.clone())),
            "ollama" => Some(Backend::Ollama(sources.clone())),
            _ => {
                if let Some(vlm) = Vlm::from_id(id) {
                    return Some(Backend::Vision(sources.vision.labeler(vlm, None)));
                }
                let model_id = py_int(id.strip_prefix("model:")?)?;
                Some(Backend::Registry(Box::new(RegistryModel::new(sources, model_id))))
            }
        }
    }

    pub fn info(&self) -> Result<BackendInfo> {
        Ok(match self {
            Backend::Builtin(detector) => builtin_info(detector),
            Backend::Ollama(sources) => ollama_info(sources),
            Backend::Registry(model) => model.info()?,
            Backend::Vision(labeler) => labeler.info(),
        })
    }

    /// Get ready for a session. Only a registry model has anything to do.
    pub fn prepare(&self) -> Result<()> {
        match self {
            Backend::Registry(model) => model.prepare(),
            _ => Ok(()),
        }
    }

    pub fn shutdown(&self) {
        match self {
            Backend::Registry(model) => model.shutdown(),
            Backend::Vision(labeler) => labeler.shutdown(),
            Backend::Builtin(_) | Backend::Ollama(_) => {}
        }
    }

    /// What is in one frame; `None` when inference failed.
    pub fn predict(&self, image: &RgbImage) -> Result<Option<Vec<Detection>>> {
        Ok(match self {
            Backend::Builtin(detector) => {
                detector.ensure_ready();
                Some(detector.detect(image))
            }
            // The vision model labels the whole frame: its answer is passed
            // on as one region covering it, so routing treats it like a box.
            Backend::Ollama(sources) => sources.analyzer.analyze(image).map(|analysis| {
                if analysis.label == "nothing" {
                    return Vec::new();
                }
                vec![Detection {
                    label: analysis.label,
                    confidence: analysis.confidence,
                    cx: 0.5,
                    cy: 0.5,
                    w: 1.0,
                    h: 1.0,
                }]
            }),
            Backend::Registry(model) => model.predict(image)?,
            Backend::Vision(labeler) => labeler.predict(image),
        })
    }
}

/// Everything the labelling-model selector can offer, with availability.
pub fn list_labeling_backends(sources: &BackendSources) -> Result<Vec<BackendInfo>> {
    let mut infos = vec![builtin_info(&sources.detector)];
    for record in sources.store.list_models()? {
        if record.task == "detection" {
            infos.push(RegistryModel::new(sources, record.id).info()?);
        }
    }
    infos.push(ollama_info(sources));
    infos.push(sources.vision.labeler(Vlm::Florence2, None).info());
    infos.push(sources.vision.labeler(Vlm::Qwen, None).info());
    Ok(infos)
}

/// The fine-tune targets, with what this machine supports.
pub fn list_finetune_backends(
    engine: &dyn TrainingEngine,
    vision: &dyn VisionModels,
) -> Vec<FinetuneInfo> {
    let available = engine.info().available;
    vec![
        FinetuneInfo {
            id: "yolo".to_string(),
            name: "TailCam YOLO (Ultralytics)".to_string(),
            available,
            detail: if available {
                format!("ready · device: {}", engine.device())
            } else {
                "install the training engine: pip install 'tailcam[training]'".to_string()
            },
        },
        vision.finetuner(Vlm::Florence2).info(),
        vision.finetuner(Vlm::Qwen).info(),
    ]
}

/// The operating system and accelerator, for the dashboard's notes on what
/// this machine can do.
pub fn platform_summary(engine: &dyn TrainingEngine) -> Value {
    let device = engine.device();
    let os = if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(windows) {
        "windows"
    } else {
        "linux"
    };
    json!({ "os": os, "device": device, "cuda": device == "cuda", "mps": device == "mps" })
}
