//! Typed async TailCam API client used by every MCP tool.
//!
//! The client wraps TailCam's stable REST and v1 management APIs. What
//! carries a request is a [`Backend`], and there are two:
//!
//! - [`HttpBackend`]: talk to a running node over HTTP (stdio mode,
//!   `TAILCAM_URL` or `http://127.0.0.1:8088`).
//! - the web server's own in-process backend (the mounted `/mcp` endpoint):
//!   no socket, the request goes straight into the server's dispatch.
//!
//! All non-2xx responses and transport failures are normalized into
//! [`McpError`] so tools never see a raw transport error.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use http::HeaderMap;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use regex::Regex;
use serde_json::{json, Value};

use crate::errors::{self, McpError};
use crate::{py, BoxFuture};

/// Default node URL for local stdio when TAILCAM_URL is unset.
pub const DEFAULT_URL: &str = "http://127.0.0.1:8088";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// What a backend answered: any status, the headers, the whole body.
#[derive(Debug, Clone)]
pub struct BackendResponse {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Bytes,
}

/// Why no answer came back at all.
#[derive(Debug, Clone, PartialEq)]
pub enum BackendError {
    /// Nothing is listening.
    Connect,
    Timeout,
    Other(String),
}

/// Carries one API request to a TailCam node and brings back the answer.
///
/// `path` is already percent-encoded; `query` is not.
pub trait Backend: Send + Sync {
    fn call<'a>(
        &'a self,
        method: &'a str,
        path: &'a str,
        query: &'a [(String, String)],
        body: Option<&'a Value>,
    ) -> BoxFuture<'a, Result<BackendResponse, BackendError>>;
}

/// A running node, reached over HTTP.
pub struct HttpBackend {
    client: reqwest::Client,
    base_url: String,
}

impl HttpBackend {
    pub fn new(base_url: &str) -> Self {
        // Redirects are not followed: a 3xx is reported as the unexpected
        // status it is, as the Python client reported it.
        let client = reqwest::Client::builder()
            .timeout(DEFAULT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self { client, base_url: base_url.trim_end_matches('/').to_string() }
    }
}

impl Backend for HttpBackend {
    fn call<'a>(
        &'a self,
        method: &'a str,
        path: &'a str,
        query: &'a [(String, String)],
        body: Option<&'a Value>,
    ) -> BoxFuture<'a, Result<BackendResponse, BackendError>> {
        Box::pin(async move {
            let method = reqwest::Method::from_bytes(method.as_bytes())
                .map_err(|err| BackendError::Other(err.to_string()))?;
            let mut request = self.client.request(method, format!("{}{path}", self.base_url));
            if !query.is_empty() {
                request = request.query(query);
            }
            if let Some(body) = body {
                request = request.json(body);
            }
            let failed = |err: reqwest::Error| {
                // A connect that times out is a timeout, as it was for httpx.
                if err.is_timeout() {
                    BackendError::Timeout
                } else if err.is_connect() {
                    BackendError::Connect
                } else {
                    BackendError::Other(err.to_string())
                }
            };
            let response = request.send().await.map_err(failed)?;
            let status = response.status().as_u16();
            let headers = response.headers().clone();
            let body = response.bytes().await.map_err(failed)?;
            Ok(BackendResponse { status, headers, body })
        })
    }
}

/// Everything but the characters `urllib.parse.quote` never escapes.
const QUOTE: &AsciiSet = &NON_ALPHANUMERIC.remove(b'_').remove(b'.').remove(b'-').remove(b'~');
/// The same, keeping slashes: `quote(value, safe="/")`.
const QUOTE_PATH: &AsciiSet = &QUOTE.remove(b'/');

fn quote(value: &str) -> String {
    utf8_percent_encode(value, QUOTE).to_string()
}

