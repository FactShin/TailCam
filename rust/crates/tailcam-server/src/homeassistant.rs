//! Home Assistant, from this node's side: the facts the link asks for, and
//! the camera feed it asks to be served.
//!
//! The link itself (finding Home Assistant, the approval, keeping cameras
//! and sensors up to date) is `tailcam-homeassistant`. It knows nothing of
//! the server; this module is the server's half.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Weak};

use axum::body::Body;
use axum::extract::ConnectInfo;
use base64::Engine as _;
use bytes::Bytes;
use futures_util::StreamExt;
use http::header::{HeaderValue, ALLOW, AUTHORIZATION, CONTENT_TYPE, WWW_AUTHENTICATE};
use http::{Method, Request, StatusCode};
use percent_encoding::percent_decode_str;
use serde_json::{json, Value};
use tailcam_capture::CameraStatus;
use tailcam_homeassistant::net::nearby;
use tailcam_homeassistant::{CameraRef, Feed, HomeAssistantLink, Node};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::api::{ApiError, Req, Response};
use crate::context::AppContext;
use crate::routes::stream::{self, MJPEG_CONTENT_TYPE};

/// The link as `GET /api/integrations` shows it before there is one: on a
/// node that has not finished starting.
pub fn no_link() -> Value {
    json!({
        "state": "not_found", "auto_search": true, "found": [], "home": null, "problem": "",
        "route": "", "feed_port": 8089, "sensors": false, "last_sync": null, "cameras": [],
    })
}

/// This node's link to Home Assistant, once the node has started.
pub fn link(ctx: &AppContext) -> Option<&HomeAssistantLink> {
    ctx.alerts.homeassistant.get()
}

/// Create the link and let it start looking, or keeping up to date.
pub fn startup(ctx: &Arc<AppContext>) {
    let node = Arc::new(ServerNode { ctx: Arc::downgrade(ctx) });
    let link = HomeAssistantLink::new(node, ctx.runtime.clone());
    if ctx.alerts.homeassistant.set(link).is_ok() {
        if let Some(link) = link_of(ctx) {
            link.start();
        }
    }
}

fn link_of(ctx: &AppContext) -> Option<&HomeAssistantLink> {
    ctx.alerts.homeassistant.get()
}

pub fn shutdown(ctx: &AppContext) {
    if let Some(link) = link(ctx) {
        link.stop();
    }
}

/// What the link may ask about this node. Weak: the node owns the link.
struct ServerNode {
    ctx: Weak<AppContext>,
}

impl ServerNode {
    fn with<T>(&self, otherwise: T, ask: impl FnOnce(&Arc<AppContext>) -> T) -> T {
        match self.ctx.upgrade() {
            Some(ctx) => ask(&ctx),
            None => otherwise,
        }
    }
}

impl Node for ServerNode {
    fn has_capture(&self) -> bool {
        self.with(false, |ctx| ctx.has_role("capture"))
    }

    fn cameras(&self) -> Vec<CameraRef> {
        // The test picture that stands in while no camera is connected is not
        // a camera: it stays out of people's homes.
        let made_up = !tailcam_capture::enumerate::use_synthetic();
        self.with(Vec::new(), |ctx| {
            ctx.manager
                .list()
                .into_iter()
                .filter(|camera| !(made_up && camera.descriptor.backend == "synthetic"))
                .map(|camera| {
                    let id = camera.descriptor.id;
                    let name = if camera.name.is_empty() { id.clone() } else { camera.name };
                    CameraRef { id, name }
                })
                .collect()
        })
    }

    fn hidden(&self) -> Vec<String> {
        self.with(Vec::new(), |ctx| ctx.config.read().cameras.hidden.clone())
    }

    fn online(&self, camera_id: &str) -> bool {
        self.with(false, |ctx| ctx.manager.status(camera_id) == CameraStatus::Online)
    }

    fn motion_enabled(&self, camera_id: &str) -> bool {
        self.with(false, |ctx| ctx.motion_enabled(camera_id))
    }

    fn motion_active(&self, camera_id: &str) -> bool {
        self.with(false, |ctx| ctx.motion_active(camera_id))
    }

    fn discover(&self) -> bool {
        self.with(false, |ctx| ctx.config.read().homeassistant.discover)
    }

    fn feed_port(&self) -> u16 {
        self.with(8089, |ctx| ctx.config.read().homeassistant.feed_port)
    }

    fn motion_reset_seconds(&self) -> f64 {
        self.with(10.0, |ctx| ctx.config.read().homeassistant.motion_reset_seconds)
    }

    fn node_id(&self) -> String {
        self.with(String::new(), |ctx| ctx.node_id.clone())
    }

    fn host_name(&self) -> String {
        self.with(String::new(), |ctx| {
            let name = ctx.config.read().node.name.clone();
            if !name.trim().is_empty() {
                name
            } else {
                ctx.local_host.clone()
            }
        })
    }

    fn version(&self) -> String {
        tailcam_core::VERSION.to_string()
    }

