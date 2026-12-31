//! The frame container and the latest-only frame buffer.
//!
//! Ported from `src/tailcam/camera/frame.py`. `FrameBuffer` is the seam
//! between one capture thread and any number of consumers (viewers, the
//! recorder, motion detection).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use parking_lot::{Condvar, Mutex};
use tailcam_imaging::{jpeg, ops, CameraTransform, RgbImage, StreamTransform};

/// How long a one-shot read waits for its frame. Waking an idle camera takes
/// up to two frame intervals, and a camera may be set to run at 1 fps.
pub const ONE_SHOT_TIMEOUT: Duration = Duration::from_secs(3);

/// A frame as the camera delivered it.
#[derive(Clone)]
pub enum Pixels {
    /// One complete JPEG image (a webcam's MJPEG mode).
    Jpeg(Bytes),
    Rgb(Arc<RgbImage>),
}

type EncodeKey = ((u64, u64, u64, u32), u8);
type EncodeCell = Arc<OnceLock<Option<Bytes>>>;

/// One captured frame, shared by every consumer.
///
/// Decoded pixels and encoded JPEGs are computed at most once per frame, on
/// first use, and dropped with the frame.
pub struct Frame {
    pub seq: u64,
    /// When it was captured, in seconds since the Unix epoch.
    pub timestamp: f64,
    /// The same moment on the monotonic clock, which never steps.
    pub captured_at: Instant,
    source: Pixels,
    transform: CameraTransform,
    /// Size after the camera's rotation.
    pub width: u32,
    pub height: u32,
    rgb: OnceLock<Option<Arc<RgbImage>>>,
    encodes: Mutex<Vec<(EncodeKey, EncodeCell)>>,
}

impl Frame {
    fn new(
        seq: u64,
        source: Pixels,
        transform: CameraTransform,
        captured_at: Instant,
    ) -> Option<Self> {
        let (width, height) = match &source {
            Pixels::Jpeg(data) => jpeg::dimensions(data)?,
            Pixels::Rgb(image) => (image.width, image.height),
        };
        let (width, height) =
            if transform.swaps_axes() { (height, width) } else { (width, height) };
        let now =
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        let timestamp = now - captured_at.elapsed().as_secs_f64();
        Some(Self {
            seq,
            timestamp,
            captured_at,
            source,
            transform,
            width,
            height,
            rgb: OnceLock::new(),
            encodes: Mutex::new(Vec::new()),
        })
    }

    /// The camera's own JPEG bytes, when it sent JPEG and nothing rotates it.
    pub fn native_jpeg(&self) -> Option<&Bytes> {
        match &self.source {
            Pixels::Jpeg(data) if self.transform.is_identity() => Some(data),
            _ => None,
        }
    }

    /// Full-size pixels with the camera's rotation and flip applied.
    /// `None` if the camera sent a JPEG that does not decode.
    pub fn rgb(&self) -> Option<Arc<RgbImage>> {
        self.rgb
            .get_or_init(|| {
                let image = match &self.source {
                    Pixels::Rgb(image) => image.clone(),
                    Pixels::Jpeg(data) => Arc::new(jpeg::decode(data).ok()?),
                };
                if self.transform.is_identity() {
                    Some(image)
                } else {
                    Some(Arc::new(self.transform.apply(&image)))
                }
            })
            .clone()
    }

    /// Pixels at least `min_width` wide, as small as is cheap to produce.
    ///
    /// For a JPEG frame this decodes at a reduced scale, which is several
    /// times cheaper than a full decode. Motion detection and small tiles use
    /// it; they never need the full picture.
    pub fn rgb_at_least(&self, min_width: u32) -> Option<Arc<RgbImage>> {
        if let Some(full) = self.rgb.get() {
            return full.clone();
        }
        match &self.source {
            Pixels::Jpeg(data) if min_width < self.width => {
                // Ask in the camera's own orientation, then rotate the small
                // image. Turned on its side, the wanted width is a height.
                let wanted = if self.transform.swaps_axes() {
                    (u64::from(min_width) * u64::from(self.height))
                        .div_ceil(u64::from(self.width.max(1))) as u32
                } else {
                    min_width
                };
                let image = jpeg::decode_at_least(data, wanted).ok()?;
                Some(Arc::new(if self.transform.is_identity() {
                    image
                } else {
                    self.transform.apply(&image)
                }))
            }
            _ => self.rgb(),
        }
    }

