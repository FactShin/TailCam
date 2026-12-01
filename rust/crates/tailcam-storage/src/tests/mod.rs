//! Tests of the storage service as a whole: real SQLite, real files, no
//! cameras and no network. Ported from `tests/test_storage_contracts.py`,
//! `tests/test_artifact_transfers.py`, `tests/test_storage_migration.py` and
//! `tests/test_storage_peers.py`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use serde_json::{json, Value};
use tailcam_core::config::AppConfig;
use tailcam_core::node::RoleDisabledError;
use tailcam_store::Store;

use crate::error::{Error, Result, StorageError};
use crate::http::{PeerHead, PeerRequest, PeerTransport};
use crate::locations::Registration;
use crate::models::{Contract, DestinationRef, TransferManifest, Validate};
use crate::service::StorageService;
use crate::RoleCheck;

mod compat;
mod contracts;
mod migration;
mod peers;
mod transfers;

/// A scratch directory removed when dropped.
pub(crate) struct Scratch(pub PathBuf);

impl Scratch {
    pub(crate) fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("tailcam-storage-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        // Registered paths are compared against their resolved form.
        Self(std::fs::canonicalize(&path).unwrap())
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// One node: its own database, identity and default location.
pub(crate) struct Node {
    pub scratch: Scratch,
    pub config: Arc<RwLock<AppConfig>>,
    pub service: Arc<StorageService>,
}

impl Node {
    pub(crate) fn new(name: &str) -> Self {
        let scratch = Scratch::new(name);
        let config = Arc::new(RwLock::new(AppConfig::defaults(scratch.path("config.toml"))));
        let service = open_service(&scratch, &config, None);
        service
            .register_location(
                scratch.path("media").to_str().unwrap(),
                &Registration { create: true, ..Registration::default() },
            )
            .unwrap();
        Self { scratch, config, service }
    }

    /// A second service over the same database, as after a restart.
    pub(crate) fn restarted(&self) -> Arc<StorageService> {
        open_service(&self.scratch, &self.config, None)
    }

    pub(crate) fn restarted_with(&self, role_check: RoleCheck) -> Arc<StorageService> {
        open_service(&self.scratch, &self.config, Some(role_check))
    }

    pub(crate) fn media(&self) -> PathBuf {
        PathBuf::from(self.service.locations.get(None).unwrap().path)
    }

    pub(crate) fn default_location(&self) -> String {
        self.service.locations.get(None).unwrap().location_id
    }
}

pub(crate) fn open_service(
    scratch: &Scratch,
    config: &Arc<RwLock<AppConfig>>,
    role_check: Option<RoleCheck>,
) -> Arc<StorageService> {
    let store = Store::open(scratch.path("state.db")).unwrap();
    let node_id = store.node_id().unwrap();
    Arc::new(StorageService::new(config.clone(), &store, &node_id, role_check).unwrap())
}

pub(crate) fn storage_disabled() -> RoleCheck {
    Arc::new(|| Err(RoleDisabledError::new("storage")))
}

/// The code of a refusal; panics with the error if it is anything else.
pub(crate) fn code<T: std::fmt::Debug>(result: Result<T>) -> &'static str {
    match result {
        Err(Error::Storage(StorageError { code, .. })) => code,
        other => panic!("expected a storage refusal, got {other:?}"),
    }
}

pub(crate) fn object_files(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(root)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".tailcam-object-"))
        .collect();
    names.sort();
    names
}

/// A peer reached in process: requests are answered by `owner`'s service,
/// the way its HTTP routes would answer them.
pub(crate) struct Loopback {
    owner: Arc<StorageService>,
    pub fail_chunk: AtomicBool,
    pub requests: Mutex<Vec<String>>,
}

pub(crate) const PEER_BASE: &str = "http://approved.invalid";

impl Loopback {
    fn answer(&self, request: &PeerRequest<'_>) -> Result<Vec<u8>> {
        let path = request.url.strip_prefix(PEER_BASE).unwrap_or(&request.url);
        let body = request.body.unwrap_or(&[]);
        let segments: Vec<&str> = path.split('/').collect();
        let from_end = |n: usize| segments[segments.len() - n];
        let owner = &self.owner;
        if path == "/api/v1/storage/locations" {
            return Ok(serde_json::to_vec(&json!({ "items": owner.list_locations()? }))?);
        }
        if path == "/api/v1/transfers" {
            return Ok(owner
                .transfers
                .begin(&TransferManifest::from_slice(body)?)?
                .to_json()?
                .into());
        }
        if path.ends_with("/chunks") {
            if self.fail_chunk.load(Ordering::Relaxed) {
                return Err(Error::Http("secret.invalid password=do-not-reflect".to_string()));
            }
            let offset = request
                .query
                .iter()
                .find(|(name, _)| *name == "offset")
                .unwrap()
                .1
                .parse()
                .unwrap();
            let digest =
                &request.headers.iter().find(|(name, _)| *name == "X-Chunk-SHA256").unwrap().1;
            return Ok(owner
                .transfers
                .append(from_end(2), offset, body, digest)?
                .to_json()?
                .into());
        }
        if path.ends_with("/commit") {
            return Ok(owner.transfers.commit(from_end(2))?.to_json()?.into());
        }
        if path.ends_with("/content") {
            return Ok(std::fs::read(owner.resolve(from_end(2))?)?);
        }
        if path.ends_with("/transfer") {
            let request: Value = serde_json::from_slice(body)?;
            let destination = DestinationRef::validate(&request["destination"])?;
            let remove_source = request["remove_source"].as_bool().unwrap();
            return Ok(owner
                .transfer_artifact(from_end(2), &destination, remove_source, None)?
                .to_json()?
                .into());
        }
        Ok(owner.transfers.status(from_end(1))?.to_json()?.into())
    }
}

impl PeerTransport for Loopback {
    fn send(
        &self,
        request: PeerRequest<'_>,
        on_head: &mut dyn FnMut(&PeerHead) -> Result<()>,
        on_body: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        self.requests.lock().push(request.url.clone());
        let (status, body) = match self.answer(&request) {
            Ok(body) => (200, body),
            Err(Error::Storage(refusal)) => (
                refusal.status_code,
                serde_json::to_vec(&json!({"code": refusal.code, "detail": refusal.detail}))
                    .unwrap(),
            ),
            Err(other) => return Err(other),
        };
        on_head(&PeerHead::new(status))?;
        on_body(&body)
    }
}

/// Make `owner` reachable from `source` as an approved peer.
pub(crate) fn attach(source: &StorageService, owner: &Arc<StorageService>) -> Arc<Loopback> {
    let transport = Arc::new(Loopback {
        owner: owner.clone(),
        fail_chunk: AtomicBool::new(false),
        requests: Mutex::new(Vec::new()),
    });
    let owner_id = owner.node_id.clone();
    source.set_resolve_peer(Arc::new(move |node_id| {
        (node_id == owner_id).then(|| PEER_BASE.to_string())
    }));
    source.set_transport(transport.clone());
    transport
}
