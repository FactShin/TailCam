//! The marketplace's alert and automation plugins, built in.
//!
//! In 1.x these were Python files loaded into the server
//! (`marketplace/plugins/ntfy_notifier.py`, `slack_notifier.py` and
//! `event_logger.py`). Here the same behaviour is part of the binary. The
//! server switches each one on while its published plugin file is installed
//! and enabled (see `tailcam_core::plugins::NATIVE`), and each reads the same
//! `[plugins.settings.<name>]` table it always did.
//!
//! Two things differ from the Python files, both on purpose:
//!
//! * A send that fails is reported as failed. The Python plugins logged the
//!   error and returned normally, so a test send always claimed success.
//! * ntfy titles may hold any text. The Python plugin handed the title to
//!   its HTTP client as a header, which refused anything outside ASCII, so
//!   every alert whose title has a "·" in it (all motion, camera and node
//!   alerts) was dropped.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION};
use serde_json::json;
use tailcam_core::config::NotificationsConfig;

use crate::channels::{NotificationChannel, SendFuture};
use crate::pytext;
use crate::service::{
    finish, http_client, unix_now, MotionEventData, NotificationEvent, SendError,
};

/// One plugin's settings table, `[plugins.settings.<name>]`, as it is right
/// now. An absent table is an empty one.
pub type PluginSettings = Arc<dyn Fn(&str) -> toml::Table + Send + Sync>;

/// `str(settings.get(key) or "")`: the value as text, or nothing when it is
/// absent or one of the values Python counts as false.
pub fn setting(settings: &toml::Table, key: &str) -> String {
    match settings.get(key) {
        Some(toml::Value::String(text)) => text.clone(),
        Some(toml::Value::Integer(0)) | Some(toml::Value::Boolean(false)) | None => String::new(),
        Some(toml::Value::Integer(number)) => number.to_string(),
        Some(toml::Value::Float(number)) if *number == 0.0 => String::new(),
        Some(toml::Value::Float(number)) => pytext::float_repr(*number),
        Some(toml::Value::Boolean(true)) => "True".to_string(),
        Some(toml::Value::Datetime(when)) => when.to_string(),
        // A list or a table is not something any of these settings take.
        Some(toml::Value::Array(_)) | Some(toml::Value::Table(_)) => String::new(),
    }
}

/// A header value holding `text`. Bytes outside ASCII go out as UTF-8, which
/// ntfy reads; a control character would end the header, so it becomes a
/// space.
pub(crate) fn header_text(text: &str) -> Result<HeaderValue, SendError> {
    let clean: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    HeaderValue::from_bytes(clean.as_bytes())
        .map_err(|_| SendError::Other("the text cannot be sent as a header".to_string()))
}

// -- ntfy ---------------------------------------------------------------------

/// Phone push through ntfy.sh or a self-hosted ntfy server.
///
/// ```toml
/// [plugins.settings.ntfy]
/// topic = "my-tailcam-alerts"     # pick something unguessable
/// server = "https://ntfy.sh"      # or your own server
/// token = ""                      # optional access token
/// priority = "default"            # min | low | default | high | urgent
/// ```
#[derive(Clone)]
pub struct NtfyChannel {
    settings: PluginSettings,
}

impl NtfyChannel {
    pub fn new(settings: PluginSettings) -> Self {
        Self { settings }
    }
}

fn ntfy_tag(severity: &str) -> &'static str {
    match severity {
        "warning" => "warning",
        "success" => "white_check_mark",
        _ => "movie_camera",
    }
}

async fn send_ntfy(settings: toml::Table, event: &NotificationEvent) -> Result<(), SendError> {
    let topic = setting(&settings, "topic").trim().to_string();
    if topic.is_empty() {
        return Ok(());
    }
    let server = match setting(&settings, "server") {
        server if server.is_empty() => "https://ntfy.sh".to_string(),
        server => server.trim_end_matches('/').to_string(),
    };
    let priority = match setting(&settings, "priority") {
        priority if priority.is_empty() => "default".to_string(),
        priority => priority,
    };
    let mut headers = HeaderMap::new();
    headers.insert(HeaderName::from_static("title"), header_text(&event.title)?);
    headers.insert(HeaderName::from_static("priority"), header_text(&priority)?);
    headers.insert(
        HeaderName::from_static("tags"),
        HeaderValue::from_static(ntfy_tag(&event.severity)),
    );
    let token = setting(&settings, "token");
    if !token.is_empty() {
        let mut value = header_text(&format!("Bearer {token}"))?;
        value.set_sensitive(true);
        headers.insert(AUTHORIZATION, value);
    }
    let body = if event.body.is_empty() { &event.title } else { &event.body };
    let request =
        http_client()?.post(format!("{server}/{topic}")).headers(headers).body(body.clone());
    finish(request.send().await).await
}