/// A camera id as a path. Returns the escaped id, or refuses it.
pub(crate) fn cam_path(camera_id: &str) -> Result<String, McpError> {
    // Camera ids can be path-like (e.g. `/dev/video0`); the routes use a
    // `:path` converter, so keep slashes literal and only escape the rest.
    //
    // Security: the in-process transport calls back into the app as trusted
    // loopback-admin, and the path is normalized by RFC 3986 dot-segment
    // removal before it is sent (see `normalize_path`; an HTTP client does
    // the same when it joins a path to a base URL). A camera id like
    // `../v1/node/audit` would collapse to an admin endpoint and bypass the
    // MCP role gate. Reject traversal segments outright; no legitimate camera
    // id contains a `.` or `..` path segment.
    if camera_id.split('/').any(|segment| segment == "." || segment == "..") {
        return Err(McpError::new(errors::CAMERA_UNKNOWN, "invalid camera id").status(404));
    }
    Ok(utf8_percent_encode(camera_id, QUOTE_PATH).to_string())
}

fn is_proxy_prefix(prefix: &str) -> bool {
    static PATTERN: OnceLock<Option<Regex>> = OnceLock::new();
    // The pattern is a constant. Were it ever not to compile, nothing would
    // be accepted. `$` is the end of the text only: Python's also matched
    // before a final newline, which its HTTP library then refused.
    PATTERN
        .get_or_init(|| Regex::new(r"^/proxy/[A-Za-z0-9._~:-]+$").ok())
        .as_ref()
        .is_some_and(|pattern| pattern.is_match(prefix))
}

/// Validate a camera's `proxy_prefix` before splicing it into a path.
///
/// The prefix comes from API responses; only the exact `/proxy/{key}` shape
/// the node emits is accepted so a malformed value can't rewrite the request
/// path (same reasoning as the traversal guard above).
pub(crate) fn proxy(prefix: &str) -> Result<&str, McpError> {
    if prefix.is_empty() {
        return Ok("");
    }
    if !is_proxy_prefix(prefix) {
        return Err(McpError::new(
            errors::INVALID_RESPONSE,
            format!("invalid proxy prefix {}", py::repr_str(prefix)),
        ));
    }
    Ok(prefix)
}

/// Drop `.` and `..` segments from a path, the way the Python client's HTTP
/// library did before sending it (and the way [`HttpBackend`]'s URL parser
/// does). Done here so both backends are handed the same path, and so the
/// guards above mean the same thing whichever one carries the request.
pub(crate) fn normalize_path(path: &str) -> String {
    if !path.split('/').any(|segment| segment == "." || segment == "..") {
        return path.to_string();
    }
    let mut output: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "." => {}
            ".." => {
                // Never above the root: the leading empty segment stays.
                if !(output.is_empty() || output == [""]) {
                    output.pop();
                }
            }
            other => output.push(other),
        }
    }
    output.join("/")
}

/// One query value as the Python client's HTTP library wrote it.
fn query_text(value: &Value) -> String {
    match value {
        Value::Bool(true) => "true".to_string(),
        Value::Bool(false) => "false".to_string(),
        Value::Null => String::new(),
        other => py::str_of(other),
    }
}

/// Query pairs for a request: parameters that are `None` are left out, and a
/// list sends one pair per item.
fn clean(params: &[(&str, &Value)]) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for (name, value) in params {
        match value {
            Value::Null => {}
            Value::Array(items) => {
                pairs.extend(items.iter().map(|item| (name.to_string(), query_text(item))));
            }
            other => pairs.push((name.to_string(), query_text(other))),
        }
    }
    pairs
}

/// Thin, error-normalizing wrapper over the TailCam HTTP API.
#[derive(Clone)]
pub struct TailcamClient {
    backend: Arc<dyn Backend>,
}

impl TailcamClient {
    pub fn new(backend: Arc<dyn Backend>) -> Self {
        Self { backend }
    }

    /// A client for a running node at `base_url`.
    pub fn for_url(base_url: &str) -> Self {
        Self::new(Arc::new(HttpBackend::new(base_url)))
    }

