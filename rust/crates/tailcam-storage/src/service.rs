//! Producer admission, owner-aware publication and persistent delivery recovery.
//!
//! Ported from `src/tailcam/storage/service.py`. Everything that produces
//! content (a snapshot, a recording, a timelapse, a model) goes through this
//! service in three steps: ask where the content may go ([`admit`]), write
//! it, and publish it ([`put_bytes`] or [`finalize`]). The bytes end up at
//! their owner, which may be another node, and the catalog here records where
//! they are. If the owner cannot be reached and the policy allows it, the
//! content waits in a bounded local spool and a delivery worker moves it when
//! the owner is back.
//!
//! [`admit`]: StorageService::admit
//! [`put_bytes`]: StorageService::put_bytes
//! [`finalize`]: StorageService::finalize

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Condvar, Mutex, RwLock};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tailcam_core::config::AppConfig;
use tailcam_store::Store;
use uuid::Uuid;

use crate::catalog::ArtifactCatalog;
use crate::error::{refuse, Error, Result, StorageError};
use crate::fsx;
use crate::http::{self, collect_body, HttpTransport, Method, PeerRequest, PeerTransport};
use crate::lax;
use crate::locations::{path_text, LocationChange, LocationRegistry, Registration};
use crate::models::{
    same_content, Admission, Artifact, ArtifactState, ContentKind, Contract, DestinationRef,
    LocationState, OutagePolicy, RetentionPolicy, SourceCleanup, StorageLocation, StoragePolicy,
    Transfer, TransferManifest, Validate, DEFAULT_MIME_TYPE, MAX_CHUNK_BYTES,
};
use crate::policy::destination_for;
use crate::transfers::{self, artifact_filename, hex, read_full, sha256_hex, TransferReceiver};
use crate::{ResolvePeer, RoleCheck};

/// How long a storage peer may make no progress (the Python client's 5 s).
const PEER_TIMEOUT: Duration = Duration::from_secs(5);
/// Largest protocol answer accepted from a peer.
const PEER_RESPONSE_LIMIT: usize = 2 * 1024 * 1024;

/// A flag threads can wait on (`threading.Event`).
#[derive(Default)]
pub(crate) struct Event {
    flag: Mutex<bool>,
    changed: Condvar,
}

impl Event {
    pub(crate) fn set(&self) {
        *self.flag.lock() = true;
        self.changed.notify_all();
    }

    pub(crate) fn clear(&self) {
        *self.flag.lock() = false;
    }

    pub(crate) fn is_set(&self) -> bool {
        *self.flag.lock()
    }

    /// Wait until the flag is set or `timeout` passes; returns the flag.
    pub(crate) fn wait(&self, timeout: Duration) -> bool {
        let mut flag = self.flag.lock();
        if !*flag {
            self.changed.wait_for(&mut flag, timeout);
        }
        *flag
    }
}

/// A background thread and the means to wait for it with a limit.
pub(crate) struct Worker {
    pub(crate) thread: std::thread::ThreadId,
    pub(crate) finished: Arc<Event>,
}

impl Worker {
    /// Start `body` on a named thread.
    pub(crate) fn spawn(name: &str, body: impl FnOnce() + Send + 'static) -> std::io::Result<Self> {
        let finished = Arc::new(Event::default());
        let done = finished.clone();
        let handle = std::thread::Builder::new().name(name.to_string()).spawn(move || {
            // Set even if `body` panics, so nobody waits for a dead thread.
            struct Finish(Arc<Event>);
            impl Drop for Finish {
                fn drop(&mut self) {
                    self.0.set();
                }
            }
            let _finish = Finish(done);
            body();
        })?;
        Ok(Self { thread: handle.thread().id(), finished })
    }

    pub(crate) fn is_alive(&self) -> bool {
        !self.finished.is_set()
    }

    /// `thread.join(timeout)`: give the thread a bounded time to end.
    pub(crate) fn join(&self, timeout: Duration) {
        if std::thread::current().id() != self.thread {
            self.finished.wait(timeout);
        }
    }
}

/// What a producer knows about the content it is about to store.
#[derive(Debug, Clone, Default)]
pub struct AdmitOptions<'a> {
    /// The node the content originates from; this node when `None`.
    pub origin_node_id: Option<&'a str>,
    pub camera_id: &'a str,
    pub expected_bytes: i64,
    /// The work needs local scratch space to run at all.
    pub requires_workspace: bool,
    /// Decide against this policy instead of the current one, so several
    /// artifacts of one job are all planned under the same revision.
    pub policy_snapshot: Option<&'a StoragePolicy>,
}

/// The descriptive fields of a new artifact.
#[derive(Debug, Clone)]
pub struct ArtifactOptions {
    pub origin_node_id: Option<String>,
    pub camera_id: String,
    pub metadata: Map<String, Value>,
    pub parent_id: Option<String>,
    /// Give the artifact this id instead of a new one. Publishing the same id
    /// again with the same content is a retry, not a second artifact.
    pub artifact_id: Option<String>,
    pub mime_type: String,
}

impl Default for ArtifactOptions {
    fn default() -> Self {
        Self {
            origin_node_id: None,
            camera_id: String::new(),
            metadata: Map::new(),
            parent_id: None,
            artifact_id: None,
            mime_type: DEFAULT_MIME_TYPE.to_string(),
        }
    }
}

/// Explicit bounded scratch. Producers must check before/after bounded write batches.
///
/// A pathname alone cannot constrain an external encoder: callers must also configure
/// its output-size bound. Failed work retains its reservation and files for recovery.
pub struct WorkspaceLease {
    locations: Arc<LocationRegistry>,
    pub token: String,
    pub path: PathBuf,
    pub admission: Admission,
    pub max_bytes: i64,
    pub location_id: String,
    closed: Mutex<bool>,
}

impl std::fmt::Debug for WorkspaceLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceLease")
            .field("token", &self.token)
            .field("path", &self.path)
            .field("max_bytes", &self.max_bytes)
            .field("location_id", &self.location_id)
            .finish_non_exhaustive()
    }
}

impl WorkspaceLease {
    /// The bytes in the workspace now. Fails if the limit is exceeded, if
    /// the workspace contains a symbolic link (which could point the producer
    /// outside its budget), or if its drive is gone.
    pub fn check(&self) -> Result<i64> {
        if *self.closed.lock() {
            return refuse("workspace_closed", "Workspace reservation has been released.", 409);
        }
        self.locations.verify(&self.locations.get(Some(&self.location_id))?)?;
        let mut size: i128 = 0;
        let mut pending = vec![self.path.clone()];
        while let Some(directory) = pending.pop() {
            // A directory that cannot be listed contributes nothing, as in
            // `os.walk`.
            let Ok(entries) = std::fs::read_dir(&directory) else { continue };
            let entries: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
            if entries.iter().any(|entry| fsx::is_symlink(entry)) {
                return refuse("unsafe_workspace", "Workspace contains a symbolic link.", 409);
            }
            for entry in entries {
                if entry.is_dir() {
                    pending.push(entry);
                    continue;
                }
                size += i128::from(std::fs::metadata(&entry)?.len());
                if size > i128::from(self.max_bytes) {
                    return refuse("workspace_full", "Workspace byte limit has been reached.", 507);
                }
            }
        }
        Ok(size as i64)
    }

    /// Give the reservation back. With `remove` the files go too; without it
    /// the workspace must already be empty, because files that stay must keep
    /// the reservation that accounts for them.
    pub fn release(&self, remove: bool) -> Result<()> {
        if *self.closed.lock() {
            return Ok(());
        }
        self.locations.verify(&self.locations.get(Some(&self.location_id))?)?;
        if remove {
            std::fs::remove_dir_all(&self.path)?;
        } else if self.path.exists() && std::fs::read_dir(&self.path)?.next().is_some() {
            return refuse(
                "workspace_not_empty",
                "Retained files must keep their reservation.",
                409,
            );
        }
        self.locations.release(&self.token)?;
        *self.closed.lock() = true;
        Ok(())
    }

