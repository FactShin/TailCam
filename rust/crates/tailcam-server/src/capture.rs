//! Deciding where a camera's recordings and timelapses are produced.
//!
//! Ported from `src/tailcam/media/capture_router.py`. `[storage] node` names
//! a peer (its key, its hostname or its base URL). When set and reachable,
//! this node hands recording and timelapse jobs for its cameras to that peer,
//! which pulls the camera's stream and writes the files on its own disk. The
//! API, the motion worker and the dashboard all go through this router, so
//! "Record" on a Raspberry Pi camera lands on the NAS without anyone caring.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use http::StatusCode;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tailcam_fleet::cluster::key_for;
use tailcam_media::{MediaError, StartOptions, TimelapseStart};
use tailcam_store::TimelapseRecord;

use crate::api::ApiError;
use crate::context::AppContext;

const TIMEOUT: Duration = Duration::from_secs(8);
/// Stopping a remote recording waits for the storage node's encoder to close
/// the file; give it room instead of declaring the node down.
const STOP_TIMEOUT: Duration = Duration::from_secs(90);

/// After a connection failure or a 5xx, how long the storage node is treated
/// as down before it is tried again.
pub const DOWN_BACKOFF: Duration = Duration::from_secs(20);

#[derive(Default)]
struct State {
    down_until: Option<Instant>,
    last_error: String,
    /// Camera id to peer key, for recordings running on the storage node.
    remote_recordings: HashMap<String, String>,
    /// Stops the storage node did not acknowledge (it was unreachable at
    /// that moment). Retried from the monitor loop, so a remote session
    /// cannot run forever.
    pending_stops: HashMap<String, String>,
}

/// A refusal from the storage node, or an outcome that is not known, which
/// must reach the caller as it is. Falling back to local capture after one
/// of these would put footage somewhere the user did not choose, or make a
/// second copy of a capture that did start.
#[derive(Debug)]
pub struct RoutingError {
    pub status: u16,
    pub detail: String,
    pub code: Option<String>,
    pub role: Option<String>,
}

impl From<RoutingError> for ApiError {
    fn from(error: RoutingError) -> Self {
        let status = StatusCode::from_u16(error.status).unwrap_or(StatusCode::BAD_GATEWAY);
        let mut body = serde_json::Map::new();
        body.insert("detail".to_string(), error.detail.into());
        if let Some(code) = error.code {
            body.insert("code".to_string(), code.into());
        }
        if let Some(role) = error.role {
            body.insert("role".to_string(), role.into());
        }
        ApiError::Raw(status, Value::Object(body))
    }
}

#[derive(Debug)]
pub enum CaptureError {
    Routing(RoutingError),
    Media(MediaError),
}

impl From<RoutingError> for CaptureError {
    fn from(error: RoutingError) -> Self {
        Self::Routing(error)
    }
}

impl From<MediaError> for CaptureError {
    fn from(error: MediaError) -> Self {
        Self::Media(error)
    }
}

impl From<tailcam_core::node::RoleDisabledError> for CaptureError {
    fn from(error: tailcam_core::node::RoleDisabledError) -> Self {
        Self::Media(MediaError::RoleDisabled(error))
    }
}

impl From<MediaError> for ApiError {
    fn from(error: MediaError) -> Self {
        match error {
            MediaError::RoleDisabled(role) => role.into(),
            MediaError::MediaRootUnavailable(detail) => ApiError::unavailable(detail),
            // A refusal of unified storage answers with its own status and
            // code: the destination is full or away, the policy forbids it.
            MediaError::Storage(refusal) => refusal.into(),
            other => ApiError::internal(other),
        }
    }
}

impl From<CaptureError> for ApiError {
    fn from(error: CaptureError) -> Self {
        match error {
            CaptureError::Routing(error) => error.into(),
            CaptureError::Media(error) => error.into(),
        }
    }
}

/// What starting a timelapse produced.
pub enum TimelapseOutcome {
    /// Capturing on this node.
    Local(Box<TimelapseRecord>),
    /// Capturing on the storage node: its answer, with the owner and the
    /// route to it filled in for this node's dashboard.
    Remote(Value),
    /// No such camera.
    Unavailable,
}

