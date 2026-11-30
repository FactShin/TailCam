//! The training services of one node, and what they are built from.
//!
//! Everything that needs the optional Python add-on (the training engine,
//! the vision-language models, the Label Studio SDK) is given its "not
//! installed" stand-in here. This is the one place to change when the
//! add-on exists.

use std::sync::Arc;

use parking_lot::RwLock;
use tailcam_ai::{NoEngine, NoLabelStudio, NoLoader, NoVisionModels};
use tailcam_capture::CameraManager;
use tailcam_core::config::AppConfig;
use tailcam_core::paths::Paths;
use tailcam_storage::StorageService;
use tailcam_store::Store;
use tailcam_studio::backends::BackendSources;
use tailcam_studio::training::{RunNotice, RunNotifier};
use tailcam_studio::{ActiveLearningService, Roles, TrainingService};

use crate::ai::AiServices;
use crate::alerts::Alerts;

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
        Arc::new(NoEngine),
        roles,
    ));
    let sources = BackendSources {
        store: store.clone(),
        config: config.clone(),
        detector: ai.detector.clone(),
        analyzer: ai.analyzer.clone(),
        storage: storage.clone(),
        vision: Arc::new(NoVisionModels),
        // Trained weights are Python pickles; they load through the add-on.
        loader: Arc::new(NoLoader),
        roles,
    };
    let active_learning = Arc::new(ActiveLearningService::new(
        manager.clone(),
        training.clone(),
        sources,
        Arc::new(NoLabelStudio),
    ));
    (training, active_learning)
}