    /// Run `work` in the workspace. On success the workspace is released and
    /// removed; on failure it is kept, files and reservation both, so the
    /// work can be recovered or inspected.
    pub fn run<T>(&self, work: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        let value = work(self)?;
        self.release(true)?;
        Ok(value)
    }
}

/// The policy in force: the applied one, else one from `config.toml`, else
/// "everything stays on this node".
fn load_policy(
    catalog: &ArtifactCatalog,
    config: &RwLock<AppConfig>,
    node_id: &str,
) -> Result<StoragePolicy> {
    if let Some(saved) = catalog.setting("policy")?.filter(|saved| !saved.is_empty()) {
        return StoragePolicy::from_json(&saved);
    }
    let configured = config.read().storage.policy.clone();
    if !configured.is_empty() {
        return StoragePolicy::from_toml(&configured);
    }
    Ok(StoragePolicy::local(node_id))
}

pub struct StorageService {
    config: Arc<RwLock<AppConfig>>,
    db_path: PathBuf,
    pub node_id: String,
    resolve_peer: RwLock<ResolvePeer>,
    role_check: RoleCheck,
    /// The roles this node was started with.
    active_roles: Vec<String>,
    pub catalog: Arc<ArtifactCatalog>,
    pub locations: Arc<LocationRegistry>,
    pub transfers: TransferReceiver,
    transport: RwLock<Arc<dyn PeerTransport>>,
    /// Held by the one delivery pass that is running.
    pub(crate) retry_lock: Mutex<()>,
    pub(crate) stop: Event,
    pub(crate) wake: Event,
    worker: Mutex<Option<Worker>>,
}

impl StorageService {
    /// The storage service over `store`'s database. `role_check` says whether
    /// this node may hold content; without one it always may.
    pub fn new(
        config: Arc<RwLock<AppConfig>>,
        store: &Store,
        node_id: &str,
        role_check: Option<RoleCheck>,
    ) -> Result<Self> {
        let node_id = lax::py_uuid(node_id).ok_or_else(|| Error::value("node id is not a UUID"))?;
        let role_check: RoleCheck = role_check.unwrap_or_else(|| Arc::new(|| Ok(())));
        let active_roles = config.read().node.roles.clone();
        let catalog = Arc::new(ArtifactCatalog::new(store, &node_id)?);
        let locations = Arc::new(LocationRegistry::new(catalog.clone()));
        let transfers = {
            let (catalog, config, node_id) = (catalog.clone(), config.clone(), node_id.clone());
            TransferReceiver::new(
                catalog.clone(),
                locations.clone(),
                role_check.clone(),
                move || Ok(load_policy(&catalog, &config, &node_id)?.artifact_max_bytes),
            )
        };
        Ok(Self {
            config,
            db_path: store.path().to_path_buf(),
            node_id,
            resolve_peer: RwLock::new(Arc::new(|_| None)),
            role_check,
            active_roles,
            catalog,
            locations,
            transfers,
            transport: RwLock::new(Arc::new(HttpTransport::new())),
            retry_lock: Mutex::new(()),
            stop: Event::default(),
            wake: Event::default(),
            worker: Mutex::new(None),
        })
    }

    /// Set how node ids are turned into peer addresses. Until this is called
    /// no peer can be reached.
    pub fn set_resolve_peer(&self, resolve: ResolvePeer) {
        *self.resolve_peer.write() = resolve;
    }

    /// Replace the peer transport.
    pub fn set_transport(&self, transport: Arc<dyn PeerTransport>) {
        *self.transport.write() = transport;
    }

    pub(crate) fn transport(&self) -> Arc<dyn PeerTransport> {
        self.transport.read().clone()
    }

    pub(crate) fn check_role(&self) -> Result<()> {
        Ok((self.role_check)()?)
    }

    /// Whether producers write through this service. Unified storage is
    /// opt-in: a node nobody applied a policy on keeps the older media paths.
    pub fn enabled(&self) -> Result<bool> {
        Ok(match self.catalog.setting("policy_enabled")? {
            Some(enabled) => enabled == "true",
            None => self.config.read().storage.unified_enabled,
        })
    }

    pub fn get_policy(&self) -> Result<StoragePolicy> {
        load_policy(&self.catalog, &self.config, &self.node_id)
    }

    /// Apply a policy. With `expected_revision`, only if nobody else changed
    /// the policy since the caller read it. Applying one, even an unchanged
    /// one, is what turns unified storage on.
    pub fn set_policy(
        &self,
        policy: &StoragePolicy,
        expected_revision: Option<i64>,
    ) -> Result<StoragePolicy> {
        let mut candidate = policy.revalidated()?;
        self.catalog.transaction(|conn| {
            let current = self.get_policy()?;
            if expected_revision.is_some_and(|expected| expected != current.revision) {
                return refuse(
                    "policy_changed",
                    "Storage settings changed; reload before applying.",
                    409,
                );
            }
            candidate.revision = current
                .revision
                .checked_add(1)
                .ok_or_else(|| Error::value("StoragePolicy: revision is out of range"))?;
            self.catalog.set_setting_on(conn, "policy", &candidate.to_json()?)?;
            self.catalog.set_setting_on(conn, "policy_enabled", "true")
        })?;
        let table = candidate.to_toml()?;
        let mut config = self.config.write();
        config.storage.policy = table;
        config.storage.unified_enabled = true;
        Ok(candidate)
    }

    pub fn register_location(
        &self,
        path: &str,
        options: &Registration<'_>,
    ) -> Result<StorageLocation> {
        self.check_role()?;
        self.locations.register(path, options)
    }

    pub fn list_locations(&self) -> Result<Vec<StorageLocation>> {
        self.locations.list()
    }

    pub fn update_location(
        &self,
        location_id: &str,
        change: &LocationChange<'_>,
    ) -> Result<StorageLocation> {
        self.check_role()?;
        self.locations.update(location_id, change)
    }

    /// The address of an approved peer, or "owner unavailable".
    pub(crate) fn base(&self, node_id: &str) -> Result<String> {
        let resolve = self.resolve_peer.read().clone();
        match resolve(node_id) {
            Some(base) if http::is_peer_base(&base) => Ok(base.trim_end_matches('/').to_string()),
            _ => refuse("owner_unavailable", "The selected owner is unavailable.", 503),
        }
    }