    fn render(&self, view: &StreamTransform, quality: u8) -> Option<Bytes> {
        let image = if view.zoom <= 1.0 && view.max_width > 0 && view.max_width < self.width {
            // Only shrinking: start from the cheapest sufficient decode.
            let small = self.rgb_at_least(view.max_width)?;
            ops::resize_max_width(&small, view.max_width).ok()?
        } else {
            let full = self.rgb()?;
            if view.is_identity_for(full.width) {
                return jpeg::encode(&full, quality).ok().map(Bytes::from);
            }
            view.apply(&full).ok()?
        };
        jpeg::encode(&image, quality).ok().map(Bytes::from)
    }

    /// This frame as a JPEG for one view of it.
    ///
    /// With `native_ok`, a frame the camera already delivered as JPEG is
    /// returned untouched when the view does not change the picture: no
    /// decode, no re-compression, the camera's full quality. Otherwise it is
    /// rendered once per (view, quality) and shared by every viewer asking
    /// for the same thing: a dashboard grid, a video wall, HomeKit's ffmpeg
    /// and a phone can all watch one camera for the cost of one encode.
    pub fn jpeg(&self, view: &StreamTransform, quality: u8, native_ok: bool) -> Option<Bytes> {
        if native_ok && view.is_identity_for(self.width) {
            if let Some(native) = self.native_jpeg() {
                return Some(native.clone());
            }
        }
        let key = (view.key(), quality.clamp(1, 100));
        let cell = {
            let mut encodes = self.encodes.lock();
            match encodes.iter().find(|(existing, _)| *existing == key) {
                Some((_, cell)) => cell.clone(),
                None => {
                    let cell = EncodeCell::default();
                    encodes.push((key, cell.clone()));
                    cell
                }
            }
        };
        // Outside the lock: a second viewer of the same view waits for this
        // encode instead of repeating it, and other views are not blocked.
        cell.get_or_init(|| self.render(view, key.1)).clone()
    }
}

struct Slot {
    frame: Option<Arc<Frame>>,
    next_seq: u64,
}

/// Holds only the most recent frame and wakes waiters on each publish.
pub struct FrameBuffer {
    slot: Mutex<Slot>,
    published: Condvar,
    published_async: tokio::sync::Notify,
    closed: AtomicBool,
    created: Instant,
    /// When a consumer last waited, in nanoseconds since `created`, plus one;
    /// 0 means never. Lets capture idle when nobody watches, and lets a
    /// pulled remote feed notice nobody is reading and shut down.
    last_wait: AtomicU64,
}

impl Default for FrameBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameBuffer {
    pub fn new() -> Self {
        Self {
            slot: Mutex::new(Slot { frame: None, next_seq: 0 }),
            published: Condvar::new(),
            published_async: tokio::sync::Notify::new(),
            closed: AtomicBool::new(false),
            created: Instant::now(),
            last_wait: AtomicU64::new(0),
        }
    }

    /// Publish a frame captured just now. `None` if a JPEG frame has no
    /// readable header; such a frame is dropped rather than handed to viewers.
    pub fn publish(&self, pixels: Pixels, transform: CameraTransform) -> Option<Arc<Frame>> {
        self.publish_captured(pixels, transform, Instant::now())
    }

    /// [`publish`](Self::publish) a frame the device delivered at `captured_at`.
    pub fn publish_captured(
        &self,
        pixels: Pixels,
        transform: CameraTransform,
        captured_at: Instant,
    ) -> Option<Arc<Frame>> {
        let mut slot = self.slot.lock();
        let frame = Arc::new(Frame::new(slot.next_seq, pixels, transform, captured_at)?);
        slot.next_seq += 1;
        slot.frame = Some(frame.clone());
        drop(slot);
        self.published.notify_all();
        self.published_async.notify_waiters();
        Some(frame)
    }

    pub fn latest(&self) -> Option<Arc<Frame>> {
        self.slot.lock().frame.clone()
    }

    fn touch(&self) {
        let nanos = self.created.elapsed().as_nanos().min(u128::from(u64::MAX - 1)) as u64;
        self.last_wait.store(nanos + 1, Ordering::Relaxed);
    }