    fn local_base_url(&self) -> String {
        self.with(String::new(), |ctx| format!("http://127.0.0.1:{}", ctx.port()))
    }

    fn tailscale_base_url(&self) -> Option<String> {
        self.with(None, |ctx| {
            ctx.served().then(|| ctx.access_url().trim_end_matches('/').to_string())
        })
    }

    fn tailnet(&self) -> Vec<String> {
        self.with(Vec::new(), |ctx| {
            ctx.tailscale
                .peers()
                .into_iter()
                .filter(|peer| peer.online)
                .map(|peer| peer.dns_name)
                .collect()
        })
    }

    fn mqtt_connected(&self) -> bool {
        self.with(false, |ctx| ctx.alerts.mqtt_connected())
    }

    fn state_file(&self) -> PathBuf {
        self.with(PathBuf::from("homeassistant.json"), |ctx| {
            ctx.paths.config_dir().join("homeassistant.json")
        })
    }

    fn start_feed(&self, ip: Ipv4Addr, port: u16, password: &str) -> Result<Box<dyn Feed>, String> {
        match self.ctx.upgrade() {
            Some(ctx) => CameraFeed::start(ctx, ip, port, password),
            None => Err("TailCam is shutting down.".to_string()),
        }
    }
}

// -- the camera feed ------------------------------------------------------------------------

/// The camera feed: live pictures for a Home Assistant that is not on
/// Tailscale.
///
/// The dashboard only listens on this computer. This second, tiny server
/// listens on one address of the local network and knows nothing but the
/// live picture and the snapshot of this node's cameras. It runs only while
/// Home Assistant uses it, and every request needs the password TailCam gave
/// it.
struct CameraFeed {
    ip: Ipv4Addr,
    port: u16,
    accepting: JoinHandle<()>,
    /// Turned to true to end every live picture: one never ends by itself.
    stopped: watch::Sender<bool>,
}

impl CameraFeed {
    fn start(
        ctx: Arc<AppContext>,
        ip: Ipv4Addr,
        port: u16,
        password: &str,
    ) -> Result<Box<dyn Feed>, String> {
        if !nearby(IpAddr::V4(ip)) {
            return Err(
                "This computer has no local network address to share the cameras on.".to_string()
            );
        }
        let in_use = |error: std::io::Error| {
            tracing::debug!("camera feed for Home Assistant: {ip}:{port}: {error}");
            format!(
                "Port {port} on this computer is in use, so the cameras cannot be shared with \
                 Home Assistant. Set another feed_port under [homeassistant] in config.toml."
            )
        };
        let listener = std::net::TcpListener::bind((ip, port)).map_err(in_use)?;
        listener.set_nonblocking(true).map_err(in_use)?;
        let listener = {
            let _runtime = ctx.runtime.enter();
            tokio::net::TcpListener::from_std(listener).map_err(in_use)?
        };
        let (stopped, stop) = watch::channel(false);
        let expected: Arc<[u8]> = Arc::from(password.as_bytes());
        let runtime = ctx.runtime.clone();
        let service = axum::Router::new().fallback(
            move |ConnectInfo(peer): ConnectInfo<SocketAddr>, request: Request<Body>| {
                let (ctx, expected, stop) = (ctx.clone(), expected.clone(), stop.clone());
                async move { answer(ctx, &expected, stop, peer, request).await }
            },
        );
        let accepting = runtime.spawn(async move {
            let serving =
                axum::serve(listener, service.into_make_service_with_connect_info::<SocketAddr>());
            if let Err(error) = serving.await {
                tracing::debug!("camera feed for Home Assistant ended: {error}");
            }
        });
        tracing::info!("Camera feed for Home Assistant on {ip}:{port}");
        Ok(Box::new(Self { ip, port, accepting, stopped }))
    }
}

impl Feed for CameraFeed {
    fn address(&self) -> (Ipv4Addr, u16) {
        (self.ip, self.port)
    }

    fn running(&self) -> bool {
        !self.accepting.is_finished()
    }

