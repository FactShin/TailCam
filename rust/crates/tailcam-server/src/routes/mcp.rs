//! The Model Context Protocol endpoint (`/mcp`) and the settings that
//! describe it to the dashboard (`/api/mcp`).
//!
//! Ported from `src/tailcam/mcp/transport_http.py` and the MCP handlers in
//! `src/tailcam/web/routes_api.py`. The protocol, the tools and every
//! transport decision that needs no request type live in `tailcam-mcp`; this
//! file is the HTTP around them.
//!
//! The endpoint is fail-closed: the caller is parsed with TailCam's principal
//! parser and unverified callers are rejected before any tool runs. Tools
//! execute against the node in-process while the server core enforces roles
//! and confirmation and audits every state-changing action with the real
//! remote principal.

use std::sync::Arc;

use axum::body::Body;
use http::header::{HeaderName, HeaderValue, ALLOW, CACHE_CONTROL};
use http::StatusCode;
use serde::Serialize;
use serde_json::Value;
use tailcam_mcp::client::TailcamClient;
use tailcam_mcp::protocol::{error_response, INVALID_REQUEST, PARSE_ERROR};
use tailcam_mcp::server::McpServer;
use tailcam_mcp::streamable_http::{self as transport, Exchange};
use tailcam_mcp::toolctx::{self, AuditEntry, AuditSink, ToolContext, Transport};
use tailcam_notify::public_base_url;
use tailcam_store::{NewAudit, Store};

use crate::api::{bytes, json, json_status, ApiError, HandlerResult, Req, Response};
use crate::context::AppContext;
use crate::loopback::InProcess;
use crate::principal::{self, Principal, Role};
use crate::validate::{Fields, Problems};

/// `tailcam_mcp::protocol::PROTOCOL_VERSION_HEADER`, as a header name.
const PROTOCOL_VERSION_HEADER: &str = "mcp-protocol-version";

/// Stateless: responses are never a cacheable representation of a resource.
const NO_STORE: &str = "no-store";

fn empty(status: StatusCode) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response
}

/// 405 for the verbs a stateless endpoint has nothing to do with.
///
/// There are no server-initiated SSE streams to GET and no session to DELETE.
fn post_only() -> Response {
    let mut response = empty(StatusCode::METHOD_NOT_ALLOWED);
    response.headers_mut().insert(ALLOW, HeaderValue::from_static("POST"));
    response
}

/// A JSON-RPC error with no request to answer, as the body of an HTTP error.
fn refusal(status: StatusCode, code: i64, message: &str) -> Response {
    json_status(status, &error_response(&Value::Null, code, message, None))
}

/// Runtime gate (not mount-time): the MCP settings page toggles this live.
fn http_disabled(ctx: &AppContext) -> bool {
    let config = ctx.config.read();
    !(config.mcp.enabled && config.mcp.http_enabled)
}

fn disabled_response() -> Response {
    refusal(StatusCode::NOT_FOUND, INVALID_REQUEST, transport::DISABLED_MESSAGE)
}

/// `GET /mcp` from anything but a browser, and `DELETE /mcp`.
///
/// Gated the same as POST so a disabled node doesn't advertise the endpoint.
/// Otherwise: we do not offer server-initiated SSE streams, and session
/// teardown is meaningless here, because there is no session to delete. The
/// spec lets a server that does not support either answer 405, which is
/// exactly the stateless case.
pub fn not_post(ctx: &AppContext, _req: &Req) -> HandlerResult {
    if http_disabled(ctx) {
        return Ok(disabled_response());
    }
    Ok(post_only())
}

fn role(role: Role) -> toolctx::Role {
    match role {
        Role::Viewer => toolctx::Role::Viewer,
        Role::Operator => toolctx::Role::Operator,
        Role::Admin => toolctx::Role::Admin,
    }
}

/// The caller as the MCP layer knows it. Its own ranked check on these roles
/// is the only authorization a tool gets: the node itself is called as its
/// local admin.
fn caller(who: Principal) -> toolctx::Principal {
    toolctx::Principal {
        actor: who.actor,
        display_name: who.display_name,
        source: who.source.to_string(),
        verified: who.verified,
        roles: who.roles.into_iter().map(role).collect(),
    }
}

