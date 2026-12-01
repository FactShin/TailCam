//! Notification dispatch for TailCam.
//!
//! Pushes alerts to Discord, Telegram, and/or a generic JSON webhook (the
//! latter is the route for a personal bot like Hermes/OpenClaw). Sending
//! happens on a background task and never fails into the caller, so motion
//! and training threads are never blocked or broken by a flaky channel.
//!
//! Ported from `src/tailcam/notify/service.py`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::{Mutex, RwLock};
use reqwest::multipart::{Form, Part};
use serde_json::{json, Value};
use tailcam_core::config::NotificationsConfig;
use tokio::runtime::Handle;

use crate::channels::{builtin_channels, NotificationChannel};
use crate::pytext;

/// How long a channel gets to accept the connection, and again to answer
/// (and for every further piece of its answer).
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_IMAGE_BYTES: u64 = 8_000_000;

pub(crate) const TELEGRAM_API: &str = "https://api.telegram.org";

/// A JSON object in insertion order: an event's structured payload, or the
/// metrics of a training run.
pub type JsonMap = serde_json::Map<String, Value>;

/// Reads the notification settings as they are right now. The settings API
/// changes them while the node runs, so nothing here keeps a copy.
pub type NotificationsConfigGetter = Arc<dyn Fn() -> NotificationsConfig + Send + Sync>;

type Channels = Vec<Arc<dyn NotificationChannel>>;

/// Discord embed colours by severity.
fn color(severity: &str) -> u32 {
    match severity {
        "warning" => 0xFFB224,
        "success" => 0x2EE6A8,
        _ => 0x5B7FFF,
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct NotificationEvent {
    /// motion | camera | node | training | test
    pub kind: String,
    pub title: String,
    pub body: String,
    /// info | warning | success
    pub severity: String,
    /// A JPEG on disk to attach (the motion thumbnail).
    pub image_path: Option<PathBuf>,
    /// A JPEG to attach that is already in memory. Preferred over the
    /// file: a node that keeps no media has no file to read.
    pub image: Option<Arc<Vec<u8>>>,
    /// Where a tap on the alert should lead, for channels that can link.
    pub link: Option<String>,
    /// Structured payload for the webhook.
    pub data: JsonMap,
}

impl NotificationEvent {
    fn new(kind: &str, title: String, body: String, severity: &str, data: Value) -> Self {
        Self {
            kind: kind.to_string(),
            title,
            body,
            severity: severity.to_string(),
            image_path: None,
            image: None,
            link: None,
            data: match data {
                Value::Object(map) => map,
                _ => JsonMap::new(),
            },
        }
    }
}

/// One motion event, as the motion worker reports it. This is also what an
/// automation hook receives for each motion event.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MotionEventData {
    pub camera_id: String,
    pub label: Option<String>,
    pub confidence: Option<f64>,
    pub description: Option<String>,
    pub event_id: Option<i64>,
    pub image_path: Option<PathBuf>,
    /// The picture itself, when the event has a better one than its
    /// thumbnail file, or no file at all.
    pub image: Option<Arc<Vec<u8>>>,
    /// Whether the local model confirmed the event. `None` when nothing
    /// judged it, which is every event of a node without smart alerts.
    pub confirmed: Option<bool>,
    /// The names of the people recognised, best match first.
    pub people: Vec<String>,
    /// What they were doing, in a sentence.
    pub activity: Option<String>,
    /// Where a tap on the alert should lead.
    pub link: Option<String>,
    /// Whether a face was seen that is nobody's enrolled.
    pub stranger: bool,
}

/// Why a channel could not deliver an event.
#[derive(Debug)]
pub enum SendError {
    /// The request could not be made, or its answer could not be read.
    Http(reqwest::Error),
    /// The channel answered with something other than 2xx.
    Status(u16),
    /// Any other failure, for channels that are not plain HTTP.
    Other(String),
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SendError::Http(err) => {
                write!(f, "{err}")?;
                // reqwest keeps the reason (refused, timed out, bad
                // certificate) in the source chain.
                let mut source = std::error::Error::source(err);
                while let Some(cause) = source {
                    write!(f, ": {cause}")?;
                    source = cause.source();
                }
                Ok(())
            }
            SendError::Status(status) => write!(f, "HTTP status {status}"),
            SendError::Other(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for SendError {}

impl From<reqwest::Error> for SendError {
    fn from(err: reqwest::Error) -> Self {
        // Webhook URLs and bot tokens are secrets; keep them out of the log.
        SendError::Http(err.without_url())
    }
}

/// What a test send did: the channels that were configured, and whether each
/// one accepted the message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TestOutcome {
    pub channels: Vec<String>,
    pub results: Vec<(String, bool)>,
}

impl TestOutcome {
    /// The channels whose send failed, in channel order.
    pub fn failed(&self) -> Vec<String> {
        self.results.iter().filter(|(_, ok)| !ok).map(|(id, _)| id.clone()).collect()
    }
}

struct Inner {
    config: NotificationsConfigGetter,
    runtime: Handle,
    /// Per-camera cooldown: when the last motion alert went out.
    last_motion: Mutex<HashMap<String, f64>>,
    channels: RwLock<Arc<Channels>>,
}

#[derive(Clone)]
pub struct NotificationService {
    inner: Arc<Inner>,
}

impl NotificationService {
    /// A service that sends through the built-in channels. `runtime` is where
    /// the sending happens.
    pub fn new(config: NotificationsConfigGetter, runtime: Handle) -> Self {
        Self::with_channels(config, builtin_channels(), runtime)
    }

    pub fn with_channels(
        config: NotificationsConfigGetter,
        channels: Vec<Arc<dyn NotificationChannel>>,
        runtime: Handle,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                runtime,
                last_motion: Mutex::new(HashMap::new()),
                channels: RwLock::new(Arc::new(channels)),
            }),
        }
    }

    /// The settings as they are right now.
    pub fn config(&self) -> NotificationsConfig {
        (self.inner.config)()
    }

    pub fn channels_configured(&self) -> Vec<String> {
        let config = self.config();
        self.channels()
            .iter()
            .filter(|channel| channel.configured(&config))
            .map(|channel| channel.id().to_string())
            .collect()
    }

    /// Swap the channel set (plugin reload). A send that is already running
    /// keeps the list it started with, which stays valid.
    pub fn set_channels(&self, channels: Vec<Arc<dyn NotificationChannel>>) {
        *self.inner.channels.write() = Arc::new(channels);
    }

    fn channels(&self) -> Arc<Channels> {
        self.inner.channels.read().clone()
    }

    // -- triggers ----------------------------------------------------------
    /// Raise the alert for a motion event. False when a filter or the
    /// camera's cooldown held it back, or alerts are off.
    pub fn notify_motion(&self, motion: &MotionEventData) -> bool {
        match self.motion_alert(motion, unix_now()) {
            Some(event) => {
                self.dispatch(event);
                true
            }
            None => false,
        }
    }

    /// Say more about a motion event that has already been alerted: what
    /// the people in it are doing. The same filters apply; the cooldown
    /// does not, because this is the same event, not another one. False
    /// when a filter held it back, alerts are off, or there is nothing to
    /// add.
    pub fn notify_follow_up(&self, motion: &MotionEventData) -> bool {
        let Some(activity) = motion.activity.as_deref().filter(|text| !text.is_empty()) else {
            return false;
        };
        let Some(mut event) = motion_event(&self.config(), motion) else { return false };
        event.body = activity.to_string();
        event.data.insert("activity".to_string(), json!(activity));
        event.data.insert("follow_up".to_string(), json!(true));
        // The picture went out with the first alert.
        event.image = None;
        event.image_path = None;
        self.dispatch(event);
        true
    }

    /// The alert for a motion event, unless a filter or the camera's
    /// cooldown holds it back.
    fn motion_alert(&self, motion: &MotionEventData, now: f64) -> Option<NotificationEvent> {
        let config = self.config();
        let event = motion_event(&config, motion)?;
        let mut last_motion = self.inner.last_motion.lock();
        let last = last_motion.get(&motion.camera_id).copied().unwrap_or(0.0);
        if now - last < config.cooldown_seconds {
            return None;
        }
        last_motion.insert(motion.camera_id.clone(), now);
        Some(event)
    }

    pub fn notify_camera_status(&self, camera_id: &str, name: &str, old: Option<&str>, new: &str) {
        if let Some(event) = camera_status_event(&self.config(), camera_id, name, old, new) {
            self.dispatch(event);
        }
    }

    pub fn notify_node_status(&self, node_key: &str, host: &str, online: bool) {
        if let Some(event) = node_status_event(&self.config(), node_key, host, online) {
            self.dispatch(event);
        }
    }

    pub fn notify_training(
        &self,
        run_id: i64,
        dataset_id: i64,
        status: &str,
        model_id: Option<i64>,
        metrics: Option<&JsonMap>,
    ) {
        let event = training_event(&self.config(), run_id, dataset_id, status, model_id, metrics);
        if let Some(event) = event {
            self.dispatch(event);
        }
    }

    /// Send a test message to every configured channel and wait for the
    /// outcome, so the UI can report success or failure of the test.
    pub async fn send_test(&self) -> TestOutcome {
        let channels = self.channels_configured();
        let event = NotificationEvent::new(
            "test",
            "TailCam test notification".to_string(),
            "If you can read this, your TailCam notifications are wired up. 🎉".to_string(),
            "info",
            json!({"test": true}),
        );
        let results = self.send_all(Arc::new(event)).await;
        TestOutcome { channels, results }
    }

    // -- dispatch ----------------------------------------------------------
    fn dispatch(&self, event: NotificationEvent) {
        let service = self.clone();
        // Not awaited by anyone: the caller is a motion or monitor thread
        // and must not wait for the network.
        self.inner.runtime.spawn(async move {
            service.send_all(Arc::new(event)).await;
        });
    }

    async fn send_all(&self, event: Arc<NotificationEvent>) -> Vec<(String, bool)> {
        // Read at send time: an edit made in the UI applies to the very
        // next alert.
        let config = Arc::new(self.config());
        let mut results: Vec<(String, bool)> = Vec::new();
        for channel in self.channels().iter() {
            if !channel.configured(&config) {
                continue;
            }
            let id = channel.id().to_string();
            let ok = self.safe(channel.clone(), event.clone(), config.clone()).await;
            match results.iter_mut().find(|(seen, _)| *seen == id) {
                Some(slot) => slot.1 = ok,
                None => results.push((id, ok)),
            }
        }
        results
    }

    /// Never let a channel break the app: an error and a panic inside a
    /// channel both count as a failed send, nothing more.
    async fn safe(
        &self,
        channel: Arc<dyn NotificationChannel>,
        event: Arc<NotificationEvent>,
        config: Arc<NotificationsConfig>,
    ) -> bool {
        let sending = self.inner.runtime.spawn(async move { channel.send(&event, &config).await });
        match sending.await {
            Ok(Ok(())) => true,
            Ok(Err(err)) => {
                tracing::debug!("notification channel failed: {err}");
                false
            }
            Err(err) => {
                tracing::debug!("notification channel failed: {err}");
                false
            }
        }
    }
}