    // -- core request ------------------------------------------------------
    pub async fn request(
        &self,
        method: &str,
        path: &str,
        params: &[(&str, &Value)],
        body: Option<&Value>,
    ) -> Result<Value, McpError> {
        let query = clean(params);
        let response =
            self.backend.call(method, &normalize_path(path), &query, body).await.map_err(
                |err| match err {
                    BackendError::Connect => McpError::new(
                        errors::NOT_RUNNING,
                        "TailCam node is not reachable; is it running?",
                    ),
                    BackendError::Timeout => {
                        McpError::new(errors::TIMEOUT, "TailCam request timed out")
                    }
                    BackendError::Other(reason) => McpError::new(
                        errors::INVALID_RESPONSE,
                        format!("TailCam request failed: {reason}"),
                    ),
                },
            )?;

        if (200..300).contains(&response.status) {
            if response.body.is_empty() {
                return Ok(Value::Null);
            }
            return serde_json::from_slice(&response.body).map_err(|_| {
                McpError::new(errors::INVALID_RESPONSE, "TailCam returned a non-JSON response")
            });
        }
        Err(status_error(&response, path))
    }

    pub async fn get(&self, path: &str, params: &[(&str, &Value)]) -> Result<Value, McpError> {
        self.request("GET", path, params, None).await
    }

    pub async fn post(&self, path: &str, body: Option<&Value>) -> Result<Value, McpError> {
        self.request("POST", path, &[], body).await
    }

    pub async fn patch(&self, path: &str, body: Option<&Value>) -> Result<Value, McpError> {
        self.request("PATCH", path, &[], body).await
    }

    pub async fn delete(&self, path: &str) -> Result<Value, McpError> {
        self.request("DELETE", path, &[], None).await
    }

    // -- system / fleet ----------------------------------------------------
    pub async fn system(&self) -> Result<Value, McpError> {
        self.get("/api/system", &[]).await
    }

    pub async fn hosts(&self) -> Result<Value, McpError> {
        self.get("/api/hosts", &[]).await
    }

    pub async fn update_info(&self) -> Result<Value, McpError> {
        self.get("/api/update", &[]).await
    }

    pub async fn node_health(&self, node_key: &str) -> Result<Value, McpError> {
        self.get(&format!("/api/v1/fleet/nodes/{}/health", quote(node_key)), &[]).await
    }

    pub async fn node_capabilities(&self, node_key: &str) -> Result<Value, McpError> {
        self.get(&format!("/api/v1/fleet/nodes/{}/capabilities", quote(node_key)), &[]).await
    }