/// Writes MCP audit entries to this node's audit log.
struct StoreAudit {
    store: Arc<Store>,
}

impl AuditSink for StoreAudit {
    fn record(&self, entry: AuditEntry) -> tailcam_mcp::BoxFuture<'_, ()> {
        let store = self.store.clone();
        Box::pin(async move {
            let action = entry.action.clone();
            // The database is blocking work.
            let written = tokio::task::spawn_blocking(move || {
                store.add_audit_event(&NewAudit {
                    actor: &entry.actor,
                    source: &entry.source,
                    action: &entry.action,
                    target: &entry.target,
                    result: &entry.result,
                    detail: entry.detail.as_deref(),
                    metadata: entry.metadata,
                })
            })
            .await;
            match written {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => tracing::warn!("could not write audit event {action}: {err}"),
                Err(err) => tracing::warn!("could not write audit event {action}: {err}"),
            }
        })
    }
}

/// `POST /mcp`: one self-contained exchange.
pub async fn post(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    if http_disabled(&ctx) {
        return Ok(disabled_response());
    }
    let who = principal::from_request(&req);
    if !who.verified {
        return Ok(refusal(
            StatusCode::UNAUTHORIZED,
            INVALID_REQUEST,
            transport::UNVERIFIED_MESSAGE,
        ));
    }
    let version = match transport::request_version(req.header(PROTOCOL_VERSION_HEADER).as_deref()) {
        Ok(version) => version,
        Err(message) => return Ok(refusal(StatusCode::BAD_REQUEST, INVALID_REQUEST, &message)),
    };
    let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
        return Ok(refusal(StatusCode::BAD_REQUEST, PARSE_ERROR, "parse error"));
    };

    let Some(dispatch) = ctx.dispatch.get().cloned() else {
        return Err(ApiError::internal("the MCP endpoint has no way to reach the node's API"));
    };
    let server = McpServer::new(ToolContext {
        client: TailcamClient::new(Arc::new(InProcess::new(dispatch))),
        principal: caller(who),
        config: ctx.config.read().mcp.clone(),
        transport: Transport::StreamableHttp,
        client_name: transport::client_name(&body, req.header("user-agent").as_deref()),
        protocol_version: version.to_string(),
        audit: Some(Arc::new(StoreAudit { store: ctx.store.clone() })),
    });

    let payload = match transport::exchange(&server, &body).await {
        Exchange::Reply(payload) => Some(payload),
        // Only notifications/responses were sent: acknowledge with no body.
        Exchange::Accepted => None,
        Exchange::NotAnObject => {
            return Ok(refusal(
                StatusCode::BAD_REQUEST,
                INVALID_REQUEST,
                transport::NOT_AN_OBJECT_MESSAGE,
            ))
        }
    };
    let answered = transport::answered_version(payload.as_ref(), version);
    let mut response = match &payload {
        None => empty(StatusCode::ACCEPTED),
        Some(payload) if transport::wants_sse_only(&req.header("accept").unwrap_or_default()) => {
            bytes(StatusCode::OK, transport::SSE_CONTENT_TYPE, transport::sse_frame(payload))
        }
        Some(payload) => json(payload),
    };
    let headers = response.headers_mut();
    if let Ok(answered) = HeaderValue::from_str(answered) {
        headers.insert(HeaderName::from_static(PROTOCOL_VERSION_HEADER), answered);
    }
    headers.insert(CACHE_CONTROL, HeaderValue::from_static(NO_STORE));
    Ok(response)
}

// -- settings ------------------------------------------------------------------

