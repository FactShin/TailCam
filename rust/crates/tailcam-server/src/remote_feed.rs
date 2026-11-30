//! Pulling a peer's camera over its MJPEG stream into a local frame buffer.
//!
//! Ported from `src/tailcam/cluster/remote_feed.py`. This is how a storage
//! node records and timelapses a camera attached to another node (say, a
//! Raspberry Pi): the Pi keeps doing the one cheap thing it is good at,
//! capturing and serving MJPEG, while the bigger machine pulls that stream
//! over the tailnet and runs the recorder against an ordinary frame buffer.
//! Nothing downstream knows the camera is remote.
//!
//! The pulled JPEGs are published as they arrive, never decoded here.
//!
//! A feed lives while something reads it and shuts itself down after about
//! 30 seconds of nobody waiting on the buffer, so an idle storage node holds
//! no streams open.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use parking_lot::Mutex;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use tailcam_capture::{FrameBuffer, Pixels};
use tailcam_imaging::CameraTransform;

const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const RECONNECT_MAX: Duration = Duration::from_secs(30);
/// A source that stops sending without closing the connection (a relay
/// drop, a network partition) must not hang the pull forever.
const READ_TIMEOUT: Duration = Duration::from_secs(15);
/// A JPEG frame larger than this is garbage.
const MAX_PART: usize = 16 * 1024 * 1024;

/// Everything Python's `quote(camera_id, safe="/")` leaves alone.
const CAMERA_ID: &AsciiSet =
    &NON_ALPHANUMERIC.remove(b'/').remove(b'_').remove(b'.').remove(b'-').remove(b'~');

/// Finds complete JPEG images in an MJPEG byte stream.
///
/// Boundary and header handling is deliberately loose: it scans for the
/// JPEG start and end markers, which is what every browser does, so any
/// server's multipart framing works.
#[derive(Default)]
pub struct FrameScanner {
    buffer: BytesMut,
}

fn find(haystack: &[u8], needle: [u8; 2], from: usize) -> Option<usize> {
    haystack.get(from..)?.windows(2).position(|pair| pair == needle).map(|at| at + from)
}

impl FrameScanner {
    /// Add bytes and take every frame they complete.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Bytes> {
        self.buffer.extend_from_slice(chunk);
        let mut frames = Vec::new();
        loop {
            let Some(start) = find(&self.buffer, [0xFF, 0xD8], 0) else {
                // No frame start. Keep the last byte: a marker may straddle
                // two chunks.
                let keep = self.buffer.len().min(1);
                let _ = self.buffer.split_to(self.buffer.len() - keep);
                break;
            };
            let Some(end) = find(&self.buffer, [0xFF, 0xD9], start + 2) else {
                let _ = self.buffer.split_to(start);
                if self.buffer.len() > MAX_PART {
                    self.buffer.clear();
                }
                break;
            };
            let _ = self.buffer.split_to(start);
            frames.push(self.buffer.split_to(end + 2 - start).freeze());
        }
        frames
    }
}

struct Shared {
    key: String,
    url: String,
    buffer: Arc<FrameBuffer>,
    stop: AtomicBool,
    finished: AtomicBool,
    wake: tokio::sync::Notify,
    last_error: Mutex<String>,
    frames: AtomicU64,
    started: Instant,
    /// Milliseconds after `started` of the last frame, plus one; 0 is never.
    last_frame: AtomicU64,
}

impl Shared {
    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Somebody did read this feed, and has not for a while.
    fn idle(&self) -> bool {
        let idle = self.buffer.idle_for();
        idle != Duration::MAX && idle > IDLE_TIMEOUT
    }

