//! Revisioned storage policy, stable artifacts and resumable transfers:
//! `/api/v1/storage/...`, `/api/v1/artifacts...` and `/api/v1/transfers...`.
//!
//! Ported from `src/tailcam/web/routes_storage_v1.py`. These routes are the
//! storage protocol between nodes as well as the dashboard's storage API, so
//! every one checks who is calling: reading takes the viewer role, moving
//! bytes the operator role, and changing what is kept or where the admin
//! role. The checks are exact role membership, as everywhere on `/api/v1`.
//!
//! The order of checks in each handler is the Python order, because callers
//! see it: the caller's role first (403), then path and query parameters
//! (422 naming the field), then the body or the node's storage role.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use bytes::Bytes;
use futures_util::stream::{self, StreamExt};
use http::header::{
    HeaderName, HeaderValue, ACCEPT_RANGES, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH,
    CONTENT_RANGE, CONTENT_TYPE, ETAG, LAST_MODIFIED,
};
use http::StatusCode;
use md5::{Digest, Md5};
use parking_lot::RwLock;
use serde_json::{json, Value};
use tailcam_core::config::AppConfig;
use tailcam_core::node::RoleDisabledError;
use tailcam_fleet::{cluster, ClusterService};
use tailcam_storage::catalog::ArtifactFilter;
use tailcam_storage::lax;
use tailcam_storage::models::requests::{
    AdmissionRequest, ArtifactTransfer, LocationCreate, LocationUpdate, MigrationPreviewRequest,
    MigrationStart, PolicyUpdate,
};
use tailcam_storage::models::{
    Artifact, ArtifactState, ContentKind, RetentionPolicy, TransferManifest, Validate,
    MAX_CHUNK_BYTES, MAX_INTEGER,
};
use tailcam_storage::{
    AdmitOptions, ApprovedPeer, LocationChange, MigrationService, PeerRegistry, Registration,
    StoragePeerDirectory, StorageService,
};
use tailcam_store::{NewAudit, Store};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::api::{json as reply, ok, ApiError, HandlerResult, Req, Response};
use crate::context::{AppContext, StartError};
use crate::principal::{self, Principal, Role};
use crate::validate::{int, text, Fields, Loc, Problem, Problems};

/// A storage refusal answers `{"detail": ..., "code": ...}` with its own
/// status; a disabled storage role answers 503 `role_disabled`; anything
/// else is a fault in this node and answers 500 without detail.
impl From<tailcam_storage::Error> for ApiError {
    fn from(err: tailcam_storage::Error) -> Self {
        match err {
            tailcam_storage::Error::Storage(refusal) => ApiError::with_code(
                StatusCode::from_u16(refusal.status_code).unwrap_or(StatusCode::CONFLICT),
                refusal.detail,
                refusal.code,
            ),
            tailcam_storage::Error::RoleDisabled(disabled) => disabled.into(),
            other => ApiError::internal(other),
        }
    }
}

// -- request plumbing --------------------------------------------------------------

/// The request body, refused if it is larger than the protocol allows.
fn bounded_body(req: &Req, maximum: usize) -> Result<&[u8], ApiError> {
    let too_large = || {
        ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "Request exceeds the storage protocol limit")
    };
    if let Some(length) = req.header("content-length") {
        match length.trim().parse::<u64>() {
            Ok(length) if length <= maximum as u64 => {}
            Ok(_) => return Err(too_large()),
            Err(_) => return Err(ApiError::bad_request("Invalid content length")),
        }
    }
    if req.body.len() > maximum {
        return Err(too_large());
    }
    Ok(&req.body)
}

/// A JSON body of at most 1 MiB, read as `T`.
fn body<T: Validate>(req: &Req) -> Result<T, ApiError> {
    let raw = bounded_body(req, 1024 * 1024)?;
    // Pydantic's default error payload echoes input values; policies can
    // include private paths and transfer metadata, so return a safe error.
    T::from_slice(raw).map_err(|_| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid storage request; check the documented fields and limits",
        )
    })
}

/// A UUID from the path or the query, in canonical form. An invalid one is
/// recorded as pydantic reports it.
fn uuid_value(raw: &str, place: &str, name: &str, problems: &Problems) -> String {
    lax::strict_uuid(raw).unwrap_or_else(|error| {
        problems.push(Problem {
            kind: "uuid_parsing".to_string(),
            loc: vec![Loc::from(place), Loc::from(name)],
            msg: format!("Input should be a valid UUID, {error}"),
            input: Value::String(raw.to_string()),
            ctx: Some(json!({ "error": error })),
        });
        String::new()
    })
}

/// The one UUID path parameter most of these routes have.
fn path_uuid(req: &Req, name: &str) -> Result<String, ApiError> {
    let problems = Problems::new();
    let id = uuid_value(req.param(name), "path", name, &problems);
    problems.finish()?;
    Ok(id)
}

fn record(
    ctx: &AppContext,
    who: &Principal,
    action: &str,
    target: &str,
    detail: &str,
    metadata: Value,
) -> Result<(), ApiError> {
    ctx.store.add_audit_event(&NewAudit {
        actor: &who.actor,
        source: who.source,
        action,
        target,
        result: "success",
        detail: Some(detail),
        metadata,
    })?;
    Ok(())
}

/// Run blocking storage work from an async handler.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(work).await.map_err(ApiError::internal)?
}

/// `{"items": [...], "next_cursor": ...}`: a full page says where the next
/// one starts.
fn page<T: serde::Serialize>(items: &[T], offset: i64, limit: i64) -> Response {
    let next_cursor =
        (items.len() as i64 == limit).then(|| (i128::from(offset) + i128::from(limit)).to_string());
    reply(&json!({ "items": items, "next_cursor": next_cursor }))
}