    /// How long since a consumer last waited on this buffer; `Duration::MAX`
    /// if none ever did.
    pub fn idle_for(&self) -> Duration {
        match self.last_wait.load(Ordering::Relaxed) {
            0 => Duration::MAX,
            stamp => self.created.elapsed().saturating_sub(Duration::from_nanos(stamp - 1)),
        }
    }

    /// Block until a frame other than `last_seq` is available, the timeout
    /// passes, or the buffer closes. For capture-side threads.
    ///
    /// With no `last_seq` to go by, the frame can be old: capture stops
    /// publishing while nobody waits here. To read a single frame, use
    /// [`await_fresh`](Self::await_fresh).
    pub fn await_latest(&self, last_seq: Option<u64>, timeout: Duration) -> Option<Arc<Frame>> {
        self.await_frame(timeout, |frame| Some(frame.seq) != last_seq)
    }

    /// Block until a frame captured after this call is available.
    ///
    /// For one-shot reads (a snapshot, one detection). Waiting here also
    /// wakes an idle capture loop. `None` if the timeout passes or the buffer
    /// closes first, never an older frame.
    pub fn await_fresh(&self, timeout: Duration) -> Option<Arc<Frame>> {
        let asked = Instant::now();
        self.await_frame(timeout, |frame| frame.captured_at > asked)
    }

    fn await_frame(
        &self,
        timeout: Duration,
        wanted: impl Fn(&Frame) -> bool,
    ) -> Option<Arc<Frame>> {
        self.touch();
        let deadline = Instant::now() + timeout;
        let mut slot = self.slot.lock();
        loop {
            if self.is_closed() {
                return None;
            }
            if let Some(frame) = slot.frame.as_ref().filter(|frame| wanted(frame)) {
                return Some(frame.clone());
            }
            if self.published.wait_until(&mut slot, deadline).timed_out() {
                return None;
            }
        }
    }

    /// The async form of [`await_latest`](Self::await_latest), for request
    /// handlers. Holds no thread while it waits.
    pub async fn wait_latest(
        &self,
        last_seq: Option<u64>,
        timeout: Duration,
    ) -> Option<Arc<Frame>> {
        self.wait_frame(timeout, |frame| Some(frame.seq) != last_seq).await
    }

    /// The async form of [`await_fresh`](Self::await_fresh).
    pub async fn wait_fresh(&self, timeout: Duration) -> Option<Arc<Frame>> {
        let asked = Instant::now();
        self.wait_frame(timeout, |frame| frame.captured_at > asked).await
    }

    async fn wait_frame(
        &self,
        timeout: Duration,
        wanted: impl Fn(&Frame) -> bool,
    ) -> Option<Arc<Frame>> {
        self.touch();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // Register for the wake-up before looking, so a publish between
            // the look and the wait is not missed.
            let notified = self.published_async.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_closed() {
                return None;
            }
            if let Some(frame) = self.latest().filter(|frame| wanted(frame)) {
                return Some(frame);
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return None;
            }
        }
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        // Take the lock so a waiter between its check and its wait is woken.
        drop(self.slot.lock());
        self.published.notify_all();
        self.published_async.notify_waiters();
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

/// A read side that follows its camera across restarts.
///
/// Restarting a camera replaces its buffer with a fresh one and closes the
/// old. A consumer holding the old buffer would spin (a closed buffer returns
/// at once) and never see the new camera. `FrameConsumer` re-acquires the
/// live buffer when its current one closes; when there is none (the camera
/// was removed) it reports `ended` so the caller's loop can exit.
pub struct FrameConsumer {
    buffer: Arc<FrameBuffer>,
    reacquire: Option<Box<dyn Fn() -> Option<Arc<FrameBuffer>> + Send>>,
    last_seq: Option<u64>,
    pub ended: bool,
}

impl FrameConsumer {
    pub fn new(buffer: Arc<FrameBuffer>) -> Self {
        Self { buffer, reacquire: None, last_seq: None, ended: false }
    }

    pub fn following(
        buffer: Arc<FrameBuffer>,
        reacquire: impl Fn() -> Option<Arc<FrameBuffer>> + Send + 'static,
    ) -> Self {
        Self { buffer, reacquire: Some(Box::new(reacquire)), last_seq: None, ended: false }
    }

    pub fn buffer(&self) -> &Arc<FrameBuffer> {
        &self.buffer
    }