pub(crate) fn unix_now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn motion_event(c: &NotificationsConfig, motion: &MotionEventData) -> Option<NotificationEvent> {
    if !c.enabled || !c.notify_motion {
        return None;
    }
    // A missing confidence and a zero one are the same thing.
    let conf = motion.confidence.filter(|value| *value != 0.0).unwrap_or(0.0);
    if c.min_confidence != 0.0 && conf < c.min_confidence {
        return None;
    }
    let label = motion.label.as_deref();
    if !c.labels.is_empty() && !c.labels.iter().any(|allowed| allowed == label.unwrap_or("")) {
        return None;
    }
    // An empty label reads as no label in the text; the payload keeps it.
    let named = label.filter(|label| !label.is_empty());
    // Someone recognised is the headline; a face nobody knows is next;
    // otherwise what was seen, as 1.x words it.
    let subject = if !motion.people.is_empty() {
        let shown = motion.people.iter().take(3).cloned().collect::<Vec<_>>().join(" & ");
        match motion.people.len().saturating_sub(3) {
            0 => shown,
            more => format!("{shown} +{more}"),
        }
    } else if motion.stranger {
        "Unknown person".to_string()
    } else {
        pytext::capitalize(named.unwrap_or("Motion"))
    };
    let title = format!("{subject} · {}", motion.camera_id);
    let body = match (motion.description.as_deref().filter(|text| !text.is_empty()), named) {
        (Some(description), _) => description.to_string(),
        (None, Some(label)) => format!("{label} ({})", pytext::percent0(conf)),
        (None, None) => "Motion detected".to_string(),
    };
    let mut event = NotificationEvent::new(
        "motion",
        title,
        body,
        "warning",
        json!({
            "camera_id": motion.camera_id,
            "label": motion.label,
            "confidence": pytext::round3(conf),
            "event_id": motion.event_id,
        }),
    );
    event.image_path = motion.image_path.clone();
    event.image = motion.image.clone();
    event.link = motion.link.clone();
    Some(event)
}