/// What stopping a recording produced.
#[derive(Debug, PartialEq)]
pub struct Stopped {
    pub media_id: Option<i64>,
    /// The peer that holds the clip; empty when it is on this node.
    pub remote_host: String,
}

#[derive(Default)]
pub struct CaptureRouter {
    state: Mutex<State>,
}

/// Where captures go, for the storage settings page.
pub struct RouteStatus {
    pub node: String,
    pub node_online: bool,
    pub error: String,
}

impl CaptureRouter {
    /// The storage node as configured, trimmed. Empty means "this node".
    pub fn configured_node(&self, ctx: &AppContext) -> String {
        ctx.config.read().storage.node.trim().to_string()
    }

    /// `(peer key, base URL)` of the storage node, or `None` to capture here.
    pub fn target(&self, ctx: &AppContext) -> Option<(String, String)> {
        // Delegation as 1.x knew it cannot carry a unified-storage plan.
        // With unified storage on, the recorder and the timelapse service
        // admit their own workspace and destinations here, and the policy
        // may still send what they make to another node.
        let unified = ctx
            .storage_service
            .enabled()
            .unwrap_or_else(|_| ctx.config.read().storage.unified_enabled);
        if unified {
            return None;
        }
        let node = self.configured_node(ctx);
        if node.is_empty() {
            return None;
        }
        if self.state.lock().down_until.is_some_and(|until| Instant::now() < until) {
            return None;
        }
        let Some(base) = ctx.resolve_node_base(&node) else {
            self.state.lock().last_error =
                format!("storage node '{node}' is not visible on the tailnet");
            return None;
        };
        let key = ctx
            .cluster
            .cached_peers()
            .into_iter()
            .find(|peer| peer.base_url == base)
            .map(|peer| peer.key);
        Some((key.unwrap_or(node), base))
    }

    pub fn status(&self, ctx: &AppContext) -> RouteStatus {
        let node = self.configured_node(ctx);
        let online = !node.is_empty() && self.target(ctx).is_some();
        let error = if node.is_empty() || online {
            String::new()
        } else {
            let last = self.state.lock().last_error.clone();
            if last.is_empty() {
                "unreachable".to_string()
            } else {
                last
            }
        };
        RouteStatus { node, node_online: online, error }
    }

