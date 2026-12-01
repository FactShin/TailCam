//! Still images from a camera's latest frame, and thumbnails.
//!
//! Ported from `src/tailcam/media/snapshot.py`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{Local, TimeZone};
use tailcam_capture::{CameraManager, Frame};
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
    let stem = std::path::Path::new(source_filename).file_stem()?.to_string_lossy().into_owned();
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

    /// Save the camera's current frame. `None` if the camera is unknown or
    /// produced no frame in time.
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
        let Some(frame) = buffer.await_latest(None, Duration::from_secs(3)) else {
            return Ok(None);
        };
        let Some(image) = frame.jpeg(&StreamTransform::default(), SNAPSHOT_QUALITY, true) else {
            return Ok(None);
        };
        if let Some(service) = managed {
            return self.capture_managed(service, camera_id, trigger, &frame, &image);
        }
        let ts = tailcam_store::now();
        let filename = format!("{}_{}.jpg", safe_filename(camera_id), stamp(ts, true));
        require_media_root(&self.paths)?;
        let path = self.paths.media_dir().join(&filename);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, &image)?;
        let thumbnail = write_thumbnail(&self.paths, &frame, &filename);
        let id = self.store.add_media(&NewMedia {
            camera_id: camera_id.to_string(),
            media_type: "snapshot".to_string(),
            path: path.display().to_string(),
            thumbnail: thumbnail.map(|thumb| thumb.display().to_string()),
            created_ts: ts,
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
            created_ts: tailcam_store::now(),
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
    use super::*;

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