fn camera_status_event(
    c: &NotificationsConfig,
    camera_id: &str,
    name: &str,
    old: Option<&str>,
    new: &str,
) -> Option<NotificationEvent> {
    if !c.enabled || !c.notify_camera_offline {
        return None;
    }
    let bad = matches!(new, "offline" | "degraded");
    let recovered = new == "online" && matches!(old, Some("offline" | "degraded"));
    if !bad && !recovered {
        return None;
    }
    let who = if name.is_empty() { camera_id } else { name };
    Some(if bad {
        NotificationEvent::new(
            "camera",
            format!("Camera {new}: {who}"),
            format!("{who} is {new}."),
            "warning",
            json!({"camera_id": camera_id, "status": new}),
        )
    } else {
        NotificationEvent::new(
            "camera",
            format!("Camera back online: {who}"),
            format!("{who} recovered."),
            "success",
            json!({"camera_id": camera_id, "status": "online"}),
        )
    })
}

fn node_status_event(
    c: &NotificationsConfig,
    node_key: &str,
    host: &str,
    online: bool,
) -> Option<NotificationEvent> {
    // Fleet nodes share the camera up/down switch.
    if !c.enabled || !c.notify_camera_offline {
        return None;
    }
    let who = if host.is_empty() { node_key } else { host };
    Some(if !online {
        NotificationEvent::new(
            "node",
            format!("Node offline: {who}"),
            format!("Fleet node {who} is unreachable."),
            "warning",
            json!({"node_key": node_key, "online": false}),
        )
    } else {
        NotificationEvent::new(
            "node",
            format!("Node back online: {who}"),
            format!("Fleet node {who} recovered."),
            "success",
            json!({"node_key": node_key, "online": true}),
        )
    })
}

fn training_event(
    c: &NotificationsConfig,
    run_id: i64,
    dataset_id: i64,
    status: &str,
    model_id: Option<i64>,
    metrics: Option<&JsonMap>,
) -> Option<NotificationEvent> {
    if !c.enabled || !c.notify_training {
        return None;
    }
    if !matches!(status, "complete" | "error" | "stopped") {
        return None;
    }
    let severity = if status == "complete" { "success" } else { "warning" };
    let mut body = format!("Run #{run_id} (dataset #{dataset_id}) {status}.");
    if status == "complete" {
        // The first metric the trainer reported is the headline one.
        if let Some((name, value)) = metrics.and_then(|metrics| metrics.iter().next()) {
            body.push_str(&format!(" {name}={}", pytext::py_str(value)));
        }
    }
    Some(NotificationEvent::new(
        "training",
        format!("Training {status} · run #{run_id}"),
        body,
        severity,
        json!({
            "run_id": run_id,
            "dataset_id": dataset_id,
            "status": status,
            "model_id": model_id,
            "metrics": metrics.cloned().unwrap_or_default(),
        }),
    ))
}

/// The picture to attach, if there is one worth attaching: the one in
/// memory, else the thumbnail file.
pub(crate) async fn picture(event: &NotificationEvent) -> Option<Vec<u8>> {
    if let Some(image) = event.image.as_deref() {
        let fits = !image.is_empty() && image.len() as u64 <= MAX_IMAGE_BYTES;
        return fits.then(|| image.clone());
    }
    read_image(event.image_path.as_deref()).await
}

async fn read_image(path: Option<&Path>) -> Option<Vec<u8>> {
    let path = path.filter(|path| !path.as_os_str().is_empty())?;
    let metadata = tokio::fs::metadata(path).await.ok()?;
    if !metadata.is_file() || metadata.len() > MAX_IMAGE_BYTES {
        return None;
    }
    // An empty file is sent as no image at all.
    tokio::fs::read(path).await.ok().filter(|bytes| !bytes.is_empty())
}

pub(crate) fn http_client() -> Result<reqwest::Client, SendError> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let builder = reqwest::Client::builder()
        .user_agent(format!("tailcam/{}", tailcam_core::VERSION))
        .connect_timeout(TIMEOUT)
        .read_timeout(TIMEOUT)
        // A redirect is not followed; it is an answer other than 2xx, so
        // the send has failed.
        .redirect(reqwest::redirect::Policy::none())
        // A fresh connection for every message, which is what the Python
        // client did: an alert every few minutes must not trip over a kept
        // connection the far end closed long ago.
        .pool_max_idle_per_host(0);
    // Tests talk to a server on loopback, which a proxy named in the
    // environment could not reach.
    #[cfg(test)]
    let builder = builder.no_proxy();
    let client = builder.build()?;
    Ok(CLIENT.get_or_init(|| client).clone())
}

/// Read the answer to the end, then accept only 2xx.
pub(crate) async fn finish(
    sent: Result<reqwest::Response, reqwest::Error>,
) -> Result<(), SendError> {
    let mut response = sent?;
    let status = response.status();
    while response.chunk().await?.is_some() {}
    if status.is_success() {
        Ok(())
    } else {
        Err(SendError::Status(status.as_u16()))
    }
}

fn thumbnail(image: Vec<u8>) -> Result<Part, SendError> {
    Ok(Part::bytes(image).file_name("thumb.jpg").mime_str("image/jpeg")?)
}