// -- policy and locations ----------------------------------------------------------

fn policy_body(ctx: &AppContext) -> Result<Response, ApiError> {
    Ok(reply(&json!({
        "enabled": ctx.storage_service.enabled()?,
        "source_node_id": ctx.node_id,
        "policy": ctx.storage_service.get_policy()?,
    })))
}

pub fn get_policy(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Viewer)?;
    policy_body(ctx)
}

/// Apply a policy. Applying one, even unchanged, turns unified storage on
/// for new work on this node.
pub fn set_policy(ctx: &AppContext, req: &Req) -> HandlerResult {
    let who = principal::require(req, Role::Admin)?;
    let update: PolicyUpdate = body(req)?;
    ctx.storage_service.set_policy(&update.policy, Some(update.expected_revision))?;
    record(
        ctx,
        &who,
        "storage.policy",
        &ctx.node_id,
        "storage policy saved for new work",
        json!({ "revision": ctx.storage_service.get_policy()?.revision }),
    )?;
    policy_body(ctx)
}

pub fn locations(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Viewer)?;
    Ok(reply(&Items { items: ctx.storage_service.list_locations()? }))
}

/// `{"items": [...]}`, serialized from the typed items so that wide location
/// identities are written exactly.
#[derive(serde::Serialize)]
struct Items<T> {
    items: Vec<T>,
}

/// This node and every storage peer, as places content could be sent.
pub async fn destinations(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    principal::require(&req, Role::Viewer)?;
    ctx.cluster.peers().await;
    let items = blocking(move || Ok(ctx.storage_peers.destinations()?)).await?;
    Ok(reply(&Items { items }))
}

pub fn reset_peer_identity(ctx: &AppContext, req: &Req) -> HandlerResult {
    let who = principal::require(req, Role::Admin)?;
    let node_id = path_uuid(req, "node_id")?;
    ctx.storage_peers.reset_identity(&node_id)?;
    record(
        ctx,
        &who,
        "storage.peer_identity.reset",
        &node_id,
        "stored peer address binding cleared",
        json!({}),
    )?;
    Ok(ok())
}

/// Register an existing directory. The route never creates one: a missing
/// directory usually means a drive that is not mounted.
pub fn register_location(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Admin)?;
    let request: LocationCreate = body(req)?;
    let location = ctx.storage_service.register_location(
        &request.path,
        &Registration {
            label: &request.label,
            create: false,
            quota_bytes: request.quota_bytes,
            reserve_bytes: request.reserve_bytes,
            make_default: request.make_default,
        },
    )?;
    Ok(reply(&location))
}

pub fn update_location(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Admin)?;
    let location_id = path_uuid(req, "location_id")?;
    let request: LocationUpdate = body(req)?;
    let location = ctx.storage_service.update_location(
        &location_id,
        &LocationChange {
            label: request.label.as_deref(),
            quota_bytes: request.quota_bytes,
            reserve_bytes: request.reserve_bytes,
            make_default: request.make_default,
        },
    )?;
    Ok(reply(&location))
}

/// Say where content would go, without storing anything. A refusal is a 200
/// with `allowed: false`, so the dashboard can show the reason.
pub fn preview_admission(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Viewer)?;
    let request: AdmissionRequest = body(req)?;
    let outcome = ctx.storage_service.admit(
        request.kind,
        &AdmitOptions {
            origin_node_id: request.origin_node_id.as_deref(),
            camera_id: &request.camera_id,
            expected_bytes: request.size_bytes,
            requires_workspace: request.requires_workspace,
            policy_snapshot: None,
        },
    );
    match outcome {
        Ok(admission) => {
            let mut body = serde_json::to_value(&admission).map_err(ApiError::internal)?;
            body["code"] = "available".into();
            body["detail"] = "Destination is available".into();
            Ok(reply(&body))
        }
        Err(tailcam_storage::Error::Storage(refusal)) => {
            Ok(reply(&json!({ "allowed": false, "code": refusal.code, "detail": refusal.detail })))
        }
        Err(other) => Err(other.into()),
    }
}

// -- the catalog -------------------------------------------------------------------

/// The change feed peers follow to mirror this node's catalog.
pub fn artifact_changes(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Viewer)?;
    let problems = Problems::new();
    let query = Fields::query(req, &problems);
    let after = query.int_or("after", 0, int().ge(0));
    let limit = query.int_or("limit", 100, int().ge(1).le(100));
    problems.finish()?;
    Ok(reply(&ctx.storage_service.catalog.changes(after, limit)?))
}

struct ArtifactQuery {
    kind: Option<ContentKind>,
    origin_node_id: Option<String>,
    camera_id: Option<String>,
    state: Option<ArtifactState>,
    cursor: i64,
    limit: i64,
}

fn artifact_query(req: &Req) -> Result<ArtifactQuery, ApiError> {
    let problems = Problems::new();
    let query = Fields::query(req, &problems);
    let kinds: Vec<&str> = ContentKind::ALL.iter().map(|kind| kind.as_str()).collect();
    let states: Vec<&str> = ArtifactState::ALL.iter().map(|state| state.as_str()).collect();
    let kind = query.opt_literal("kind", &kinds);
    let origin_node_id = query
        .raw("origin_node_id")
        .and_then(Value::as_str)
        .map(|raw| uuid_value(raw, "query", "origin_node_id", &problems));
    let camera_id = query.opt_str("camera_id", text().max(256));
    let state = query.opt_literal("state", &states);
    let cursor = query.int_or("cursor", 0, int().ge(0).le(MAX_INTEGER));
    let limit = query.int_or("limit", 50, int().ge(1).le(100));
    problems.finish()?;
    Ok(ArtifactQuery {
        kind: kind.as_deref().and_then(ContentKind::parse),
        origin_node_id,
        camera_id,
        state: state.as_deref().and_then(ArtifactState::parse),
        cursor,
        limit,
    })
}

