//! Versioned node-management API: `/api/v1/node/...`.
//!
//! Ported from `src/tailcam/web/routes_node_v1.py` and
//! `src/tailcam/management/`. Unlike the older `/api` routes, these check who
//! the caller is.

use serde::Serialize;
use serde_json::{json, Value};
use tailcam_core::config::NodeConfig;
use tailcam_core::node;
use tailcam_store::{AuditRecord, NewAudit};

use crate::api::{json as reply, ApiError, HandlerResult, Req};
use crate::context::AppContext;
use crate::health::{self, NodeHealth};
use crate::principal::{self, Principal, Role};
use crate::readiness::{self, ReadinessSnapshot};
use crate::validate::{int, read_body, Fields, Problems};

#[derive(Serialize)]
struct PrincipalInfo {
    actor: String,
    display_name: Option<String>,
    source: &'static str,
    verified: bool,
    roles: Vec<&'static str>,
}

impl From<&Principal> for PrincipalInfo {
    fn from(principal: &Principal) -> Self {
        Self {
            actor: principal.actor.clone(),
            display_name: principal.display_name.clone(),
            source: principal.source,
            verified: principal.verified,
            roles: principal.role_names(),
        }
    }
}

#[derive(Serialize)]
struct Capabilities {
    api_version: &'static str,
    capabilities: Vec<&'static str>,
    actions: Vec<&'static str>,
    principal: PrincipalInfo,
    node_id: String,
    node_name: String,
    node_roles: Vec<String>,
    readiness: ReadinessSnapshot,
}

const CAPABILITIES: [&str; 11] = [
    "ai.ollama.status",
    "camera.control",
    "camera.record",
    "camera.view",
    "node.audit",
    "node.health",
    "node.reload",
    "storage.catalog.v1",
    "storage.migration.v1",
    "storage.policy.v1",
    "storage.transfers.v1",
];

/// What this node can do for a caller, given the roles it runs.
pub fn capability_names(ctx: &AppContext) -> Vec<&'static str> {
    let records_elsewhere = !ctx.config.read().storage.node.is_empty();
    CAPABILITIES
        .into_iter()
        .filter(|name| match *name {
            "camera.view" | "camera.control" => ctx.has_role("capture"),
            "camera.record" => {
                ctx.has_role("capture") && (ctx.has_role("storage") || records_elsewhere)
            }
            "storage.transfers.v1" | "storage.migration.v1" => ctx.has_role("storage"),
            "ai.ollama.status" => ctx.has_role("analysis"),
            _ => true,
        })
        .collect()
}

pub fn capabilities(ctx: &AppContext, req: &Req) -> HandlerResult {
    let principal = principal::from_request(req);
    let problems = Problems::new();
    let probe = Fields::query(req, &problems).bool_or("probe", false);
    problems.finish()?;
    Ok(reply(&Capabilities {
        api_version: "1",
        capabilities: capability_names(ctx),
        actions: vec!["reload"],
        principal: PrincipalInfo::from(&principal),
        node_id: ctx.node_id.clone(),
        node_name: ctx.config.read().node.name.clone(),
        node_roles: ctx.active_roles(),
        readiness: readiness::snapshot(ctx, probe),
    }))
}

#[derive(Serialize)]
struct NodeConfigInfo {
    node_id: String,
    name: String,
    configured_roles: Vec<String>,
    active_roles: Vec<String>,
    restart_required: bool,
}

fn restart_required(ctx: &AppContext, configured: &[String]) -> bool {
    // Compared as sets: order is canonical on both sides, but be explicit.
    let active = ctx.active_roles();
    configured.len() != active.len() || configured.iter().any(|role| !active.contains(role))
}

fn config_info(ctx: &AppContext) -> NodeConfigInfo {
    let node = ctx.config.read().node.clone();
    NodeConfigInfo {
        node_id: ctx.node_id.clone(),
        restart_required: restart_required(ctx, &node.roles),
        name: node.name,
        configured_roles: node.roles,
        active_roles: ctx.active_roles(),
    }
}

pub fn config(ctx: &AppContext, _req: &Req) -> HandlerResult {
    Ok(reply(&config_info(ctx)))
}

fn record(
    ctx: &AppContext,
    who: &Principal,
    action: &str,
    target: &str,
    result: &str,
    detail: &str,
    metadata: Value,
) {
    let entry = NewAudit {
        actor: &who.actor,
        source: who.source,
        action,
        target,
        result,
        detail: Some(detail),
        metadata,
    };
    if let Err(err) = ctx.store.add_audit_event(&entry) {
        tracing::warn!("could not write audit event {action}: {err}");
    }
}

