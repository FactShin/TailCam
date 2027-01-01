//! The TailCam HTTP server.
//!
//! One function, [`handle`], sees every request: it applies the security
//! checks, finds the route, reads the body, runs the handler, and stamps the
//! security headers on whatever comes back.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::ConnectInfo;
use futures_util::FutureExt;
use http::header::{HeaderValue, ALLOW};
use http::{Method, Request, StatusCode};
use percent_encoding::percent_decode_str;

pub mod ai;
pub mod alerts;
pub mod api;
pub mod capture;
pub mod context;
pub mod contract;
pub mod files;
pub mod health;
mod homeassistant;
mod homekit;
pub mod loopback;
pub mod monitor;
pub mod motion;
pub mod people;
pub mod principal;
pub mod readiness;
pub mod remote_feed;
pub mod router;
pub mod routes;
pub mod security;
pub mod spa;
mod timelapse_analysis;
mod training;
pub mod validate;
pub mod watch;

use crate::api::{ApiError, Req, Response};
use crate::context::AppContext;
use crate::router::{Matched, Router};

/// Largest request body accepted. The Python server had no limit at all; the
/// largest legitimate bodies are transfer chunks and uploaded images.
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

pub struct App {
    pub ctx: Arc<AppContext>,
    router: Router,
}

impl App {
    pub fn new(ctx: Arc<AppContext>) -> Arc<Self> {
        let app = Arc::new(Self { ctx, router: routes::table() });
        // Give the context a way back into `dispatch` (see `loopback`). Weak:
        // the app owns the context, so the context must not own the app.
        let weak = Arc::downgrade(&app);
        let dispatch: loopback::Dispatch = Arc::new(move |peer, request| {
            let app = weak.upgrade();
            Box::pin(async move {
                match app {
                    Some(app) => dispatch(&app, peer, request).await,
                    None => ApiError::unavailable("TailCam is shutting down").into_response(),
                }
            })
        });
        let _ = app.ctx.dispatch.set(dispatch);
        app
    }
}

/// Split a raw query string the way Python's `parse_qsl` does with
/// `keep_blank_values=True`.
pub fn parse_query(raw: &str) -> Vec<(String, String)> {
    let decode =
        |part: &str| percent_decode_str(&part.replace('+', " ")).decode_utf8_lossy().into_owned();
    raw.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (decode(key), decode(value)),
            None => (decode(pair), String::new()),
        })
        .collect()
}

async fn dispatch(app: &App, peer: SocketAddr, request: Request<Body>) -> Response {
    let (parts, body) = request.into_parts();
    if let Some(refusal) = security::check(&parts.method, &parts.headers) {
        return ApiError::forbidden(refusal).into_response();
    }
    // Decoded once, before matching: "%2F" in a camera id is a slash.
    let path = percent_decode_str(parts.uri.path()).decode_utf8_lossy().into_owned();
    let (handler, params) = match app.router.find(&parts.method, &path) {
        Matched::Handler(handler, params) => (handler.clone(), params),
        Matched::MethodNotAllowed(methods) => {
            let mut allow: Vec<&str> = methods.iter().map(Method::as_str).collect();
            if methods.contains(&Method::GET) {
                allow.push("HEAD");
            }
            allow.sort_unstable();
            let mut response =
                ApiError::new(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed").into_response();
            if let Ok(value) = HeaderValue::from_str(&allow.join(", ")) {
                response.headers_mut().insert(ALLOW, value);
            }
            return response;
        }
        Matched::NotFound => return ApiError::not_found("Not Found").into_response(),
    };
    let body = match axum::body::to_bytes(body, MAX_BODY_BYTES).await {
        Ok(body) => body,
        Err(_) => {
            return ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large")
                .into_response()
        }
    };
    let req = Req {
        method: parts.method,
        path,
        params,
        query: parse_query(parts.uri.query().unwrap_or("")),
        raw_query: parts.uri.query().unwrap_or("").to_string(),
        headers: parts.headers,
        peer: Some(peer.ip()),
        body,
    };
    // A panic in a handler is a bug, but it must cost one response, not the
    // connection or the process.
    match std::panic::AssertUnwindSafe(handler(app.ctx.clone(), req)).catch_unwind().await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => error.into_response(),
        Err(_) => ApiError::internal("handler panicked").into_response(),
    }
}

pub async fn handle(app: Arc<App>, peer: SocketAddr, request: Request<Body>) -> Response {
    let method = request.method().clone();
    let target = request.uri().path().to_string();
    let mut response = dispatch(&app, peer, request).await;
    security::apply_headers(response.headers_mut());
    tracing::debug!("{} \"{method} {target}\" {}", peer, response.status().as_u16());
    response
}

/// Serve until `shutdown` resolves, then finish in-flight requests.
pub async fn serve(
    app: Arc<App>,
    listener: tokio::net::TcpListener,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let service = axum::Router::new().fallback(
        move |ConnectInfo(peer): ConnectInfo<SocketAddr>, request: Request<Body>| {
            let app = app.clone();
            async move { handle(app, peer, request).await }
        },
    );
    axum::serve(listener, service.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_strings_parse_like_python() {
        assert_eq!(
            parse_query("scope=local&name=a+b%2Fc&blank=&flag&&x=1&x=2"),
            vec![
                ("scope".to_string(), "local".to_string()),
                ("name".to_string(), "a b/c".to_string()),
                ("blank".to_string(), String::new()),
                ("flag".to_string(), String::new()),
                ("x".to_string(), "1".to_string()),
                ("x".to_string(), "2".to_string()),
            ]
        );
        assert!(parse_query("").is_empty());
    }
}
