//! The fleet seen from this node: the peer list, the reverse proxy that
//! reaches a peer's cameras and files, and the management relay.
//!
//! Ported from `src/tailcam/web/routes_proxy.py`, `routes_fleet_v1.py` and
//! the hosts list in `routes_api.py`.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use futures_util::TryStreamExt;
use http::{HeaderMap, Method, StatusCode};
use percent_encoding::percent_decode_str;
use serde::Serialize;
use serde_json::{json, Value};
use tailcam_store::NewAudit;

use crate::api::{json as reply, ApiError, HandlerResult, Req, Response};
use crate::context::AppContext;
use crate::contract::conform;
use crate::principal::{self, Principal, Role};
use crate::routes::node_v1;
use crate::validate::{int, Fields, Problems};

#[derive(Serialize)]
struct HostInfo {
    host: String,
    node_key: String,
    /// `local` or `peer`.
    kind: &'static str,
    online: bool,
    version: Option<String>,
    camera_count: usize,
    proxy_prefix: String,
    node_id: Option<String>,
    node_name: Option<String>,
    node_roles: Option<Vec<String>>,
}

/// `GET /api/hosts`: this node, then every peer it has discovered.
pub async fn hosts(ctx: Arc<AppContext>, _req: Req) -> HandlerResult {
    let mut roles = ctx.active_roles();
    roles.sort();
    let mut hosts = vec![HostInfo {
        host: ctx.local_host.clone(),
        node_key: "local".to_string(),
        kind: "local",
        online: true,
        version: Some(tailcam_core::VERSION.to_string()),
        camera_count: ctx.manager.list().len(),
        proxy_prefix: String::new(),
        node_id: Some(ctx.node_id.clone()),
        node_name: Some(ctx.config.read().node.name.clone()),
        node_roles: Some(roles),
    }];
    for peer in ctx.cluster.peers().await {
        hosts.push(HostInfo {
            proxy_prefix: format!("/proxy/{}", peer.key),
            host: peer.host,
            node_key: peer.key,
            kind: "peer",
            online: peer.online,
            version: peer.version,
            camera_count: peer.camera_count,
            node_id: peer.node_id,
            node_name: peer.node_name,
            node_roles: peer.node_roles,
        });
    }
    Ok(reply(&hosts))
}

/// Headers that describe one hop and must not be copied to the next.
const HOP_BY_HOP: [&str; 9] = [
    "connection",
    "keep-alive",
    "transfer-encoding",
    "te",
    "trailer",
    "upgrade",
    "content-length",
    "content-encoding",
    "host",
];

/// Request headers safe to send to a peer. Tailscale identity headers never
/// are: a peer must only ever see the calling node's own identity, or it
/// could not tell a viewer from the node.
pub(crate) fn forwardable(headers: &HeaderMap, also_drop: &[&str]) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in headers {
        let lowered = name.as_str();
        if HOP_BY_HOP.contains(&lowered)
            || also_drop.contains(&lowered)
            || lowered.starts_with("tailscale-")
        {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out
}

/// Check the path a peer will interpret, including the further decoding it
/// does at its own HTTP boundary, so that nothing changes which endpoint is
/// reached after the checks below have run. Device paths may contain empty
/// segments (`stream//dev/video0.mjpg`) but never dot segments.
pub fn validate_proxy_path(path: &str) -> Result<(), ApiError> {
    let decoded = percent_decode_str(path).decode_utf8_lossy();
    if decoded.split('/').any(|segment| segment == "." || segment == "..")
        || decoded.contains(['\\', '%', '?', '#'])
        || decoded.chars().any(|c| (c as u32) < 32)
    {
        return Err(ApiError::bad_request("invalid proxy path"));
    }
    let normalized: Vec<&str> = decoded.split('/').filter(|part| !part.is_empty()).collect();
    // The versioned APIs decide by the caller's role, and a generic hop to a
    // peer cannot carry that role.
    if normalized.len() >= 2 && normalized[0] == "api" && normalized[1] == "v1" {
        return Err(ApiError::forbidden("management API cannot use generic proxy"));
    }
    // MCP must be reached directly, and a proxy reached through a proxy
    // would turn these checks into a multi-hop bypass.
    let root = decoded.trim_start_matches('/').split('/').next().unwrap_or("");
    if root == "mcp" || root == "proxy" {
        return Err(ApiError::forbidden("endpoint cannot use generic proxy"));
    }
    Ok(())
}

fn upstream_url(base: &str, path: &str, raw_query: &str) -> Result<reqwest::Url, ApiError> {
    let mut url = reqwest::Url::parse(&format!("{base}/{path}"))
        .map_err(|_| ApiError::bad_request("invalid proxy path"))?;
    url.set_query((!raw_query.is_empty()).then_some(raw_query));
    Ok(url)
}

fn reqwest_method(method: &Method) -> reqwest::Method {
    reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET)
}