/// Everything the MCP page needs to show plug-and-play setup.
#[derive(Serialize)]
struct McpInfo {
    enabled: bool,
    http_enabled: bool,
    /// The /mcp endpoint answers right now (enabled + http_enabled).
    http_live: bool,
    tools_count: usize,
    stdio_command: &'static str,
    /// Command args for JSON/TOML client configs.
    stdio_args: [&'static str; 2],
    /// Safe starter tool set for autoEnableTools.
    recommended_tools: [&'static str; 8],
    /// TAILCAM_URL env for stdio (this node's local API).
    tailcam_url: String,
    /// `https://<magicdns>:8443/mcp` when Tailscale is up.
    http_url_tailnet: String,
    http_url_local: String,
    tailscale_running: bool,
    /// MCP revision this server speaks by default.
    protocol_version: &'static str,
    /// Revisions a client may negotiate.
    supported_protocol_versions: [&'static str; 3],
    /// No sessions: /mcp never issues an Mcp-Session-Id.
    stateless: bool,
}

fn info(ctx: &AppContext) -> McpInfo {
    let (settings, port, serve_port) = {
        let config = ctx.config.read();
        (config.mcp.clone(), config.server.port, config.tailscale.serve_port)
    };
    // The tailnet MCP URL only exists when Tailscale Serve fronts the node
    // with HTTPS + identity headers; a plain http:// base can't authenticate
    // callers. public_base_url() is the single source of truth for the
    // served/HTTPS/port rules (reused instead of re-deriving them here).
    let served = ctx.served().then(|| ctx.tailscale.access_url(port, true, serve_port));
    let base = public_base_url(served.as_deref(), &ctx.local_host, port);
    let http_url_tailnet =
        if base.starts_with("https://") { format!("{base}/mcp") } else { String::new() };
    McpInfo {
        enabled: settings.enabled,
        http_enabled: settings.http_enabled,
        http_live: settings.enabled && settings.http_enabled,
        tools_count: tailcam_mcp::tools::tool_count(),
        stdio_command: tailcam_mcp::STDIO_COMMAND,
        stdio_args: tailcam_mcp::STDIO_ARGS,
        recommended_tools: tailcam_mcp::RECOMMENDED_TOOLS,
        tailcam_url: format!("http://127.0.0.1:{port}"),
        http_url_tailnet,
        http_url_local: format!("http://localhost:{port}/mcp"),
        tailscale_running: ctx.tailscale.status().running,
        protocol_version: tailcam_mcp::PROTOCOL_VERSION,
        supported_protocol_versions: tailcam_mcp::SUPPORTED_PROTOCOL_VERSIONS,
        stateless: tailcam_mcp::STATELESS,
    }
}

/// `GET /api/mcp`: MCP server status + the URLs/commands agents need to connect.
pub fn settings(ctx: &AppContext, _req: &Req) -> HandlerResult {
    Ok(json(&info(ctx)))
}

/// `POST /api/mcp`: toggle the MCP server / its HTTP endpoint (persisted,
/// effective immediately: the /mcp route checks config per request).
pub fn update_settings(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    let enabled = body.opt_bool("enabled");
    let http_enabled = body.opt_bool("http_enabled");
    problems.finish()?;
    {
        let mut config = ctx.config.write();
        if let Some(enabled) = enabled {
            config.mcp.enabled = enabled;
        }
        if let Some(http_enabled) = http_enabled {
            config.mcp.http_enabled = http_enabled;
        }
        config.save().map_err(ApiError::internal)?;
    }
    Ok(json(&info(ctx)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_caller_keeps_exactly_the_roles_it_was_granted() {
        let who = Principal {
            actor: "agent@example.com".to_string(),
            display_name: Some("Agent".to_string()),
            source: "tailscale-user",
            verified: true,
            roles: vec![Role::Admin],
        };
        let mapped = caller(who);
        assert_eq!(mapped.actor, "agent@example.com");
        assert_eq!(mapped.source, "tailscale-user");
        assert!(mapped.verified);
        // Not widened to the roles below it: the MCP layer ranks, it does not
        // need the grant rewritten.
        assert_eq!(mapped.roles, [toolctx::Role::Admin]);
        assert_eq!(tailcam_mcp::toolctx::principal_rank(&mapped), 3);
    }

    #[test]
    fn the_verbs_a_stateless_endpoint_has_no_use_for_are_405_post_only() {
        let response = post_only();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(response.headers()["allow"], "POST");
        assert!(!response.headers().contains_key("content-type"));
    }

    #[test]
    fn the_version_header_name_is_the_protocols() {
        assert!(PROTOCOL_VERSION_HEADER
            .eq_ignore_ascii_case(tailcam_mcp::protocol::PROTOCOL_VERSION_HEADER));
        // A header name given to `from_static` must already be lower case.
        assert_eq!(PROTOCOL_VERSION_HEADER, PROTOCOL_VERSION_HEADER.to_lowercase());
    }
}