    pub async fn node_audit(
        &self,
        node_key: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Value, McpError> {
        self.get(
            &format!("/api/v1/fleet/nodes/{}/audit", quote(node_key)),
            &[("limit", &json!(limit)), ("offset", &json!(offset))],
        )
        .await
    }

    pub async fn reload_node(&self, node_key: &str) -> Result<Value, McpError> {
        self.post(&format!("/api/v1/fleet/nodes/{}/actions/reload", quote(node_key)), None).await
    }

    // -- cameras -----------------------------------------------------------
    pub async fn cameras(&self, scope: &Value) -> Result<Value, McpError> {
        self.get("/api/cameras", &[("scope", scope)]).await
    }

    pub async fn camera(&self, camera_id: &str, prefix: &str) -> Result<Value, McpError> {
        self.get(&format!("{}/api/cameras/{}", proxy(prefix)?, cam_path(camera_id)?), &[]).await
    }

    pub async fn update_camera(
        &self,
        camera_id: &str,
        body: &Value,
        prefix: &str,
    ) -> Result<Value, McpError> {
        self.patch(&format!("{}/api/cameras/{}", proxy(prefix)?, cam_path(camera_id)?), Some(body))
            .await
    }

    pub async fn restart_camera(&self, camera_id: &str, prefix: &str) -> Result<Value, McpError> {
        self.camera_action(camera_id, prefix, "restart").await
    }

    pub async fn snapshot(&self, camera_id: &str, prefix: &str) -> Result<Value, McpError> {
        self.camera_action(camera_id, prefix, "snapshot").await
    }

    pub async fn start_recording(&self, camera_id: &str, prefix: &str) -> Result<Value, McpError> {
        self.camera_action(camera_id, prefix, "recording/start").await
    }

    pub async fn stop_recording(&self, camera_id: &str, prefix: &str) -> Result<Value, McpError> {
        self.camera_action(camera_id, prefix, "recording/stop").await
    }

    async fn camera_action(
        &self,
        camera_id: &str,
        prefix: &str,
        action: &str,
    ) -> Result<Value, McpError> {
        let path = format!("{}/api/cameras/{}/{action}", proxy(prefix)?, cam_path(camera_id)?);
        self.post(&path, None).await
    }

    // -- events / media ----------------------------------------------------
    pub async fn events(
        &self,
        limit: i64,
        camera_id: &Value,
        scope: &Value,
    ) -> Result<Value, McpError> {
        self.get(
            "/api/events",
            &[
                ("limit", &json!(limit)),
                ("offset", &json!(0)),
                ("camera_id", camera_id),
                ("scope", scope),
            ],
        )
        .await
    }

    pub async fn media(
        &self,
        limit: i64,
        camera_id: &Value,
        media_type: &Value,
        scope: &Value,
    ) -> Result<Value, McpError> {
        self.get(
            "/api/media",
            &[
                ("limit", &json!(limit)),
                ("offset", &json!(0)),
                ("camera_id", camera_id),
                ("media_type", media_type),
                ("scope", scope),
            ],
        )
        .await
    }

    // -- ai / training -----------------------------------------------------
    pub async fn ai(&self) -> Result<Value, McpError> {
        self.get("/api/ai", &[]).await
    }

    pub async fn update_ai(&self, body: &Value) -> Result<Value, McpError> {
        self.post("/api/ai", Some(body)).await
    }

    pub async fn training(&self) -> Result<Value, McpError> {
        self.get("/api/training", &[]).await
    }

    pub async fn update_collection(&self, body: &Value) -> Result<Value, McpError> {
        self.post("/api/training/collection", Some(body)).await
    }

    pub async fn ollama_models(&self) -> Result<Value, McpError> {
        self.get("/api/ai/models", &[]).await
    }

    pub async fn pull_ollama_model(&self, model: &str) -> Result<Value, McpError> {
        self.post("/api/ai/pull", Some(&json!({ "model": model }))).await
    }

    pub async fn load_ollama_model(&self, model: &str) -> Result<Value, McpError> {
        self.post("/api/ai/load", Some(&json!({ "model": model }))).await
    }

    // -- datasets / samples ------------------------------------------------
    pub async fn datasets(&self) -> Result<Value, McpError> {
        self.get("/api/datasets", &[]).await
    }

    pub async fn dataset(&self, dataset_id: i64) -> Result<Value, McpError> {
        self.get(&format!("/api/datasets/{dataset_id}"), &[]).await
    }

    pub async fn create_dataset(&self, body: &Value) -> Result<Value, McpError> {
        self.post("/api/datasets", Some(body)).await
    }

    pub async fn delete_dataset(&self, dataset_id: i64) -> Result<Value, McpError> {
        self.delete(&format!("/api/datasets/{dataset_id}")).await
    }

    pub async fn import_events(&self, dataset_id: i64) -> Result<Value, McpError> {
        self.post(&format!("/api/datasets/{dataset_id}/import-events"), None).await
    }

    pub async fn dataset_samples(
        &self,
        dataset_id: i64,
        label: &Value,
        limit: i64,
        offset: i64,
    ) -> Result<Value, McpError> {
        self.get(
            &format!("/api/datasets/{dataset_id}/samples"),
            &[("label", label), ("limit", &json!(limit)), ("offset", &json!(offset))],
        )
        .await
    }

    pub async fn relabel_sample(&self, sample_id: i64, label: &Value) -> Result<Value, McpError> {
        self.patch(&format!("/api/samples/{sample_id}"), Some(&json!({ "label": label }))).await
    }

    pub async fn delete_sample(&self, sample_id: i64) -> Result<Value, McpError> {
        self.delete(&format!("/api/samples/{sample_id}")).await
    }

    // -- models ------------------------------------------------------------
    pub async fn models(&self) -> Result<Value, McpError> {
        self.get("/api/models", &[]).await
    }

    pub async fn register_model(&self, body: &Value) -> Result<Value, McpError> {
        self.post("/api/models", Some(body)).await
    }

    pub async fn activate_model(&self, model_id: i64) -> Result<Value, McpError> {
        self.post(&format!("/api/models/{model_id}/activate"), None).await
    }

    pub async fn deactivate_model(&self) -> Result<Value, McpError> {
        self.post("/api/models/deactivate", None).await
    }

    pub async fn delete_model(&self, model_id: i64) -> Result<Value, McpError> {
        self.delete(&format!("/api/models/{model_id}")).await
    }

    // -- training runs -----------------------------------------------------
    pub async fn start_run(&self, body: &Value) -> Result<Value, McpError> {
        self.post("/api/training/runs", Some(body)).await
    }

    pub async fn runs(&self) -> Result<Value, McpError> {
        self.get("/api/training/runs", &[]).await
    }

    pub async fn run(&self, run_id: i64) -> Result<Value, McpError> {
        self.get(&format!("/api/training/runs/{run_id}"), &[]).await
    }

    pub async fn stop_run(&self, run_id: i64) -> Result<Value, McpError> {
        self.post(&format!("/api/training/runs/{run_id}/stop"), None).await
    }
}

/// `path` is the path as the tool built it, before normalization: the error
/// code names what the tool was reaching for.
fn status_error(response: &BackendResponse, path: &str) -> McpError {
    let status = response.status;
    let detail = detail(response);
    let or = |fallback: &str| if detail.is_empty() { fallback.to_string() } else { detail.clone() };
    match status {
        401 | 403 => {
            let code = if detail.to_lowercase().contains("admin") {
                errors::ADMIN_REQUIRED
            } else {
                errors::UNAUTHORIZED
            };
            McpError::new(code, or("not authorized")).status(status)
        }
        404 => {
            let code = if path.contains("/nodes/") {
                errors::NODE_UNKNOWN
            } else if path.contains("/cameras/") {
                errors::CAMERA_UNKNOWN
            } else {
                errors::INVALID_REQUEST
            };
            McpError::new(code, or("not found")).status(status)
        }
        502 | 504 => McpError::new(errors::PEER_UNREACHABLE, or("upstream unreachable"))
            .status(status)
            .retryable(true),
        503 => McpError::new(errors::INVALID_RESPONSE, or("service unavailable"))
            .status(status)
            .retryable(false),
        _ => {
            McpError::new(errors::INVALID_RESPONSE, or(&format!("TailCam returned HTTP {status}")))
                .status(status)
        }
    }
}

/// The `detail` of an error response, or its text when it is not JSON.
fn detail(response: &BackendResponse) -> String {
    let Ok(body) = serde_json::from_slice::<Value>(&response.body) else {
        return String::from_utf8_lossy(&response.body).trim().to_string();
    };
    // Only an object has a detail; a string is passed on, anything else is
    // printed the way Python printed it.
    match body.as_object().and_then(|body| body.get("detail")) {
        None | Some(Value::Null) => String::new(),
        Some(detail) => py::str_of(detail),
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::sync::Mutex;

    use super::*;

    /// One request a [`Scripted`] backend was asked to make.
    #[derive(Debug, Clone, PartialEq)]
    pub(crate) struct Call {
        pub method: String,
        pub path: String,
        pub query: Vec<(String, String)>,
        pub body: Option<Value>,
    }

    type Answer = Box<dyn Fn(&Call) -> Result<(u16, Value), BackendError> + Send + Sync>;

    /// A backend that answers from a closure and remembers what it was asked.
    pub(crate) struct Scripted {
        answer: Answer,
        pub calls: Mutex<Vec<Call>>,
    }

    impl Scripted {
        pub(crate) fn new(
            answer: impl Fn(&Call) -> Result<(u16, Value), BackendError> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self { answer: Box::new(answer), calls: Mutex::new(Vec::new()) })
        }

        pub(crate) fn calls(&self) -> Vec<Call> {
            self.calls.lock().map(|calls| calls.clone()).unwrap_or_default()
        }

        /// `METHOD path` of every call, in order.
        pub(crate) fn lines(&self) -> Vec<String> {
            self.calls().iter().map(|call| format!("{} {}", call.method, call.path)).collect()
        }
    }

    impl Backend for Scripted {
        fn call<'a>(
            &'a self,
            method: &'a str,
            path: &'a str,
            query: &'a [(String, String)],
            body: Option<&'a Value>,
        ) -> BoxFuture<'a, Result<BackendResponse, BackendError>> {
            Box::pin(async move {
                let call = Call {
                    method: method.to_string(),
                    path: path.to_string(),
                    query: query.to_vec(),
                    body: body.cloned(),
                };
                let answer = (self.answer)(&call);
                if let Ok(mut calls) = self.calls.lock() {
                    calls.push(call);
                }
                let (status, body) = answer?;
                // A JSON string stands for a raw (non-JSON) body in tests.
                let body = match body {
                    Value::String(raw) => raw.into_bytes(),
                    Value::Null => Vec::new(),
                    other => serde_json::to_vec(&other).unwrap_or_default(),
                };
                Ok(BackendResponse { status, headers: HeaderMap::new(), body: body.into() })
            })
        }
    }

    pub(crate) fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(future)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{block_on, Scripted};
    use super::*;

    fn code(result: Result<String, McpError>) -> Option<(&'static str, Option<u16>)> {
        result.err().map(|err| (err.code, err.status_code))
    }

    #[test]
    fn camera_ids_keep_slashes_and_escape_the_rest() {
        assert_eq!(cam_path("synthetic-0").unwrap(), "synthetic-0");
        assert_eq!(cam_path("/dev/video0").unwrap(), "/dev/video0");
        assert_eq!(cam_path("a b?c#d%e").unwrap(), "a%20b%3Fc%23d%25e");
        assert_eq!(cam_path("caméra~1_2.x").unwrap(), "cam%C3%A9ra~1_2.x");
        // Dots inside a segment are an ordinary name.
        assert_eq!(cam_path("usb-1.2/cam..a/...").unwrap(), "usb-1.2/cam..a/...");
    }

    #[test]
    fn camera_ids_with_a_traversal_segment_are_refused() {
        for id in [
            "..",
            ".",
            "../v1/node/audit",
            "a/../../v1/node/audit",
            "a/./b",
            "/dev/../video0",
            "a/..",
            "./a",
            "a/.",
        ] {
            assert_eq!(code(cam_path(id)), Some((errors::CAMERA_UNKNOWN, Some(404))), "{id}");
        }
        let error = cam_path("../v1/node/audit").unwrap_err();
        assert_eq!(error.message, "invalid camera id");
        assert!(!error.retryable);
    }

    #[test]
    fn an_encoded_traversal_stays_encoded_and_so_stays_one_segment() {
        // `%` is escaped, so the node never sees `%2e%2e` as dots.
        assert_eq!(cam_path("%2e%2e/x").unwrap(), "%252e%252e/x");
        assert_eq!(normalize_path("/api/cameras/%252e%252e/x"), "/api/cameras/%252e%252e/x");
    }

    #[test]
    fn only_the_exact_proxy_prefix_shape_is_accepted() {
        assert_eq!(proxy("").unwrap(), "");
        for good in ["/proxy/cam-pi", "/proxy/a.b_c~d:8-e", "/proxy/127"] {
            assert_eq!(proxy(good).unwrap(), good);
        }
        for bad in [
            "/proxy/",
            "/proxy",
            "proxy/key",
            "/proxy/key/",
            "/proxy/a/b",
            "/proxy/../api",
            "/proxy/key?x=1",
            "/proxy/key#x",
            "/proxy/key%2f..",
            "/proxy/k y",
            "/proxy/key\n",
            "\n/proxy/key",
            "/api/v1/node",
            "http://evil.example/proxy/key",
            "/proxy/ké",
        ] {
            let error = proxy(bad).unwrap_err();
            assert_eq!(error.code, errors::INVALID_RESPONSE, "{bad:?}");
            assert_eq!(error.status_code, None);
        }
        assert_eq!(proxy("/proxy/a/b").unwrap_err().message, "invalid proxy prefix '/proxy/a/b'");
    }

    #[test]
    fn paths_are_normalized_as_the_python_http_client_normalized_them() {
        assert_eq!(normalize_path("/api/cameras//dev/video0"), "/api/cameras//dev/video0");
        assert_eq!(normalize_path("/api/cameras/a.b/..c"), "/api/cameras/a.b/..c");
        assert_eq!(normalize_path("/api/v1/fleet/nodes/../health"), "/api/v1/fleet/health");
        assert_eq!(normalize_path("/api/v1/fleet/nodes/./health"), "/api/v1/fleet/nodes/health");
        assert_eq!(normalize_path("/a/b/../../../c"), "/c");
        assert_eq!(normalize_path("/a/b/.."), "/a");
    }

    #[test]
    fn a_guarded_camera_path_never_changes_under_normalization() {
        for id in ["synthetic-0", "/dev/video0", "a..b/c.d", "...", "%2e%2e"] {
            let path = format!("/api/cameras/{}/restart", cam_path(id).unwrap());
            assert_eq!(normalize_path(&path), path);
        }
    }

    #[test]
    fn node_keys_are_one_escaped_segment() {
        let backend = Scripted::new(|_| Ok((200, json!({}))));
        let client = TailcamClient::new(backend.clone());
        block_on(client.node_health("a/b c")).unwrap();
        block_on(client.node_audit("../../node", 5, 2)).unwrap();
        assert_eq!(
            backend.lines(),
            [
                "GET /api/v1/fleet/nodes/a%2Fb%20c/health",
                "GET /api/v1/fleet/nodes/..%2F..%2Fnode/audit"
            ]
        );
        assert_eq!(
            backend.calls()[1].query,
            [("limit".to_string(), "5".to_string()), ("offset".to_string(), "2".to_string())]
        );
    }

    #[test]
    fn a_refused_camera_id_or_prefix_never_reaches_the_backend() {
        let backend = Scripted::new(|_| Ok((200, json!({}))));
        let client = TailcamClient::new(backend.clone());
        for attempt in [
            block_on(client.camera("../v1/node/audit", "")),
            block_on(client.update_camera("a/../b", &json!({}), "")),
            block_on(client.restart_camera("..", "")),
            block_on(client.snapshot("x/./y", "")),
            block_on(client.start_recording("../x", "")),
            block_on(client.stop_recording("x/..", "")),
        ] {
            assert_eq!(attempt.unwrap_err().code, errors::CAMERA_UNKNOWN);
        }
        for attempt in [
            block_on(client.camera("cam", "/proxy/a/../../api/v1")),
            block_on(client.snapshot("cam", "/api/v1/node/audit?x=")),
        ] {
            assert_eq!(attempt.unwrap_err().code, errors::INVALID_RESPONSE);
        }
        assert!(backend.calls().is_empty());
    }

    #[test]
    fn peer_cameras_are_reached_through_their_prefix() {
        let backend = Scripted::new(|_| Ok((200, json!({}))));
        let client = TailcamClient::new(backend.clone());
        block_on(client.snapshot("/dev/video0", "/proxy/cam-pi")).unwrap();
        block_on(client.update_camera("0", &json!({"name": "x"}), "")).unwrap();
        assert_eq!(
            backend.lines(),
            ["POST /proxy/cam-pi/api/cameras//dev/video0/snapshot", "PATCH /api/cameras/0"]
        );
        assert_eq!(backend.calls()[0].body, None);
        assert_eq!(backend.calls()[1].body, Some(json!({"name": "x"})));
    }

    #[test]
    fn absent_parameters_are_left_out_and_lists_repeat() {
        let null = Value::Null;
        assert_eq!(
            clean(&[
                ("limit", &json!(25)),
                ("camera_id", &null),
                ("scope", &json!("all")),
                ("flag", &json!(true)),
                ("ratio", &json!(1.5)),
                ("many", &json!(["a", 2, null])),
            ]),
            [
                ("limit", "25"),
                ("scope", "all"),
                ("flag", "true"),
                ("ratio", "1.5"),
                ("many", "a"),
                ("many", "2"),
                ("many", ""),
            ]
            .map(|(name, value)| (name.to_string(), value.to_string()))
        );
    }

    #[test]
    fn an_empty_success_is_null_and_a_non_json_success_is_an_error() {
        let backend = Scripted::new(|call| match call.path.as_str() {
            "/api/system" => Ok((200, Value::Null)),
            _ => Ok((200, json!("<html>"))),
        });
        let client = TailcamClient::new(backend);
        assert_eq!(block_on(client.system()).unwrap(), Value::Null);
        let error = block_on(client.hosts()).unwrap_err();
        assert_eq!(error.code, errors::INVALID_RESPONSE);
        assert_eq!(error.message, "TailCam returned a non-JSON response");
    }

    fn failure(status: u16, body: Value, path: &'static str) -> McpError {
        let backend = Scripted::new(move |_| Ok((status, body.clone())));
        block_on(TailcamClient::new(backend).get(path, &[])).unwrap_err()
    }

    #[test]
    fn statuses_map_to_stable_codes() {
        let error = failure(403, json!({"detail": "admin role required"}), "/api/v1/node/audit");
        assert_eq!((error.code, error.status_code), (errors::ADMIN_REQUIRED, Some(403)));
        assert_eq!(error.message, "admin role required");
        let error = failure(401, json!({}), "/api/x");
        assert_eq!((error.code, error.message.as_str()), (errors::UNAUTHORIZED, "not authorized"));

        let error = failure(404, json!({"detail": "unknown node"}), "/api/v1/fleet/nodes/x/health");
        assert_eq!(error.code, errors::NODE_UNKNOWN);
        let error = failure(404, json!({"detail": "Camera not found"}), "/api/cameras/x");
        assert_eq!(error.code, errors::CAMERA_UNKNOWN);
        let error = failure(404, json!("  \n"), "/api/datasets/9");
        assert_eq!((error.code, error.message.as_str()), (errors::INVALID_REQUEST, "not found"));

        for status in [502, 504] {
            let error = failure(status, json!({"detail": "peer unavailable"}), "/proxy/k/api");
            assert_eq!((error.code, error.retryable), (errors::PEER_UNREACHABLE, true));
        }
        let error = failure(503, json!({"other": 1}), "/api/x");
        assert_eq!((error.code, error.retryable), (errors::INVALID_RESPONSE, false));
        assert_eq!(error.message, "service unavailable");
        let error = failure(302, Value::Null, "/api/x");
        assert_eq!(error.message, "TailCam returned HTTP 302");
    }

    #[test]
    fn a_route_this_build_does_not_serve_is_an_ordinary_failed_response() {
        let error = failure(
            501,
            json!({"detail": "AI settings is not available in this TailCam build yet", "code": "not_implemented"}),
            "/api/ai",
        );
        assert_eq!((error.code, error.status_code), (errors::INVALID_RESPONSE, Some(501)));
        assert_eq!(error.message, "AI settings is not available in this TailCam build yet");
        assert!(!error.retryable);
    }

    #[test]
    fn a_structured_detail_is_printed_as_python_printed_it() {
        let error = failure(
            422,
            json!({"detail": [{"type": "missing", "loc": ["body", "name"], "input": null}]}),
            "/api/datasets",
        );
        assert_eq!(error.message, "[{'type': 'missing', 'loc': ['body', 'name'], 'input': None}]");
        // A non-JSON body is passed on as text; a JSON list has no detail.
        assert_eq!(
            failure(500, json!("Internal Server Error"), "/x").message,
            "Internal Server Error"
        );
        assert_eq!(failure(500, json!([1, 2]), "/x").message, "TailCam returned HTTP 500");
    }

    #[test]
    fn transport_failures_have_their_own_codes() {
        let failing = |err: BackendError| {
            let backend = Scripted::new(move |_| Err(err.clone()));
            block_on(TailcamClient::new(backend).system()).unwrap_err()
        };
        let error = failing(BackendError::Connect);
        assert_eq!((error.code, error.retryable), (errors::NOT_RUNNING, true));
        assert_eq!(error.message, "TailCam node is not reachable; is it running?");
        assert_eq!(failing(BackendError::Timeout).code, errors::TIMEOUT);
        let error = failing(BackendError::Other("connection reset".to_string()));
        assert_eq!(error.code, errors::INVALID_RESPONSE);
        assert_eq!(error.message, "TailCam request failed: connection reset");
    }
}