    /// The next frame newer than the last one returned, or `None` on timeout.
    /// Callers stop when `ended` is set and carry on after a plain `None`.
    pub fn next_frame(&mut self, timeout: Duration) -> Option<Arc<Frame>> {
        if let Some(frame) = self.buffer.await_latest(self.last_seq, timeout) {
            self.last_seq = Some(frame.seq);
            return Some(frame);
        }
        if self.buffer.is_closed() {
            match self.reacquire.as_ref().and_then(|reacquire| reacquire()) {
                Some(fresh) if !fresh.is_closed() => {
                    self.buffer = fresh;
                    self.last_seq = None; // a fresh buffer restarts at 0
                }
                _ => self.ended = true,
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(width: u32, height: u32, value: u8) -> Pixels {
        Pixels::Rgb(Arc::new(RgbImage {
            width,
            height,
            data: vec![value; (width * height * 3) as usize],
        }))
    }

    fn identity() -> CameraTransform {
        CameraTransform::default()
    }

    #[test]
    fn sequence_starts_at_zero_and_only_the_latest_is_kept() {
        let buffer = FrameBuffer::new();
        assert!(buffer.latest().is_none());
        assert_eq!(buffer.publish(image(4, 2, 1), identity()).unwrap().seq, 0);
        assert_eq!(buffer.publish(image(4, 2, 2), identity()).unwrap().seq, 1);
        let latest = buffer.latest().unwrap();
        assert_eq!((latest.seq, latest.width, latest.height), (1, 4, 2));
    }

    #[test]
    fn waiting_returns_only_a_different_frame() {
        let buffer = Arc::new(FrameBuffer::new());
        assert_eq!(buffer.idle_for(), Duration::MAX);
        assert!(buffer.await_latest(None, Duration::from_millis(20)).is_none());
        assert!(buffer.idle_for() < Duration::from_secs(5));
        buffer.publish(image(4, 2, 1), identity());
        assert_eq!(buffer.await_latest(None, Duration::from_millis(20)).unwrap().seq, 0);
        assert!(buffer.await_latest(Some(0), Duration::from_millis(20)).is_none());
        let publisher = buffer.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            publisher.publish(image(4, 2, 2), identity());
        });
        assert_eq!(buffer.await_latest(Some(0), Duration::from_secs(5)).unwrap().seq, 1);
        thread.join().unwrap();
    }

    #[test]
    fn a_fresh_frame_is_one_captured_after_the_request() {
        let buffer = Arc::new(FrameBuffer::new());
        buffer.publish(image(4, 2, 1), identity());
        // The frame a camera nobody watches left behind.
        assert_eq!(buffer.await_latest(None, Duration::from_millis(20)).unwrap().seq, 0);
        assert!(buffer.await_fresh(Duration::from_millis(20)).is_none());
        // Published after the request but captured before it: still too old.
        let captured_before = Instant::now();
        let publisher = buffer.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            publisher.publish_captured(image(4, 2, 2), identity(), captured_before);
            std::thread::sleep(Duration::from_millis(30));
            publisher.publish(image(4, 2, 3), identity());
        });
        let asked = Instant::now();
        let frame = buffer.await_fresh(Duration::from_secs(5)).unwrap();
        assert_eq!(frame.seq, 2);
        assert!(frame.captured_at > asked);
        thread.join().unwrap();
        buffer.close();
        assert!(buffer.await_fresh(Duration::from_secs(5)).is_none());
    }