fn list_artifacts(
    ctx: &AppContext,
    query: &ArtifactQuery,
    owner_node_id: Option<&str>,
) -> HandlerResult {
    let items = ctx.storage_service.catalog.list(&ArtifactFilter {
        kind: query.kind,
        origin_node_id: query.origin_node_id.as_deref(),
        camera_id: query.camera_id.as_deref(),
        state: query.state,
        owner_node_id,
        limit: query.limit,
        offset: query.cursor,
    })?;
    Ok(page(&items, query.cursor, query.limit))
}

/// The artifacts this node owns.
pub fn artifacts(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Viewer)?;
    let query = artifact_query(req)?;
    list_artifacts(ctx, &query, Some(&ctx.node_id))
}

/// The artifacts of every node, from this node's mirror of their catalogs,
/// brought up to date first. An owner that is offline keeps its entries.
pub async fn fleet_artifacts(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    principal::require(&req, Role::Viewer)?;
    let query = artifact_query(&req)?;
    ctx.cluster.peers().await;
    blocking(move || {
        ctx.storage_peers.refresh_catalog()?;
        list_artifacts(&ctx, &query, None)
    })
    .await
}

pub fn artifact(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Viewer)?;
    let artifact_id = path_uuid(req, "artifact_id")?;
    match ctx.storage_service.catalog.get(&artifact_id)? {
        Some(item) => Ok(reply(&item)),
        None => Err(ApiError::not_found("Artifact not found")),
    }
}

pub fn delete_artifact(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Admin)?;
    let artifact_id = path_uuid(req, "artifact_id")?;
    Ok(reply(&json!({ "deleted": ctx.storage_service.delete(&artifact_id)? })))
}

pub fn artifact_retention(ctx: &AppContext, req: &Req) -> HandlerResult {
    let who = principal::require(req, Role::Admin)?;
    let artifact_id = path_uuid(req, "artifact_id")?;
    let retention: RetentionPolicy = body(req)?;
    let result = ctx.storage_service.set_retention(&artifact_id, &retention)?;
    record(
        ctx,
        &who,
        "storage.retention",
        &artifact_id,
        "artifact retention updated",
        serde_json::to_value(&retention).map_err(ApiError::internal)?,
    )?;
    Ok(reply(&result))
}

/// Hand an artifact to another location or node.
pub fn transfer_artifact(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Operator)?;
    let artifact_id = path_uuid(req, "artifact_id")?;
    ctx.require_role("storage")?;
    let request: ArtifactTransfer = body(req)?;
    // A forwarded handoff is only valid at the current byte owner. This also
    // prevents stale ownership metadata from creating recursive peer calls.
    let item = ctx.storage_service.catalog.get(&artifact_id)?;
    if item.is_none_or(|item| item.owner_node_id != ctx.node_id) {
        return Err(ApiError::conflict(
            "Transfer must be requested from the current artifact owner",
        ));
    }
    Ok(reply(&ctx.storage_service.transfer_artifact(
        &artifact_id,
        &request.destination,
        request.remove_source,
        None,
    )?))
}

// -- transfers ---------------------------------------------------------------------

pub fn transfers(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Viewer)?;
    let problems = Problems::new();
    let query = Fields::query(req, &problems);
    let cursor = query.int_or("cursor", 0, int().ge(0).le(MAX_INTEGER));
    let limit = query.int_or("limit", 50, int().ge(1).le(100));
    problems.finish()?;
    Ok(page(&ctx.storage_service.list_transfers(limit, cursor)?, cursor, limit))
}

/// Declare an upload. The body is validated before the node's storage role
/// is checked, so a malformed manifest is a 422 on any node.
pub fn begin_transfer(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Operator)?;
    let manifest: TransferManifest = body(req)?;
    ctx.require_role("storage")?;
    Ok(reply(&ctx.storage_service.transfers.begin(&manifest)?))
}

pub fn transfer_status(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Operator)?;
    let transfer_id = path_uuid(req, "transfer_id")?;
    Ok(reply(&ctx.storage_service.transfers.status(&transfer_id)?))
}

/// One chunk at `?offset=`, with its SHA-256 in `X-Chunk-SHA256`.
pub fn transfer_chunk(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Operator)?;
    let problems = Problems::new();
    let transfer_id = uuid_value(req.param("transfer_id"), "path", "transfer_id", &problems);
    let offset = Fields::query(req, &problems).req_int("offset", int().ge(0).le(MAX_INTEGER));
    problems.finish()?;
    ctx.require_role("storage")?;
    let chunk = bounded_body(req, MAX_CHUNK_BYTES)?;
    let digest = req.header("x-chunk-sha256").unwrap_or_default();
    Ok(reply(&ctx.storage_service.transfers.append(&transfer_id, offset, chunk, &digest)?))
}

pub fn commit_transfer(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Operator)?;
    let transfer_id = path_uuid(req, "transfer_id")?;
    ctx.require_role("storage")?;
    Ok(reply(&ctx.storage_service.transfers.commit(&transfer_id)?))
}

pub fn cancel_transfer(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Operator)?;
    let transfer_id = path_uuid(req, "transfer_id")?;
    ctx.storage_service.transfers.cancel(&transfer_id)?;
    Ok(ok())
}

/// Try an outbound delivery now. Answers how many were delivered: 0 or 1.
pub fn retry_transfer(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Operator)?;
    let transfer_id = path_uuid(req, "transfer_id")?;
    Ok(reply(&ctx.storage_service.retry_pending(Some(&transfer_id), 10)?))
}

