//! The training services of one node, and what they are built from.
//!
//! What needs the optional Python add-on is chosen here: the training
//! engine and the loader for trained models (`tailcam_addon::Ml`), the
//! vision-language models, and the Label Studio client. Each answers "not
//! installed", in 1.x's own words, until its part has been installed with
//! `tailcam addon install`, and starts no Python process to say so.

use std::path::Path;
use std::sync::Arc;

use parking_lot::RwLock;
use tailcam_addon::ml::Model;
use tailcam_addon::{AddonVisionModels, LabelStudioClient, Ml};
use tailcam_ai::{Analysis, Detection, Loaded, LocalModel, ModelLoader};
use tailcam_capture::CameraManager;
use tailcam_core::config::AppConfig;
use tailcam_core::paths::Paths;
use tailcam_imaging::RgbImage;
use tailcam_storage::StorageService;
use tailcam_store::{ModelRecord, Store};
use tailcam_studio::backends::BackendSources;
use tailcam_studio::managed::ManagedModel;
use tailcam_studio::training::{RunNotice, RunNotifier};
use tailcam_studio::{ActiveLearningService, Roles, TrainingService};

use crate::ai::AiServices;
use crate::alerts::Alerts;

/// The add-on's training engine and model runner for this node. Making it
/// starts nothing.
pub fn engine(paths: &Arc<Paths>) -> Arc<Ml> {
    Ml::new(tailcam_addon::launcher(paths.clone(), &["ultralytics", "torch"]))
}

/// Loads a registered model into the add-on, fetching its weights first when
/// the storage catalog keeps them.
pub struct AddonLoader {
    ml: Arc<Ml>,
    storage: Arc<StorageService>,
}

impl AddonLoader {
    pub fn new(ml: &Arc<Ml>, storage: &Arc<StorageService>) -> Self {
        Self { ml: ml.clone(), storage: storage.clone() }
    }
}

/// A loaded model together with where its weights came from: a workspace
/// the catalog lent is given back when the model is unloaded.
struct Held {
    model: Model,
    weights: ManagedModel,
}

impl LocalModel for Held {
    fn analyze(&self, image: &RgbImage) -> Option<Analysis> {
        self.model.analyze(image)
    }

    fn detect(&self, image: &RgbImage) -> Option<Vec<Detection>> {
        self.model.detect(image)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.weights.close();
    }
}

impl ModelLoader for AddonLoader {
    fn load(&self, record: &ModelRecord, detect_conf: f64) -> Option<Loaded> {
        // Checkpoints of the vision-language models are run by their own
        // code, which the add-on does not have yet.
        if record.task == "detection"
            && matches!(record.base_model.as_str(), "florence2" | "qwen2.5-vl")
        {
            tracing::warn!(
                "model {} is a {} checkpoint, which this build cannot run yet",
                record.name,
                record.base_model
            );
            return None;
        }
        let weights = match ManagedModel::resolve(&self.storage, record) {
            Ok(weights) => weights,
            Err(error) => {
                tracing::warn!("could not fetch the weights of model {}: {error}", record.name);
                return None;
            }
        };
        let detector = record.task == "detection";
        let classes: Vec<String> = serde_json::from_str(&record.classes_json).unwrap_or_default();
        let kind = if detector { "detector" } else { "classifier" };
        match self.ml.load(kind, Path::new(&weights.path), &classes, detect_conf) {
            Ok(model) => {
                let held = Arc::new(Held { model, weights });
                Some(if detector { Loaded::Detector(held) } else { Loaded::Classifier(held) })
            }
            Err(reason) => {
                tracing::warn!("could not load model {}: {reason}", record.name);
                weights.close();
                None
            }
        }
    }

    fn has_weights(&self, record: &ModelRecord) -> bool {
        // The catalog may hold the weights of a model whose row has no path.
        !record.path.is_empty()
            || matches!(
                self.storage.catalog.resolve_alias("model", &record.id.to_string(), "file"),
                Ok(Some(_))
            )
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build(
    config: &Arc<RwLock<AppConfig>>,
    store: &Arc<Store>,
    paths: &Arc<Paths>,
    manager: &Arc<CameraManager>,
    ai: &AiServices,
    alerts: &Alerts,
    storage: &Arc<StorageService>,
    local_host: &str,
    active_roles: &[String],
    ml: &Arc<Ml>,
) -> (Arc<TrainingService>, Arc<ActiveLearningService>) {
    let has = |role: &str| active_roles.iter().any(|active| active == role);
    let roles = Roles { training: has("training"), analysis: has("analysis") };
    // A finished run is announced like any other event. A notification that
    // cannot be sent never disturbs training: sending happens elsewhere.
    let notifications = alerts.notifications.clone();
    let notifier: RunNotifier = Arc::new(move |notice: &RunNotice<'_>| {
        notifications.notify_training(
            notice.run_id,
            notice.dataset_id,
            notice.status,
            notice.model_id,
            notice.metrics,
        );
    });
    let training = Arc::new(TrainingService::new(
        manager.clone(),
        store.clone(),
        config.clone(),
        paths.clone(),
        ai.analyzer.clone(),
        local_host,
        Some(notifier),
        storage.clone(),
        ml.clone(),
        roles,
    ));
    let sources = BackendSources {
        store: store.clone(),
        config: config.clone(),
        detector: ai.detector.clone(),
        analyzer: ai.analyzer.clone(),
        storage: storage.clone(),
        vision: Arc::new(AddonVisionModels::new(tailcam_addon::launcher(
            paths.clone(),
            &["torch", "transformers"],
        ))),
        // Trained weights are Python pickles; they load through the add-on.
        loader: Arc::new(AddonLoader::new(ml, storage)),
        roles,
    };
    let active_learning = Arc::new(ActiveLearningService::new(
        manager.clone(),
        training.clone(),
        sources,
        Arc::new(LabelStudioClient::new(tailcam_addon::launcher(
            paths.clone(),
            &["label_studio_sdk"],
        ))),
    ));
    (training, active_learning)
}