impl NotificationChannel for NtfyChannel {
    fn id(&self) -> &str {
        "ntfy"
    }

    fn name(&self) -> &str {
        "ntfy"
    }

    fn configured(&self, _config: &NotificationsConfig) -> bool {
        !setting(&(self.settings)("ntfy"), "topic").trim().is_empty()
    }

    fn send<'a>(
        &'a self,
        event: &'a NotificationEvent,
        _config: &'a NotificationsConfig,
    ) -> SendFuture<'a> {
        Box::pin(send_ntfy((self.settings)("ntfy"), event))
    }
}

// -- Slack --------------------------------------------------------------------

/// Alerts to a Slack channel through an incoming webhook.
///
/// ```toml
/// [plugins.settings.slack]
/// webhook_url = "https://hooks.slack.com/services/..."
/// ```
#[derive(Clone)]
pub struct SlackChannel {
    settings: PluginSettings,
    /// Tests post to a local server, which is plain HTTP.
    any_scheme: bool,
}

impl SlackChannel {
    pub fn new(settings: PluginSettings) -> Self {
        Self { settings, any_scheme: false }
    }
}

async fn send_slack(url: String, event: &NotificationEvent) -> Result<(), SendError> {
    if url.is_empty() {
        return Ok(());
    }
    let text = if event.body.is_empty() {
        format!("*{}*", event.title)
    } else {
        format!("*{}*\n{}", event.title, event.body)
    };
    finish(http_client()?.post(url).json(&json!({ "text": text })).send().await).await
}

impl NotificationChannel for SlackChannel {
    fn id(&self) -> &str {
        "slack"
    }

    fn name(&self) -> &str {
        "Slack"
    }

    fn configured(&self, _config: &NotificationsConfig) -> bool {
        let url = setting(&(self.settings)("slack"), "webhook_url");
        url.starts_with("https://") || (self.any_scheme && !url.is_empty())
    }

    fn send<'a>(
        &'a self,
        event: &'a NotificationEvent,
        _config: &'a NotificationsConfig,
    ) -> SendFuture<'a> {
        Box::pin(send_slack(setting(&(self.settings)("slack"), "webhook_url"), event))
    }
}

// -- the motion event log -------------------------------------------------------

/// Appends every motion event to a file, one JSON object per line, for `jq`,
/// a spreadsheet or your own automation. It sees every event, whatever the
/// notification filters say.
///
/// ```toml
/// [plugins.settings.event_logger]
/// path = ""    # blank = <data-dir>/motion-events.jsonl
/// ```
#[derive(Clone)]
pub struct EventLogger {
    settings: PluginSettings,
    data_dir: PathBuf,
}

impl EventLogger {
    pub fn new(settings: PluginSettings, data_dir: &Path) -> Self {
        Self { settings, data_dir: data_dir.to_path_buf() }
    }

    pub fn path(&self) -> PathBuf {
        let configured = setting(&(self.settings)("event_logger"), "path");
        match configured.trim() {
            "" => self.data_dir.join("motion-events.jsonl"),
            path => PathBuf::from(path),
        }
    }

    /// One line, written the way Python's `json.dumps` writes it.
    fn line(event: &MotionEventData, now: f64) -> String {
        let image = event.image_path.as_ref().map(|path| path.to_string_lossy().into_owned());
        let mut record = serde_json::Map::new();
        record.insert("ts".to_string(), json!(now));
        record.insert("camera_id".to_string(), json!(event.camera_id));
        record.insert("label".to_string(), json!(event.label));
        record.insert("confidence".to_string(), json!(event.confidence));
        record.insert("description".to_string(), json!(event.description));
        record.insert("event_id".to_string(), json!(event.event_id));
        record.insert("image_path".to_string(), json!(image));
        pytext::json_dumps(&serde_json::Value::Object(record))
    }