// -- migrations --------------------------------------------------------------------

pub fn migration_preview(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Admin)?;
    let request: MigrationPreviewRequest = body(req)?;
    Ok(reply(&ctx.storage_migration.preview(
        &request.source_location_id,
        &request.destination,
        request.content_kinds.as_deref(),
        request.remove_source,
    )?))
}

pub fn migration_start(ctx: &AppContext, req: &Req) -> HandlerResult {
    let who = principal::require(req, Role::Admin)?;
    let request: MigrationStart = body(req)?;
    let job = ctx.storage_migration.start(&request.preview_id)?;
    record(
        ctx,
        &who,
        "storage.migrate",
        &job.migration_id,
        "reviewed media migration started",
        json!({ "move": job.remove_source }),
    )?;
    Ok(reply(&job))
}

pub fn migrations(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Viewer)?;
    Ok(reply(&Items { items: ctx.storage_migration.list()? }))
}

pub fn migration(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Viewer)?;
    let migration_id = path_uuid(req, "migration_id")?;
    Ok(reply(&ctx.storage_migration.get(&migration_id)?))
}

/// `.../{migration_id}/cancel` or `.../resume`.
pub fn migration_action(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Admin)?;
    let problems = Problems::new();
    let migration_id = uuid_value(req.param("migration_id"), "path", "migration_id", &problems);
    let action = Fields::path(req, &problems).req_literal("action", &["cancel", "resume"]);
    problems.finish()?;
    let job = if action == "cancel" {
        ctx.storage_migration.cancel(&migration_id)?
    } else {
        ctx.storage_migration.resume(&migration_id)?
    };
    Ok(reply(&job))
}

// -- artifact content --------------------------------------------------------------

/// `GET /api/v1/artifacts/{id}/content` (and the older `/file`).
pub async fn content(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    principal::require(&req, Role::Viewer)?;
    let artifact_id = path_uuid(&req, "artifact_id")?;
    let lookup = ctx.clone();
    let item = blocking(move || Ok(lookup.storage_service.catalog.get(&artifact_id)?)).await?;
    match item {
        Some(item) => artifact_response(ctx, item, &req).await,
        None => Err(ApiError::not_found("Artifact not found")),
    }
}

/// Where an artifact's bytes will come from.
enum Source {
    Local(PathBuf),
    /// The base URL of the node that owns them.
    Peer(String),
}