    #[tokio::test]
    async fn an_async_reader_gets_a_fresh_frame_too() {
        let buffer = Arc::new(FrameBuffer::new());
        buffer.publish(image(4, 2, 1), identity());
        assert!(buffer.wait_fresh(Duration::from_millis(20)).await.is_none());
        let publisher = buffer.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            publisher.publish(image(4, 2, 2), identity());
        });
        assert_eq!(buffer.wait_fresh(Duration::from_secs(5)).await.unwrap().seq, 1);
    }

    #[test]
    fn a_frame_is_dated_by_its_capture_not_its_publishing() {
        let captured_at = Instant::now();
        std::thread::sleep(Duration::from_millis(200));
        let frame =
            FrameBuffer::new().publish_captured(image(4, 2, 1), identity(), captured_at).unwrap();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        assert!(now - frame.timestamp >= 0.19, "{}", now - frame.timestamp);
    }

    #[test]
    fn closing_wakes_waiters() {
        let buffer = Arc::new(FrameBuffer::new());
        let closer = buffer.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            closer.close();
        });
        let started = Instant::now();
        assert!(buffer.await_latest(None, Duration::from_secs(10)).is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(buffer.is_closed());
        thread.join().unwrap();
    }

    #[tokio::test]
    async fn async_waiters_see_publishes_and_close() {
        let buffer = Arc::new(FrameBuffer::new());
        assert!(buffer.wait_latest(None, Duration::from_millis(20)).await.is_none());
        let publisher = buffer.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            publisher.publish(image(4, 2, 1), identity());
        });
        assert_eq!(buffer.wait_latest(None, Duration::from_secs(5)).await.unwrap().seq, 0);
        let closer = buffer.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            closer.close();
        });
        assert!(buffer.wait_latest(Some(0), Duration::from_secs(5)).await.is_none());
    }

    #[test]
    fn a_consumer_follows_its_camera_to_a_new_buffer() {
        let first = Arc::new(FrameBuffer::new());
        let second = Arc::new(FrameBuffer::new());
        first.publish(image(4, 2, 1), identity());
        let next = second.clone();
        let mut consumer = FrameConsumer::following(first.clone(), move || Some(next.clone()));
        assert_eq!(consumer.next_frame(Duration::from_millis(20)).unwrap().seq, 0);
        first.close();
        second.publish(image(4, 2, 2), identity());
        assert!(consumer.next_frame(Duration::from_millis(20)).is_none());
        assert!(!consumer.ended);
        // The new buffer's first frame is seq 0 again, and is still delivered.
        assert_eq!(consumer.next_frame(Duration::from_millis(20)).unwrap().seq, 0);
        second.close();
        let mut orphan = FrameConsumer::new(second);
        assert!(orphan.next_frame(Duration::from_millis(20)).is_none());
        assert!(orphan.ended);
    }

    #[test]
    fn a_camera_jpeg_passes_through_untouched_when_the_view_allows() {
        let source = jpeg::encode(&RgbImage::new(640, 360), 95).unwrap();
        let buffer = FrameBuffer::new();
        let frame = buffer.publish(Pixels::Jpeg(Bytes::from(source.clone())), identity()).unwrap();
        assert_eq!((frame.width, frame.height), (640, 360));
        let full = StreamTransform { max_width: 1280, ..Default::default() };
        assert_eq!(frame.jpeg(&full, 80, true).unwrap(), source);
        // Asked to re-encode, or to change the picture: a new JPEG.
        assert_ne!(frame.jpeg(&full, 80, false).unwrap(), source);
        let small = StreamTransform { max_width: 320, ..Default::default() };
        let tile = frame.jpeg(&small, 80, true).unwrap();
        assert_eq!(jpeg::dimensions(&tile), Some((320, 180)));
        // Same view and quality: the same bytes, encoded once.
        assert!(frame.jpeg(&small, 80, true).unwrap().as_ptr() == tile.as_ptr());
    }

    #[test]
    fn rotation_applies_to_size_pixels_and_jpeg() {
        let source = jpeg::encode(&RgbImage::new(640, 360), 90).unwrap();
        let turned = CameraTransform { rotation: 90, flip_h: false, flip_v: false };
        let buffer = FrameBuffer::new();
        let frame = buffer.publish(Pixels::Jpeg(Bytes::from(source.clone())), turned).unwrap();
        assert_eq!((frame.width, frame.height), (360, 640));
        assert!(frame.native_jpeg().is_none());
        // Before anything decoded the full frame, a small request decodes small.
        let small = frame.rgb_at_least(90).unwrap();
        assert_eq!((small.width, small.height), (90, 160));
        let rendered = frame.jpeg(&StreamTransform::default(), 80, true).unwrap();
        assert_eq!(jpeg::dimensions(&rendered), Some((360, 640)));
        // Once the full frame exists it is reused rather than decoded again.
        assert_eq!(frame.rgb_at_least(90).unwrap().width, 360);
    }

    #[test]
    fn an_unreadable_jpeg_is_not_published() {
        let buffer = FrameBuffer::new();
        assert!(buffer.publish(Pixels::Jpeg(Bytes::from_static(b"junk")), identity()).is_none());
        assert!(buffer.latest().is_none());
    }
}