/// `/proxy/{key}/{path}`: forward a request for a peer's camera, stream,
/// file or control action to the node that owns it, so the browser only ever
/// talks to the node it opened.
pub async fn proxy(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let path = req.param("path").to_string();
    validate_proxy_path(&path)?;
    ctx.cluster.peers().await; // make sure discovery has run at least once
    let base = ctx
        .cluster
        .peer_base(req.param("key"))
        .ok_or_else(|| ApiError::not_found("unknown host"))?;

    // The browser's Origin and Referer describe this node. Forwarded, they
    // would trip the peer's cross-origin guard whenever the dashboard was
    // opened by IP address. This node already made that check on the way in.
    let mut request = ctx
        .cluster
        .client()
        .request(reqwest_method(&req.method), upstream_url(&base, &path, &req.raw_query)?)
        .headers(forwardable(&req.headers, &["origin", "referer"]));
    if !req.body.is_empty() {
        request = request.body(req.body.clone());
    }
    let upstream = request
        .send()
        .await
        .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "peer unavailable"))?;

    let status =
        StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    if status == StatusCode::OK
        && req.method == Method::POST
        && path.starts_with("api/cameras/")
        && path.ends_with("/timelapse/start")
    {
        return rebase_timelapse(&ctx, upstream).await;
    }
    let headers = forwardable(upstream.headers(), &[]);
    let mut response =
        Response::new(Body::from_stream(upstream.bytes_stream().map_err(std::io::Error::other)));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    Ok(response)
}

/// A peer's answer to "start a timelapse" was written for that peer's own
/// dashboard. Point its owner at the route this dashboard reaches it by,
/// which may be this very node; otherwise the next action would address the
/// owner as an unknown peer.
async fn rebase_timelapse(ctx: &AppContext, upstream: reqwest::Response) -> HandlerResult {
    let unresolved = || {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "Timelapse may have started, but its storage owner could not be resolved. \
             Check the storage node before retrying.",
        )
    };
    let data: Value = upstream.json().await.map_err(|_| unresolved())?;
    let mut info = conform("TimelapseInfo", &data).ok_or_else(unresolved)?;
    let host = info["host"].as_str().unwrap_or("").trim().to_string();
    if host.is_empty() || info["id"].as_i64().unwrap_or(0) < 1 {
        return Err(unresolved());
    }
    let (owner, prefix) = ctx.cluster.media_owner_reference(&host);
    info["host"] = owner.into();
    info["proxy_prefix"] = prefix.ok_or_else(unresolved)?.into();
    Ok(reply(&info))
}

// -- the management relay ------------------------------------------------------