/// Change this node's name or its configured roles. Roles take effect on the
/// next start: the running process keeps the roles it started with.
pub fn update_config(ctx: &AppContext, req: &Req) -> HandlerResult {
    let body = read_body(req)?;
    let who = principal::require(req, Role::Admin)?;
    let problems = Problems::new();
    let fields = Fields::body(&body, &problems)?;
    // The one strict model: a typo here could change which workloads run.
    fields.forbid_extra(&["name", "roles"]);
    // Both validators see the raw value, so a wrong type gets the same
    // message as a wrong value.
    let name = match fields.raw("name") {
        None => None,
        Some(Value::String(name)) => match node::validate_node_name(name) {
            Ok(name) => Some(name),
            Err(err) => {
                fields.reject("name", &err.0);
                None
            }
        },
        Some(_) => {
            fields.reject("name", "node.name must be a string of at most 64 characters");
            None
        }
    };
    let role_names: Option<Vec<&str>> = match fields.raw("roles") {
        None => None,
        Some(Value::Array(items)) => items.iter().map(Value::as_str).collect::<Option<Vec<&str>>>().or_else(|| {
            fields.reject(
                "roles",
                "node.roles must be a list containing capture, storage, analysis, or training; use [] for a hub",
            );
            None
        }),
        Some(_) => {
            fields.reject(
                "roles",
                "node.roles must be a list containing capture, storage, analysis, or training; use [] for a hub",
            );
            None
        }
    };
    let roles = match role_names.as_deref().map(node::validate_roles::<&str>) {
        Some(Err(err)) => {
            fields.reject("roles", &err.0);
            None
        }
        Some(Ok(roles)) => Some(roles),
        None => None,
    };
    problems.finish()?;

    let _guard = ctx.node_config_lock.lock();
    let mut candidate = ctx.config.read().clone();
    candidate.node = NodeConfig {
        name: name.unwrap_or_else(|| candidate.node.name.clone()),
        roles: roles.unwrap_or_else(|| candidate.node.roles.clone()),
    };
    if candidate.save().is_err() {
        record(
            ctx,
            &who,
            "node.config",
            &ctx.node_id,
            "failure",
            "configuration could not be saved",
            json!({}),
        );
        return Err(ApiError::unavailable(
            "Could not save node configuration; settings are unchanged",
        ));
    }
    // Publish only the persisted node section; active roles remain frozen.
    ctx.config.write().node = candidate.node.clone();
    record(
        ctx,
        &who,
        "node.config",
        &ctx.node_id,
        "success",
        "node configuration saved",
        json!({
            "configured_roles": candidate.node.roles,
            "restart_required": restart_required(ctx, &candidate.node.roles),
        }),
    );
    Ok(reply(&config_info(ctx)))
}

pub fn health(ctx: &AppContext, _req: &Req) -> HandlerResult {
    Ok(reply(&health::snapshot(ctx)?))
}

#[derive(Serialize)]
struct AuditEvent {
    id: i64,
    created_ts: f64,
    actor: String,
    source: String,
    action: String,
    target: String,
    result: String,
    detail: Option<String>,
    metadata: Value,
}

impl From<AuditRecord> for AuditEvent {
    fn from(record: AuditRecord) -> Self {
        // A row whose metadata is not a JSON object reads as empty.
        let metadata = serde_json::from_str::<Value>(&record.metadata_json)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        Self {
            id: record.id,
            created_ts: record.created_ts,
            actor: record.actor,
            source: record.source,
            action: record.action,
            target: record.target,
            result: record.result,
            detail: record.detail,
            metadata,
        }
    }
}

pub fn audit(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Admin)?;
    let problems = Problems::new();
    let query = Fields::query(req, &problems);
    let limit = query.int_or("limit", 100, int().ge(1).le(500));
    let offset = query.int_or("offset", 0, int().ge(0));
    problems.finish()?;
    let events: Vec<AuditEvent> =
        ctx.store.list_audit_events(limit, offset)?.into_iter().map(AuditEvent::from).collect();
    Ok(reply(&events))
}

#[derive(Serialize)]
struct ActionResponse {
    action: &'static str,
    target: String,
    result: &'static str,
    detail: &'static str,
    health: NodeHealth,
}

/// Restart capture workers and re-scan for cameras.
pub fn reload(ctx: &AppContext, req: &Req) -> HandlerResult {
    let who = principal::require(req, Role::Admin)?;
    let action = "node.reload";
    let detail = if ctx.has_role("capture") {
        "capture workers reloaded"
    } else {
        "node status refreshed; capture role disabled"
    };
    let outcome = super::cameras::reload(ctx).and_then(|()| health::snapshot(ctx));
    let health = match outcome {
        Ok(health) => health,
        Err(err) => {
            let message = match &err {
                ApiError::Internal(message) => message.clone(),
                other => format!("{other:?}"),
            };
            record(ctx, &who, action, &ctx.local_host, "failure", &message, json!({}));
            return Err(ApiError::new(
                http::StatusCode::INTERNAL_SERVER_ERROR,
                "node reload failed",
            ));
        }
    };
    record(
        ctx,
        &who,
        action,
        &ctx.local_host,
        "success",
        detail,
        json!({ "camera_count": health.camera_total }),
    );
    Ok(reply(&ActionResponse {
        action,
        target: ctx.local_host.clone(),
        result: "success",
        detail,
        health,
    }))
}
