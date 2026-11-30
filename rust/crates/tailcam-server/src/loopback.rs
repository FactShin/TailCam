//! Requests this server makes to itself, without a socket.
//!
//! The MCP tools are written against TailCam's HTTP API. When they run inside
//! the server (`POST /mcp`) each of their requests is handed straight to the
//! server's own dispatch: the same host and origin check, the same router,
//! the same handlers. It arrives as a loopback peer with a local `Host` and
//! no Tailscale identity headers, so the principal parser sees the local
//! admin, exactly as the Python server's in-process transport was seen. The
//! node therefore does whatever is asked of it, and the MCP layer's own role
//! check is the only one there is; see `tailcam_mcp::server`.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use axum::body::Body;
use http::header::{ACCEPT, CONTENT_TYPE, HOST};
use http::Request;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::Value;
use tailcam_mcp::client::{Backend, BackendError, BackendResponse};

use crate::api::Response;
use crate::router::BoxFuture;

/// The server's request handling as a function. `App::new` installs it on the
/// context, because handlers are given the context and not the app that owns
/// the route table.
pub type Dispatch = Arc<dyn Fn(SocketAddr, Request<Body>) -> BoxFuture<Response> + Send + Sync>;

/// The peer an in-process request comes from. Loopback is what matters; the
/// port is the one the Python server's in-process transport reported.
const PEER: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 123);

/// The `Host` of an in-process request. It must be loopback: the anti
/// DNS-rebinding guard only lets localhost, IP-literal and `*.ts.net` hosts
/// through, and the principal parser only treats a local host as the local
/// admin.
const LOOPBACK_HOST: &str = "127.0.0.1";

/// An in-process answer is held in memory whole, so it is bounded. Every
/// route the tools call answers with a JSON document far smaller than this.
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// Query text: everything escaped but the unreserved characters.
const QUERY: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

fn encode(text: &str) -> String {
    utf8_percent_encode(text, QUERY).to_string()
}

/// The request target for a path that is already escaped and query pairs
/// that are not.
fn target(path: &str, query: &[(String, String)]) -> String {
    if query.is_empty() {
        return path.to_string();
    }
    let pairs: Vec<String> =
        query.iter().map(|(name, value)| format!("{}={}", encode(name), encode(value))).collect();
    format!("{path}?{}", pairs.join("&"))
}

fn request(
    method: &str,
    path: &str,
    query: &[(String, String)],
    body: Option<&Value>,
) -> Result<Request<Body>, BackendError> {
    let failed = |err: &dyn std::fmt::Display| BackendError::Other(err.to_string());
    let mut builder = Request::builder()
        .method(method)
        .uri(target(path, query))
        .header(HOST, LOOPBACK_HOST)
        .header(ACCEPT, "*/*");
    let payload = match body {
        Some(body) => {
            builder = builder.header(CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(body).map_err(|err| failed(&err))?)
        }
        None => Body::empty(),
    };
    builder.body(payload).map_err(|err| failed(&err))
}

/// Carries the MCP tools' API requests into this server's own dispatch.
pub struct InProcess {
    dispatch: Dispatch,
}

impl InProcess {
    pub fn new(dispatch: Dispatch) -> Self {
        Self { dispatch }
    }
}

impl Backend for InProcess {
    fn call<'a>(
        &'a self,
        method: &'a str,
        path: &'a str,
        query: &'a [(String, String)],
        body: Option<&'a Value>,
    ) -> tailcam_mcp::BoxFuture<'a, Result<BackendResponse, BackendError>> {
        Box::pin(async move {
            let request = request(method, path, query, body)?;
            let (parts, body) = (self.dispatch)(PEER, request).await.into_parts();
            let body = axum::body::to_bytes(body, MAX_RESPONSE_BYTES)
                .await
                .map_err(|err| BackendError::Other(err.to_string()))?;
            Ok(BackendResponse { status: parts.status.as_u16(), headers: parts.headers, body })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect()
    }

    #[test]
    fn the_target_keeps_the_path_and_escapes_the_query() {
        assert_eq!(target("/api/cameras//dev/video0", &[]), "/api/cameras//dev/video0");
        assert_eq!(
            target("/api/events", &pairs(&[("limit", "25"), ("camera_id", "/dev/video 0&x=1+2")])),
            "/api/events?limit=25&camera_id=%2Fdev%2Fvideo%200%26x%3D1%2B2"
        );
        // What was escaped reads back as what was sent.
        let query = target("/x", &pairs(&[("scope", "a b&c=d+é")]));
        assert_eq!(
            crate::parse_query(query.split_once('?').unwrap().1),
            pairs(&[("scope", "a b&c=d+é")])
        );
    }

    #[test]
    fn a_request_is_a_loopback_one_with_no_identity() {
        let built = request("POST", "/api/cameras/c/snapshot", &[], None).unwrap();
        assert_eq!(built.method(), "POST");
        assert_eq!(built.uri().path(), "/api/cameras/c/snapshot");
        assert_eq!(built.headers()["host"], "127.0.0.1");
        assert!(!built.headers().contains_key("content-type"));
        assert!(built.headers().keys().all(|name| !name.as_str().starts_with("tailscale-")));
        assert!(!built.headers().contains_key("origin"));
        assert!(PEER.ip().is_loopback());
        // The host and origin check lets it through, mutating or not.
        assert_eq!(crate::security::check(built.method(), built.headers()), None);

        let with_body =
            request("PATCH", "/api/cameras/c", &[], Some(&serde_json::json!({"name": "x"})))
                .unwrap();
        assert_eq!(with_body.headers()["content-type"], "application/json");
    }

    #[test]
    fn a_target_that_is_not_a_request_path_is_refused_not_sent() {
        assert!(request("GET", "/api/x y", &[], None).is_err());
        assert!(request("GE T", "/api/x", &[], None).is_err());
    }
}