    async fn pull(&self, client: &reqwest::Client) -> Result<(), String> {
        let response = client.get(&self.url).send().await.map_err(|err| err.to_string())?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(format!("HTTP {}", response.status().as_u16()));
        }
        self.last_error.lock().clear();
        let mut scanner = FrameScanner::default();
        let mut stream = response.bytes_stream();
        loop {
            let chunk = tokio::select! {
                _ = self.wake.notified() => return Ok(()),
                next = tokio::time::timeout(READ_TIMEOUT, stream.next()) => next,
            };
            let chunk = match chunk {
                Err(_) => return Err("no data from the source".to_string()),
                Ok(None) => return Err("the source closed the stream".to_string()),
                Ok(Some(Err(err))) => return Err(err.to_string()),
                Ok(Some(Ok(chunk))) => chunk,
            };
            for frame in scanner.push(&chunk) {
                if self.stopping() {
                    return Ok(());
                }
                // A frame whose header does not parse is skipped.
                if self.buffer.publish(Pixels::Jpeg(frame), CameraTransform::default()).is_none() {
                    continue;
                }
                self.frames.fetch_add(1, Ordering::Relaxed);
                self.last_frame
                    .store(self.started.elapsed().as_millis() as u64 + 1, Ordering::Relaxed);
                if self.idle() {
                    tracing::info!("remote feed {} idle; closing", self.key);
                    self.stop.store(true, Ordering::Release);
                    return Ok(());
                }
            }
        }
    }

    async fn run(self: Arc<Self>, client: reqwest::Client) {
        let mut backoff = Duration::from_secs(1);
        while !self.stopping() {
            match self.pull(&client).await {
                Ok(()) => {}
                Err(error) if self.stopping() => drop(error),
                Err(error) => {
                    tracing::warn!(
                        "remote feed {}: {error} (retry in {}s)",
                        self.key,
                        backoff.as_secs()
                    );
                    *self.last_error.lock() = error;
                }
            }
            if self.stopping() {
                break;
            }
            if self.idle() {
                tracing::info!("remote feed {} idle; closing", self.key);
                break;
            }
            tokio::select! {
                _ = self.wake.notified() => break,
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(RECONNECT_MAX);
        }
        self.buffer.close();
        self.finished.store(true, Ordering::Release);
    }
}

pub struct RemoteFeed {
    shared: Arc<Shared>,
}

impl RemoteFeed {
    fn start(
        key: String,
        url: String,
        client: reqwest::Client,
        runtime: &tokio::runtime::Handle,
    ) -> Self {
        let shared = Arc::new(Shared {
            key,
            url,
            buffer: Arc::new(FrameBuffer::new()),
            stop: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            wake: tokio::sync::Notify::new(),
            last_error: Mutex::new(String::new()),
            frames: AtomicU64::new(0),
            started: Instant::now(),
            last_frame: AtomicU64::new(0),
        });
        runtime.spawn(shared.clone().run(client));
        Self { shared }
    }

    pub fn alive(&self) -> bool {
        !self.shared.finished.load(Ordering::Acquire) && !self.shared.buffer.is_closed()
    }

    /// How long since the last frame arrived (since the start, if none has).
    pub fn frame_age(&self) -> Duration {
        match self.shared.last_frame.load(Ordering::Relaxed) {
            0 => self.shared.started.elapsed(),
            stamp => self.shared.started.elapsed().saturating_sub(Duration::from_millis(stamp - 1)),
        }
    }

    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.buffer.close();
        self.shared.wake.notify_one();
    }
}

/// Feeds started on demand, keyed by `<peer key>|<camera id>`.
pub struct RemoteFeedRegistry {
    client: reqwest::Client,
    runtime: tokio::runtime::Handle,
    feeds: Mutex<HashMap<String, RemoteFeed>>,
}

pub fn feed_key(source_key: &str, camera_id: &str) -> String {
    format!("{source_key}|{camera_id}")
}

pub fn stream_url(base: &str, camera_id: &str, fps: Option<u32>) -> String {
    let url = format!("{base}/stream/{}.mjpg", utf8_percent_encode(camera_id, CAMERA_ID));
    match fps {
        Some(fps) if fps > 0 => format!("{url}?fps={fps}"),
        _ => url,
    }
}

impl RemoteFeedRegistry {
    pub fn new(runtime: tokio::runtime::Handle) -> Self {
        // No overall timeout: the stream is open-ended. A stalled stream is
        // caught by the per-read timeout in the pull loop.
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap_or_default();
        Self { client, runtime, feeds: Mutex::new(HashMap::new()) }
    }