    fn stop(&mut self) {
        let _ = self.stopped.send(true);
        self.accepting.abort();
        // The port is free once the task has let go of the listener.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !self.accepting.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

impl Drop for CameraFeed {
    fn drop(&mut self) {
        let _ = self.stopped.send(true);
        self.accepting.abort();
    }
}

/// The password of a request. The user name only says which computer an
/// entry in Home Assistant is for.
fn password_of(authorization: &[u8]) -> Vec<u8> {
    let mut parts = authorization.splitn(2, |byte| *byte == b' ');
    let (scheme, login) = (parts.next().unwrap_or(b""), parts.next().unwrap_or(b""));
    if !scheme.eq_ignore_ascii_case(b"basic") {
        return Vec::new();
    }
    let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(login) else {
        return Vec::new();
    };
    match decoded.iter().position(|byte| *byte == b':') {
        Some(colon) => decoded[colon + 1..].to_vec(),
        None => Vec::new(),
    }
}

/// Compare without stopping at the first difference.
fn same(given: &[u8], expected: &[u8]) -> bool {
    given.len() == expected.len()
        && given.iter().zip(expected).fold(0u8, |difference, (a, b)| difference | (a ^ b)) == 0
}

fn bare(status: StatusCode) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response
}

/// Which picture a path asks for: the camera's id, and whether it is the
/// live one.
fn picture(path: &str) -> Option<(&str, bool)> {
    let rest = path.strip_prefix("/stream/")?;
    if let Some(camera_id) = rest.strip_suffix("/snapshot.jpg") {
        return (!camera_id.is_empty()).then_some((camera_id, false));
    }
    let camera_id = rest.strip_suffix(".mjpg")?;
    (!camera_id.is_empty()).then_some((camera_id, true))
}

/// One request to the feed: only from nearby, only with the password, only
/// to read, and only the two pictures.
async fn answer(
    ctx: Arc<AppContext>,
    expected: &[u8],
    stop: watch::Receiver<bool>,
    peer: SocketAddr,
    request: Request<Body>,
) -> Response {
    let (parts, _) = request.into_parts();
    if !nearby(peer.ip()) {
        return bare(StatusCode::FORBIDDEN);
    }
    let given = parts.headers.get(AUTHORIZATION).map(HeaderValue::as_bytes).unwrap_or(b"");
    if !same(&password_of(given), expected) {
        let mut refused = bare(StatusCode::UNAUTHORIZED);
        refused
            .headers_mut()
            .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Basic realm=\"TailCam\""));
        return refused;
    }
    if parts.method != Method::GET && parts.method != Method::HEAD {
        let mut refused = bare(StatusCode::METHOD_NOT_ALLOWED);
        refused.headers_mut().insert(ALLOW, HeaderValue::from_static("GET, HEAD"));
        return refused;
    }
    let path = percent_decode_str(parts.uri.path()).decode_utf8_lossy().into_owned();
    let Some((camera_id, live)) = picture(&path) else {
        return ApiError::not_found("Not Found").into_response();
    };
    if parts.method == Method::HEAD {
        let known = ctx.manager.get(camera_id).is_some();
        let mut response = bare(if known { StatusCode::OK } else { StatusCode::NOT_FOUND });
        let kind = if live { MJPEG_CONTENT_TYPE } else { "image/jpeg" };
        response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(kind));
        return response;
    }
    let req = Req {
        method: parts.method,
        path: path.clone(),
        params: vec![("camera_id".to_string(), camera_id.to_string())],
        query: crate::parse_query(parts.uri.query().unwrap_or("")),
        raw_query: parts.uri.query().unwrap_or("").to_string(),
        headers: parts.headers,
        peer: Some(peer.ip()),
        body: Bytes::new(),
    };
    let answered =
        if live { stream::mjpeg(ctx, req).await } else { stream::snapshot(ctx, req).await };
    let response = match answered {
        Ok(response) => response,
        Err(error) => return error.into_response(),
    };
    if !live {
        return response;
    }
    // A live picture ends when the feed stops.
    let (head, body) = response.into_parts();
    let mut stop = stop;
    let ended = async move {
        let _ = stop.wait_for(|stopped| *stopped).await;
    };
    let body = Body::from_stream(body.into_data_stream().take_until(Box::pin(ended)));
    Response::from_parts(head, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn basic(login: &[u8]) -> Vec<u8> {
        let mut header = b"Basic ".to_vec();
        header.extend(base64::engine::general_purpose::STANDARD.encode(login).as_bytes());
        header
    }

    #[test]
    fn only_the_password_of_a_basic_login_counts() {
        assert_eq!(password_of(&basic(b"tailcam_ha:secret")), b"secret");
        assert_eq!(password_of(&basic(b":secret")), b"secret");
        assert_eq!(password_of(&basic(b"name:with:colons")), b"with:colons");
        let lower = [b"basic ".as_slice(), &basic(b"x:pw")[6..]].concat();
        assert_eq!(password_of(&lower), b"pw");
        // No colon, not base64, another scheme, nothing at all: no password.
        assert_eq!(password_of(&basic(b"not a login")), b"");
        assert_eq!(password_of(b"Basic ???"), b"");
        assert_eq!(password_of(b"Bearer c2VjcmV0"), b"");
        assert_eq!(password_of(b""), b"");
        assert!(same(b"secret", b"secret"));
        assert!(!same(b"secreT", b"secret") && !same(b"secret1", b"secret") && !same(b"", b"x"));
    }

    #[test]
    fn the_feed_knows_two_pictures_and_nothing_else() {
        assert_eq!(picture("/stream//dev/video0.mjpg"), Some(("/dev/video0", true)));
        assert_eq!(picture("/stream//dev/video0/snapshot.jpg"), Some(("/dev/video0", false)));
        assert_eq!(picture("/stream/cam.mjpg"), Some(("cam", true)));
        for other in ["/", "/api/system", "/stream/", "/stream/.mjpg", "/stream/cam", "/settings"] {
            assert_eq!(picture(other), None, "{other}");
        }
    }
}