/// Call one allow-listed management endpoint on a peer.
async fn relay(
    ctx: &AppContext,
    req: &Req,
    method: reqwest::Method,
    path: &str,
    query: &[(&str, String)],
) -> Result<Value, ApiError> {
    let node_key = req.param("node_key");
    let base = match ctx.cluster.peer_base(node_key) {
        Some(base) => base,
        None => {
            ctx.cluster.peers().await;
            ctx.cluster.peer_base(node_key).ok_or_else(|| ApiError::not_found("unknown node"))?
        }
    };
    let response = ctx
        .cluster
        .client()
        .request(method, format!("{base}{path}"))
        .query(query)
        .headers(forwardable(&req.headers, &[]))
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "peer unreachable"))?;
    if response.status().as_u16() >= 400 {
        // A peer's error body can contain credentials, endpoint URLs or a
        // proxy's page. Keep the status; do not reflect the text.
        let status =
            StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        return Err(ApiError::new(status, "peer rejected the request"));
    }
    response
        .json()
        .await
        .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "peer returned invalid JSON"))
}

fn is_local(req: &Req) -> bool {
    req.param("node_key") == "local"
}

/// Run one of this node's own (blocking) handlers.
async fn locally(
    ctx: Arc<AppContext>,
    req: Req,
    handler: fn(&AppContext, &Req) -> HandlerResult,
) -> HandlerResult {
    tokio::task::spawn_blocking(move || handler(&ctx, &req)).await.map_err(ApiError::internal)?
}

fn shaped(model: &str, data: &Value, what: &str) -> Result<Value, ApiError> {
    conform(model, data).ok_or_else(|| {
        ApiError::new(StatusCode::BAD_GATEWAY, format!("peer returned invalid {what}"))
    })
}

pub async fn capabilities(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let problems = Problems::new();
    let probe = Fields::query(&req, &problems).bool_or("probe", false);
    problems.finish()?;
    if is_local(&req) {
        return locally(ctx, req, node_v1::capabilities).await;
    }
    let query: Vec<(&str, String)> =
        if probe { vec![("probe", "true".to_string())] } else { Vec::new() };
    let data = relay(&ctx, &req, reqwest::Method::GET, "/api/v1/node/capabilities", &query).await?;
    Ok(reply(&shaped("NodeCapabilitiesInfo", &data, "capabilities")?))
}

pub async fn health(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    if is_local(&req) {
        return locally(ctx, req, node_v1::health).await;
    }
    let data = relay(&ctx, &req, reqwest::Method::GET, "/api/v1/node/health", &[]).await?;
    Ok(reply(&shaped("NodeHealthInfo", &data, "health")?))
}

pub async fn audit(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    principal::require(&req, Role::Admin)?;
    let problems = Problems::new();
    let query = Fields::query(&req, &problems);
    let limit = query.int_or("limit", 100, int().ge(1).le(500));
    let offset = query.int_or("offset", 0, int().ge(0));
    problems.finish()?;
    if is_local(&req) {
        return locally(ctx, req, node_v1::audit).await;
    }
    let query = [("limit", limit.to_string()), ("offset", offset.to_string())];
    let data = relay(&ctx, &req, reqwest::Method::GET, "/api/v1/node/audit", &query).await?;
    let invalid = || ApiError::new(StatusCode::BAD_GATEWAY, "peer returned invalid audit events");
    let events: Vec<Value> = data
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .map(|event| conform("AuditEventInfo", event))
        .collect::<Option<_>>()
        .ok_or_else(invalid)?;
    Ok(reply(&events))
}

fn record(
    ctx: &AppContext,
    who: &Principal,
    target: &str,
    result: &str,
    detail: &str,
    metadata: Value,
) {
    let entry = NewAudit {
        actor: &who.actor,
        source: who.source,
        action: "fleet.node.reload",
        target,
        result,
        detail: Some(detail),
        metadata,
    };
    if let Err(err) = ctx.store.add_audit_event(&entry) {
        tracing::warn!("could not write audit event fleet.node.reload: {err}");
    }
}

