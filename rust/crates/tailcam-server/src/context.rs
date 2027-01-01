//! Shared application state: every service a handler can reach.
//!
//! Ported from `src/tailcam/web/context.py`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Instant;

use parking_lot::{Mutex, RwLock};
use tailcam_ai::printer::PrinterAnalyzer;
use tailcam_capture::{CameraManager, StreamDefaults};
use tailcam_core::config::AppConfig;
use tailcam_core::node::{self, NodeConfigError, RoleDisabledError, ROLE_NAMES};
use tailcam_core::paths::Paths;
use tailcam_fleet::{cluster, ClusterService, TailscaleClient};
use tailcam_media::{RecordingService, SnapshotService, TimelapseService};
use tailcam_storage::{MigrationService, StoragePeerDirectory, StorageService};
use tailcam_store::Store;
use tailcam_studio::{ActiveLearningService, TrainingService};

use crate::ai::AiServices;
use crate::alerts::Alerts;
use crate::capture::CaptureRouter;
use crate::monitor::Monitor;
use crate::motion::MotionWorker;
use crate::readiness::ReadinessState;
use crate::remote_feed::RemoteFeedRegistry;
use crate::timelapse_analysis::AnalysisQueue;

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("{0}")]
    Config(#[from] NodeConfigError),
    #[error("{0}")]
    Store(#[from] tailcam_store::StoreError),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

pub struct AppContext {
    pub paths: Arc<Paths>,
    /// The live configuration. Settings handlers change it and save; a
    /// handler that only reads takes a short read lock.
    pub config: Arc<RwLock<AppConfig>>,
    pub store: Arc<Store>,
    pub node_id: String,
    pub manager: Arc<CameraManager>,
    pub recorder: Arc<RecordingService>,
    pub snapshots: SnapshotService,
    pub timelapse: Arc<TimelapseService>,
    /// Frames of timelapses that watch a print, waiting for the model.
    print_watch: AnalysisQueue,
    /// Streams pulled from peers, when this node captures on their behalf.
    pub remote_feeds: RemoteFeedRegistry,
    /// The async runtime, for blocking code that has to make a network call.
    pub runtime: tokio::runtime::Handle,
    /// The server's own request handling, once `App::new` has installed it:
    /// how the MCP tools call this node's API from inside the process.
    pub dispatch: OnceLock<crate::loopback::Dispatch>,
    /// The roles this process was started with, in canonical order. Changing
    /// `[node] roles` takes a restart; these never change while running.
    active_roles: Vec<String>,
    /// This node's name on the fleet.
    pub local_host: String,
    pub tailscale: Arc<TailscaleClient>,
    pub cluster: Arc<ClusterService>,
    /// Unified storage: the artifact catalog and transfers, the peers that
    /// can hold content, and reviewed migrations between locations.
    pub storage_service: Arc<StorageService>,
    pub storage_peers: Arc<StoragePeerDirectory>,
    pub storage_migration: Arc<MigrationService>,
    /// Whether `tailscale serve` is publishing this node.
    served: AtomicBool,
    pub started: Instant,
    /// Serializes node-configuration saves against each other.
    pub node_config_lock: Mutex<()>,
    pub readiness: ReadinessState,
    /// Decides whether a capture is made here or on the storage node.
    pub capture: CaptureRouter,
    motion_workers: Mutex<HashMap<String, MotionWorker>>,
    /// Detection, frame labelling and the model downloads behind them.
    pub ai: AiServices,
    /// Notification channels and the Home Assistant publisher.
    pub alerts: Alerts,
    /// Datasets, samples, the model registry and training runs.
    pub training: Arc<TrainingService>,
    /// The watch, label, review and fine-tune loop.
    pub active_learning: Arc<ActiveLearningService>,
    /// The plugin registry as last fetched.
    pub market: crate::routes::plugins::Market,
    monitor: Monitor,
    /// This context, for workers that outlive the call that starts them.
    me: Arc<OnceLock<Weak<AppContext>>>,
}

/// The base URLs worth probing for peers: the configured list, the
/// `TAILCAM_PEERS` variable, an explicitly configured storage node, and every
/// online device on the tailnet. Explicit storage URLs need discovery too:
/// media routes use the destination's node key, never the URL itself.
fn peer_candidates(
    config: Arc<RwLock<AppConfig>>,
    tailscale: Arc<TailscaleClient>,
) -> cluster::Candidates {
    Arc::new(move || {
        let (mut urls, auto_discover, serve_port) = {
            let config = config.read();
            let mut urls = config.peers.static_peers.clone();
            urls.extend(cluster::env_static_peers());
            let storage = config.storage.node.trim();
            if storage.starts_with("http://") || storage.starts_with("https://") {
                urls.push(storage.to_string());
            }
            (urls, config.peers.auto_discover, config.tailscale.serve_port)
        };
        if auto_discover {
            for peer in tailscale.peers().into_iter().filter(|peer| peer.online) {
                urls.push(format!("https://{}:{serve_port}", peer.dns_name));
            }
        }
        urls
    })
}

impl AppContext {
    pub fn new(config: AppConfig, paths: Paths) -> Result<Self, StartError> {
        let active_roles = node::validate_roles(&config.node.roles)?;
        // Send recordings and snapshots to a custom drive if configured,
        // before any service computes a media path.
        paths.set_media_override(&config.storage.media_dir);
        paths.ensure_dirs()?;
        let store = Arc::new(Store::open(paths.database_file())?);
        let node_id = store.node_id()?;
        let paths = Arc::new(paths);
        let manager = Arc::new(CameraManager::new(
            store.clone(),
            active_roles.iter().any(|role| role == "capture"),
        ));
        let runtime = tokio::runtime::Handle::current();
        let remote_feeds = RemoteFeedRegistry::new(runtime.clone());
        let tailscale = Arc::new(TailscaleClient::new());
        let local_host = tailcam_fleet::resolve_local_host(&tailscale);
        let config = Arc::new(RwLock::new(config));
        let cluster = Arc::new(ClusterService::new(
            local_host.clone(),
            peer_candidates(config.clone(), tailscale.clone()),
        ));
        let storage = crate::routes::storage_v1::build(
            &config,
            &store,
            &node_id,
            active_roles.iter().any(|role| role == "storage"),
            &cluster,
            peer_candidates(config.clone(), tailscale.clone()),
            &local_host,
        )?;
        // Every producer is handed the storage service: once a policy is
        // applied, what it makes is an artifact the policy places.
        let recorder = Arc::new(
            RecordingService::new(manager.clone(), store.clone(), paths.clone())
                .with_storage(storage.service.clone()),
        );
        let snapshots = SnapshotService::new(manager.clone(), store.clone(), paths.clone())
            .with_storage(storage.service.clone());
        let timelapse = {
            let config = config.clone();
            TimelapseService::new(
                manager.clone(),
                store.clone(),
                paths.clone(),
                Arc::new(move || config.read().timelapse.clone()),
                Some(storage.service.clone()),
            )
        };
        let me = Arc::new(OnceLock::new());
        // One engine for both: training a model and running one.
        let ml = crate::training::engine(&paths);
        let ai = AiServices::new(
            &config,
            &store,
            &paths,
            runtime.clone(),
            active_roles.iter().any(|role| role == "analysis"),
            me.clone(),
            Box::new(crate::training::AddonLoader::new(&ml, &storage.service)),
        );
        // A timelapse started with analysis on has its frames looked at by
        // the local model, on a thread of the queue's own.
        let print_watch = AnalysisQueue::new(
            store.clone(),
            PrinterAnalyzer::new(
                config.clone(),
                ai.http.clone(),
                active_roles.iter().any(|role| role == "analysis"),
            ),
        );
        {
            let queue = print_watch.clone();
            timelapse.set_analysis_hook(Arc::new(move |timelapse_id, frame, picture| {
                queue.submit(timelapse_id, frame, picture);
            }));
        }
        let alerts = Alerts::new(
            &config,
            &manager,
            &local_host,
            runtime.clone(),
            active_roles.iter().any(|role| role == "capture"),
        );
        let (training, active_learning) = crate::training::build(
            &config,
            &store,
            &paths,
            &manager,
            &ai,
            &alerts,
            &storage.service,
            &local_host,
            &active_roles,
            &ml,
        );
        Ok(Self {
            paths,
            config,
            store,
            node_id,
            manager,
            recorder,
            snapshots,
            timelapse,
            print_watch,
            remote_feeds,
            runtime,
            dispatch: OnceLock::new(),
            active_roles,
            local_host,
            tailscale,
            cluster,
            storage_service: storage.service,
            storage_peers: storage.peers,
            storage_migration: storage.migration,
            served: AtomicBool::new(false),
            started: Instant::now(),
            node_config_lock: Mutex::new(()),
            readiness: ReadinessState::default(),
            capture: CaptureRouter::default(),
            motion_workers: Mutex::new(HashMap::new()),
            ai,
            alerts,
            training,
            active_learning,
            market: Default::default(),
            monitor: Monitor::default(),
            me,
        })
    }

    /// Whether this running process was started with a local work role.
    pub fn has_role(&self, role: &str) -> bool {
        self.active_roles.iter().any(|active| active == role)
    }

    pub fn require_role(&self, role: &str) -> Result<(), RoleDisabledError> {
        if self.has_role(role) {
            Ok(())
        } else {
            Err(RoleDisabledError::new(role))
        }
    }

    /// Active roles in canonical order (capture, storage, analysis, training).
    pub fn active_roles(&self) -> Vec<String> {
        ROLE_NAMES.iter().filter(|role| self.has_role(role)).map(|role| role.to_string()).collect()
    }

    pub fn served(&self) -> bool {
        self.served.load(Ordering::Relaxed)
    }

    pub fn port(&self) -> u16 {
        self.config.read().server.port
    }

    pub fn access_url(&self) -> String {
        let (port, serve_port) = {
            let config = self.config.read();
            (config.server.port, config.tailscale.serve_port)
        };
        self.tailscale.access_url(port, self.served(), serve_port)
    }

    /// The node-wide stream settings a camera uses until it has its own.
    pub fn stream_defaults(&self) -> StreamDefaults {
        let config = self.config.read();
        StreamDefaults {
            fps: config.stream.default_fps,
            quality: config.stream.jpeg_quality,
            max_width: config.stream.max_width,
        }
    }

    /// Look for cameras again and start a worker for each one found.
    pub fn rescan_cameras(&self) {
        let hidden = self.config.read().cameras.hidden.clone();
        self.manager.discover(&hidden);
        self.manager.start_all();
    }

    /// The base URL of a configured node reference: a peer key, a hostname
    /// (full or short), or a full URL. `None` while it is not known.
    pub fn resolve_node_base(&self, node: &str) -> Option<String> {
        let reference = node.trim().trim_end_matches('/');
        if reference.is_empty() {
            return None;
        }
        if reference.starts_with("http://") || reference.starts_with("https://") {
            return Some(reference.to_string());
        }
        let wanted = reference.to_lowercase();
        self.cluster.cached_peers().into_iter().find_map(|peer| {
            let host = peer.host.to_lowercase();
            let short = host.split('.').next().unwrap_or("").to_string();
            (wanted == peer.key || wanted == host || wanted == short).then_some(peer.base_url)
        })
    }

    /// Share the context. Workers started later hold their own reference.
    pub fn shared(self) -> Arc<Self> {
        let shared = Arc::new(self);
        let _ = shared.me.set(Arc::downgrade(&shared));
        shared
    }

    pub(crate) fn arc(&self) -> Option<Arc<Self>> {
        self.me.get().and_then(Weak::upgrade)
    }

    /// The cell that will hold this context once it is shared.
    pub(crate) fn me_cell(&self) -> Arc<OnceLock<Weak<AppContext>>> {
        self.me.clone()
    }

    // -- motion ----------------------------------------------------------
    pub fn motion_enabled(&self, camera_id: &str) -> bool {
        self.motion_workers.lock().contains_key(camera_id)
    }

    /// Whether a motion event is going on right now.
    pub fn motion_active(&self, camera_id: &str) -> bool {
        self.motion_workers.lock().get(camera_id).is_some_and(MotionWorker::active)
    }

    /// Start motion detection on a camera. With `persist`, remember the
    /// choice so it is restored after a restart. False if there is no such
    /// camera.
    pub fn enable_motion(&self, camera_id: &str, persist: bool) -> Result<bool, RoleDisabledError> {
        self.require_role("capture")?;
        if persist {
            self.manager.set_motion_enabled(camera_id, true);
        }
        let mut workers = self.motion_workers.lock();
        if workers.contains_key(camera_id) {
            return Ok(true);
        }
        let (Some(buffer), Some(me)) = (self.manager.get_buffer(camera_id), self.arc()) else {
            return Ok(false);
        };
        match MotionWorker::start(me, camera_id, buffer) {
            Some(worker) => {
                workers.insert(camera_id.to_string(), worker);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    pub fn disable_motion(&self, camera_id: &str, persist: bool) {
        if persist {
            self.manager.set_motion_enabled(camera_id, false);
        }
        let worker = self.motion_workers.lock().remove(camera_id);
        if let Some(worker) = worker {
            worker.stop();
        }
    }

    /// Work that must happen before the first request is served.
    pub fn startup(&self) {
        let host = tailcam_core::hostinfo::profile();
        tracing::info!(
            "Host: {} · {:.1} GB RAM · {} CPU · profile={}",
            if host.model.is_empty() { "generic" } else { &host.model },
            host.total_ram_gb(),
            host.cpu_count,
            if host.low_power { "low-power" } else { "standard" },
        );
        // Nothing can genuinely be in progress at startup: these rows are
        // leftovers from a crash or a power cut.
        match self.store.close_stale_motion_events() {
            Ok(0) => {}
            Ok(count) => {
                tracing::info!("Closed {count} orphaned motion event(s) from a previous run")
            }
            Err(err) => tracing::warn!("could not close stale motion events: {err}"),
        }
        match self.store.interrupt_active_timelapses() {
            Ok(0) => {}
            Ok(count) => {
                tracing::info!("Marked {count} timelapse(s) interrupted (encode them to finish)")
            }
            Err(err) => tracing::warn!("could not mark interrupted timelapses: {err}"),
        }
        match self.store.interrupt_active_runs() {
            Ok(0) => {}
            Ok(count) => {
                tracing::info!("Marked {count} training run(s) interrupted (re-run to finish)")
            }
            Err(err) => tracing::warn!("could not mark interrupted training runs: {err}"),
        }
        if self.has_role("training") {
            // The base model's registry entry, and collection if it was on.
            if let Err(error) = self.training.startup() {
                tracing::warn!("training could not start: {error}");
            }
        }
        if self.has_role("capture") {
            // Start every worker now so status reflects reality from the
            // first poll: the dashboard only streams cameras that report online.
            self.rescan_cameras();
        }
        // Re-arm motion detection on the cameras it was enabled for.
        let restored = self
            .manager
            .motion_enabled_ids()
            .into_iter()
            .filter(|camera_id| matches!(self.enable_motion(camera_id, false), Ok(true)))
            .count();
        if restored > 0 {
            tracing::info!("Motion detection restored on {restored} camera(s)");
        }
        // Fetch the detection model now rather than on the first viewer, so
        // boxes are there when someone opens a camera. The test pattern has
        // nothing to detect.
        if self.has_role("analysis") && !tailcam_capture::enumerate::use_synthetic() {
            self.ai.detector.ensure_ready();
        }
        // The monitor's first pass enforces retention; queued deliveries
        // start alongside it.
        crate::routes::storage_v1::startup(self);
        if let Some(me) = self.arc() {
            self.monitor.start(me);
        }
        crate::routes::plugins::apply(self);
        self.alerts.apply_homeassistant_config();
        crate::homekit::start(self);
        let (auto_serve, port, serve_port) = {
            let config = self.config.read();
            (config.tailscale.auto_serve, config.server.port, config.tailscale.serve_port)
        };
        if auto_serve && self.tailscale.status().running {
            let served = self.tailscale.serve(port, serve_port);
            self.served.store(served, Ordering::Relaxed);
            if served {
                tracing::info!(
                    "Tailscale serve enabled: tailnet :{serve_port} -> localhost:{port}"
                );
            }
        }
        // After serve: the link may hand out the Tailscale address.
        if let Some(me) = self.arc() {
            crate::homeassistant::startup(&me);
        }
    }

    pub fn shutdown(&self) {
        self.monitor.stop();
        // While the cameras still run: it tells Home Assistant they are going.
        crate::homeassistant::shutdown(self);
        self.storage_migration.shutdown();
        self.alerts.shutdown();
        self.market.shutdown();
        crate::homekit::shutdown(self);
        let workers: Vec<MotionWorker> =
            self.motion_workers.lock().drain().map(|(_, worker)| worker).collect();
        for worker in workers {
            worker.stop();
        }
        self.capture.stop_all(self);
        self.timelapse.shutdown();
        self.print_watch.shutdown();
        self.remote_feeds.shutdown();
        self.active_learning.shutdown();
        self.training.shutdown();
        self.manager.stop_all();
        self.ai.inference.shutdown();
        self.storage_service.close();
    }
}