    /// One protocol request to a peer; returns the body of a successful answer.
    fn peer_bytes(
        &self,
        node_id: &str,
        method: Method,
        path: &str,
        query: Option<(&'static str, String)>,
        headers: &[(&'static str, String)],
        body: Option<&[u8]>,
    ) -> Result<Vec<u8>> {
        let mut request =
            PeerRequest::new(method, format!("{}{path}", self.base(node_id)?), PEER_TIMEOUT)
                .header("Accept-Encoding", "identity");
        request.query.extend(query);
        request.headers.extend(headers.iter().cloned());
        request.body = body;
        let mut status = 0u16;
        let mut received = Vec::new();
        let outcome = self.transport().send(
            request,
            &mut |head| {
                if !head.content_encoding().eq_ignore_ascii_case("identity") {
                    return refuse(
                        "invalid_peer_response",
                        "Compressed protocol response rejected.",
                        502,
                    );
                }
                status = head.status;
                Ok(())
            },
            &mut collect_body(&mut received, PEER_RESPONSE_LIMIT, || {
                Error::Storage(StorageError::with_status(
                    "invalid_peer_response",
                    "Storage peer response is too large.",
                    502,
                ))
            }),
        );
        match outcome {
            Ok(()) => {}
            Err(Error::Http(_) | Error::Io(_)) => {
                return refuse("owner_unavailable", "Storage owner could not be reached.", 503)
            }
            Err(Error::Value(_)) => {
                return refuse("invalid_peer_response", "Storage peer returned invalid data.", 502)
            }
            Err(other) => return Err(other),
        }
        if status >= 300 {
            // Never expose peer URLs, proxy pages, credentials or untrusted exception text.
            return refuse(
                "owner_unavailable",
                "Storage owner rejected the operation.",
                if status >= 500 { 503 } else { 409 },
            );
        }
        Ok(received)
    }

    fn peer_json(
        &self,
        node_id: &str,
        method: Method,
        path: &str,
        query: Option<(&'static str, String)>,
        headers: &[(&'static str, String)],
        body: Option<&[u8]>,
    ) -> Result<Value> {
        let received = self.peer_bytes(node_id, method, path, query, headers, body)?;
        serde_json::from_slice(&received).or_else(|_| {
            refuse("invalid_peer_response", "Storage peer returned invalid data.", 502)
        })
    }

    fn post_json(&self, node_id: &str, path: &str, body: &impl serde::Serialize) -> Result<Value> {
        let encoded = serde_json::to_vec(body)?;
        self.peer_json(
            node_id,
            Method::Post,
            path,
            None,
            &[("Content-Type", "application/json".to_string())],
            Some(&encoded),
        )
    }

    /// Check that `target` can take `size` bytes right now, and pin it to a
    /// concrete location.
    pub(crate) fn destination(&self, target: &DestinationRef, size: i64) -> Result<DestinationRef> {
        let location = if target.node_id == self.node_id {
            self.check_role()?;
            self.locations.describe(target.location_id.as_deref())?
        } else {
            let body = self.peer_bytes(
                &target.node_id,
                Method::Get,
                "/api/v1/storage/locations",
                None,
                &[],
                None,
            )?;
            if serde_json::from_slice::<Value>(&body).is_err() {
                return refuse("invalid_peer_response", "Storage peer returned invalid data.", 502);
            }
            let found = crate::models::location_items(&body, true)
                .filter(|items| items.len() <= 1000)
                .and_then(|items| {
                    items
                        .iter()
                        .map(|item| StorageLocation::from_json(item.get()).ok())
                        .collect::<Option<Vec<StorageLocation>>>()
                })
                .and_then(|locations| {
                    locations.into_iter().find(|location| match &target.location_id {
                        Some(wanted) => location.location_id == *wanted,
                        None => location.is_default,
                    })
                })
                .filter(|location| location.node_id == target.node_id);
            match found {
                Some(location) => location,
                None => {
                    return refuse(
                        "owner_unavailable",
                        "Storage owner has no matching location.",
                        503,
                    )
                }
            }
        };
        if location.state != LocationState::Ready {
            return refuse("mount_unavailable", "The selected storage mount is unavailable.", 503);
        }
        if location.allocatable_bytes.is_none_or(|allocatable| size > allocatable) {
            return refuse("quota_exceeded", "Selected destination cannot admit these bytes.", 507);
        }
        Ok(DestinationRef::new(target.node_id.clone(), Some(location.location_id)))
    }

    /// Decide where content of `kind` goes and under which limits, without
    /// writing anything. A refusal says why the work cannot start.
    pub fn admit(&self, kind: ContentKind, options: &AdmitOptions<'_>) -> Result<Admission> {
        let expected_bytes = options.expected_bytes;
        if expected_bytes < 0 {
            return refuse("invalid_artifact", "Invalid content kind or byte count.", 422);
        }
        let policy = match options.policy_snapshot {
            Some(snapshot) => snapshot.clone(),
            None => self.get_policy()?,
        };
        if expected_bytes > policy.artifact_max_bytes {
            return refuse("artifact_too_large", "Artifact exceeds the configured limit.", 413);
        }
        if options.requires_workspace
            && (policy.zero_local_media || policy.workspace_max_bytes == 0)
        {
            return refuse(
                "workspace_forbidden",
                "This execution needs local scratch; policy forbids it.",
                409,
            );
        }
        let origin = options.origin_node_id.filter(|origin| !origin.is_empty());
        let mut primary =
            destination_for(&policy, kind, origin.unwrap_or(&self.node_id), options.camera_id);
        if policy.zero_local_media && primary.node_id == self.node_id {
            return refuse(
                "local_media_forbidden",
                "Zero-local-media policy requires another owner.",
                409,
            );
        }
        let mut spooled = false;
        let destination = match self.destination(&primary, expected_bytes) {
            Ok(destination) => {
                primary = destination.clone();
                destination
            }
            // Only a refusal counts as "the owner is out"; a disabled role or
            // a failing database is not something a fallback should paper over.
            Err(Error::Storage(refusal)) => match &policy.secondary_destination {
                Some(secondary) if policy.outage_policy == OutagePolicy::Secondary => {
                    if policy.zero_local_media && secondary.node_id == self.node_id {
                        return refuse(
                            "local_media_forbidden",
                            "Secondary owner would create local media.",
                            409,
                        );
                    }
                    self.destination(secondary, expected_bytes)?
                }
                _ if policy.outage_policy == OutagePolicy::LocalSpool
                    && !policy.zero_local_media =>
                {
                    if expected_bytes > policy.spool_max_bytes {
                        return refuse(
                            "spool_full",
                            "Artifact exceeds the local spool budget.",
                            507,
                        );
                    }
                    let local =
                        self.destination(&DestinationRef::node(&self.node_id), expected_bytes)?;
                    self.catalog.with(|conn| {
                        self.check_spool(conn, expected_bytes, policy.spool_max_bytes)
                    })?;
                    spooled = true;
                    local
                }
                _ => return Err(Error::Storage(refusal)),
            },
            Err(other) => return Err(other),
        };
        Ok(Admission {
            allowed: true,
            kind,
            destination,
            requested_destination: primary,
            policy_revision: policy.revision,
            outage_policy: policy.outage_policy,
            max_bytes: policy.artifact_max_bytes,
            spooled,
            workspace_allowed: !policy.zero_local_media && policy.workspace_max_bytes > 0,
            workspace_max_bytes: policy.workspace_max_bytes,
            spool_max_bytes: policy.spool_max_bytes,
            spool_max_age_seconds: policy.spool_max_age_seconds,
            source_cleanup: policy.source_cleanup,
            retention: policy.retention.clone(),
            secondary_destination: policy.secondary_destination.clone(),
        })
    }

    fn check_spool(&self, conn: &Connection, additional: i64, max_bytes: i64) -> Result<()> {
        let total: i64 = conn.query_row(
            "SELECT COALESCE(SUM(bytes),0) FROM storage_reservations WHERE category='spool'",
            [],
            |row| row.get(0),
        )?;
        if i128::from(total) + i128::from(additional) > i128::from(max_bytes) {
            return refuse("spool_full", "The bounded local spool is full.", 507);
        }
        Ok(())
    }

    /// The record for content that is about to be published under `admission`.
    fn artifact(
        &self,
        kind: ContentKind,
        size: i64,
        sha256: String,
        admission: &Admission,
        options: &ArtifactOptions,
    ) -> Result<Artifact> {
        if kind != admission.kind || size > admission.max_bytes {
            return refuse("admission_mismatch", "Artifact does not match its admitted plan.", 413);
        }
        let now = tailcam_store::now();
        let origin = options.origin_node_id.as_deref().filter(|origin| !origin.is_empty());
        let artifact_id = options.artifact_id.as_deref().filter(|id| !id.is_empty());
        let mut artifact = Artifact {
            artifact_id: artifact_id.map_or_else(|| Uuid::new_v4().to_string(), str::to_string),
            owner_node_id: admission.destination.node_id.clone(),
            origin_node_id: origin.unwrap_or(&self.node_id).to_string(),
            camera_id: options.camera_id.clone(),
            kind,
            mime_type: options.mime_type.clone(),
            size_bytes: size,
            sha256,
            created_at: now,
            updated_at: now,
            state: ArtifactState::Committed,
            location_id: admission.destination.location_id.clone(),
            requested_destination: admission.requested_destination.clone(),
            policy_revision: admission.policy_revision,
            parent_id: options.parent_id.clone(),
            metadata: options.metadata.clone(),
            retention: admission.retention.clone(),
            replicas: Vec::new(),
            owner_online: None,
            last_seen: None,
        }
        // The caller's values are checked here as the Python model checks
        // them on construction: ids, the MIME type, the metadata size.
        .revalidated()?;
        if let Some(existing) = self.catalog.get(&artifact.artifact_id)? {
            artifact.created_at = existing.created_at;
            if !same_content(&existing, &artifact) {
                return refuse("artifact_conflict", "Artifact UUID has different content.", 409);
            }
            if existing.state == ArtifactState::Deleted {
                return refuse(
                    "artifact_deleted",
                    "A deleted artifact UUID cannot be reused.",
                    409,
                );
            }
            return Ok(existing);
        }
        Ok(artifact)
    }

    /// Deliver `stream` to `destination` through the transfer protocol, in
    /// process when the destination is this node. Resumes where the receiver
    /// says it is.
    fn send(
        &self,
        artifact: &Artifact,
        destination: &DestinationRef,
        stream: &mut (impl Read + Seek),
        retain_source: bool,
    ) -> Result<Artifact> {
        let manifest = TransferManifest {
            artifact: artifact.clone(),
            destination: destination.clone(),
            idempotency_key: format!(
                "{}:{}",
                artifact.artifact_id,
                destination.location_id.as_deref().filter(|id| !id.is_empty()).unwrap_or("default")
            ),
            retain_source,
        };
        let peer = &destination.node_id;
        let local = *peer == self.node_id;
        let mut transfer = if local {
            self.transfers.begin(&manifest)?
        } else {
            Transfer::validate(&self.post_json(peer, "/api/v1/transfers", &manifest)?)?
        };
        if transfer.artifact_id != artifact.artifact_id
            || transfer.size_bytes != artifact.size_bytes
        {
            return refuse("invalid_peer_response", "Peer transfer identity does not match.", 502);
        }
        if !(0..=artifact.size_bytes).contains(&transfer.offset) {
            return refuse("invalid_peer_response", "Peer transfer offset is invalid.", 502);
        }
        stream.seek(SeekFrom::Start(transfer.offset as u64))?;
        let mut buffer = vec![0u8; MAX_CHUNK_BYTES.min(artifact.size_bytes.max(0) as usize)];
        while transfer.offset < artifact.size_bytes {
            if self.stop.is_set() {
                return refuse("service_stopping", "Storage service is stopping.", 503);
            }
            let wanted =
                (MAX_CHUNK_BYTES as i64).min(artifact.size_bytes - transfer.offset) as usize;
            let read = read_full(stream, &mut buffer[..wanted])?;
            if read == 0 {
                return refuse("source_changed", "Source content changed during transfer.", 409);
            }
            let chunk = &buffer[..read];
            let chunk_digest = sha256_hex(chunk);
            let expected = transfer.offset + read as i64;
            transfer = if local {
                self.transfers.append(
                    &transfer.transfer_id,
                    transfer.offset,
                    chunk,
                    &chunk_digest,
                )?
            } else {
                Transfer::validate(&self.peer_json(
                    peer,
                    Method::Put,
                    &format!("/api/v1/transfers/{}/chunks", transfer.transfer_id),
                    Some(("offset", transfer.offset.to_string())),
                    &[
                        ("X-Chunk-SHA256", chunk_digest),
                        ("Content-Type", "application/octet-stream".to_string()),
                    ],
                    Some(chunk),
                )?)?
            };
            if transfer.offset != expected {
                return refuse(
                    "invalid_peer_response",
                    "Peer acknowledged an unexpected offset.",
                    502,
                );
            }
        }
        let committed = if local {
            self.transfers.commit(&transfer.transfer_id)?
        } else {
            Artifact::validate(&self.peer_json(
                peer,
                Method::Post,
                &format!("/api/v1/transfers/{}/commit", transfer.transfer_id),
                None,
                &[],
                None,
            )?)?
        };
        // The owner must confirm this artifact, at the place it was sent to.
        if !same_content(&committed, artifact)
            || committed.owner_node_id != destination.node_id
            || committed.location_id != destination.location_id
            || !committed.state.is_settled()
        {
            return refuse("invalid_commit", "Storage owner did not confirm this artifact.", 502);
        }
        if !local {
            self.catalog.save(&committed, None, None)?;
        }
        Ok(committed)
    }

    fn publish(
        &self,
        mut artifact: Artifact,
        admission: &Admission,
        stream: &mut (impl Read + Seek),
    ) -> Result<Artifact> {
        let saved = self.catalog.get(&artifact.artifact_id)?;
        match &saved {
            Some(saved) if saved.state.is_settled() => return Ok(saved.clone()),
            Some(_) => {}
            None => {
                // Journal the intent first: if the process dies mid-transfer,
                // the artifact and the plan it was admitted under are both
                // there for the retry.
                artifact.state = ArtifactState::PendingTransfer;
                self.catalog.transaction(|conn| {
                    self.catalog.save_on(conn, &artifact, None, Some(false))?;
                    self.catalog.set_setting_on(
                        conn,
                        &format!("admission:{}", artifact.artifact_id),
                        &admission.to_json()?,
                    )
                })?;
            }
        }
        let spool_token = admission.spooled.then(|| format!("spool:{}", artifact.artifact_id));
        if let Some(token) = &spool_token {
            self.catalog.transaction(|conn| {
                let held: Option<i64> = conn
                    .query_row("SELECT 1 FROM storage_reservations WHERE id=?1", [token], |row| {
                        row.get(0)
                    })
                    .optional()?;
                if held.is_none() {
                    self.check_spool(conn, artifact.size_bytes, admission.spool_max_bytes)?;
                    // The receiver reserves physical bytes; this row bounds the spool policy.
                    conn.execute(
                        "INSERT INTO storage_reservations VALUES(?1,?2,?3,?4,?5,?6)",
                        params![
                            token,
                            "spool-budget",
                            artifact.size_bytes,
                            "spool",
                            Option::<String>::None,
                            tailcam_store::now()
                        ],
                    )?;
                }
                Ok(())
            })?;
        }
        let mut result = match self.send(&artifact, &admission.destination, stream, false) {
            Ok(result) => result,
            Err(err) => {
                if let Some(token) = &spool_token {
                    self.locations.release(token)?;
                }
                // The owner went away after admission. If the policy has an
                // outage plan and this was the first choice, fall back to it
                // now rather than lose the content.
                let outage = matches!(&err, Error::Storage(refusal) if refusal.status_code >= 500);
                if outage
                    && !admission.spooled
                    && admission.destination == admission.requested_destination
                {
                    let fallback =
                        match (&admission.outage_policy, &admission.secondary_destination) {
                            (OutagePolicy::LocalSpool, _) if admission.spool_max_bytes != 0 => {
                                Some(self.destination(
                                    &DestinationRef::node(&self.node_id),
                                    artifact.size_bytes,
                                )?)
                            }
                            (OutagePolicy::Secondary, Some(secondary)) => {
                                Some(self.destination(secondary, artifact.size_bytes)?)
                            }
                            _ => None,
                        };
                    if let Some(fallback) = fallback {
                        let mut recovery = admission.clone();
                        recovery.spooled = admission.outage_policy == OutagePolicy::LocalSpool;
                        artifact.owner_node_id = fallback.node_id.clone();
                        artifact.location_id = fallback.location_id.clone();
                        artifact.state = ArtifactState::PendingTransfer;
                        recovery.destination = fallback;
                        self.catalog.save(&artifact, None, Some(false))?;
                        self.catalog.set_setting(
                            &format!("admission:{}", artifact.artifact_id),
                            &recovery.to_json()?,
                        )?;
                        stream.seek(SeekFrom::Start(0))?;
                        return self.publish(artifact, &recovery, stream);
                    }
                }
                return Err(err);
            }
        };
        let secondary = admission.destination != admission.requested_destination;
        if admission.spooled || secondary {
            // The content is safe but not where the policy wants it. Queue
            // its delivery to the requested owner.
            result.state = if admission.spooled {
                ArtifactState::PendingTransfer
            } else {
                ArtifactState::Committed
            };
            result.updated_at = tailcam_store::now();
            let local_path = self.catalog.local_path(&result.artifact_id)?;
            self.catalog.save(&result, local_path.as_deref(), None)?;
            self.enqueue_delivery(&result, admission, spool_token.as_deref())?;
        }
        Ok(result)
    }

    /// The plan for one artifact: the one journaled when it was first
    /// published under this id, else the caller's, else a fresh admission.
    fn plan(
        &self,
        kind: ContentKind,
        admission: Option<&Admission>,
        options: &ArtifactOptions,
        size: i64,
    ) -> Result<Admission> {
        if let Some(identifier) = options.artifact_id.as_deref().filter(|id| !id.is_empty()) {
            let saved = self.catalog.setting(&format!("admission:{identifier}"))?;
            if let Some(saved) = saved.filter(|saved| !saved.is_empty()) {
                return Admission::from_json(&saved);
            }
        }
        match admission {
            Some(admission) => Ok(admission.clone()),
            None => self.admit(
                kind,
                &AdmitOptions {
                    origin_node_id: options.origin_node_id.as_deref(),
                    camera_id: &options.camera_id,
                    expected_bytes: size,
                    ..AdmitOptions::default()
                },
            ),
        }
    }

    /// Store content that is already in memory.
    pub fn put_bytes(
        &self,
        kind: ContentKind,
        data: &[u8],
        admission: Option<&Admission>,
        options: &ArtifactOptions,
    ) -> Result<Artifact> {
        if data.len() > 64 * 1024 * 1024 {
            return refuse(
                "payload_too_large",
                "Use a file transfer for content above 64 MiB.",
                413,
            );
        }
        let size = data.len() as i64;
        let admission = self.plan(kind, admission, options, size)?;
        let artifact = self.artifact(kind, size, sha256_hex(data), &admission, options)?;
        self.publish(artifact, &admission, &mut std::io::Cursor::new(data))
    }

    /// Store a finished file. With `remove_source` the file is deleted once
    /// its content is safely at its owner.
    pub fn finalize(
        &self,
        path: &Path,
        kind: ContentKind,
        admission: Option<&Admission>,
        remove_source: bool,
        options: &ArtifactOptions,
    ) -> Result<Artifact> {
        if fsx::is_symlink(path) || !path.is_file() {
            return refuse("invalid_source", "Artifact source must be a regular file.", 422);
        }
        let size = narrow(std::fs::metadata(path)?.len())?;
        let admission = self.plan(kind, admission, options, size)?;
        if size > admission.max_bytes {
            return refuse("artifact_too_large", "Artifact exceeds its admitted limit.", 413);
        }
        let mut stream = std::fs::File::open(path)?;
        let (verified_size, sha256) = transfers::digest(&mut stream)?;
        if size as u64 != verified_size {
            return refuse("source_changed", "Artifact source changed during verification.", 409);
        }
        let artifact = self.artifact(kind, size, sha256, &admission, options)?;
        stream.seek(SeekFrom::Start(0))?;
        let result = self.publish(artifact, &admission, &mut stream)?;
        drop(stream);
        if remove_source {
            std::fs::remove_file(path)?;
        }
        Ok(result)
    }

    /// The location scratch work happens in: beside the database, never on a
    /// media drive. Registered on first use.
    fn runtime_location(&self) -> Result<StorageLocation> {
        let saved = self.catalog.setting("workspace_location")?;
        if let Some(saved) = saved.filter(|saved| !saved.is_empty()) {
            return self.locations.get(Some(&saved));
        }
        let root = self.db_path.parent().unwrap_or(Path::new(".")).join("storage-workspace");
        let location = self.locations.register(
            &path_text(&root)?,
            &Registration {
                label: "Bounded runtime workspace",
                create: true,
                make_default: false,
                ..Registration::default()
            },
        )?;
        self.catalog.set_setting("workspace_location", &location.location_id)?;
        Ok(location)
    }

    /// Reserve up to `max_bytes` of local scratch for work producing `kind`.
    pub fn workspace(
        &self,
        kind: ContentKind,
        max_bytes: i64,
        options: &AdmitOptions<'_>,
        admission: Option<&Admission>,
    ) -> Result<WorkspaceLease> {
        self.workspace_for(kind, max_bytes, options, admission, false)
    }

    fn workspace_for(
        &self,
        kind: ContentKind,
        max_bytes: i64,
        options: &AdmitOptions<'_>,
        admission: Option<&Admission>,
        artifact_cache: bool,
    ) -> Result<WorkspaceLease> {
        if admission.is_none() && self.get_policy()?.zero_local_media {
            return refuse(
                "workspace_forbidden",
                "Zero-local-media policy forbids scratch files.",
                409,
            );
        }
        // Analysis and training nodes need scratch for their own outputs and
        // for artifacts they read, whether or not they also store media.
        let runtime_kind = matches!(
            kind,
            ContentKind::ModelOutput
                | ContentKind::TrainingSample
                | ContentKind::Annotation
                | ContentKind::Export
        );
        let compute_node =
            self.active_roles.iter().any(|role| role == "analysis" || role == "training");
        if !((artifact_cache || runtime_kind) && compute_node) {
            self.check_role()?;
        }
        let admission = match admission {
            Some(admission) => admission.clone(),
            None => self.admit(
                kind,
                &AdmitOptions {
                    origin_node_id: options.origin_node_id,
                    camera_id: options.camera_id,
                    requires_workspace: true,
                    ..AdmitOptions::default()
                },
            )?,
        };
        if !admission.workspace_allowed {
            return refuse(
                "workspace_forbidden",
                "This admission does not allow a local workspace.",
                409,
            );
        }
        if max_bytes <= 0 || max_bytes > admission.workspace_max_bytes {
            return refuse(
                "workspace_forbidden",
                "Requested scratch exceeds its admitted limit.",
                507,
            );
        }
        let location = self.runtime_location()?;
        let token = Uuid::new_v4().to_string();
        let name = format!("work-{token}");
        let path = PathBuf::from(&location.path).join(&name);
        let path_string = path_text(&path)?;
        self.catalog.transaction(|conn| {
            let reserved: i64 = conn.query_row(
                "SELECT COALESCE(SUM(bytes),0) FROM storage_reservations WHERE category='workspace'",
                [],
                |row| row.get(0),
            )?;
            if i128::from(reserved) + i128::from(max_bytes) > i128::from(admission.workspace_max_bytes)
            {
                return refuse(
                    "workspace_full",
                    "Concurrent workspaces consume the scratch budget.",
                    507,
                );
            }
            self.locations.reserve_on(conn, &token, &location.location_id, max_bytes, "workspace")?;
            self.locations.with_root(&location.location_id, |root| Ok(root.mkdir(&name)?))?;
            conn.execute(
                "UPDATE storage_reservations SET path=?1 WHERE id=?2",
                params![path_string, token],
            )?;
            Ok(())
        })?;
        Ok(WorkspaceLease {
            locations: self.locations.clone(),
            token,
            path,
            admission,
            max_bytes,
            location_id: location.location_id,
            closed: Mutex::new(false),
        })
    }

    /// Scratch for reading an existing artifact. Unlike new output, this does
    /// not need a destination to be available.
    pub fn workspace_for_artifact(
        &self,
        artifact_id: &str,
        max_bytes: i64,
    ) -> Result<WorkspaceLease> {
        let artifact = self.existing(artifact_id)?;
        let policy = self.get_policy()?;
        if policy.zero_local_media || policy.workspace_max_bytes == 0 {
            return refuse("workspace_forbidden", "Policy forbids local artifact caches.", 409);
        }
        let plan = Admission {
            allowed: true,
            kind: artifact.kind,
            destination: DestinationRef::new(
                artifact.owner_node_id.clone(),
                artifact.location_id.clone(),
            ),
            requested_destination: artifact.requested_destination.clone(),
            policy_revision: policy.revision,
            outage_policy: OutagePolicy::DestinationRequired,
            max_bytes: policy.artifact_max_bytes,
            spooled: false,
            workspace_allowed: true,
            workspace_max_bytes: policy.workspace_max_bytes,
            spool_max_bytes: 0,
            spool_max_age_seconds: 86400,
            source_cleanup: SourceCleanup::AfterPrimaryCommit,
            retention: RetentionPolicy::default(),
            secondary_destination: None,
        };
        self.workspace_for(artifact.kind, max_bytes, &AdmitOptions::default(), Some(&plan), true)
    }

    /// Clean exactly one journaled workspace, including after an interrupted process.
    /// Returns whether `path` was one.
    pub fn release_workspace(&self, path: &Path) -> Result<bool> {
        let requested = path_text(path)?;
        let row: Option<(String, String)> = self.catalog.with(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id,location FROM storage_reservations \
                     WHERE category='workspace' AND path=?1",
                    [&requested],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?)
        })?;
        let Some((token, location_id)) = row else { return Ok(false) };
        let root = self.locations.verify(&self.locations.get(Some(&location_id))?)?;
        // Only the directory this reservation created, directly under its
        // root: never whatever a path in the database happens to point at.
        let expected_name = format!("work-{token}");
        if fsx::is_symlink(path)
            || path.parent().is_none_or(|parent| !fsx::same_path(parent, &root))
            || path.file_name().and_then(|name| name.to_str()) != Some(expected_name.as_str())
        {
            return refuse(
                "unsafe_workspace",
                "Workspace does not match its recorded reservation.",
                409,
            );
        }
        if path.exists() && std::fs::remove_dir_all(path).is_err() {
            // The reservation stays: the files still occupy the space.
            return refuse(
                "workspace_cleanup_failed",
                "Workspace files could not be removed.",
                503,
            );
        }
        self.locations.release(&token)?;
        Ok(true)
    }

    fn existing(&self, artifact_id: &str) -> Result<Artifact> {
        match self.catalog.get(artifact_id)? {
            Some(artifact) if artifact.state != ArtifactState::Deleted => Ok(artifact),
            _ => refuse("artifact_missing", "Artifact does not exist.", 404),
        }
    }

    /// The local file holding an artifact's bytes. Fails unless this node
    /// owns the artifact and the file is where the catalog says, on the
    /// mount it was registered on.
    pub fn resolve(&self, artifact_id: &str) -> Result<PathBuf> {
        let artifact = self.existing(artifact_id)?;
        if artifact.owner_node_id != self.node_id {
            return refuse("remote_owner", "Artifact bytes belong to another node.", 409);
        }
        let local = self.catalog.local_path(artifact_id)?.filter(|local| !local.is_empty());
        let (Some(local), Some(location_id)) = (local, artifact.location_id.as_deref()) else {
            return refuse("artifact_missing", "Artifact bytes are unavailable.", 404);
        };
        let root = self.locations.verify(&self.locations.get(Some(location_id))?)?;
        let path = PathBuf::from(local);
        if fsx::is_symlink(&path) || !path.is_file() || !fsx::is_within(&fsx::resolve(&path), &root)
        {
            return refuse(
                "artifact_missing",
                "Artifact bytes are unavailable on their registered mount.",
                404,
            );
        }
        Ok(path)
    }

    /// Copy an artifact into a workspace and verify it, fetching it from its
    /// owner if that is another node. A verified copy already there is reused.
    pub fn materialize(&self, artifact_id: &str, lease: &WorkspaceLease) -> Result<PathBuf> {
        lease.check()?;
        let artifact = self.existing(artifact_id)?;
        let name = artifact_filename(&artifact);
        let destination = lease.path.join(&name);
        if destination.exists() {
            let (size, sha256) = transfers::digest(&mut std::fs::File::open(&destination)?)?;
            if (size, sha256.as_str()) == (artifact.size_bytes as u64, artifact.sha256.as_str()) {
                return Ok(destination);
            }
            return refuse("workspace_conflict", "Cached artifact verification failed.", 409);
        }
        if i128::from(lease.check()?) + i128::from(artifact.size_bytes)
            > i128::from(lease.max_bytes)
        {
            return refuse("workspace_full", "Artifact exceeds the remaining scratch budget.", 507);
        }
        let pending = lease.path.join(format!("{name}.pending"));
        let outcome = self.fetch_into(&artifact, &pending, &destination, lease);
        if outcome.is_err() {
            let _ = std::fs::remove_file(&pending);
        }
        outcome.map(|()| destination)
    }

    fn fetch_into(
        &self,
        artifact: &Artifact,
        pending: &Path,
        destination: &Path,
        lease: &WorkspaceLease,
    ) -> Result<()> {
        let mut target = std::fs::OpenOptions::new().write(true).create_new(true).open(pending)?;
        let mut hasher = Sha256::new();
        let mut size: i128 = 0;
        let mut take = |part: &[u8], target: &mut std::fs::File| -> Result<()> {
            size += part.len() as i128;
            if size > i128::from(artifact.size_bytes) {
                return refuse("source_changed", "Artifact bytes exceed the catalog size.", 409);
            }
            hasher.update(part);
            target.write_all(part)?;
            Ok(())
        };
        if artifact.owner_node_id == self.node_id {
            let mut source = std::fs::File::open(self.resolve(&artifact.artifact_id)?)?;
            let mut buffer = vec![0u8; 1024 * 1024];
            loop {
                let read = source.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                take(&buffer[..read], &mut target)?;
            }
        } else {
            let url = format!(
                "{}/api/v1/artifacts/{}/content",
                self.base(&artifact.owner_node_id)?,
                artifact.artifact_id
            );
            let request = PeerRequest::new(Method::Get, url, PEER_TIMEOUT)
                .header("Accept-Encoding", "identity");
            self.transport().send(
                request,
                &mut |head| {
                    if head.status != 200 {
                        return refuse("owner_unavailable", "Artifact owner is unavailable.", 503);
                    }
                    // Checked before a single byte of the body is read.
                    if head.content_encoding() != "identity" {
                        return refuse(
                            "invalid_peer_response",
                            "Encoded artifact responses are not accepted.",
                            502,
                        );
                    }
                    Ok(())
                },
                &mut |part| take(part, &mut target),
            )?;
        }
        target.flush()?;
        fsx::sync(&target)?;
        drop(target);
        if size != i128::from(artifact.size_bytes) || hex(&hasher.finalize()) != artifact.sha256 {
            return refuse("checksum_mismatch", "Downloaded artifact verification failed.", 422);
        }
        std::fs::rename(pending, destination)?;
        lease.check()?;
        Ok(())
    }

    /// Put a file from before unified storage into the catalog where it lies,
    /// under a stable name (`namespace`/`legacy_id`/`variant`) that the old
    /// URLs keep resolving through. Nothing is moved or copied.
    pub fn adopt_existing(
        &self,
        path: &Path,
        kind: ContentKind,
        namespace: &str,
        legacy_id: &str,
        variant: &str,
        options: &ArtifactOptions,
    ) -> Result<Artifact> {
        if let Some(previous) = self.catalog.resolve_alias(namespace, legacy_id, variant)? {
            return Ok(previous);
        }
        let source = fsx::resolve_strict(path)?;
        if !source.is_file() {
            return refuse("invalid_source", "Legacy artifact is not a regular file.", 422);
        }
        // The most specific registered root containing the file, or its own
        // directory registered for the purpose.
        let mut location: Option<StorageLocation> = None;
        for candidate in self.locations.list()? {
            if fsx::is_within(&source, Path::new(&candidate.path))
                && location
                    .as_ref()
                    .is_none_or(|best| candidate.path.chars().count() > best.path.chars().count())
            {
                location = Some(candidate);
            }
        }
        let location = match location {
            Some(location) => location,
            None => self.locations.register(
                &path_text(source.parent().unwrap_or(Path::new("/")))?,
                &Registration {
                    label: "Legacy media",
                    make_default: false,
                    ..Registration::default()
                },
            )?,
        };
        self.locations.verify(&location)?;
        let (size, sha256) = transfers::digest(&mut std::fs::File::open(&source)?)?;
        let size = narrow(size)?;
        let policy = self.get_policy()?;
        let destination = DestinationRef::new(self.node_id.clone(), Some(location.location_id));
        let admission = Admission {
            allowed: true,
            kind,
            destination: destination.clone(),
            requested_destination: destination,
            policy_revision: policy.revision,
            outage_policy: OutagePolicy::DestinationRequired,
            // A file that is already here is never too large to list.
            max_bytes: size.max(policy.artifact_max_bytes),
            spooled: false,
            workspace_allowed: false,
            workspace_max_bytes: 0,
            spool_max_bytes: 0,
            spool_max_age_seconds: 86400,
            source_cleanup: SourceCleanup::AfterPrimaryCommit,
            retention: RetentionPolicy::default(),
            secondary_destination: None,
        };
        let options = ArtifactOptions {
            artifact_id: Some(legacy_artifact_id(&self.node_id, namespace, legacy_id, variant)?),
            ..options.clone()
        };
        let artifact = self.artifact(kind, size, sha256, &admission, &options)?;
        self.catalog.save(&artifact, Some(&path_text(&source)?), None)?;
        self.catalog.alias(namespace, legacy_id, variant, &artifact.artifact_id)?;
        Ok(artifact)
    }

    fn copies(&self, artifact_id: &str) -> Result<Vec<(String, String)>> {
        self.catalog.with(|conn| {
            let mut statement =
                conn.prepare("SELECT location,path FROM storage_copies WHERE artifact_id=?1")?;
            let rows = statement
                .query_map([artifact_id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })
    }

    /// Hand an artifact to another location or another node.
    ///
    /// With `remove_source` the copy that was transferred from is deleted
    /// afterwards (only the one on `source_location_id`, if given), but never
    /// before the destination has confirmed the bytes and the handoff is
    /// recorded here, and never if that would leave fewer copies than the
    /// artifact's retention asks for.
    pub fn transfer_artifact(
        &self,
        artifact_id: &str,
        destination: &DestinationRef,
        remove_source: bool,
        source_location_id: Option<&str>,
    ) -> Result<Artifact> {
        self.transfer_to(
            artifact_id,
            || destination.revalidated(),
            remove_source,
            source_location_id,
        )
    }

    /// [`transfer_artifact`](Self::transfer_artifact) with the destination
    /// read only once the artifact is known to exist and this node may act
    /// on it, which is the order the checks are made in.
    pub(crate) fn transfer_to(
        &self,
        artifact_id: &str,
        destination: impl FnOnce() -> Result<DestinationRef>,
        remove_source: bool,
        source_location_id: Option<&str>,
    ) -> Result<Artifact> {
        let artifact = self.existing(artifact_id)?;
        let owned_here = artifact.owner_node_id == self.node_id;
        if owned_here {
            self.check_role()?;
        }
        let desired = destination()?;
        let source_location_id = source_location_id.filter(|id| !id.is_empty());
        let already_committed = desired.node_id == artifact.owner_node_id
            && desired
                .location_id
                .as_ref()
                .is_none_or(|wanted| Some(wanted) == artifact.location_id.as_ref())
            && artifact.state.is_settled();
        let (target, mut result) = if already_committed {
            (
                DestinationRef::new(artifact.owner_node_id.clone(), artifact.location_id.clone()),
                artifact.clone(),
            )
        } else if !owned_here {
            // Only the node that holds the bytes can hand them over.
            #[derive(serde::Serialize)]
            struct Handoff<'a> {
                destination: &'a DestinationRef,
                remove_source: bool,
            }
            let result = Artifact::validate(&self.post_json(
                &artifact.owner_node_id,
                &format!("/api/v1/artifacts/{artifact_id}/transfer"),
                &Handoff { destination: &desired, remove_source },
            )?)?;
            if !same_content(&result, &artifact)
                || result.owner_node_id != desired.node_id
                || desired.location_id.as_ref().is_some_and(|wanted| {
                    !wanted.is_empty() && Some(wanted) != result.location_id.as_ref()
                })
                || !result.state.is_settled()
            {
                return refuse(
                    "invalid_commit",
                    "Owner did not confirm the requested handoff.",
                    502,
                );
            }
            self.catalog.save(&result, None, Some(false))?;
            return Ok(result);
        } else {
            if source_location_id
                .is_some_and(|reviewed| artifact.location_id.as_deref() != Some(reviewed))
            {
                return refuse(
                    "source_changed",
                    "Artifact is no longer on the reviewed source location.",
                    409,
                );
            }
            let source = self.resolve(artifact_id)?;
            let target = self.destination(&desired, artifact.size_bytes)?;
            let mut stream = std::fs::File::open(&source)?;
            let (size, sha256) = transfers::digest(&mut stream)?;
            if (size, sha256.as_str()) != (artifact.size_bytes as u64, artifact.sha256.as_str()) {
                return refuse(
                    "source_changed",
                    "Source no longer matches its artifact checksum.",
                    409,
                );
            }
            stream.seek(SeekFrom::Start(0))?;
            let result = self.send(&artifact, &target, &mut stream, !remove_source)?;
            drop(stream);
            // Persist the authoritative ownership handoff before source cleanup. A migration
            // journal interrupted immediately afterwards can replay this durable evidence.
            let local_path = self.catalog.local_path(artifact_id)?;
            self.catalog.save(&result, local_path.as_deref(), Some(true))?;
            (target, result)
        };
        let mut remaining: Vec<(String, String)> = self
            .copies(artifact_id)?
            .into_iter()
            .filter(|(location, _)| {
                !(target.node_id == self.node_id && Some(location) == target.location_id.as_ref())
            })
            .collect();
        if remove_source {
            let removed: Vec<(String, String)> = remaining
                .iter()
                .filter(|(location, _)| {
                    source_location_id.is_none_or(|reviewed| location == reviewed)
                })
                .cloned()
                .collect();
            if !removed.is_empty() {
                self.check_role()?;
            }
            let remaining_count = 1 + remaining.len() as i64 - removed.len() as i64;
            if remaining_count < artifact.retention.min_replicas {
                return refuse(
                    "replicas_required",
                    "Source copy is required by the replica policy.",
                    409,
                );
            }
            for (location, path) in &removed {
                self.remove_copy(&artifact, location, Path::new(path))?;
            }
            remaining.retain(|row| !removed.contains(row));
        }
        if remaining.len() > 10 {
            return Err(Error::value("Artifact: more than 10 replicas"));
        }
        result.replicas = remaining
            .iter()
            .map(|(location, _)| DestinationRef::new(self.node_id.clone(), Some(location.clone())))
            .collect();
        result.state = if result.replicas.is_empty() {
            ArtifactState::Committed
        } else {
            ArtifactState::Replicated
        };
        let local_path = self.catalog.local_path(artifact_id)?;
        self.catalog.save(&result, local_path.as_deref(), Some(owned_here))?;
        Ok(result)
    }

    /// Delete one local copy after its content is confirmed elsewhere.
    ///
    /// The file is hashed again first and must still be the artifact, byte
    /// for byte, and must not change while it is being hashed. If something
    /// else is at that path now (the user saved a different file there), it
    /// is their data and it stays.
    fn remove_copy(&self, artifact: &Artifact, location_id: &str, path: &Path) -> Result<()> {
        let root = self.locations.verify(&self.locations.get(Some(location_id))?)?;
        if fsx::is_symlink(path)
            || !fsx::same_path(&fsx::resolve(path), path)
            || !fsx::is_within(path, &root)
        {
            return refuse("unsafe_path", "Artifact copy escaped its registered location.", 409);
        }
        if path.exists() {
            let before = fsx::stat(path)?;
            let (size, sha256) = transfers::digest(&mut std::fs::File::open(path)?)?;
            let after = fsx::stat(path)?;
            if (size, sha256.as_str()) != (artifact.size_bytes as u64, artifact.sha256.as_str())
                || (before.ino, before.size, before.mtime_ns)
                    != (after.ino, after.size, after.mtime_ns)
            {
                return refuse(
                    "source_changed",
                    "Source changed after destination commit; original retained.",
                    409,
                );
            }
            std::fs::remove_file(path)?;
        }
        self.catalog.with(|conn| {
            conn.execute(
                "DELETE FROM storage_copies WHERE artifact_id=?1 AND location=?2",
                params![artifact.artifact_id, location_id],
            )?;
            Ok(())
        })
    }

    /// Everything that must hold before any file of an artifact is removed.
    fn delete_preflight(&self, artifact: &Artifact) -> Result<()> {
        self.check_role()?;
        if artifact.retention.protect {
            return refuse("artifact_protected", "Artifact is protected from deletion.", 409);
        }
        if artifact.owner_node_id != self.node_id {
            return refuse("remote_owner", "Delete this artifact through its owner.", 409);
        }
        // Every drive holding a copy must be present: deleting the record
        // while a copy sits on an unplugged drive would orphan that copy.
        for (location, _) in self.copies(&artifact.artifact_id)? {
            self.locations.verify(&self.locations.get(Some(&location))?)?;
        }
        Ok(())
    }

    pub fn set_retention(
        &self,
        artifact_id: &str,
        retention: &RetentionPolicy,
    ) -> Result<Artifact> {
        self.check_role()?;
        let selected = retention.revalidated()?;
        self.catalog.transaction(|conn| {
            let mut artifact = self.existing(artifact_id)?;
            if artifact.owner_node_id != self.node_id {
                return refuse("remote_owner", "Edit retention through the artifact's owner.", 409);
            }
            artifact.retention = selected;
            artifact.updated_at = tailcam_store::now();
            let local_path = self.catalog.local_path(artifact_id)?;
            self.catalog.save_on(conn, &artifact, local_path.as_deref(), None)?;
            Ok(artifact)
        })
    }

    /// Delete an artifact's bytes and leave a tombstone in the catalog, so
    /// mirrors learn of the deletion. Returns `false` if there was nothing
    /// to delete.
    pub fn delete(&self, artifact_id: &str) -> Result<bool> {
        let mut artifact = match self.catalog.get(artifact_id)? {
            Some(artifact) if artifact.state != ArtifactState::Deleted => artifact,
            _ => return Ok(false),
        };
        self.delete_preflight(&artifact)?;
        for (location, path) in self.copies(artifact_id)? {
            let root = self.locations.verify(&self.locations.get(Some(&location))?)?;
            let path = PathBuf::from(path);
            if fsx::is_symlink(&path) || !fsx::is_within(&fsx::resolve(&path), &root) {
                return refuse(
                    "unsafe_path",
                    "Stored artifact path escaped its registered location.",
                    409,
                );
            }
            match std::fs::remove_file(&path) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.into()),
                _ => {}
            }
        }
        artifact.state = ArtifactState::Deleted;
        artifact.updated_at = tailcam_store::now();
        self.catalog.transaction(|conn| {
            self.catalog.save_on(conn, &artifact, None, None)?;
            conn.execute("DELETE FROM storage_copies WHERE artifact_id=?1", [artifact_id])?;
            self.cancel_delivery_on(conn, artifact_id)
        })?;
        Ok(true)
    }

    /// Delete every artifact recorded for one legacy item (a media row's file
    /// and its thumbnail, say), or none of them if any cannot be deleted.
    pub fn delete_family(&self, namespace: &str, legacy_id: &str) -> Result<usize> {
        let mut unique: Vec<Artifact> = Vec::new();
        for alias in self.catalog.aliases(namespace, legacy_id)? {
            if let Some(artifact) = self.catalog.get(&alias.artifact_id)? {
                if artifact.state != ArtifactState::Deleted
                    && !unique.iter().any(|seen| seen.artifact_id == artifact.artifact_id)
                {
                    unique.push(artifact);
                }
            }
        }
        for artifact in &unique {
            self.delete_preflight(artifact)?;
        }
        let mut deleted = 0;
        for artifact in &unique {
            deleted += usize::from(self.delete(&artifact.artifact_id)?);
        }
        Ok(deleted)
    }

    /// Start one bounded delivery worker explicitly during application startup.
    pub fn start(self: &Arc<Self>, retry_interval: f64) -> Result<()> {
        if !(0.01..=300.0).contains(&retry_interval) {
            return Err(Error::value("retry interval must be between 0.01 and 300 seconds"));
        }
        let mut worker = self.worker.lock();
        if worker.as_ref().is_some_and(Worker::is_alive) {
            return Ok(());
        }
        self.stop.clear();
        let service = self.clone();
        let interval = Duration::from_secs_f64(retry_interval);
        *worker = Some(Worker::spawn("storage-delivery", move || service.run(interval))?);
        Ok(())
    }

    fn run(&self, interval: Duration) {
        while !self.stop.is_set() {
            if let Err(err) = self.retry_pending(None, 10) {
                // Keep the durable journal; never log URLs, manifests or private source paths.
                tracing::debug!(
                    "storage delivery pass failed: {}",
                    err.code().unwrap_or("internal error")
                );
            }
            self.wake.wait(interval);
            self.wake.clear();
        }
    }

    /// Whether the delivery worker is running.
    pub fn is_running(&self) -> bool {
        self.worker.lock().as_ref().is_some_and(Worker::is_alive)
    }

    /// Expire explicitly opted-in canonical artifacts, preserving active dependencies.
    ///
    /// min_replicas guards copies while content is retained; explicit canonical expiry
    /// ends that retention period. A spool or in-progress transfer never expires here.
    pub fn prune(&self, now: Option<f64>, limit: i64) -> Result<usize> {
        let moment = now.unwrap_or_else(tailcam_store::now);
        let rows: Vec<String> = self.catalog.with(|conn| {
            let mut statement = conn.prepare(
                "SELECT data FROM storage_artifacts WHERE owner=?1 \
                 AND state IN ('committed','replicated') \
                 AND json_extract(data,'$.retention.enabled')=1 \
                 AND json_extract(data,'$.retention.protect')=0 \
                 AND json_extract(data,'$.retention.max_age_seconds')>0 \
                 AND created + json_extract(data,'$.retention.max_age_seconds')<=?2 \
                 ORDER BY created LIMIT ?3",
            )?;
            let rows = statement
                .query_map(params![self.node_id, moment, limit.clamp(1, 1000)], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })?;
        let mut removed = 0;
        for data in rows {
            let artifact = Artifact::from_json(&data)?;
            let retention = &artifact.retention;
            if !retention.enabled
                || retention.protect
                || retention.max_age_seconds == 0
                || artifact.created_at + retention.max_age_seconds as f64 > moment
            {
                continue;
            }
            let id = &artifact.artifact_id;
            // Still being delivered, still arriving, or something else is
            // derived from it (a thumbnail of this video): not yet.
            let busy = self.catalog.with(|conn| {
                let exists = |sql: &str| -> Result<bool> {
                    Ok(conn.query_row(sql, [id], |row| row.get::<_, i64>(0)).optional()?.is_some())
                };
                Ok(exists(
                    "SELECT 1 FROM storage_outbound WHERE artifact_id=?1 \
                     AND json_extract(data,'$.state')!='replicated'",
                )? || exists(
                    "SELECT 1 FROM storage_transfers WHERE artifact_id=?1 \
                     AND json_extract(data,'$.state') IN ('receiving','verifying')",
                )? || exists(
                    "SELECT 1 FROM storage_artifacts WHERE json_extract(data,'$.parent_id')=?1 \
                     AND state!='deleted'",
                )?)
            })?;
            if busy {
                continue;
            }
            match self.delete(id) {
                Ok(deleted) => removed += usize::from(deleted),
                Err(Error::Storage(_) | Error::Io(_)) => continue,
                Err(other) => return Err(other),
            }
        }
        Ok(removed)
    }

    /// Stop the delivery worker and release peer connections.
    pub fn close(&self) {
        self.stop.set();
        self.wake.set();
        if let Some(worker) = self.worker.lock().as_ref() {
            worker.join(Duration::from_secs(6));
        }
        self.transport().close();
    }
}

fn narrow(size: u64) -> Result<i64> {
    i64::try_from(size).map_err(|_| Error::value("byte count is out of range"))
}

/// The id a pre-existing file is adopted under: derived from this node's id
/// and the file's old name, so adopting it twice gives the same artifact.
/// (The migration preview derives its ids differently; see
/// [`crate::migration`]. Both schemes exist in databases in the field.)
pub fn legacy_artifact_id(
    node_id: &str,
    namespace: &str,
    legacy_id: &str,
    variant: &str,
) -> Result<String> {
    let node = Uuid::parse_str(node_id).map_err(|_| Error::value("node id is not a UUID"))?;
    let name = format!("legacy:{namespace}:{legacy_id}:{variant}");
    Ok(Uuid::new_v5(&node, name.as_bytes()).to_string())
}
