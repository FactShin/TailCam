//! The analysis services of one node, and the glue between them and the rest
//! of the server: which peer detection is routed to, and a short-lived cache
//! so several viewers of one camera cost one inference.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use serde_json::Value;
use tailcam_ai::describe::Describer;
use tailcam_ai::people::FaceService;
use tailcam_ai::{
    BuiltinDetector, Http, InferenceRouter, ModelLoader, ModelPuller, OllamaAnalyzer,
    RemoteDetector,
};
use tailcam_capture::Frame;
use tailcam_core::config::AppConfig;
use tailcam_core::paths::Paths;
use tailcam_imaging::RgbImage;
use tailcam_store::Store;

use crate::context::AppContext;

/// A context that does not exist yet when its services are built.
pub type LateContext = Arc<OnceLock<Weak<AppContext>>>;

pub struct AiServices {
    pub http: Http,
    pub analyzer: Arc<OllamaAnalyzer>,
    pub pulls: ModelPuller,
    pub detector: BuiltinDetector,
    /// Asks the vision model what is happening in an event.
    pub describer: Describer,
    /// The face models, for recognising people. Fetched when first wanted.
    pub faces: FaceService,
    pub inference: Arc<InferenceRouter>,
    /// The client for the node detection is routed to, and the reference it
    /// was built for.
    remote: Mutex<Option<(String, Arc<RemoteDetector>)>>,
    detect_cache: Mutex<HashMap<String, (Instant, Value)>>,
    detect_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl AiServices {
    pub fn new(
        config: &Arc<RwLock<AppConfig>>,
        store: &Arc<Store>,
        paths: &Paths,
        runtime: tokio::runtime::Handle,
        analysis: bool,
        context: LateContext,
        loader: Box<dyn ModelLoader>,
    ) -> Self {
        let http = Http::new(runtime);
        let analyzer = Arc::new(OllamaAnalyzer::new(config.clone(), http.clone()));
        let detector = BuiltinDetector::new(
            config.clone(),
            paths.models_dir().join("builtin"),
            http.clone(),
            move || analysis,
        );
        let inference = Arc::new(InferenceRouter::new(
            store.clone(),
            config.clone(),
            analyzer.clone(),
            detector.clone(),
            move || context.get().and_then(Weak::upgrade).and_then(|ctx| ctx.remote_detector()),
            move || analysis,
            // Trained models are Python pickles; they load through the
            // optional Python add-on.
            loader,
        ));
        Self {
            pulls: ModelPuller::new(config.clone(), http.clone()),
            describer: Describer::new(config.clone(), analyzer.clone(), http.clone(), analysis),
            faces: FaceService::new(
                config.clone(),
                paths.models_dir().join("faces"),
                http.clone(),
                move || analysis,
            ),
            http,
            analyzer,
            detector,
            inference,
            remote: Mutex::new(None),
            detect_cache: Mutex::new(HashMap::new()),
            detect_locks: Mutex::new(HashMap::new()),
        }
    }

    /// The lock that makes concurrent viewers of one camera share a result.
    pub fn detect_lock(&self, camera_id: &str) -> Arc<Mutex<()>> {
        self.detect_locks.lock().entry(camera_id.to_string()).or_default().clone()
    }

    pub fn cached_detection(&self, camera_id: &str, max_age: Duration) -> Option<Value> {
        let cache = self.detect_cache.lock();
        let (at, result) = cache.get(camera_id)?;
        (at.elapsed() <= max_age).then(|| result.clone())
    }

    pub fn store_detection(&self, camera_id: &str, result: &Value) {
        self.detect_cache.lock().insert(camera_id.to_string(), (Instant::now(), result.clone()));
    }

    /// Forget cached results, so a new detection source takes over at once.
    pub fn clear_detections(&self) {
        self.detect_cache.lock().clear();
    }
}

impl AppContext {
    /// The detection node's client while `[detection] node` routes detection
    /// elsewhere and the switch is on. `None` means detect here.
    pub fn remote_detector(&self) -> Option<Arc<RemoteDetector>> {
        let (node, enabled) = {
            let config = self.config.read();
            (config.detection.node.trim().to_string(), config.detection.enabled)
        };
        let mut remote = self.ai.remote.lock();
        let involved = self.has_role("capture") || self.has_role("analysis");
        if !involved || node.is_empty() || !enabled {
            *remote = None;
            return None;
        }
        if let Some((built_for, detector)) = remote.as_ref() {
            if *built_for == node {
                return Some(detector.clone());
            }
        }
        let context = self.me_cell();
        let reference = node.clone();
        let resolve = Arc::new(move || {
            context.get().and_then(Weak::upgrade).and_then(|ctx| ctx.resolve_node_base(&reference))
        });
        let detector = Arc::new(RemoteDetector::new(resolve, &node, self.ai.http.clone()));
        *remote = Some((node, detector.clone()));
        Some(detector)
    }

    /// The name of whatever produces boxes, for the overlay badge.
    pub fn detection_model_name(&self) -> Option<String> {
        if let Ok(Some(model)) = self.store.active_model() {
            if model.task == "detection" {
                return Some(model.name);
            }
        }
        if let Some(remote) = self.remote_detector() {
            return Some(remote.model_name());
        }
        Some(self.ai.detector.status().model).filter(|name| !name.is_empty())
    }
}

/// Pixels for analysis: large enough that neither the detector (416 pixels
/// on both axes) nor a vision model (768 wide) is starved, and no larger
/// than is cheap to decode.
pub fn analysis_pixels(frame: &Frame) -> Option<Arc<RgbImage>> {
    let for_detector = (416 * u64::from(frame.width)).div_ceil(u64::from(frame.height.max(1)));
    frame.rgb_at_least(for_detector.clamp(768, 4096) as u32)
}