/// Serve an artifact's bytes: from this node's disk if it holds them, else
/// relayed from the node that does.
///
/// Also the entry point for the older media URLs, which resolve a legacy id
/// to an artifact first and then answer through here.
pub async fn artifact_response(ctx: Arc<AppContext>, item: Artifact, req: &Req) -> HandlerResult {
    if item.state == ArtifactState::Deleted {
        return Err(ApiError::new(StatusCode::GONE, "Artifact was deleted"));
    }
    // Only types a browser renders safely are shown in place; anything else
    // is a download with a neutral type, whatever the artifact claims to be.
    let inline =
        matches!(item.mime_type.as_str(), "image/jpeg" | "image/png" | "image/webp" | "video/mp4");
    let media_type =
        if inline { item.mime_type.clone() } else { "application/octet-stream".to_string() };
    let mut headers = vec![
        (HeaderName::from_static("x-content-type-options"), HeaderValue::from_static("nosniff")),
        (CACHE_CONTROL, HeaderValue::from_static("no-store")),
        (
            CONTENT_DISPOSITION,
            HeaderValue::from_static(if inline { "inline" } else { "attachment" }),
        ),
    ];

    let hop = req.header("x-tailcam-artifact-hop").is_some_and(|hop| !hop.is_empty());
    let (lookup, wanted) = (ctx.clone(), item.clone());
    let source = blocking(move || {
        match lookup.storage_service.resolve(&wanted.artifact_id) {
            Ok(path) => return Ok(Source::Local(path)),
            // This node should have the bytes and does not: say why.
            Err(tailcam_storage::Error::Storage(refusal))
                if wanted.owner_node_id == lookup.node_id =>
            {
                return Err(tailcam_storage::Error::Storage(refusal).into());
            }
            Err(tailcam_storage::Error::Storage(_)) => {}
            Err(other) => return Err(other.into()),
        }
        // A request that already came from a peer is not passed on again: if
        // two nodes each believe the other owns the artifact, the request
        // would circle between them.
        if hop {
            return Err(ApiError::conflict(
                "Artifact ownership changed; refresh its catalog entry",
            ));
        }
        match lookup.storage_peers.resolve(&wanted.owner_node_id)? {
            Some(base) => Ok(Source::Peer(base)),
            None => Err(ApiError::unavailable(
                "Artifact owner is unavailable; its catalog entry is retained",
            )),
        }
    })
    .await?;
    let base = match source {
        Source::Local(path) => return file_response(path, &media_type, headers, req).await,
        Source::Peer(base) => base,
    };

    let requested_range = req.header("range");
    let requested = requested_range.as_deref().filter(|range| !range.is_empty());
    let unavailable =
        || ApiError::new(StatusCode::RANGE_NOT_SATISFIABLE, "Requested range is unavailable");
    let requested_bounds = match requested {
        None => None,
        Some(range) => {
            let Some((left, right)) = single_range(range) else {
                return Err(ApiError::new(
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    "Only one byte range is supported for remote content",
                ));
            };
            let size = i128::from(item.size_bytes);
            if left.len() > 20 || right.len() > 20 || size == 0 {
                return Err(unavailable());
            }
            let number = |digits: &str| digits.parse::<i128>().unwrap_or(i128::MAX);
            let (first, last) = if left.is_empty() {
                ((size - number(right)).max(0), size - 1)
            } else if right.is_empty() {
                (number(left), size - 1)
            } else {
                (number(left), number(right).min(size - 1))
            };
            if !(0 <= first && first <= last && last < size) {
                return Err(unavailable());
            }
            Some((first, last))
        }
    };

    let failed = || ApiError::unavailable("Artifact owner could not serve this content");
    let mut outgoing = relay_client()
        .get(format!("{base}/api/v1/artifacts/{}/content", item.artifact_id))
        .header("X-TailCam-Artifact-Hop", "1")
        .header("Accept-Encoding", "identity");
    if let Some(range) = &requested_range {
        outgoing = outgoing.header("Range", range);
    }
    let upstream = outgoing.send().await.map_err(|_| failed())?;
    let status = upstream.status().as_u16();
    if status != 200 && status != 206 {
        return Err(failed());
    }
    let header = |name: &str| {
        upstream
            .headers()
            .get(name)
            .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
    };
    if header("content-encoding").is_some_and(|encoding| encoding != "identity") {
        return Err(failed());
    }
    // What the owner says it is sending must be exactly what was asked for;
    // the caller is told the length up front and must be able to rely on it.
    let mut expected = i128::from(item.size_bytes);
    if status == 206 {
        let content_range = header("content-range").unwrap_or_default();
        let (Some((first, last, total)), Some(asked)) =
            (parse_content_range(&content_range), requested_bounds)
        else {
            return Err(failed());
        };
        if !(0 <= first && first <= last && last < total)
            || total != i128::from(item.size_bytes)
            || (first, last) != asked
        {
            return Err(failed());
        }
        expected = last - first + 1;
        headers.push((CONTENT_RANGE, HeaderValue::from_str(&content_range).map_err(|_| failed())?));
    } else if header("content-range").is_some() {
        return Err(failed());
    }
    if let Some(length) = header("content-length") {
        let digits = !length.is_empty() && length.bytes().all(|b| b.is_ascii_digit());
        if !digits || length.parse::<i128>().ok() != Some(expected) {
            return Err(failed());
        }
    }
    headers.push((CONTENT_LENGTH, HeaderValue::from(expected as u64)));
    headers.push((ACCEPT_RANGES, HeaderValue::from_static("bytes")));

    // Relay the bytes as they arrive, and stop the response short if the
    // owner sends more or fewer than it declared.
    let expected = expected as u64;
    let body =
        stream::unfold((upstream, 0u64, false), move |(mut upstream, received, done)| async move {
            if done {
                return None;
            }
            match upstream.chunk().await {
                Ok(Some(part)) => {
                    let received = received + part.len() as u64;
                    if received > expected {
                        let error =
                            std::io::Error::other("Artifact response exceeded its declared length");
                        return Some((Err(error), (upstream, received, true)));
                    }
                    Some((Ok(part), (upstream, received, false)))
                }
                Ok(None) if received == expected => None,
                Ok(None) => {
                    let error =
                        std::io::Error::other("Artifact response ended before its declared length");
                    Some((Err(error), (upstream, received, true)))
                }
                Err(error) => Some((Err(std::io::Error::other(error)), (upstream, received, true))),
            }
        });
    Ok(respond(
        StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
        &media_type,
        headers,
        Body::from_stream(body),
    ))
}

/// The client used to fetch content from its owner: no redirects, no proxy
/// from the environment, and 15 s for the owner to connect, answer, or send
/// the next part.
fn relay_client() -> reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .connect_timeout(Duration::from_secs(15))
                .read_timeout(Duration::from_secs(15))
                .build()
                .unwrap_or_default()
        })
        .clone()
}

/// `bytes=<first>-[<last>]` or `bytes=-<suffix>`: the two sides of the dash.
fn single_range(range: &str) -> Option<(&str, &str)> {
    let (left, right) = range.strip_prefix("bytes=")?.split_once('-')?;
    let digits = |text: &str| text.bytes().all(|b| b.is_ascii_digit());
    let valid = digits(left) && digits(right) && !(left.is_empty() && right.is_empty());
    valid.then_some((left, right))
}

/// `bytes <first>-<last>/<total>`.
fn parse_content_range(value: &str) -> Option<(i128, i128, i128)> {
    let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    let number = |text: &str| {
        (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse::<i128>().ok())
            .flatten()
    };
    Some((number(first)?, number(last)?, number(total)?))
}

fn respond(
    status: StatusCode,
    media_type: &str,
    headers: Vec<(HeaderName, HeaderValue)>,
    body: Body,
) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    if let Ok(value) = HeaderValue::from_str(media_type) {
        response.headers_mut().insert(CONTENT_TYPE, value);
    }
    for (name, value) in headers {
        response.headers_mut().insert(name, value);
    }
    response
}

// -- serving a file ----------------------------------------------------------------

/// A part of a file response: literal bytes, or a span of the file.
enum Segment {
    Bytes(Vec<u8>),
    File { start: u64, end: u64 },
}

/// `int(text)` as far as a Range header can exercise it.
fn python_int(text: &str) -> Option<i128> {
    let text = text.trim();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
    {
        return None;
    }
    let cleaned: String = digits.chars().filter(|c| *c != '_').collect();
    if !cleaned.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value: i128 = cleaned.parse().ok()?;
    Some(if negative { -value } else { value })
}

