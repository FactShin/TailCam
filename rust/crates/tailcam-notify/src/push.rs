//! Phone push, built in: alerts to an ntfy topic, with the picture.
//!
//! New in 2.0. ntfy is a free app for iOS and Android that shows whatever is
//! published to a topic, through the public server or one of your own. The
//! marketplace's ntfy plugin (see `plugins`) sends a line of text. This
//! channel is part of the program, set up in the dashboard, and sends what a
//! phone alert about a camera wants:
//!
//! * the picture, attached, so the notification shows who is at the door;
//! * high priority for a warning, so it is not held back as a low-key one;
//! * a link, so a tap opens the event.
//!
//! Its settings are the `[watch.push]` table.

use std::sync::Arc;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION};
use tailcam_core::config::{NotificationsConfig, PushConfig};

use crate::channels::{NotificationChannel, SendFuture};
use crate::plugins::header_text;
use crate::service::{finish, http_client, picture, NotificationEvent, SendError};

/// The push settings as they are right now.
pub type PushSettings = Arc<dyn Fn() -> PushConfig + Send + Sync>;

const PUBLIC_SERVER: &str = "https://ntfy.sh";

#[derive(Clone)]
pub struct PushChannel {
    settings: PushSettings,
}

impl PushChannel {
    pub fn new(settings: PushSettings) -> Self {
        Self { settings }
    }
}

fn tag(severity: &str) -> &'static str {
    match severity {
        "warning" => "warning",
        "success" => "white_check_mark",
        _ => "movie_camera",
    }
}

/// A warning should reach the phone as one. Everything else is ordinary.
fn priority(severity: &str) -> &'static str {
    if severity == "warning" {
        "high"
    } else {
        "default"
    }
}

pub(crate) async fn send_push(
    settings: PushConfig,
    event: &NotificationEvent,
) -> Result<(), SendError> {
    let topic = settings.topic.trim();
    if topic.is_empty() {
        return Ok(());
    }
    let server = match settings.server.trim().trim_end_matches('/') {
        "" => PUBLIC_SERVER,
        server => server,
    };
    let mut headers = HeaderMap::new();
    headers.insert(HeaderName::from_static("title"), header_text(&event.title)?);
    headers.insert(
        HeaderName::from_static("priority"),
        HeaderValue::from_static(priority(&event.severity)),
    );
    headers.insert(HeaderName::from_static("tags"), HeaderValue::from_static(tag(&event.severity)));
    if !settings.token.is_empty() {
        let mut value = header_text(&format!("Bearer {}", settings.token))?;
        value.set_sensitive(true);
        headers.insert(AUTHORIZATION, value);
    }
    if let Some(link) = event.link.as_deref().filter(|link| !link.is_empty()) {
        headers.insert(HeaderName::from_static("click"), header_text(link)?);
    }
    let words = if event.body.is_empty() { &event.title } else { &event.body };
    let url = format!("{server}/{topic}");
    let client = http_client()?;
    let request = match picture(event).await {
        // The picture is the body of the request, which is how ntfy takes
        // an attachment; the words ride in a header beside it.
        Some(image) => {
            headers.insert(HeaderName::from_static("message"), header_text(words)?);
            headers
                .insert(HeaderName::from_static("filename"), HeaderValue::from_static("alert.jpg"));
            client.put(url).headers(headers).body(image)
        }
        None => client.post(url).headers(headers).body(words.clone()),
    };
    finish(request.send().await).await
}

impl NotificationChannel for PushChannel {
    fn id(&self) -> &str {
        "push"
    }

    fn name(&self) -> &str {
        "Phone push"
    }

    fn configured(&self, _config: &NotificationsConfig) -> bool {
        !(self.settings)().topic.trim().is_empty()
    }