/// Reload a peer's capture workers. Audited here, on the node the request
/// came through, as well as on the peer that acts on it.
pub async fn reload(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let who = principal::require(&req, Role::Admin)?;
    if is_local(&req) {
        return locally(ctx, req, node_v1::reload).await;
    }
    let node_key = req.param("node_key").to_string();
    let outcome =
        match relay(&ctx, &req, reqwest::Method::POST, "/api/v1/node/actions/reload", &[]).await {
            Ok(data) => shaped("NodeActionResponse", &data, "response"),
            Err(error) => Err(error),
        };
    match outcome {
        Ok(response) => {
            record(
                &ctx,
                &who,
                &node_key,
                response["result"].as_str().unwrap_or(""),
                response["detail"].as_str().unwrap_or(""),
                json!({ "remote_action": response["action"] }),
            );
            Ok(reply(&response))
        }
        Err(error) => {
            if let ApiError::Http(http) = &error {
                let detail = http.detail.as_str().unwrap_or("").to_string();
                record(
                    &ctx,
                    &who,
                    &node_key,
                    "failure",
                    &detail,
                    json!({ "status_code": http.status.as_u16() }),
                );
            }
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refusal(path: &str) -> Option<(u16, String)> {
        match validate_proxy_path(path) {
            Ok(()) => None,
            Err(ApiError::Http(error)) => {
                Some((error.status.as_u16(), error.detail.as_str().unwrap().to_string()))
            }
            Err(other) => panic!("{other:?}"),
        }
    }

    #[test]
    fn ordinary_paths_pass_including_device_ids() {
        for path in [
            "api/cameras",
            "stream//dev/video0.mjpg",
            "media/5/file",
            "api/cameras//dev/video0/restart",
        ] {
            assert_eq!(refusal(path), None, "{path}");
        }
    }

    #[test]
    fn management_and_chained_endpoints_are_refused() {
        let management = Some((403, "management API cannot use generic proxy".to_string()));
        assert_eq!(refusal("api/v1/node/audit"), management);
        assert_eq!(refusal("api/v1"), management);
        assert_eq!(refusal("/api//v1/node/audit"), management);
        // Encoded slashes are decoded by the peer; check what it will see.
        assert_eq!(refusal("api%2Fv1%2Fnode/audit"), management);
        let chained = Some((403, "endpoint cannot use generic proxy".to_string()));
        assert_eq!(refusal("mcp"), chained);
        assert_eq!(refusal("proxy/store/api/system"), chained);
        assert_eq!(refusal("//mcp/x"), chained);
        assert_eq!(refusal("api/v10/x"), None);
    }

    #[test]
    fn paths_that_could_change_meaning_downstream_are_invalid() {
        let invalid = Some((400, "invalid proxy path".to_string()));
        for path in [
            "x/../api/v1/node/audit",
            "x/%2e%2e/api/system",
            "./api",
            "a\\b",
            "a%25b",
            "a?b",
            "a#b",
            "a\u{1}b",
            "a%00b",
        ] {
            assert_eq!(refusal(path), invalid, "{path:?}");
        }
    }

    #[test]
    fn identity_and_hop_headers_are_never_forwarded() {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("host", "hub:8088"),
            ("tailscale-user-login", "viewer@example.com"),
            ("tailscale-app-capabilities", "{}"),
            ("content-length", "5"),
            ("origin", "http://10.0.0.2:8088"),
            ("accept", "application/json"),
            ("range", "bytes=0-15"),
        ] {
            headers.insert(name, value.parse().unwrap());
        }
        let proxied = forwardable(&headers, &["origin", "referer"]);
        let names: Vec<&str> = proxied.keys().map(|name| name.as_str()).collect();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"accept") && names.contains(&"range"));
        // The management relay keeps Origin; the peer applies its own check.
        assert!(forwardable(&headers, &[]).contains_key("origin"));
    }

    #[test]
    fn upstream_urls_keep_the_query_and_double_slashes() {
        let url =
            upstream_url("http://10.0.0.5:8088", "stream//dev/video0.mjpg", "fps=5&w=320").unwrap();
        assert_eq!(url.as_str(), "http://10.0.0.5:8088/stream//dev/video0.mjpg?fps=5&w=320");
        let bare = upstream_url("https://cam.ts.net:8443", "api/cameras", "").unwrap();
        assert_eq!(bare.as_str(), "https://cam.ts.net:8443/api/cameras");
    }
}