enum RangeError {
    /// 400 with this text.
    Malformed(&'static str),
    /// 416.
    NotSatisfiable,
}

/// The byte ranges a `Range` header asks for, as half-open spans, merged and
/// in order. An empty list means "serve the whole file".
fn parse_ranges(header: &str, file_size: i128) -> Result<Vec<(i128, i128)>, RangeError> {
    let Some((units, spec)) = header.split_once('=') else {
        return Err(RangeError::Malformed("Malformed range header."));
    };
    if units.trim().to_lowercase() != "bytes" {
        return Err(RangeError::Malformed("Only support bytes range"));
    }
    if spec.matches(',').count() + 1 > 100 {
        return Ok(Vec::new());
    }
    let mut ranges: Vec<(i128, i128)> = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        // An empty part, a lone dash and anything without a dash are ignored.
        if part.is_empty() || part == "-" {
            continue;
        }
        let Some((start_text, end_text)) = part.split_once('-') else { continue };
        let (start_text, end_text) = (start_text.trim(), end_text.trim());
        let start = if start_text.is_empty() {
            let Some(suffix) = python_int(end_text) else { continue };
            (file_size - suffix).max(0)
        } else {
            let Some(start) = python_int(start_text) else { continue };
            start
        };
        let end = if !start_text.is_empty() && !end_text.is_empty() {
            let Some(last) = python_int(end_text) else { continue };
            if last < file_size {
                last + 1
            } else {
                file_size
            }
        } else {
            file_size
        };
        ranges.push((start, end));
    }
    if ranges.is_empty() {
        return Err(RangeError::Malformed("Range header: range must be requested"));
    }
    if ranges.iter().any(|(start, _)| !(0 <= *start && *start < file_size)) {
        return Err(RangeError::NotSatisfiable);
    }
    if ranges.iter().any(|(start, end)| start >= end) {
        return Err(RangeError::Malformed("Range header: start must be less than end"));
    }
    if ranges.len() == 1 {
        return Ok(ranges);
    }
    ranges.sort_unstable();
    let mut merged: Vec<(i128, i128)> = vec![ranges[0]];
    for (start, end) in ranges.into_iter().skip(1) {
        let last = merged.len() - 1;
        if start <= merged[last].1 {
            merged[last].1 = merged[last].1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    Ok(merged)
}

fn md5_hex(text: &str) -> String {
    Md5::digest(text.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A boundary for a multi-range answer: unique, not secret.
fn boundary() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let count = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    md5_hex(&format!("{nanos}-{count}-{}", std::process::id()))[..26].to_string()
}

/// Serve a file the way the Python server's `FileResponse` does: validators
/// (`ETag`, `Last-Modified`), `Accept-Ranges`, and `Range` requests with one
/// range (206), several (206 `multipart/byteranges`), none satisfiable (416)
/// or malformed (400). `If-Range` with a stale validator gets the whole file.
///
/// Every file the server sends goes through here, stored artifact or plain
/// media file (`crate::files::serve`).
pub(crate) async fn file_response(
    path: PathBuf,
    media_type: &str,
    mut headers: Vec<(HeaderName, HeaderValue)>,
    req: &Req,
) -> HandlerResult {
    let meta = tokio::fs::metadata(&path)
        .await
        .map_err(|_| ApiError::internal("artifact file disappeared before it could be served"))?;
    if !meta.is_file() {
        return Err(ApiError::internal("artifact path is not a file"));
    }
    let size = meta.len();
    let modified = meta.modified().unwrap_or(UNIX_EPOCH);
    // The modification time as Python's float of seconds, whose text is part
    // of the ETag.
    let mtime = match modified.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_secs() as f64 + 1e-9 * f64::from(after.subsec_nanos()),
        Err(before) => {
            let before = before.duration();
            -(before.as_secs() as f64) + 1e-9 * -f64::from(before.subsec_nanos())
        }
    };
    let last_modified = httpdate::fmt_http_date(modified);
    let etag = format!("\"{}\"", md5_hex(&format!("{}-{size}", lax::py_float_repr(mtime))));
    let header = |value: &str| HeaderValue::from_str(value).map_err(ApiError::internal);
    headers.push((ACCEPT_RANGES, HeaderValue::from_static("bytes")));
    headers.push((LAST_MODIFIED, header(&last_modified)?));
    headers.push((ETAG, header(&etag)?));

    let range = req.header("range");
    // A range is only honoured if the copy the client has part of is still
    // the current one.
    let use_range = match (&range, req.header("if-range")) {
        (None, _) => false,
        (Some(_), None) => true,
        (Some(_), Some(validator)) => {
            !validator.starts_with("W/") && (validator == last_modified || validator == etag)
        }
    };
    let ranges = match (use_range, &range) {
        (true, Some(range)) => match parse_ranges(range, i128::from(size)) {
            Ok(ranges) => ranges,
            Err(RangeError::Malformed(reason)) => {
                return Ok(crate::api::text(StatusCode::BAD_REQUEST, reason));
            }
            Err(RangeError::NotSatisfiable) => {
                let mut response = crate::api::text(StatusCode::RANGE_NOT_SATISFIABLE, "");
                response.headers_mut().insert(CONTENT_RANGE, header(&format!("bytes */{size}"))?);
                return Ok(response);
            }
        },
        _ => Vec::new(),
    };
    let spans: Vec<(u64, u64)> =
        ranges.iter().map(|(start, end)| (*start as u64, *end as u64)).collect();

    let (status, content_type, length, segments) = match spans.as_slice() {
        [] => (
            StatusCode::OK,
            media_type.to_string(),
            size,
            vec![Segment::File { start: 0, end: size }],
        ),
        [(start, end)] => {
            headers.push((CONTENT_RANGE, header(&format!("bytes {start}-{}/{size}", end - 1))?));
            (
                StatusCode::PARTIAL_CONTENT,
                media_type.to_string(),
                end - start,
                vec![Segment::File { start: *start, end: *end }],
            )
        }
        many => {
            let boundary = boundary();
            let mut segments = Vec::new();
            let mut length = 0u64;
            for (start, end) in many {
                let part = format!(
                    "--{boundary}\r\nContent-Type: {media_type}\r\n\
                     Content-Range: bytes {start}-{}/{size}\r\n\r\n",
                    end - 1
                );
                length += part.len() as u64 + (end - start) + 2;
                segments.push(Segment::Bytes(part.into_bytes()));
                segments.push(Segment::File { start: *start, end: *end });
                segments.push(Segment::Bytes(b"\r\n".to_vec()));
            }
            let closing = format!("--{boundary}--");
            length += closing.len() as u64;
            segments.push(Segment::Bytes(closing.into_bytes()));
            (
                StatusCode::PARTIAL_CONTENT,
                format!("multipart/byteranges; boundary={boundary}"),
                length,
                segments,
            )
        }
    };
    headers.push((CONTENT_LENGTH, HeaderValue::from(length)));
    if length == 0 {
        return Ok(respond(status, &content_type, headers, Body::empty()));
    }
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|_| ApiError::internal("artifact file disappeared before it could be served"))?;
    Ok(respond(status, &content_type, headers, Body::from_stream(file_stream(file, segments))))
}

/// The segments of a response, read from the file 64 KiB at a time.
fn file_stream(
    file: tokio::fs::File,
    segments: Vec<Segment>,
) -> impl futures_util::Stream<Item = std::io::Result<Bytes>> {
    const CHUNK: u64 = 64 * 1024;
    let segments = segments.into_iter().collect::<std::collections::VecDeque<_>>();
    stream::unfold((file, segments, None::<u64>), |(mut file, mut segments, position)| async move {
        loop {
            match segments.pop_front()? {
                Segment::Bytes(bytes) => {
                    return Some((Ok(Bytes::from(bytes)), (file, segments, position)));
                }
                Segment::File { start, end } if start >= end => {}
                Segment::File { start, end } => {
                    if position != Some(start) {
                        if let Err(error) = file.seek(std::io::SeekFrom::Start(start)).await {
                            segments.clear();
                            return Some((Err(error), (file, segments, None)));
                        }
                    }
                    let mut buffer = vec![0u8; (end - start).min(CHUNK) as usize];
                    return match file.read(&mut buffer).await {
                        // The file is shorter than it was when its length was
                        // declared: end the response rather than pad it.
                        Ok(0) => {
                            segments.clear();
                            let error =
                                std::io::Error::other("artifact file is shorter than expected");
                            Some((Err(error), (file, segments, None)))
                        }
                        Ok(read) => {
                            buffer.truncate(read);
                            let start = start + read as u64;
                            segments.push_front(Segment::File { start, end });
                            Some((Ok(Bytes::from(buffer)), (file, segments, Some(start))))
                        }
                        Err(error) => {
                            segments.clear();
                            Some((Err(error), (file, segments, None)))
                        }
                    };
                }
            }
        }
    })
    .boxed()
}

// -- wiring ------------------------------------------------------------------------

/// What the storage peer directory needs to know about the rest of the node.
struct FleetPeers {
    cluster: Arc<ClusterService>,
    /// The same source of candidate addresses peer discovery probes.
    candidates: cluster::Candidates,
    config: Arc<RwLock<AppConfig>>,
    local_host: String,
}

impl PeerRegistry for FleetPeers {
    fn cached_peers(&self) -> Vec<ApprovedPeer> {
        self.cluster
            .cached_peers()
            .into_iter()
            .map(|peer| ApprovedPeer { key: peer.key, host: peer.host, base_url: peer.base_url })
            .collect()
    }