/// The first `count` characters, as a Python slice takes them.
fn head(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

pub async fn send_discord(webhook: &str, event: &NotificationEvent) -> Result<(), SendError> {
    let mut embed = JsonMap::new();
    embed.insert("title".to_string(), json!(head(&event.title, 256)));
    embed.insert("description".to_string(), json!(head(&event.body, 2000)));
    embed.insert("color".to_string(), json!(color(&event.severity)));
    let image = picture(event).await;
    let client = http_client()?;
    let request = match image {
        Some(image) => {
            embed.insert("image".to_string(), json!({"url": "attachment://thumb.jpg"}));
            let payload = json!({"username": "TailCam", "embeds": [embed]});
            let form = Form::new()
                .text("payload_json", pytext::json_dumps(&payload))
                .part("file", thumbnail(image)?);
            client.post(webhook).multipart(form)
        }
        None => client.post(webhook).json(&json!({"username": "TailCam", "embeds": [embed]})),
    };
    finish(request.send().await).await
}

pub async fn send_telegram(
    token: &str,
    chat_id: &str,
    event: &NotificationEvent,
) -> Result<(), SendError> {
    send_telegram_via(TELEGRAM_API, token, chat_id, event).await
}

pub(crate) async fn send_telegram_via(
    api: &str,
    token: &str,
    chat_id: &str,
    event: &NotificationEvent,
) -> Result<(), SendError> {
    let base = format!("{api}/bot{token}");
    let text = format!("<b>{}</b>\n{}", esc(&event.title), esc(&event.body));
    let image = picture(event).await;
    let client = http_client()?;
    let request = match image {
        Some(image) => {
            let form = Form::new()
                .text("chat_id", chat_id.to_string())
                .text("caption", text)
                .text("parse_mode", "HTML")
                .part("photo", thumbnail(image)?);
            client.post(format!("{base}/sendPhoto")).multipart(form)
        }
        None => client
            .post(format!("{base}/sendMessage"))
            .json(&json!({"chat_id": chat_id, "text": text, "parse_mode": "HTML"})),
    };
    finish(request.send().await).await
}

pub async fn send_webhook(url: &str, event: &NotificationEvent) -> Result<(), SendError> {
    let mut payload = JsonMap::new();
    payload.insert("source".to_string(), json!("tailcam"));
    payload.insert("kind".to_string(), json!(event.kind));
    payload.insert("title".to_string(), json!(event.title));
    payload.insert("body".to_string(), json!(event.body));
    payload.insert("severity".to_string(), json!(event.severity));
    payload.insert("ts".to_string(), json!(unix_now()));
    // The event's own fields come last. One that repeats a name above
    // replaces that value where it stands.
    for (key, value) in &event.data {
        payload.insert(key.clone(), value.clone());
    }
    finish(http_client()?.post(url).json(&payload).send().await).await
}

fn esc(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels::{DiscordChannel, SendFuture, TelegramChannel, WebhookChannel};
    use axum::http::{header, StatusCode};

    fn settings(change: impl FnOnce(&mut NotificationsConfig)) -> NotificationsConfig {
        let mut config = NotificationsConfig { enabled: true, ..NotificationsConfig::default() };
        change(&mut config);
        config
    }

    fn getter(config: NotificationsConfig) -> NotificationsConfigGetter {
        Arc::new(move || config.clone())
    }

    fn service(change: impl FnOnce(&mut NotificationsConfig)) -> NotificationService {
        NotificationService::new(getter(settings(change)), Handle::current())
    }

    fn motion(camera_id: &str, label: &str, confidence: f64) -> MotionEventData {
        MotionEventData {
            camera_id: camera_id.to_string(),
            label: Some(label.to_string()),
            confidence: Some(confidence),
            ..MotionEventData::default()
        }
    }

    const NOW: f64 = 1_790_000_000.0;

    // -- filters -----------------------------------------------------------
    #[tokio::test]
    async fn disabled_service_sends_nothing() {
        let svc = service(|c| c.enabled = false);
        assert!(svc.motion_alert(&motion("cam0", "person", 0.9), NOW).is_none());
    }

    #[tokio::test]
    async fn motion_off_sends_nothing() {
        let svc = service(|c| c.notify_motion = false);
        assert!(svc.motion_alert(&motion("cam0", "person", 0.9), NOW).is_none());
    }

    #[tokio::test]
    async fn min_confidence_filters_low() {
        let svc = service(|c| {
            c.min_confidence = 0.5;
            c.cooldown_seconds = 0.0;
        });
        assert!(svc.motion_alert(&motion("cam0", "person", 0.3), NOW).is_none());
        assert!(svc.motion_alert(&motion("cam0", "person", 0.8), NOW).is_some());
        // An event without a confidence counts as zero.
        let unlabelled = MotionEventData { camera_id: "cam0".to_string(), ..Default::default() };
        assert!(svc.motion_alert(&unlabelled, NOW).is_none());
    }

    #[tokio::test]
    async fn label_allowlist_filters() {
        let svc = service(|c| {
            c.labels = vec!["person".to_string(), "vehicle".to_string()];
            c.cooldown_seconds = 0.0;
        });
        assert!(svc.motion_alert(&motion("cam0", "animal", 0.9), NOW).is_none());
        let unlabelled = MotionEventData { camera_id: "cam0".to_string(), ..Default::default() };
        assert!(svc.motion_alert(&unlabelled, NOW).is_none(), "no label is not on the list");
        let sent = svc.motion_alert(&motion("cam0", "person", 0.9), NOW).unwrap();
        assert_eq!(sent.kind, "motion");
        assert_eq!(sent.data["label"], "person");
    }

    #[tokio::test]
    async fn cooldown_per_camera() {
        let svc = service(|c| c.cooldown_seconds = 999.0);
        let mut sent = 0;
        for (camera, at) in [("cam0", NOW), ("cam0", NOW + 5.0), ("cam1", NOW + 6.0)] {
            // The second cam0 event is within the cooldown; cam1 has its own.
            sent += usize::from(svc.motion_alert(&motion(camera, "person", 0.9), at).is_some());
        }
        assert_eq!(sent, 2, "cam0 once, cam1 once");
        assert!(svc.motion_alert(&motion("cam0", "person", 0.9), NOW + 998.0).is_none());
        assert!(svc.motion_alert(&motion("cam0", "person", 0.9), NOW + 999.0).is_some());
    }

    #[tokio::test]
    async fn a_filtered_event_does_not_start_the_cooldown() {
        let svc = service(|c| {
            c.labels = vec!["person".to_string()];
            c.cooldown_seconds = 60.0;
        });
        assert!(svc.motion_alert(&motion("cam0", "animal", 0.9), NOW).is_none());
        assert!(svc.motion_alert(&motion("cam0", "person", 0.9), NOW + 1.0).is_some());
    }

    #[test]
    fn camera_status_transitions() {
        let c = settings(|_| {});
        let fired: Vec<String> = [
            (Some("online"), "offline"),
            (Some("offline"), "online"),
            (Some("online"), "online"), // no-op
        ]
        .into_iter()
        .filter_map(|(old, new)| camera_status_event(&c, "cam0", "Front", old, new))
        .map(|event| event.severity)
        .collect();
        assert_eq!(fired, ["warning", "success"]);
        // Coming online from an unknown state is not a recovery.
        assert!(camera_status_event(&c, "cam0", "Front", None, "online").is_none());
        // Going offline is news whatever came before.
        assert!(camera_status_event(&c, "cam0", "Front", None, "offline").is_some());
        let off = settings(|c| c.notify_camera_offline = false);
        assert!(camera_status_event(&off, "cam0", "Front", Some("online"), "offline").is_none());
    }

    #[test]
    fn training_only_terminal_states() {
        let c = settings(|_| {});
        assert!(training_event(&c, 1, 2, "training", None, None).is_none(), "not terminal");
        let metrics = json!({"top1": 0.9});
        let event = training_event(&c, 1, 2, "complete", None, metrics.as_object()).unwrap();
        assert_eq!(event.severity, "success");
        let off = settings(|c| c.notify_training = false);
        assert!(training_event(&off, 1, 2, "complete", None, None).is_none());
    }

    // -- channels ----------------------------------------------------------
    #[tokio::test]
    async fn channels_configured() {
        let svc = service(|c| {
            c.discord_webhook = "https://discord/x".to_string();
            c.webhook_url = "https://bot/x".to_string();
            c.telegram_token = "123:abc".to_string(); // needs the chat id too
        });
        assert_eq!(svc.channels_configured(), ["discord", "webhook"]);
    }

    #[tokio::test]
    async fn send_test_no_channels() {
        let svc = service(|_| {}); // enabled but nothing configured
        let outcome = svc.send_test().await;
        assert!(outcome.channels.is_empty());
        assert!(outcome.results.is_empty());
    }

    // -- event text (expectations produced by the Python service) -----------
    fn as_json(event: &NotificationEvent) -> Value {
        json!({
            "kind": event.kind, "title": event.title, "body": event.body,
            "severity": event.severity, "data": event.data,
        })
    }

    #[test]
    fn motion_events_read_like_the_python_ones() {
        let c = settings(|_| {});
        let event = motion_event(&c, &motion("cam0", "person", 0.9)).unwrap();
        assert_eq!(
            serde_json::to_string(&as_json(&event)).unwrap(),
            r#"{"kind":"motion","title":"Person · cam0","body":"person (90%)","severity":"warning","data":{"camera_id":"cam0","label":"person","confidence":0.9,"event_id":null}}"#
        );

        let detailed = MotionEventData {
            event_id: Some(7),
            image_path: Some(PathBuf::from("/tmp/t.jpg")),
            ..motion("/dev/video0", "PERSON walking", 0.87654)
        };
        let event = motion_event(&c, &detailed).unwrap();
        assert_eq!(event.title, "Person walking · /dev/video0");
        assert_eq!(event.body, "PERSON walking (88%)");
        assert_eq!(event.image_path.as_deref(), Some(Path::new("/tmp/t.jpg")));
        assert_eq!(
            serde_json::to_string(&event.data).unwrap(),
            r#"{"camera_id":"/dev/video0","label":"PERSON walking","confidence":0.877,"event_id":7}"#
        );

        let bare = MotionEventData { camera_id: "cam0".to_string(), ..Default::default() };
        let event = motion_event(&c, &bare).unwrap();
        assert_eq!(
            (event.title.as_str(), event.body.as_str()),
            ("Motion · cam0", "Motion detected")
        );
        assert_eq!(
            serde_json::to_string(&event.data).unwrap(),
            r#"{"camera_id":"cam0","label":null,"confidence":0.0,"event_id":null}"#
        );

        // An empty label is "no label" in the text but is passed through.
        let event = motion_event(&c, &motion("cam0", "", 0.5)).unwrap();
        assert_eq!(
            (event.title.as_str(), event.body.as_str()),
            ("Motion · cam0", "Motion detected")
        );
        assert_eq!(event.data["label"], "");
        assert_eq!(event.data["confidence"], 0.5);

        // A description replaces the generated body; an empty one does not.
        let described = MotionEventData {
            confidence: None,
            description: Some("A cat on the porch".to_string()),
            ..motion("cam0", "cat", 0.0)
        };
        assert_eq!(motion_event(&c, &described).unwrap().body, "A cat on the porch");
        let blank =
            MotionEventData { description: Some(String::new()), ..motion("cam0", "cat", 0.125) };
        assert_eq!(motion_event(&c, &blank).unwrap().body, "cat (12%)");
    }

    #[test]
    fn status_and_training_events_read_like_the_python_ones() {
        let c = settings(|_| {});
        let text = |event: Option<NotificationEvent>| {
            serde_json::to_string(&as_json(&event.unwrap())).unwrap()
        };
        assert_eq!(
            text(camera_status_event(&c, "cam0", "Front", Some("online"), "offline")),
            r#"{"kind":"camera","title":"Camera offline: Front","body":"Front is offline.","severity":"warning","data":{"camera_id":"cam0","status":"offline"}}"#
        );
        assert_eq!(
            text(camera_status_event(&c, "cam0", "", Some("online"), "degraded")),
            r#"{"kind":"camera","title":"Camera degraded: cam0","body":"cam0 is degraded.","severity":"warning","data":{"camera_id":"cam0","status":"degraded"}}"#
        );
        assert_eq!(
            text(camera_status_event(&c, "cam0", "Front", Some("degraded"), "online")),
            r#"{"kind":"camera","title":"Camera back online: Front","body":"Front recovered.","severity":"success","data":{"camera_id":"cam0","status":"online"}}"#
        );
        assert_eq!(
            text(node_status_event(&c, "pi", "pi.tail1.ts.net", false)),
            r#"{"kind":"node","title":"Node offline: pi.tail1.ts.net","body":"Fleet node pi.tail1.ts.net is unreachable.","severity":"warning","data":{"node_key":"pi","online":false}}"#
        );
        assert_eq!(
            text(node_status_event(&c, "pi", "", true)),
            r#"{"kind":"node","title":"Node back online: pi","body":"Fleet node pi recovered.","severity":"success","data":{"node_key":"pi","online":true}}"#
        );
        let off = settings(|c| c.notify_camera_offline = false);
        assert!(node_status_event(&off, "pi", "pi", false).is_none());

        let metrics = json!({"top1": 0.9, "loss": 0.25});
        assert_eq!(
            text(training_event(&c, 1, 2, "complete", None, metrics.as_object())),
            r#"{"kind":"training","title":"Training complete · run #1","body":"Run #1 (dataset #2) complete. top1=0.9","severity":"success","data":{"run_id":1,"dataset_id":2,"status":"complete","model_id":null,"metrics":{"top1":0.9,"loss":0.25}}}"#
        );
        let metrics = json!({"mAP": 1, "x": 2});
        let event = training_event(&c, 3, 4, "complete", Some(9), metrics.as_object()).unwrap();
        assert_eq!(event.body, "Run #3 (dataset #4) complete. mAP=1");
        assert_eq!(event.data["model_id"], 9);
        assert_eq!(
            text(training_event(&c, 5, 6, "error", None, json!({"top1": 0.9}).as_object())),
            r#"{"kind":"training","title":"Training error · run #5","body":"Run #5 (dataset #6) error.","severity":"warning","data":{"run_id":5,"dataset_id":6,"status":"error","model_id":null,"metrics":{"top1":0.9}}}"#
        );
        assert_eq!(
            text(training_event(&c, 5, 6, "stopped", None, None)),
            r#"{"kind":"training","title":"Training stopped · run #5","body":"Run #5 (dataset #6) stopped.","severity":"warning","data":{"run_id":5,"dataset_id":6,"status":"stopped","model_id":null,"metrics":{}}}"#
        );
        let event = training_event(&c, 5, 6, "complete", None, None).unwrap();
        assert_eq!(event.body, "Run #5 (dataset #6) complete.");
    }

    #[test]
    fn telegram_text_is_escaped_for_html() {
        assert_eq!(esc("a < b & c > d"), "a &lt; b &amp; c &gt; d");
    }

    // -- sending, against a local server ------------------------------------
    #[derive(Debug, Clone)]
    struct Seen {
        method: String,
        path: String,
        content_type: String,
        user_agent: String,
        body: Vec<u8>,
    }

    impl Seen {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.body).into_owned()
        }

        fn json(&self) -> Value {
            serde_json::from_slice(&self.body).unwrap()
        }
    }

    type Log = Arc<Mutex<Vec<Seen>>>;

    /// A server that records every request and answers with `status`.
    async fn server(status: StatusCode, location: Option<String>) -> (String, Log) {
        let log: Log = Arc::default();
        let seen = log.clone();
        let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
            let seen = seen.clone();
            let location = location.clone();
            async move {
                let (parts, body) = request.into_parts();
                let header_text = |name: header::HeaderName| {
                    parts.headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
                };
                let body = axum::body::to_bytes(body, usize::MAX).await.unwrap().to_vec();
                seen.lock().push(Seen {
                    method: parts.method.to_string(),
                    path: parts.uri.path().to_string(),
                    content_type: header_text(header::CONTENT_TYPE),
                    user_agent: header_text(header::USER_AGENT),
                    body,
                });
                let mut response = axum::response::Response::new(axum::body::Body::from("ok"));
                *response.status_mut() = status;
                if let Some(location) = location {
                    response.headers_mut().insert(header::LOCATION, location.parse().unwrap());
                }
                response
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}"), log)
    }

    async fn ok_server() -> (String, Log) {
        server(StatusCode::OK, None).await
    }

    fn event(title: &str, body: &str, severity: &str) -> NotificationEvent {
        NotificationEvent::new(
            "motion",
            title.to_string(),
            body.to_string(),
            severity,
            json!({"camera_id": "cam0", "label": "person", "confidence": 0.9, "event_id": 7}),
        )
    }

    fn jpeg(tag: &str, bytes: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "tailcam-notify-{}-{tag}-{:x}.jpg",
            std::process::id(),
            unix_now().to_bits()
        ));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|window| window == needle)
    }

    #[tokio::test]
    async fn discord_without_an_image_is_one_json_embed() {
        let (base, log) = ok_server().await;
        let url = format!("{base}/api/webhooks/1/token");
        send_discord(&url, &event("Person · cam0", "person (90%)", "warning")).await.unwrap();
        let seen = log.lock().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            (seen[0].method.as_str(), seen[0].path.as_str()),
            ("POST", "/api/webhooks/1/token")
        );
        assert_eq!(seen[0].content_type, "application/json");
        assert_eq!(seen[0].user_agent, format!("tailcam/{}", tailcam_core::VERSION));
        assert_eq!(
            seen[0].text(),
            r#"{"username":"TailCam","embeds":[{"title":"Person · cam0","description":"person (90%)","color":16757284}]}"#
        );
    }

    #[tokio::test]
    async fn discord_colours_follow_severity_and_long_text_is_cut() {
        let (base, log) = ok_server().await;
        // 300 two-byte characters: the cut is by character, not by byte.
        let title = "é".repeat(300);
        let body = "x".repeat(2500);
        for severity in ["info", "success", "something-else"] {
            send_discord(&base, &event(&title, &body, severity)).await.unwrap();
        }
        let embeds: Vec<Value> =
            log.lock().iter().map(|seen| seen.json()["embeds"][0].clone()).collect();
        assert_eq!(embeds[0]["color"], 0x5B7FFF);
        assert_eq!(embeds[1]["color"], 0x2EE6A8);
        assert_eq!(embeds[2]["color"], 0x5B7FFF, "unknown severities use the info colour");
        assert_eq!(embeds[0]["title"].as_str().unwrap().chars().count(), 256);
        assert_eq!(embeds[0]["description"].as_str().unwrap().len(), 2000);
    }

    #[tokio::test]
    async fn discord_with_an_image_uploads_it_next_to_the_payload() {
        let (base, log) = ok_server().await;
        let image = b"\xff\xd8\xff\xe0 not really a jpeg \xff\xd9";
        let path = jpeg("discord", image);
        let mut alert = event("Person · cam0", "person (90%)", "warning");
        alert.image_path = Some(path.clone());
        send_discord(&base, &alert).await.unwrap();
        std::fs::remove_file(&path).unwrap();

        let seen = log.lock().clone();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].content_type.starts_with("multipart/form-data; boundary="));
        let body = &seen[0].body;
        // The payload field is Python's `json.dumps` text: spaced, ASCII only.
        let payload = concat!(
            "Content-Disposition: form-data; name=\"payload_json\"\r\n\r\n",
            r#"{"username": "TailCam", "embeds": [{"title": "Person "#,
            "\\u00b7",
            r#" cam0", "#,
            r#""description": "person (90%)", "color": 16757284, "#,
            r#""image": {"url": "attachment://thumb.jpg"}}]}"#,
            "\r\n--"
        );
        let payload_at = find(body, payload.as_bytes()).expect("payload_json field");
        let file = "Content-Disposition: form-data; name=\"file\"; filename=\"thumb.jpg\"\r\n\
                    Content-Type: image/jpeg\r\n\r\n";
        let file_at = find(body, file.as_bytes()).expect("file field");
        assert!(payload_at < file_at, "form fields come before the file");
        let data_at = file_at + file.len();
        assert_eq!(&body[data_at..data_at + image.len()], image);
    }

    #[tokio::test]
    async fn an_image_that_is_missing_empty_or_too_big_is_left_out() {
        let (base, log) = ok_server().await;
        let empty = jpeg("empty", b"");
        let huge = jpeg("huge", b"");
        std::fs::File::options()
            .write(true)
            .open(&huge)
            .unwrap()
            .set_len(MAX_IMAGE_BYTES + 1)
            .unwrap();
        let directory = std::env::temp_dir();
        for path in [
            PathBuf::from("/nonexistent/thumb.jpg"),
            PathBuf::new(),
            empty.clone(),
            huge.clone(),
            directory,
        ] {
            let mut alert = event("t", "b", "info");
            alert.image_path = Some(path);
            send_discord(&base, &alert).await.unwrap();
        }
        std::fs::remove_file(&empty).unwrap();
        std::fs::remove_file(&huge).unwrap();
        let seen = log.lock().clone();
        assert_eq!(seen.len(), 5);
        for request in &seen {
            assert_eq!(request.content_type, "application/json");
            assert!(request.json()["embeds"][0].get("image").is_none());
        }
        assert!(read_image(None).await.is_none());
    }

    #[tokio::test]
    async fn telegram_sends_html_text_or_a_captioned_photo() {
        let (base, log) = ok_server().await;
        let mut alert = event("Person <1> · cam0", "a & b", "warning");
        send_telegram_via(&base, "123:abc", "-1001", &alert).await.unwrap();

        let image = b"\xff\xd8 jpeg bytes \xff\xd9";
        let path = jpeg("telegram", image);
        alert.image_path = Some(path.clone());
        send_telegram_via(&base, "123:abc", "-1001", &alert).await.unwrap();
        std::fs::remove_file(&path).unwrap();

        let seen = log.lock().clone();
        assert_eq!(seen.len(), 2);
        assert_eq!(
            (seen[0].method.as_str(), seen[0].path.as_str()),
            ("POST", "/bot123:abc/sendMessage")
        );
        assert_eq!(seen[0].content_type, "application/json");
        assert_eq!(
            seen[0].text(),
            r#"{"chat_id":"-1001","text":"<b>Person &lt;1&gt; · cam0</b>\na &amp; b","parse_mode":"HTML"}"#
        );

        assert_eq!(seen[1].path, "/bot123:abc/sendPhoto");
        assert!(seen[1].content_type.starts_with("multipart/form-data; boundary="));
        let body = &seen[1].body;
        let fields = [
            "Content-Disposition: form-data; name=\"chat_id\"\r\n\r\n-1001\r\n--".to_string(),
            "Content-Disposition: form-data; name=\"caption\"\r\n\r\n\
             <b>Person &lt;1&gt; · cam0</b>\na &amp; b\r\n--"
                .to_string(),
            "Content-Disposition: form-data; name=\"parse_mode\"\r\n\r\nHTML\r\n--".to_string(),
            "Content-Disposition: form-data; name=\"photo\"; filename=\"thumb.jpg\"\r\n\
             Content-Type: image/jpeg\r\n\r\n"
                .to_string(),
        ];
        let positions: Vec<usize> =
            fields.iter().map(|field| find(body, field.as_bytes()).expect(field)).collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "fields in order");
        let data_at = positions[3] + fields[3].len();
        assert_eq!(&body[data_at..data_at + image.len()], image);
    }

    #[tokio::test]
    async fn webhook_payload_is_the_event_then_its_data() {
        let (base, log) = ok_server().await;
        let before = unix_now();
        send_webhook(&format!("{base}/hook"), &event("Person · cam0", "person (90%)", "warning"))
            .await
            .unwrap();
        let seen = log.lock().clone();
        assert_eq!((seen[0].method.as_str(), seen[0].path.as_str()), ("POST", "/hook"));
        assert_eq!(seen[0].content_type, "application/json");
        let payload = seen[0].json();
        let keys: Vec<&str> = payload.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "source",
                "kind",
                "title",
                "body",
                "severity",
                "ts",
                "camera_id",
                "label",
                "confidence",
                "event_id"
            ]
        );
        let ts = payload["ts"].as_f64().unwrap();
        assert!(ts >= before && ts <= unix_now(), "ts is float epoch seconds");
        let text = seen[0].text();
        assert!(text.starts_with(
            r#"{"source":"tailcam","kind":"motion","title":"Person · cam0","body":"person (90%)","severity":"warning","ts":"#
        ));
        assert!(text
            .ends_with(r#","camera_id":"cam0","label":"person","confidence":0.9,"event_id":7}"#));
    }

    #[tokio::test]
    async fn a_data_field_named_like_a_fixed_one_replaces_it_in_place() {
        let (base, log) = ok_server().await;
        let mut alert = event("t", "b", "info");
        alert.data = json!({"kind": "custom", "extra": 1}).as_object().unwrap().clone();
        send_webhook(&base, &alert).await.unwrap();
        let payload = log.lock()[0].json();
        let keys: Vec<&str> = payload.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["source", "kind", "title", "body", "severity", "ts", "extra"]);
        assert_eq!(payload["kind"], "custom");
    }

    #[tokio::test]
    async fn anything_but_2xx_is_a_failed_send() {
        let alert = event("t", "b", "info");
        for status in
            [StatusCode::NOT_FOUND, StatusCode::INTERNAL_SERVER_ERROR, StatusCode::NOT_MODIFIED]
        {
            let (base, log) = server(status, None).await;
            let err = send_webhook(&base, &alert).await.unwrap_err();
            assert!(matches!(err, SendError::Status(code) if code == status.as_u16()), "{err}");
            assert!(send_discord(&base, &alert).await.is_err());
            assert!(send_telegram_via(&base, "t", "c", &alert).await.is_err());
            assert_eq!(log.lock().len(), 3);
        }
        let (base, _log) = server(StatusCode::NO_CONTENT, None).await;
        send_discord(&base, &alert).await.expect("Discord answers 204");
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        let (target, target_log) = ok_server().await;
        let (base, log) = server(StatusCode::FOUND, Some(format!("{target}/moved"))).await;
        let err = send_webhook(&base, &event("t", "b", "info")).await.unwrap_err();
        assert!(matches!(err, SendError::Status(302)), "{err}");
        assert_eq!(log.lock().len(), 1);
        assert!(target_log.lock().is_empty());
    }

    #[tokio::test]
    async fn an_unreachable_or_malformed_url_is_a_failed_send() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed = format!("http://{}/hook", listener.local_addr().unwrap());
        drop(listener);
        let alert = event("t", "b", "info");
        let err = send_webhook(&closed, &alert).await.unwrap_err();
        assert!(matches!(err, SendError::Http(_)));
        assert!(!err.to_string().contains("/hook"), "the URL is a secret: {err}");
        assert!(send_webhook("not a url", &alert).await.is_err());
        assert!(send_discord("example.invalid/no-scheme", &alert).await.is_err());
    }

    fn all_channels(telegram_api: &str) -> Vec<Arc<dyn NotificationChannel>> {
        vec![
            Arc::new(DiscordChannel),
            Arc::new(TelegramChannel::with_api(telegram_api)),
            Arc::new(WebhookChannel),
        ]
    }

    async fn wait_for(log: &Log, count: usize) -> Vec<Seen> {
        for _ in 0..500 {
            if log.lock().len() >= count {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        log.lock().clone()
    }

    #[tokio::test]
    async fn send_test_reports_each_channel() {
        let (good, good_log) = ok_server().await;
        let (bad, bad_log) = server(StatusCode::FORBIDDEN, None).await;
        let config = settings(|c| {
            // Disabled on purpose: the test button works before alerts are on.
            c.enabled = false;
            c.discord_webhook = format!("  {good}/discord\n");
            c.telegram_token = "123:abc".to_string();
            c.telegram_chat_id = " 42 ".to_string();
            c.webhook_url = format!("{good}/hook");
        });
        let svc = NotificationService::with_channels(
            getter(config),
            all_channels(&bad),
            Handle::current(),
        );
        let outcome = svc.send_test().await;
        assert_eq!(outcome.channels, ["discord", "telegram", "webhook"]);
        assert_eq!(
            outcome.results,
            [
                ("discord".to_string(), true),
                ("telegram".to_string(), false),
                ("webhook".to_string(), true)
            ]
        );
        assert_eq!(outcome.failed(), ["telegram"]);

        let good_seen = good_log.lock().clone();
        assert_eq!(good_seen[0].path, "/discord", "settings are stripped before use");
        assert_eq!(
            good_seen[0].json()["embeds"][0],
            json!({
                "title": "TailCam test notification",
                "description": "If you can read this, your TailCam notifications are wired up. 🎉",
                "color": 0x5B7FFF,
            })
        );
        let hook = good_seen[1].json();
        assert_eq!((hook["kind"].as_str(), hook["test"].as_bool()), (Some("test"), Some(true)));
        let telegram = bad_log.lock().clone();
        assert_eq!(telegram[0].path, "/bot123:abc/sendMessage");
        assert_eq!(telegram[0].json()["chat_id"], "42");
    }

    #[tokio::test]
    async fn alerts_are_sent_in_the_background_with_the_settings_of_the_moment() {
        let (base, log) = ok_server().await;
        let live = Arc::new(Mutex::new(settings(|c| c.cooldown_seconds = 0.0)));
        let read = live.clone();
        let svc =
            NotificationService::new(Arc::new(move || read.lock().clone()), Handle::current());

        // Nothing is configured yet: the alert passes the filters and goes nowhere.
        svc.notify_motion(&motion("cam0", "person", 0.9));
        tokio::time::sleep(Duration::from_millis(50)).await;
        // The settings API adds a webhook; no restart, no new service.
        live.lock().webhook_url = format!("{base}/hook");
        svc.notify_motion(&motion("cam0", "person", 0.9));
        svc.notify_camera_status("cam0", "Front", Some("online"), "offline");
        svc.notify_node_status("pi", "pi.tail1.ts.net", false);
        svc.notify_training(1, 2, "complete", None, json!({"top1": 0.9}).as_object());
        let seen = wait_for(&log, 4).await;
        let mut kinds: Vec<String> = seen
            .iter()
            .map(|request| request.json()["kind"].as_str().unwrap().to_string())
            .collect();
        kinds.sort();
        assert_eq!(kinds, ["camera", "motion", "node", "training"]);

        // Turned off again: nothing more goes out.
        live.lock().enabled = false;
        svc.notify_motion(&motion("cam0", "person", 0.9));
        svc.notify_camera_status("cam0", "Front", Some("offline"), "online");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(log.lock().len(), 4);
    }

    struct Fixed {
        id: &'static str,
        outcome: fn() -> Result<(), SendError>,
    }

    impl NotificationChannel for Fixed {
        fn id(&self) -> &str {
            self.id
        }

        fn name(&self) -> &str {
            "Test channel"
        }

        fn configured(&self, _config: &NotificationsConfig) -> bool {
            true
        }

        fn send<'a>(
            &'a self,
            _event: &'a NotificationEvent,
            _config: &'a NotificationsConfig,
        ) -> SendFuture<'a> {
            Box::pin(async move { (self.outcome)() })
        }
    }

    #[tokio::test]
    async fn a_channel_that_fails_or_panics_does_not_stop_the_others() {
        let svc = service(|_| {});
        assert!(svc.send_test().await.results.is_empty());
        svc.set_channels(vec![
            Arc::new(Fixed { id: "broken", outcome: || panic!("channel bug") }),
            Arc::new(Fixed { id: "refused", outcome: || Err(SendError::Other("no".to_string())) }),
            Arc::new(Fixed { id: "fine", outcome: || Ok(()) }),
        ]);
        let outcome = svc.send_test().await;
        assert_eq!(outcome.channels, ["broken", "refused", "fine"]);
        assert_eq!(
            outcome.results,
            [
                ("broken".to_string(), false),
                ("refused".to_string(), false),
                ("fine".to_string(), true)
            ]
        );
    }

    #[test]
    fn an_alert_raised_after_the_runtime_is_gone_is_dropped_quietly() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let config = settings(|c| {
            c.webhook_url = "http://127.0.0.1:9/hook".to_string();
            c.cooldown_seconds = 0.0;
        });
        let svc = NotificationService::new(getter(config), runtime.handle().clone());
        drop(runtime);
        // A motion thread can outlive the server's runtime during shutdown.
        svc.notify_motion(&motion("cam0", "person", 0.9));
        svc.notify_camera_status("cam0", "Front", Some("online"), "offline");
    }
}
