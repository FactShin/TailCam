//! Request and response types shared by every handler.
//!
//! The wire behaviour here is the FastAPI behaviour the dashboard, the browser
//! extension and peer nodes already depend on: error bodies carry `detail`,
//! JSON is compact, and a handler error never leaks more than its message.

use std::net::IpAddr;

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue, CONTENT_TYPE};
use http::{HeaderMap, Method, StatusCode};
use serde::Serialize;
use serde_json::{json, Value};
use tailcam_core::node::RoleDisabledError;

use crate::validate::Problem;

pub type Response = axum::response::Response;
pub type HandlerResult = Result<Response, ApiError>;

/// One parsed request. The body is fully read before a handler runs.
pub struct Req {
    pub method: Method,
    /// Percent-decoded once, as the Python server's router sees it.
    pub path: String,
    pub params: Vec<(String, String)>,
    pub query: Vec<(String, String)>,
    /// The query string exactly as it arrived, for forwarding.
    pub raw_query: String,
    pub headers: HeaderMap,
    /// The socket peer. Never taken from a forwarding header.
    pub peer: Option<IpAddr>,
    pub body: Bytes,
}

impl Req {
    /// A path parameter the route pattern guarantees is present.
    pub fn param(&self, name: &str) -> &str {
        self.params
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .unwrap_or("")
    }

    /// A header value decoded as Latin-1, as the Python server reads headers.
    pub fn header(&self, name: &str) -> Option<String> {
        self.headers.get(name).map(|value| value.as_bytes().iter().map(|&b| b as char).collect())
    }

    /// A query parameter. When repeated, the last value wins, as in the
    /// Python server.
    pub fn query(&self, name: &str) -> Option<&str> {
        self.query.iter().rev().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }
}

/// An error answered as `{"detail": ...}` with optional `code` and `role`.
#[derive(Debug)]
pub struct HttpError {
    pub status: StatusCode,
    pub detail: Value,
    pub code: Option<String>,
    pub role: Option<String>,
    pub headers: Vec<(HeaderName, HeaderValue)>,
}

/// Everything a handler can fail with, and how each is rendered.
#[derive(Debug)]
pub enum ApiError {
    Http(Box<HttpError>),
    /// A status and a complete JSON body, passed on as they are.
    Raw(StatusCode, Value),
    /// 422 with one entry per invalid field.
    Validation(Vec<Problem>),
    /// A bug or an unexpected failure: logged, and answered without detail.
    Internal(String),
}

impl ApiError {
    pub fn new(status: StatusCode, detail: impl Into<String>) -> Self {
        Self::Http(Box::new(HttpError {
            status,
            detail: Value::String(detail.into()),
            code: None,
            role: None,
            headers: Vec::new(),
        }))
    }

    pub fn with_code(status: StatusCode, detail: impl Into<String>, code: &str) -> Self {
        Self::coded(status, detail, code, None)
    }

    fn coded(
        status: StatusCode,
        detail: impl Into<String>,
        code: &str,
        role: Option<String>,
    ) -> Self {
        Self::Http(Box::new(HttpError {
            status,
            detail: Value::String(detail.into()),
            code: Some(code.to_string()),
            role,
            headers: Vec::new(),
        }))
    }

    /// Add a response header to an HTTP error.
    pub fn header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        if let Self::Http(error) = &mut self {
            error.headers.push((name, value));
        }
        self
    }

    pub fn not_found(detail: &str) -> Self {
        Self::new(StatusCode::NOT_FOUND, detail)
    }

    pub fn forbidden(detail: &str) -> Self {
        Self::new(StatusCode::FORBIDDEN, detail)
    }

    pub fn bad_request(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, detail)
    }

    pub fn conflict(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, detail)
    }

    pub fn unavailable(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, detail)
    }

    /// A route this build does not serve yet. Never `role_disabled`: that
    /// would tell a peer the node was configured without the workload.
    pub fn not_implemented(what: &str) -> Self {
        Self::with_code(
            StatusCode::NOT_IMPLEMENTED,
            format!("{what} is not available in this TailCam {} build yet", tailcam_core::VERSION),
            "not_implemented",
        )
    }

    pub fn internal(message: impl std::fmt::Display) -> Self {
        Self::Internal(message.to_string())
    }

    pub fn into_response(self) -> Response {
        match self {
            Self::Http(error) => {
                let HttpError { status, detail, code, role, headers } = *error;
                let mut body = serde_json::Map::new();
                body.insert("detail".to_string(), detail);
                if let Some(code) = code {
                    body.insert("code".to_string(), Value::String(code));
                }
                if let Some(role) = role {
                    body.insert("role".to_string(), Value::String(role));
                }
                let mut response = json_status(status, &Value::Object(body));
                for (name, value) in headers {
                    response.headers_mut().insert(name, value);
                }
                response
            }
            Self::Raw(status, body) => json_status(status, &body),
            Self::Validation(problems) => {
                json_status(StatusCode::UNPROCESSABLE_ENTITY, &json!({ "detail": problems }))
            }
            Self::Internal(message) => {
                tracing::error!("request failed: {message}");
                text(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
            }
        }
    }
}

/// 503, never 409: 409 means "already recording" to capture clients, and a
/// disabled destination must be rejected, not adopted as a running session.
impl From<RoleDisabledError> for ApiError {
    fn from(err: RoleDisabledError) -> Self {
        Self::coded(
            StatusCode::SERVICE_UNAVAILABLE,
            err.to_string(),
            "role_disabled",
            Some(err.role),
        )
    }
}

impl From<tailcam_store::StoreError> for ApiError {
    fn from(err: tailcam_store::StoreError) -> Self {
        Self::Internal(err.to_string())
    }
}

impl From<Vec<Problem>> for ApiError {
    fn from(problems: Vec<Problem>) -> Self {
        Self::Validation(problems)
    }
}

/// 200 with a JSON body.
pub fn json<T: Serialize>(value: &T) -> Response {
    json_status(StatusCode::OK, value)
}

pub fn json_status<T: Serialize>(status: StatusCode, value: &T) -> Response {
    match serde_json::to_vec(value) {
        Ok(body) => bytes(status, "application/json", body),
        // A NaN or other unrepresentable value: the Python server answers 500
        // here rather than emitting invalid JSON.
        Err(err) => {
            ApiError::Internal(format!("response is not valid JSON: {err}")).into_response()
        }
    }
}

pub fn text(status: StatusCode, body: &str) -> Response {
    bytes(status, "text/plain; charset=utf-8", body.as_bytes().to_vec())
}

pub fn bytes(status: StatusCode, content_type: &str, body: impl Into<Bytes>) -> Response {
    let mut response = Response::new(axum::body::Body::from(body.into()));
    *response.status_mut() = status;
    if let Ok(value) = HeaderValue::from_str(content_type) {
        response.headers_mut().insert(CONTENT_TYPE, value);
    }
    response
}

pub fn redirect(status: StatusCode, location: &str) -> Response {
    let mut response = Response::new(axum::body::Body::empty());
    *response.status_mut() = status;
    if let Ok(value) = HeaderValue::from_str(location) {
        response.headers_mut().insert(http::header::LOCATION, value);
    }
    response
}

/// `{"ok": true}`, the body of every action that returns nothing else.
pub fn ok() -> Response {
    json(&json!({ "ok": true }))
}