    /// The live buffer for a peer's camera, starting the pull if needed.
    /// `base` is the peer's base URL, already resolved from its key.
    pub fn get_buffer(
        &self,
        base: &str,
        source_key: &str,
        camera_id: &str,
        fps: Option<u32>,
    ) -> Arc<FrameBuffer> {
        let key = feed_key(source_key, camera_id);
        let mut feeds = self.feeds.lock();
        if !feeds.get(&key).is_some_and(RemoteFeed::alive) {
            let url = stream_url(base, camera_id, fps);
            tracing::info!("remote feed {key} started from {base}");
            feeds.insert(
                key.clone(),
                RemoteFeed::start(key.clone(), url, self.client.clone(), &self.runtime),
            );
        }
        feeds[&key].shared.buffer.clone()
    }

    /// Feeds that have not produced a frame for `max_age`.
    pub fn stale_keys(&self, max_age: Duration) -> Vec<String> {
        self.feeds
            .lock()
            .iter()
            .filter(|(_, feed)| feed.frame_age() > max_age)
            .map(|(key, _)| key.clone())
            .collect()
    }

    pub fn stop_feed(&self, key: &str) {
        if let Some(feed) = self.feeds.lock().remove(key) {
            feed.stop();
        }
    }

    pub fn shutdown(&self) {
        for (_, feed) in self.feeds.lock().drain() {
            feed.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jpeg(fill: u8) -> Vec<u8> {
        let mut frame = vec![0xFF, 0xD8, fill, fill, fill];
        frame.extend_from_slice(&[0xFF, 0xD9]);
        frame
    }

    #[test]
    fn frames_are_found_whatever_the_framing() {
        let mut stream = Vec::new();
        for fill in [1, 2] {
            stream.extend_from_slice(
                b"--frame\r\nContent-Type: image/jpeg\r\nContent-Length: 7\r\n\r\n",
            );
            stream.extend_from_slice(&jpeg(fill));
            stream.extend_from_slice(b"\r\n");
        }
        let mut scanner = FrameScanner::default();
        let frames = scanner.push(&stream);
        assert_eq!(frames, vec![Bytes::from(jpeg(1)), Bytes::from(jpeg(2))]);
        // Another server's boundary, no Content-Length.
        let mut other = b"--xyz\r\nContent-Type: image/jpeg\r\n\r\n".to_vec();
        other.extend_from_slice(&jpeg(3));
        assert_eq!(scanner.push(&other), vec![Bytes::from(jpeg(3))]);
    }

    #[test]
    fn frames_split_across_chunks_are_reassembled() {
        let frame = jpeg(9);
        for split in 1..frame.len() {
            let mut scanner = FrameScanner::default();
            assert!(scanner.push(&frame[..split]).is_empty(), "split at {split}");
            assert_eq!(
                scanner.push(&frame[split..]),
                vec![Bytes::from(frame.clone())],
                "split at {split}"
            );
        }
        // Junk without a frame start is discarded, not accumulated.
        let mut scanner = FrameScanner::default();
        for _ in 0..100 {
            assert!(scanner.push(&[0u8; 1000]).is_empty());
        }
        assert!(scanner.buffer.len() <= 1);
    }

    #[test]
    fn stream_urls_keep_the_slashes_of_a_device_path() {
        assert_eq!(
            stream_url("http://cam:8088", "/dev/video0", Some(15)),
            "http://cam:8088/stream//dev/video0.mjpg?fps=15"
        );
        assert_eq!(
            stream_url("http://cam:8088", "front door", None),
            "http://cam:8088/stream/front%20door.mjpg"
        );
        assert_eq!(
            stream_url("http://cam:8088", "a?b#c", Some(0)),
            "http://cam:8088/stream/a%3Fb%23c.mjpg"
        );
        assert_eq!(feed_key("cam", "/dev/video0"), "cam|/dev/video0");
    }
}
