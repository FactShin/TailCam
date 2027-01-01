//! Still images from a camera, and thumbnails.
//!
//! Ported from `src/tailcam/media/snapshot.py`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{Local, TimeZone};
use tailcam_capture::{CameraManager, Frame, ONE_SHOT_TIMEOUT};
use tailcam_core::paths::Paths;
use tailcam_imaging::{jpeg, ops, StreamTransform};
use tailcam_storage::models::ContentKind;
use tailcam_storage::StorageService;
use tailcam_store::{MediaRecord, NewMedia, Store};

use crate::storage::{self, StoredImage};
use crate::MediaError;

const THUMB_WIDTH: u32 = 320;
/// JPEG quality for a snapshot that has to be encoded. A camera that sends
/// JPEG is saved as it sent it, which is better than any re-encode.
const SNAPSHOT_QUALITY: u8 = 92;
const THUMB_QUALITY: u8 = 75;

/// A name that is safe as a file name on every OS. A camera id can be a
/// device path, and a peer's id can contain `:` or `\`.
pub fn safe_filename(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut in_run = false;
    for c in value.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
            out.push(c);
            in_run = false;
        } else if !in_run {
            out.push('_');
            in_run = true;
        }
    }
    let trimmed = out.trim_matches(|c| c == '.' || c == '_');
    if trimmed.is_empty() {
        "camera".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Local time as `YYYYmmdd-HHMMSS`, with milliseconds if asked.
pub fn stamp(ts: f64, millis: bool) -> String {
    let when = Local.timestamp_opt(ts.floor() as i64, ((ts.fract() * 1e9) as u32).min(999_999_999));
    let when = when.single().unwrap_or_else(Local::now);
    if millis {
        when.format("%Y%m%d-%H%M%S-%3f").to_string()
    } else {
        when.format("%Y%m%d-%H%M%S").to_string()
    }
}

/// Fail if a configured media folder is not there (an unplugged drive).
pub fn require_media_root(paths: &Paths) -> Result<(), MediaError> {
    paths.require_media_root().map_err(|err| MediaError::MediaRootUnavailable(err.to_string()))
}

/// Write `<stem>.jpg`, or `<stem>-2.jpg` and so on if that is taken.
///
/// Snapshots asked for at the same moment are of the same frame, so they have
/// the same time. Each still needs a file of its own: deleting one snapshot
/// must not take the other's picture with it.
fn write_new(folder: &Path, stem: &str, data: &[u8]) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(folder)?;
    let mut copy = 1;
    loop {
        let path = folder.join(match copy {
            1 => format!("{stem}.jpg"),
            _ => format!("{stem}-{copy}.jpg"),
        });
        match std::fs::File::create_new(&path) {
            Ok(mut file) => return file.write_all(data).map(|()| path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => copy += 1,
            Err(error) => return Err(error),
        }
    }
}

/// Write a 320-pixel-wide thumbnail of a frame next to the other thumbnails,
/// named after the file it stands for. `None` if it could not be written;
/// a missing thumbnail never fails the capture it belongs to.
pub fn write_thumbnail(paths: &Paths, frame: &Frame, source_filename: &str) -> Option<PathBuf> {
    let image = frame.rgb_at_least(THUMB_WIDTH)?;
    let height = ((u64::from(image.height) * u64::from(THUMB_WIDTH))
        / u64::from(image.width.max(1)))
    .max(1) as u32;
    let thumb = ops::resize_exact(&image, THUMB_WIDTH, height).ok()?;
    let encoded = jpeg::encode(&thumb, THUMB_QUALITY).ok()?;
    paths.require_media_root().ok()?;
    let stem = Path::new(source_filename).file_stem()?.to_string_lossy().into_owned();
    let path = paths.thumbnails_dir().join(format!("{stem}.jpg"));
    std::fs::create_dir_all(path.parent()?).ok()?;
    std::fs::write(&path, encoded).ok()?;
    Some(path)
}

pub struct SnapshotService {
    manager: Arc<CameraManager>,
    store: Arc<Store>,
    paths: Arc<Paths>,
    /// Unified storage, which takes the snapshots once a policy is applied.
    storage: Option<Arc<StorageService>>,
}

impl SnapshotService {
    pub fn new(manager: Arc<CameraManager>, store: Arc<Store>, paths: Arc<Paths>) -> Self {
        Self { manager, store, paths, storage: None }
    }

    /// Store snapshots through `storage` whenever a policy is applied on it.
    pub fn with_storage(mut self, storage: Arc<StorageService>) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Whether snapshots are stored as artifacts right now. If so, where one
    /// lands is the policy's decision, and this node needs no storage role
    /// of its own to take one.
    pub fn unified(&self) -> Result<bool, MediaError> {
        Ok(match &self.storage {
            Some(storage) => storage::enabled(storage)?,
            None => false,
        })
    }

    /// Save a frame captured after this call, dated by when it was captured.
    /// `None` if the camera is unknown or delivered no frame in time.
    pub fn capture(
        &self,
        camera_id: &str,
        trigger: &str,
    ) -> Result<Option<MediaRecord>, MediaError> {
        let managed = match &self.storage {
            Some(storage) if storage::enabled(storage)? => Some(storage),
            _ => None,
        };
        let Some(buffer) = self.manager.get_buffer(camera_id) else { return Ok(None) };
        let Some(frame) = buffer.await_fresh(ONE_SHOT_TIMEOUT) else { return Ok(None) };
        let Some(image) = frame.jpeg(&StreamTransform::default(), SNAPSHOT_QUALITY, true) else {
            return Ok(None);
        };
        if let Some(service) = managed {
            return self.capture_managed(service, camera_id, trigger, &frame, &image);
        }
        let stem = format!("{}_{}", safe_filename(camera_id), stamp(frame.timestamp, true));
        require_media_root(&self.paths)?;
        let path = write_new(&self.paths.media_dir(), &stem, &image)?;
        let filename = path.file_name().unwrap_or_default().to_string_lossy();
        let thumbnail = write_thumbnail(&self.paths, &frame, &filename);
        let id = self.store.add_media(&NewMedia {
            camera_id: camera_id.to_string(),
            media_type: "snapshot".to_string(),
            path: path.display().to_string(),
            thumbnail: thumbnail.map(|thumb| thumb.display().to_string()),
            created_ts: frame.timestamp,
            trigger: trigger.to_string(),
            size_bytes: image.len() as i64,
            source_host: String::new(),
        })?;
        Ok(self.store.get_media(id)?)
    }

    /// The same snapshot as two artifacts, the picture and its thumbnail,
    /// with a gallery row whose id keeps naming them.
    fn capture_managed(
        &self,
        service: &StorageService,
        camera_id: &str,
        trigger: &str,
        frame: &Frame,
        image: &[u8],
    ) -> Result<Option<MediaRecord>, MediaError> {
        // Unlike the thumbnail file 1.x wrote, this one is never enlarged.
        let Some(thumbnail) = storage::frame_thumbnail(frame, THUMB_WIDTH) else {
            return Ok(None);
        };
        let mut metadata = serde_json::Map::new();
        metadata.insert("trigger".to_string(), trigger.into());
        let stored = StoredImage {
            kind: ContentKind::Snapshot,
            size: (frame.width, frame.height),
            jpeg: image,
            thumbnail: &thumbnail,
            camera_id,
            metadata: &metadata,
        };
        let (artifact, thumb) = storage::store_image(service, &stored, None)?;
        // The row names a file only where this node holds the bytes.
        let thumb_path = storage::local_path(service, &thumb)?;
        let id = self.store.add_media(&NewMedia {
            camera_id: camera_id.to_string(),
            media_type: "snapshot".to_string(),
            path: storage::local_path(service, &artifact)?,
            thumbnail: Some(thumb_path).filter(|path| !path.is_empty()),
            created_ts: frame.timestamp,
            trigger: trigger.to_string(),
            size_bytes: artifact.size_bytes,
            source_host: String::new(),
        })?;
        storage::alias(service, "media", id, "file", &artifact)?;
        storage::alias(service, "media", id, "thumbnail", &thumb)?;
        Ok(self.store.get_media(id)?)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use parking_lot::Mutex;
    use tailcam_capture::{CameraDescriptor, CameraSource, Pixels};
    use tailcam_imaging::RgbImage;

    use super::*;

    const CAMERA: &str = "/dev/video0";
    const BITS: u32 = 12;
    const BLOCK: u32 = 32;

    /// What the test camera did, and when.
    #[derive(Default)]
    struct Log {
        /// When frame N was captured.
        captured: Vec<Instant>,
        grabs_since_read: u32,
        stalled: bool,
    }

    /// A camera whose pictures say which frame they are, in black and white
    /// blocks that survive JPEG compression.
    struct Numbered(Arc<Mutex<Log>>);

    impl CameraSource for Numbered {
        fn open(&mut self) -> bool {
            true
        }
        fn read(&mut self) -> Option<Pixels> {
            std::thread::sleep(Duration::from_millis(20));
            let mut log = self.0.lock();
            if log.stalled {
                return None;
            }
            let number = log.captured.len();
            log.captured.push(Instant::now());
            log.grabs_since_read = 0;
            let mut image = RgbImage::new(BITS * BLOCK, BLOCK);
            for y in 0..BLOCK {
                for (x, pixel) in image.row_mut(y).chunks_exact_mut(3).enumerate() {
                    if number >> (x as u32 / BLOCK) & 1 == 1 {
                        pixel.fill(255);
                    }
                }
            }
            Some(Pixels::Rgb(Arc::new(image)))
        }
        fn grab(&mut self) -> bool {
            std::thread::sleep(Duration::from_millis(20));
            let mut log = self.0.lock();
            log.grabs_since_read += 1;
            !log.stalled
        }
        fn set_property(&mut self, _name: &str, _value: f64) {}
        fn close(&mut self) {}
    }

    fn frame_number(path: &str) -> usize {
        let image = jpeg::decode(&std::fs::read(path).unwrap()).unwrap();
        let row = image.row(BLOCK / 2);
        let lit = |bit: u32| row[((bit * BLOCK + BLOCK / 2) * 3) as usize] > 127;
        (0..BITS).filter(|bit| lit(*bit)).map(|bit| 1 << bit).sum()
    }

    /// Wait until capture has stopped publishing and its last frame is old.
    fn wait_until_idle(log: &Mutex<Log>) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while log.lock().grabs_since_read < 10 {
            assert!(Instant::now() < deadline, "the camera never went idle");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_snapshot_of_an_idle_camera_is_captured_after_the_request() {
        let dir = std::env::temp_dir().join(format!("tailcam-snapshot-{}", uuid::Uuid::new_v4()));
        let paths = Arc::new(Paths::at(dir.join("config"), dir.join("data")));
        paths.ensure_dirs().unwrap();
        let store = Arc::new(Store::open(paths.database_file()).unwrap());
        let log = Arc::new(Mutex::new(Log::default()));
        let camera = log.clone();
        let manager = Arc::new(CameraManager::with_sources(
            store.clone(),
            true,
            Arc::new(|| {
                vec![CameraDescriptor {
                    id: CAMERA.into(),
                    name: "Test".into(),
                    backend: "synthetic".into(),
                }]
            }),
            Arc::new(move |_, _| Box::new(Numbered(camera.clone()))),
        ));
        manager.discover(&[]);
        let snapshots = SnapshotService::new(manager.clone(), store.clone(), paths);

        // Somebody watches for a moment, and then nobody does.
        let buffer = manager.get_buffer(CAMERA).unwrap();
        let left_behind = buffer.await_latest(None, Duration::from_secs(10)).unwrap();
        wait_until_idle(&log);

        let (asked, asked_ts) = (Instant::now(), tailcam_store::now());
        let record = snapshots.capture(CAMERA, "manual").unwrap().expect("a snapshot");
        let answered_ts = tailcam_store::now();
        // The picture itself, not its label, says which frame was saved.
        let captured = log.lock().captured[frame_number(&record.path)];
        assert!(captured > asked, "captured {:?} before the request", asked - captured);
        assert!(captured > left_behind.captured_at);
        // And it is dated by when that frame was captured.
        assert!((asked_ts..=answered_ts).contains(&record.created_ts));
        let since_asked = (captured - asked).as_secs_f64();
        assert!((record.created_ts - asked_ts - since_asked).abs() < 0.05);

        // The saving stays: with nobody waiting, the camera goes idle again.
        wait_until_idle(&log);

        // A camera that stopped delivering is a failure, not its last picture.
        log.lock().stalled = true;
        assert!(snapshots.capture(CAMERA, "manual").unwrap().is_none());
        assert_eq!(store.count_media().unwrap(), 1);

        manager.stop_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_snapshots_of_one_moment_do_not_share_a_file() {
        let dir = std::env::temp_dir().join(format!("tailcam-snapshot-{}", uuid::Uuid::new_v4()));
        let first = write_new(&dir, "cam_1", b"one").unwrap();
        let second = write_new(&dir, "cam_1", b"two").unwrap();
        assert_eq!(
            (first.clone(), second.clone()),
            (dir.join("cam_1.jpg"), dir.join("cam_1-2.jpg"))
        );
        assert_eq!(
            (std::fs::read(first).unwrap(), std::fs::read(second).unwrap()),
            (b"one".to_vec(), b"two".to_vec())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn filenames_are_safe_everywhere() {
        assert_eq!(safe_filename("/dev/video0"), "dev_video0");
        assert_eq!(safe_filename("synthetic-0"), "synthetic-0");
        assert_eq!(safe_filename("C:\\cams\\1"), "C_cams_1");
        assert_eq!(safe_filename("a  //  b"), "a_b");
        assert_eq!(safe_filename("..//.."), "camera");
        assert_eq!(safe_filename(""), "camera");
    }

    #[test]
    fn stamps_have_the_1x_shape() {
        let plain = stamp(1_790_000_000.25, false);
        assert_eq!(plain.len(), 15);
        assert_eq!(&plain[8..9], "-");
        let fine = stamp(1_790_000_000.25, true);
        assert_eq!(fine.len(), 19);
        assert!(fine.ends_with("-250"), "{fine}");
    }
}
