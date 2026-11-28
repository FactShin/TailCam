//! Shared application state: every service a handler can reach.
//!
//! Ported from `src/tailcam/web/context.py`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use parking_lot::{Mutex, RwLock};
use tailcam_core::config::AppConfig;
use tailcam_core::node::{self, NodeConfigError, RoleDisabledError, ROLE_NAMES};
use tailcam_core::paths::Paths;
use tailcam_fleet::TailscaleClient;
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
    pub config: RwLock<AppConfig>,
    pub store: Store,
    pub node_id: String,
    /// The roles this process was started with, in canonical order. Changing
    /// `[node] roles` takes a restart; these never change while running.
    active_roles: Vec<String>,
    /// This node's name on the fleet.
    pub local_host: String,
    pub tailscale: TailscaleClient,
    /// Whether `tailscale serve` is publishing this node.
    served: AtomicBool,
    pub started: Instant,
    /// Serializes node-configuration saves against each other.
    pub node_config_lock: Mutex<()>,
    pub readiness: ReadinessState,
}

impl AppContext {
    pub fn new(config: AppConfig, paths: Paths) -> Result<Self, StartError> {
        let active_roles = node::validate_roles(&config.node.roles)?;
        // Send recordings and snapshots to a custom drive if configured,
        // before any service computes a media path.
        paths.set_media_override(&config.storage.media_dir);
        paths.ensure_dirs()?;
        let store = Store::open(paths.database_file())?;
        let node_id = store.node_id()?;
        let tailscale = TailscaleClient::new();
        let local_host = tailcam_fleet::resolve_local_host(&tailscale);
        Ok(Self {
            paths,
            config: RwLock::new(config),
            store,
            node_id,
            active_roles,
            local_host,
            tailscale,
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

    pub fn shutdown(&self) {}
}