    /// Record one event. A failure is the caller's to log; it must never
    /// reach motion detection.
    pub fn on_motion(&self, event: &MotionEventData) -> std::io::Result<()> {
        let path = self.path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut line = Self::line(event, unix_now());
        line.push('\n');
        // One write per event, so two cameras never interleave within a line.
        std::fs::OpenOptions::new().create(true).append(true).open(path)?.write_all(line.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use parking_lot::Mutex;

    fn settings(text: &str) -> PluginSettings {
        let all: toml::Table = toml::from_str(text).unwrap();
        Arc::new(move |name| match all.get(name) {
            Some(toml::Value::Table(table)) => table.clone(),
            _ => toml::Table::new(),
        })
    }

    #[derive(Debug, Clone)]
    struct Seen {
        path: String,
        headers: HeaderMap,
        body: Vec<u8>,
    }

    impl Seen {
        fn header(&self, name: &str) -> String {
            self.headers
                .get(name)
                .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
                .unwrap_or_default()
        }
    }

    type Log = Arc<Mutex<Vec<Seen>>>;

    async fn server(status: StatusCode) -> (String, Log) {
        let log: Log = Arc::default();
        let seen = log.clone();
        let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
            let seen = seen.clone();
            async move {
                let (parts, body) = request.into_parts();
                let body = axum::body::to_bytes(body, usize::MAX).await.unwrap().to_vec();
                seen.lock().push(Seen {
                    path: parts.uri.path().to_string(),
                    headers: parts.headers,
                    body,
                });
                status
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}"), log)
    }

    fn event(title: &str, body: &str, severity: &str) -> NotificationEvent {
        NotificationEvent {
            kind: "motion".to_string(),
            title: title.to_string(),
            body: body.to_string(),
            severity: severity.to_string(),
            ..NotificationEvent::default()
        }
    }

    #[test]
    fn settings_read_as_python_read_them() {
        let table: toml::Table = toml::from_str(
            "topic = \" cams \"\nport = 8080\nzero = 0\non = true\noff = false\nratio = 2.5\n\
             list = [1]",
        )
        .unwrap();
        let read = |key: &str| setting(&table, key);
        assert_eq!(read("topic"), " cams ");
        assert_eq!(read("port"), "8080");
        assert_eq!((read("zero"), read("off"), read("missing")), Default::default());
        assert_eq!((read("on").as_str(), read("ratio").as_str()), ("True", "2.5"));
        assert_eq!(read("list"), "");
    }

    #[tokio::test]
    async fn ntfy_posts_the_body_with_title_priority_and_tag() {
        let (base, log) = server(StatusCode::OK).await;
        let config = NotificationsConfig::default();
        let channel = NtfyChannel::new(settings(&format!(
            "[ntfy]\ntopic = \" porch \"\nserver = \"{base}/\"\ntoken = \"tk_secret\"\n\
             priority = \"high\""
        )));
        assert!(channel.configured(&config));
        channel.send(&event("Person · cam0", "person (90%)", "warning"), &config).await.unwrap();
        // With no body, the title is the message.
        channel.send(&event("Camera back", "", "success"), &config).await.unwrap();
        channel.send(&event("Line\nbreak", "x", "info"), &config).await.unwrap();

        let seen = log.lock().clone();
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[0].path, "/porch");
        assert_eq!(seen[0].body, b"person (90%)");
        // The title that 1.x could not send.
        assert_eq!(seen[0].header("title"), "Person · cam0");
        assert_eq!(seen[0].header("priority"), "high");
        assert_eq!(seen[0].header("tags"), "warning");
        assert_eq!(seen[0].header("authorization"), "Bearer tk_secret");
        assert_eq!(seen[1].body, b"Camera back");
        assert_eq!(seen[1].header("tags"), "white_check_mark");
        assert_eq!(seen[2].header("title"), "Line break");
        assert_eq!(seen[2].header("tags"), "movie_camera");
    }

    #[tokio::test]
    async fn ntfy_defaults_and_failures() {
        let config = NotificationsConfig::default();
        let unset = NtfyChannel::new(settings("[ntfy]\ntopic = \"  \""));
        assert!(!unset.configured(&config));
        // Nothing to send to is not an error.
        unset.send(&event("t", "b", "info"), &config).await.unwrap();

        let (base, log) = server(StatusCode::FORBIDDEN).await;
        let channel =
            NtfyChannel::new(settings(&format!("[ntfy]\ntopic = 7\nserver = \"{base}\"")));
        let refused = channel.send(&event("t", "b", "info"), &config).await;
        assert!(matches!(refused, Err(SendError::Status(403))), "{refused:?}");
        let seen = log.lock().clone();
        assert_eq!(seen[0].path, "/7");
        assert_eq!(seen[0].header("priority"), "default");
        assert_eq!(seen[0].header("authorization"), "");
    }

    #[tokio::test]
    async fn slack_posts_bold_title_and_body() {
        let (base, log) = server(StatusCode::OK).await;
        let config = NotificationsConfig::default();
        let table = settings(&format!("[slack]\nwebhook_url = \"{base}/services/T/B/x\""));
        // Only an https webhook counts as configured outside tests.
        assert!(!SlackChannel::new(table.clone()).configured(&config));
        let https = settings("[slack]\nwebhook_url = \"https://hooks.slack.com/services/T/B/x\"");
        assert!(SlackChannel::new(https).configured(&config));

        let channel = SlackChannel { settings: table, any_scheme: true };
        assert!(channel.configured(&config));
        channel.send(&event("Person · cam0", "person (90%)", "warning"), &config).await.unwrap();
        channel.send(&event("Camera back", "", "success"), &config).await.unwrap();
        let seen = log.lock().clone();
        assert_eq!(seen[0].path, "/services/T/B/x");
        assert_eq!(seen[0].header("content-type"), "application/json");
        let first: serde_json::Value = serde_json::from_slice(&seen[0].body).unwrap();
        assert_eq!(first, json!({"text": "*Person · cam0*\nperson (90%)"}));
        let second: serde_json::Value = serde_json::from_slice(&seen[1].body).unwrap();
        assert_eq!(second, json!({"text": "*Camera back*"}));
    }

    #[test]
    fn the_event_log_is_one_python_style_json_object_per_line() {
        let dir = std::env::temp_dir().join(format!("tailcam-events-{:x}", unix_now().to_bits()));
        let logger = EventLogger::new(settings(""), &dir);
        assert_eq!(logger.path(), dir.join("motion-events.jsonl"));
        let labelled = MotionEventData {
            camera_id: "cam0".to_string(),
            label: Some("person".to_string()),
            confidence: Some(0.9),
            description: Some("Someone at the door".to_string()),
            event_id: Some(7),
            image_path: Some(PathBuf::from("/data/thumbs/7.jpg")),
            ..MotionEventData::default()
        };
        assert_eq!(
            EventLogger::line(&labelled, 1_790_000_000.25),
            r#"{"ts": 1790000000.25, "camera_id": "cam0", "label": "person", "confidence": 0.9, "description": "Someone at the door", "event_id": 7, "image_path": "/data/thumbs/7.jpg"}"#
        );
        let bare = MotionEventData { camera_id: "café".to_string(), ..Default::default() };
        assert_eq!(
            EventLogger::line(&bare, 1.5),
            r#"{"ts": 1.5, "camera_id": "caf\u00e9", "label": null, "confidence": null, "description": null, "event_id": null, "image_path": null}"#
        );

        logger.on_motion(&labelled).unwrap();
        logger.on_motion(&bare).unwrap();
        let written = std::fs::read_to_string(logger.path()).unwrap();
        let lines: Vec<serde_json::Value> =
            written.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["event_id"], 7);
        assert_eq!(lines[1]["camera_id"], "café");

        // A configured path wins, and its folder is made on first use.
        let elsewhere = dir.join("deep/er/log.jsonl");
        let text = format!("[event_logger]\npath = {:?}", elsewhere.to_string_lossy());
        let moved = EventLogger::new(settings(&text), &dir);
        moved.on_motion(&bare).unwrap();
        assert!(elsewhere.is_file());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
