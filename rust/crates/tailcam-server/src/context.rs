//! Shared application state: every service a handler can reach.
//!
//! Ported from `src/tailcam/web/context.py`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use parking_lot::{Mutex, RwLock};
use tailcam_capture::{CameraManager, StreamDefaults};
use tailcam_core::config::AppConfig;
use tailcam_core::node::{self, NodeConfigError, RoleDisabledError, ROLE_NAMES};
use tailcam_core::paths::Paths;
use tailcam_fleet::{cluster, ClusterService, TailscaleClient};
use tailcam_storage::{MigrationService, StoragePeerDirectory, StorageService};
use tailcam_store::Store;

use crate::readiness::ReadinessState;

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
    pub paths: Paths,
    /// The live configuration. Settings handlers change it and save; a
    /// handler that only reads takes a short read lock.
    pub config: Arc<RwLock<AppConfig>>,
    pub store: Arc<Store>,
    pub node_id: String,
    pub manager: CameraManager,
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
        let manager =
            CameraManager::new(store.clone(), active_roles.iter().any(|role| role == "capture"));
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
        Ok(Self {
            paths,
            config,
            store,
            node_id,
            manager,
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
        if self.has_role("capture") {
            // Start every worker now so status reflects reality from the
            // first poll: the dashboard only streams cameras that report online.
            self.rescan_cameras();
        }
        crate::routes::storage_v1::startup(self);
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
    }

    pub fn shutdown(&self) {
        self.storage_migration.shutdown();
        self.manager.stop_all();
        self.storage_service.close();
    }
}