    fn send<'a>(
        &'a self,
        event: &'a NotificationEvent,
        _config: &'a NotificationsConfig,
    ) -> SendFuture<'a> {
        Box::pin(send_push((self.settings)(), event))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;

    use super::*;

    /// One request as a tiny server saw it.
    #[derive(Debug, Clone, Default)]
    struct Seen {
        line: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Seen {
        fn header(&self, name: &str) -> String {
            self.headers
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
                .unwrap_or_default()
        }
    }

    /// Accepts `count` requests, answers each with `status`, and returns them.
    fn serve(count: usize, status: u16) -> (String, std::thread::JoinHandle<Vec<Seen>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let handle = std::thread::spawn(move || {
            for _ in 0..count {
                let (mut stream, _) = listener.accept().unwrap();
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head_end, length) = loop {
                    let read = stream.read(&mut chunk).unwrap();
                    raw.extend_from_slice(&chunk[..read]);
                    if let Some(at) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&raw[..at]).to_lowercase();
                        let length = head
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        break (at + 4, length);
                    }
                    assert!(read > 0, "the request ended before its headers did");
                };
                while raw.len() < head_end + length {
                    let read = stream.read(&mut chunk).unwrap();
                    raw.extend_from_slice(&chunk[..read]);
                }
                let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
                let mut lines = head.split("\r\n");
                let line = lines.next().unwrap_or_default().to_string();
                let headers = lines
                    .filter_map(|line| line.split_once(':'))
                    .map(|(key, value)| (key.trim().to_lowercase(), value.trim().to_string()))
                    .collect();
                seen.lock().unwrap().push(Seen {
                    line,
                    headers,
                    body: raw[head_end..head_end + length].to_vec(),
                });
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(reply.as_bytes()).unwrap();
            }
            let seen = seen.lock().unwrap().clone();
            seen
        });
        (address, handle)
    }

    fn alert() -> NotificationEvent {
        NotificationEvent {
            kind: "motion".to_string(),
            title: "Person · Front door".to_string(),
            body: "person (92%)".to_string(),
            severity: "warning".to_string(),
            ..NotificationEvent::default()
        }
    }

    fn to(server: &str) -> PushConfig {
        PushConfig {
            server: format!("{server}/"),
            topic: " house-alerts ".to_string(),
            token: "tk_secret".to_string(),
            link_base: String::new(),
        }
    }

    #[tokio::test]
    async fn a_picture_goes_as_the_body_with_the_words_beside_it() {
        let (server, seen) = serve(1, 200);
        let jpeg = vec![0xFF, 0xD8, 1, 2, 3, 0xFF, 0xD9];
        let mut event = alert();
        event.image = Some(Arc::new(jpeg.clone()));
        event.link = Some("https://cam.example.ts.net/events".to_string());
        send_push(to(&server), &event).await.unwrap();
        let seen = seen.join().unwrap();
        assert_eq!(seen[0].line, "PUT /house-alerts HTTP/1.1");
        assert_eq!(seen[0].body, jpeg);
        assert_eq!(seen[0].header("filename"), "alert.jpg");
        assert_eq!(seen[0].header("title"), "Person · Front door");
        assert_eq!(seen[0].header("message"), "person (92%)");
        assert_eq!(seen[0].header("priority"), "high");
        assert_eq!(seen[0].header("tags"), "warning");
        assert_eq!(seen[0].header("click"), "https://cam.example.ts.net/events");
        assert_eq!(seen[0].header("authorization"), "Bearer tk_secret");
    }

    #[tokio::test]
    async fn without_a_picture_the_words_are_the_body() {
        let (server, seen) = serve(2, 200);
        let mut settings = to(&server);
        settings.token.clear();
        send_push(settings.clone(), &alert()).await.unwrap();
        let mut quiet = alert();
        quiet.severity = "info".to_string();
        quiet.body.clear();
        quiet.title = "Line\nbreak".to_string();
        send_push(settings, &quiet).await.unwrap();
        let seen = seen.join().unwrap();
        assert_eq!(seen[0].line, "POST /house-alerts HTTP/1.1");
        assert_eq!(seen[0].body, b"person (92%)");
        assert_eq!(seen[0].header("filename"), "");
        assert_eq!(seen[0].header("click"), "");
        assert_eq!(seen[0].header("authorization"), "");
        // Not a warning: ordinary priority. No body: the title is the words.
        assert_eq!(seen[1].header("priority"), "default");
        assert_eq!(seen[1].header("tags"), "movie_camera");
        assert_eq!(seen[1].header("title"), "Line break");
        assert_eq!(seen[1].body, b"Line\nbreak");
    }

    #[tokio::test]
    async fn no_topic_sends_nothing_and_a_refusal_is_a_failure() {
        let channel = PushChannel::new(Arc::new(PushConfig::default));
        let config = NotificationsConfig::default();
        assert!(!channel.configured(&config));
        assert_eq!((channel.id(), channel.name()), ("push", "Phone push"));
        // Nothing listens on this address; with no topic it is never tried.
        let nowhere =
            PushConfig { server: "http://127.0.0.1:1".to_string(), ..PushConfig::default() };
        send_push(nowhere, &alert()).await.unwrap();

        let (server, seen) = serve(1, 403);
        let settings = to(&server);
        let channel = {
            let settings = settings.clone();
            PushChannel::new(Arc::new(move || settings.clone()))
        };
        assert!(channel.configured(&config));
        let refused = channel.send(&alert(), &config).await;
        assert!(matches!(refused, Err(SendError::Status(403))), "{refused:?}");
        seen.join().unwrap();
    }
}