    /// POST to the storage node. Status 0 means it could not be reached.
    ///
    /// Only a connection failure or a 5xx marks the node down (captures are
    /// made locally for a while). A 4xx is an answer: 409 "already
    /// recording" means the session exists there and must be adopted, not
    /// duplicated here.
    fn post(
        &self,
        ctx: &AppContext,
        base: &str,
        path: &str,
        body: &Value,
        timeout: Duration,
        strict_start: bool,
    ) -> Result<(u16, Option<Value>), RoutingError> {
        let request =
            ctx.cluster.client().post(format!("{base}{path}")).json(body).timeout(timeout);
        let sent = ctx.runtime.block_on(async {
            let response = request.send().await?;
            let status = response.status().as_u16();
            let text = response.text().await.unwrap_or_default();
            Ok::<_, reqwest::Error>((status, text))
        });
        let (status, text) = match sent {
            Ok(answer) => answer,
            Err(error) => {
                if strict_start && !error.is_connect() {
                    // Once any bytes may have been sent, the destination can
                    // already be capturing. Do not mark it down: the next
                    // request must not route around it either.
                    return Err(RoutingError {
                        status: if error.is_timeout() { 504 } else { 502 },
                        detail: "Storage node did not confirm the timelapse; it may have started there. \
                                 Check that node's timelapses before retrying. No local capture was started."
                            .to_string(),
                        code: None,
                        role: None,
                    });
                }
                tracing::warn!(
                    "storage node request {path} failed: {error} — falling back to local"
                );
                self.mark_down(error.to_string());
                return Ok((0, None));
            }
        };
        let data = serde_json::from_str::<Value>(&text).ok().filter(Value::is_object);
        let field = |name: &str| {
            data.as_ref()
                .and_then(|data| data.get(name))
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        if status >= 400 && field("code").as_deref() == Some("role_disabled") {
            // An explicit refusal to take this work is not a connection
            // failure. Never treat it as an existing remote recording, and
            // never start a local copy the user did not ask for.
            return Err(RoutingError {
                status,
                detail: field("detail")
                    .filter(|detail| !detail.is_empty())
                    .unwrap_or_else(|| "Role disabled".to_string()),
                code: Some("role_disabled".to_string()),
                role: field("role"),
            });
        }
        let detail = field("detail").unwrap_or_default();
        if strict_start && status >= 300 {
            return Err(RoutingError {
                status: if status >= 400 { status } else { 502 },
                detail: if detail.is_empty() {
                    format!("Storage node returned HTTP {status}")
                } else {
                    detail
                },
                code: None,
                role: None,
            });
        }
        let shown = if data.is_some() { detail } else { text.chars().take(200).collect() };
        let summary = format!("HTTP {status} {shown}").trim().to_string();
        if status >= 500 {
            tracing::warn!("storage node {path} failed: {summary} — falling back to local");
            self.mark_down(summary);
            return Ok((status, None));
        }
        self.set_error(if status >= 400 { summary } else { String::new() });
        Ok((status, data))
    }

    fn local_key(&self, ctx: &AppContext) -> String {
        key_for(&ctx.local_host)
    }

    fn stream_fps(&self, ctx: &AppContext, camera_id: &str) -> i64 {
        match ctx.manager.get(camera_id) {
            Some(camera) => camera.stream.resolve(ctx.stream_defaults()).fps,
            None => ctx.stream_defaults().fps,
        }
    }

    fn remote_path(&self, ctx: &AppContext, camera_id: &str, action: &str) -> String {
        format!("/api/remote/{}/cameras/{camera_id}/{action}", self.local_key(ctx))
    }

    pub fn is_recording(&self, ctx: &AppContext, camera_id: &str) -> bool {
        self.state.lock().remote_recordings.contains_key(camera_id)
            || ctx.recorder.is_recording(camera_id)
    }

    pub fn remote_recording_count(&self) -> usize {
        self.state.lock().remote_recordings.len()
    }

    /// Record a camera, here or on the configured storage node. False if it
    /// is already recording or there is no such camera.
    pub fn start_recording(
        &self,
        ctx: &AppContext,
        camera_id: &str,
        trigger: &str,
    ) -> Result<bool, CaptureError> {
        if self.is_recording(ctx, camera_id) {
            return Ok(false);
        }
        let Some(camera) = ctx.manager.get(camera_id) else { return Ok(false) };
        let fps = self.stream_fps(ctx, camera_id);
        if let Some((key, base)) = self.target(ctx) {
            let body = json!({
                "trigger": trigger,
                "fps": fps,
                "camera_name": camera.name,
                "source_host": ctx.local_host,
            });
            let (status, data) = self.post(
                ctx,
                &base,
                &self.remote_path(ctx, camera_id, "recording/start"),
                &body,
                TIMEOUT,
                false,
            )?;
            let accepted = data
                .as_ref()
                .is_some_and(|data| data.get("ok").and_then(Value::as_bool).unwrap_or(true));
            if status == 200 && accepted {
                self.state.lock().remote_recordings.insert(camera_id.to_string(), key.clone());
                tracing::info!("recording {camera_id} ({trigger}) on storage node {key}");
                return Ok(true);
            }
            if status == 409 {
                // The storage node is already recording this camera (this
                // node restarted and forgot). Adopt that session; do not
                // start a second one here.
                self.state.lock().remote_recordings.insert(camera_id.to_string(), key.clone());
                tracing::info!("adopted running recording of {camera_id} on storage node {key}");
                return Ok(false);
            }
            if status != 0 && status < 500 {
                // A definite refusal (the source is not visible from there,
                // its stream could not be opened): record here, so the clip
                // is not lost.
                tracing::warn!(
                    "storage node refused {camera_id}: {} — recording locally",
                    self.last_error()
                );
            }
        }
        ctx.require_role("storage")?;
        let options = StartOptions {
            fps: fps.clamp(1, 240) as u32,
            trigger: trigger.to_string(),
            ..Default::default()
        };
        Ok(ctx.recorder.start(camera_id, options)?)
    }

    pub fn stop_recording(
        &self,
        ctx: &AppContext,
        camera_id: &str,
    ) -> Result<Option<Stopped>, CaptureError> {
        let remote = self.state.lock().remote_recordings.remove(camera_id);
        let Some(key) = remote else {
            let record = ctx.recorder.stop(camera_id)?;
            return Ok(record
                .map(|record| Stopped { media_id: Some(record.id), remote_host: String::new() }));
        };
        let base = ctx
            .resolve_node_base(&key)
            .or_else(|| ctx.resolve_node_base(&self.configured_node(ctx)));
        let (status, data) = match base {
            Some(base) => self.post(
                ctx,
                &base,
                &self.remote_path(ctx, camera_id, "recording/stop"),
                &json!({}),
                STOP_TIMEOUT,
                false,
            )?,
            None => (0, None),
        };
        if let (200, Some(data)) = (status, &data) {
            let host = ctx.cluster.peer(&key).map_or(key, |peer| peer.host);
            return Ok(Some(Stopped {
                media_id: data.get("media_id").and_then(Value::as_i64),
                remote_host: host,
            }));
        }
        if status == 409 {
            return Ok(None); // nothing was recording there any more
        }
        // Unreachable, or it timed out while finishing the file: remember to
        // stop it again later rather than leave the session running there.
        tracing::warn!("could not stop remote recording {camera_id} on {key}; will retry");
        self.state.lock().pending_stops.insert(camera_id.to_string(), key);
        Ok(None)
    }

    /// Start a timelapse, here or on the configured storage node.
    ///
    /// It runs here only when the storage node cannot be resolved or
    /// connected to. A refusal, or an answer that leaves the outcome unknown,
    /// must never create a second capture on this node.
    pub fn start_timelapse(
        &self,
        ctx: &AppContext,
        camera_id: &str,
        options: TimelapseStart,
    ) -> Result<TimelapseOutcome, CaptureError> {
        let Some(camera) = ctx.manager.get(camera_id) else {
            return Ok(TimelapseOutcome::Unavailable);
        };
        if let Some((key, base)) = self.target(ctx) {
            let mut body = serde_json::Map::new();
            let mut put = |name: &str, value: Option<Value>| {
                if let Some(value) = value.filter(|value| !value.is_null()) {
                    body.insert(name.to_string(), value);
                }
            };
            put("name", options.name.clone().map(Value::from));
            put("interval_seconds", options.interval_seconds.map(Value::from));
            put("output_fps", options.output_fps.map(Value::from));
            put("duration_seconds", Some(options.duration_seconds.into()));
            put("jpeg_quality", options.jpeg_quality.map(Value::from));
            put("max_frames", options.max_frames.map(Value::from));
            put("auto_smooth", options.auto_smooth.map(Value::from));
            put("smooth_target_fps", options.smooth_target_fps.map(Value::from));
            put("smooth_interpolate", options.smooth_interpolate.map(Value::from));
            put("smooth_deflicker", options.smooth_deflicker.map(Value::from));
            put("smooth_engine", options.smooth_engine.clone().map(Value::from));
            put("smooth_quality", options.smooth_quality.clone().map(Value::from));
            put("analysis_enabled", options.analysis_enabled.map(Value::from));
            put("analysis_cadence_seconds", options.analysis_cadence_seconds.map(Value::from));
            put("camera_name", Some(camera.name.clone().into()));
            put("source_host", Some(ctx.local_host.clone().into()));
            put("source_fps", Some(self.stream_fps(ctx, camera_id).into()));
            let path = self.remote_path(ctx, camera_id, "timelapse/start");
            let (status, data) =
                self.post(ctx, &base, &path, &Value::Object(body), TIMEOUT, true)?;
            if status != 0 {
                let uncertain = |detail: &str| RoutingError {
                    status: 502,
                    detail: detail.to_string(),
                    code: None,
                    role: None,
                };
                if key.starts_with("http://") || key.starts_with("https://") {
                    return Err(uncertain(
                        "Timelapse may have started, but the storage node's identity could not be resolved. \
                         Check that node before retrying. No local capture was started.",
                    )
                    .into());
                }
                let invalid = || {
                    uncertain(
                        "Storage node returned an invalid timelapse response; it may have started there. \
                         Check that node before retrying. No local capture was started.",
                    )
                };
                let mut info = data
                    .as_ref()
                    .filter(|_| status == 200)
                    .and_then(|data| crate::contract::conform("TimelapseInfo", data))
                    .filter(|info| {
                        info["id"].as_i64().unwrap_or(0) >= 1
                            && info["camera_id"].as_str() == Some(camera_id)
                    })
                    .ok_or_else(invalid)?;
                let reported = info["host"].as_str().unwrap_or("").to_string();
                let host = ctx
                    .cluster
                    .peer(&key)
                    .map(|peer| peer.host)
                    .unwrap_or(if reported.is_empty() { key.clone() } else { reported });
                info["host"] = host.into();
                info["source_host"] = ctx.local_host.clone().into();
                info["proxy_prefix"] = format!("/proxy/{key}").into();
                tracing::info!("timelapse for {camera_id} started on storage node {key}");
                return Ok(TimelapseOutcome::Remote(info));
            }
        }
        ctx.require_role("storage")?;
        let (config, ai_enabled) = {
            let config = ctx.config.read();
            (config.timelapse.clone(), config.ai.enabled)
        };
        let analysis = options.analysis_enabled.unwrap_or(config.analysis_enabled);
        let smooth = options.auto_smooth.unwrap_or(config.auto_smooth);
        let engine = options
            .smooth_engine
            .clone()
            .filter(|engine| !engine.is_empty())
            .unwrap_or(config.smooth_engine);
        if analysis || (smooth && engine == "rife") {
            ctx.require_role("analysis")?;
        }
        if analysis && !ai_enabled {
            return Err(RoutingError {
                status: 409,
                detail: "Enable and configure Ollama on the capture node's Models page before printer analysis"
                    .to_string(),
                code: None,
                role: None,
            }
            .into());
        }
        Ok(match ctx.timelapse.start(camera_id, options)? {
            Some(record) => TimelapseOutcome::Local(Box::new(record)),
            None => TimelapseOutcome::Unavailable,
        })
    }

    /// Send again the stops the storage node did not acknowledge. Returns
    /// how many are still pending.
    pub fn retry_pending_stops(&self, ctx: &AppContext) -> usize {
        let pending: Vec<(String, String)> = self
            .state
            .lock()
            .pending_stops
            .iter()
            .map(|(camera, key)| (camera.clone(), key.clone()))
            .collect();
        for (camera_id, key) in pending {
            let Some(base) = ctx.resolve_node_base(&key) else { continue };
            let path = self.remote_path(ctx, &camera_id, "recording/stop");
            if let Ok((200 | 409, _)) =
                self.post(ctx, &base, &path, &json!({}), STOP_TIMEOUT, false)
            {
                self.state.lock().pending_stops.remove(&camera_id);
                tracing::info!("stopped lingering remote recording {camera_id} on {key}");
            }
        }
        self.state.lock().pending_stops.len()
    }

    /// Stop every recording this node started, wherever it runs.
    pub fn stop_all(&self, ctx: &AppContext) {
        let remote: Vec<String> = self.state.lock().remote_recordings.keys().cloned().collect();
        for camera_id in remote {
            if let Err(error) = self.stop_recording(ctx, &camera_id) {
                tracing::debug!("stop remote recording {camera_id}: {error:?}");
            }
        }
        ctx.recorder.stop_all();
    }

    pub fn mark_down(&self, error: String) {
        let mut state = self.state.lock();
        state.last_error = error;
        state.down_until = Some(Instant::now() + DOWN_BACKOFF);
    }

    pub fn set_error(&self, error: String) {
        self.state.lock().last_error = error;
    }

    pub fn last_error(&self) -> String {
        self.state.lock().last_error.clone()
    }
}