    fn candidate_urls(&self) -> Vec<String> {
        (self.candidates)()
    }

    fn local_name(&self) -> String {
        let name = self.config.read().node.name.clone();
        if name.is_empty() {
            self.local_host.clone()
        } else {
            name
        }
    }
}

/// The storage service, its peer directory and its migration service, as
/// [`AppContext`] holds them.
pub struct StorageServices {
    pub service: Arc<StorageService>,
    pub peers: Arc<StoragePeerDirectory>,
    pub migration: Arc<MigrationService>,
}

fn start_error(err: tailcam_storage::Error) -> StartError {
    match err {
        tailcam_storage::Error::Sqlite(err) => {
            StartError::Store(tailcam_store::StoreError::Sqlite(err))
        }
        tailcam_storage::Error::Io(err) => StartError::Io(err),
        other => StartError::Io(std::io::Error::other(other.to_string())),
    }
}

/// Build the storage services for a node that was started with `has_storage_role`.
pub fn build(
    config: &Arc<RwLock<AppConfig>>,
    store: &Store,
    node_id: &str,
    has_storage_role: bool,
    cluster: &Arc<ClusterService>,
    candidates: cluster::Candidates,
    local_host: &str,
) -> Result<StorageServices, StartError> {
    let role_check: tailcam_storage::RoleCheck =
        Arc::new(
            move || {
                if has_storage_role {
                    Ok(())
                } else {
                    Err(RoleDisabledError::new("storage"))
                }
            },
        );
    let service = Arc::new(
        StorageService::new(config.clone(), store, node_id, Some(role_check))
            .map_err(start_error)?,
    );
    let peers = Arc::new(StoragePeerDirectory::new(
        service.clone(),
        Arc::new(FleetPeers {
            cluster: cluster.clone(),
            candidates,
            config: config.clone(),
            local_host: local_host.to_string(),
        }),
    ));
    // The service asks the directory where a node is; the directory asks the
    // service's catalog what it remembers. A weak reference keeps that from
    // being a cycle.
    let resolver: tailcam_storage::ResolvePeer = {
        let peers = Arc::downgrade(&peers);
        Arc::new(move |node_id: &str| {
            peers.upgrade().and_then(|peers| peers.resolve(node_id).ok()?)
        })
    };
    service.set_resolve_peer(resolver.clone());
    let migration =
        Arc::new(MigrationService::new(service.clone(), Some(resolver)).map_err(start_error)?);
    Ok(StorageServices { service, peers, migration })
}

/// Start the worker that delivers queued content to its destination.
/// Retention is enforced by the monitor's first pass, which runs alongside.
///
/// Nothing else has to be started for the producers. With a policy applied,
/// snapshots, recordings, timelapses and captures made for a peer go through
/// this service from `tailcam-media`: each takes a plan from `admit` before
/// it starts, stores with `put_bytes` or, for an encoder's output, in a
/// `workspace` it then gives to `finalize`, and names the result with
/// `catalog.alias` (`media` or `timelapse`, the row id, then `file`,
/// `thumbnail`, `video`, `smooth` or `frame/NNNNNN`), which is what the older
/// media URLs resolve.
pub fn startup(ctx: &AppContext) {
    if let Err(err) = ctx.storage_service.start(5.0) {
        tracing::warn!("could not start storage delivery: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spans(header: &str, size: i128) -> Option<Vec<(i128, i128)>> {
        parse_ranges(header, size).ok()
    }

    #[test]
    fn ranges_parse_as_the_python_server_parses_them() {
        assert_eq!(spans("bytes=1-3", 10), Some(vec![(1, 4)]));
        assert_eq!(spans("bytes=5-", 10), Some(vec![(5, 10)]));
        assert_eq!(spans("bytes=-3", 10), Some(vec![(7, 10)]));
        assert_eq!(spans("bytes=-30", 10), Some(vec![(0, 10)]));
        assert_eq!(spans("bytes=0-99", 10), Some(vec![(0, 10)]));
        assert_eq!(spans(" Bytes =0-0", 10), Some(vec![(0, 1)]));
        // Several ranges come back in order, overlapping ones merged.
        assert_eq!(spans("bytes=6-7, 0-2, 2-4", 10), Some(vec![(0, 5), (6, 8)]));
        // Parts that are not ranges are skipped as long as one is left.
        assert_eq!(spans("bytes=x-y, 1-2, -, 5", 10), Some(vec![(1, 3)]));
        assert!(matches!(
            parse_ranges("bytes", 10),
            Err(RangeError::Malformed("Malformed range header."))
        ));
        assert!(matches!(
            parse_ranges("items=0-1", 10),
            Err(RangeError::Malformed("Only support bytes range"))
        ));
        assert!(matches!(
            parse_ranges("bytes=", 10),
            Err(RangeError::Malformed("Range header: range must be requested"))
        ));
        assert!(matches!(parse_ranges("bytes=10-", 10), Err(RangeError::NotSatisfiable)));
        assert!(matches!(parse_ranges("bytes=0-0", 0), Err(RangeError::NotSatisfiable)));
        assert!(matches!(
            parse_ranges("bytes=5-2", 10),
            Err(RangeError::Malformed("Range header: start must be less than end"))
        ));
        // More than a hundred ranges: the whole file.
        let many = format!("bytes={}", vec!["0-0"; 101].join(","));
        assert_eq!(spans(&many, 10), Some(Vec::new()));
    }

    #[test]
    fn relayed_ranges_are_one_plain_range() {
        assert_eq!(single_range("bytes=0-1"), Some(("0", "1")));
        assert_eq!(single_range("bytes=5-"), Some(("5", "")));
        assert_eq!(single_range("bytes=-5"), Some(("", "5")));
        for bad in [
            "bytes=-",
            "bytes=0-1,2-3",
            "bytes= 0-1",
            "Bytes=0-1",
            "bytes=a-b",
            "0-1",
            "bytes=0-1-2",
        ] {
            assert_eq!(single_range(bad), None, "{bad}");
        }
        assert_eq!(parse_content_range("bytes 0-1/5"), Some((0, 1, 5)));
        for bad in ["bytes 0-1/*", "bytes 0-1", "0-1/5", "bytes -1/5", "bytes 0-1/5 "] {
            assert_eq!(parse_content_range(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_etag_is_the_python_server_s() {
        // hashlib.md5(b"1790000000.1234567-14").hexdigest()
        let mtime = 1_790_000_000.0 + 1e-9 * 123_456_700.0;
        let base = format!("{}-{}", lax::py_float_repr(mtime), 14);
        assert_eq!(base, "1790000000.1234567-14");
        assert_eq!(md5_hex(&base), "2aed176abac127fd304142bf3a0ccd6d");
        assert_eq!(boundary().len(), 26);
        assert_ne!(boundary(), boundary());
    }

    #[test]
    fn invalid_ids_are_reported_as_pydantic_reports_them() {
        let problems = Problems::new();
        assert_eq!(
            uuid_value("3FD954C3-536F-4088-BE66-55E81216F16B", "path", "artifact_id", &problems),
            "3fd954c3-536f-4088-be66-55e81216f16b"
        );
        assert!(problems.finish().is_ok());
        uuid_value("nope", "path", "artifact_id", &problems);
        let Err(ApiError::Validation(list)) = problems.finish() else { panic!() };
        assert_eq!(
            serde_json::to_value(&list[0]).unwrap(),
            json!({
                "type": "uuid_parsing", "loc": ["path", "artifact_id"],
                "msg": "Input should be a valid UUID, invalid character: found `n` at 0",
                "input": "nope", "ctx": {"error": "invalid character: found `n` at 0"},
            })
        );
    }
}
