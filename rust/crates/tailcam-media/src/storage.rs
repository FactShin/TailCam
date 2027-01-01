//! Producing content through unified storage.
//!
//! Ported from `src/tailcam/media/storage.py`. With a storage policy applied,
//! what a node produces (a snapshot, a recording, a timelapse and its frames,
//! a training sample, a model) is an artifact the policy places, on this node
//! or another, and work that needs local files (an encoder's output, a
//! training run) happens in a workspace with a fixed byte budget. Every write
//! is checked against that budget before it touches the disk; that is
//! bookkeeping, not an operating-system quota.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use serde_json::{Map, Value};
use tailcam_capture::Frame;
use tailcam_imaging::{jpeg, ops, RgbImage};
use tailcam_storage::models::{Admission, Artifact, ContentKind, StoragePolicy};
use tailcam_storage::{
    AdmitOptions, ArtifactOptions, Result, StorageError, StorageService, WorkspaceLease,
};

/// The JPEG quality of every thumbnail kept as an artifact.
pub const THUMB_QUALITY: u8 = 75;

/// Whether a storage policy is applied on this node.
pub fn enabled(service: &StorageService) -> Result<bool> {
    service.enabled()
}

/// A refusal with a fixed code and message, answered with 409.
pub(crate) fn refused(code: &'static str, detail: &'static str) -> tailcam_storage::Error {
    tailcam_storage::Error::Storage(StorageError::new(code, detail))
}

/// An upper bound on the JPEG of an image, for admission. The real size is
/// checked when the bytes arrive.
pub fn image_bound(width: u32, height: u32) -> i64 {
    i64::from(width) * i64::from(height) * 3 * 2 + 65536
}

/// The size of the thumbnail stored beside an image of `width` by `height`:
/// the same shape, at most `limit` wide, and never larger than the image.
pub fn thumbnail_size(width: u32, height: u32, limit: u32) -> (u32, u32) {
    let target = limit.min(width.max(1));
    let scaled = u64::from(height) * u64::from(target) / u64::from(width.max(1));
    (target, scaled.max(1) as u32)
}

/// A JPEG of `image` resized to `size`.
pub fn thumbnail_bytes(image: &RgbImage, size: (u32, u32), quality: u8) -> Option<Vec<u8>> {
    let small = ops::resize_exact(image, size.0, size.1).ok()?;
    jpeg::encode(&small, quality).ok()
}

/// The thumbnail of a camera frame: at most `limit` wide. A frame the camera
/// sent as JPEG is decoded no larger than the thumbnail needs.
pub fn frame_thumbnail(frame: &Frame, limit: u32) -> Option<Vec<u8>> {
    let size = thumbnail_size(frame.width, frame.height, limit);
    thumbnail_bytes(frame.rgb_at_least(size.0)?.as_ref(), size, THUMB_QUALITY)
}

/// The file a row may name for an artifact: its path when this node holds
/// the bytes, nothing when another node does.
pub fn local_path(service: &StorageService, artifact: &Artifact) -> Result<String> {
    if artifact.owner_node_id != service.node_id {
        return Ok(String::new());
    }
    Ok(service.resolve(&artifact.artifact_id)?.display().to_string())
}

/// Record that the item `legacy_id` of `namespace` is now `artifact`, so the
/// URLs that name the item keep working.
pub fn alias(
    service: &StorageService,
    namespace: &str,
    legacy_id: i64,
    variant: &str,
    artifact: &Artifact,
) -> Result<()> {
    service.catalog.alias(namespace, &legacy_id.to_string(), variant, &artifact.artifact_id)
}

/// An image to keep as an artifact of `kind`, with its thumbnail. Both are
/// already encoded; `size` is the full picture's, in pixels.
pub struct StoredImage<'a> {
    pub kind: ContentKind,
    pub size: (u32, u32),
    pub jpeg: &'a [u8],
    pub thumbnail: &'a [u8],
    pub camera_id: &'a str,
    /// Recorded on the image and on its thumbnail alike.
    pub metadata: &'a Map<String, Value>,
}

/// Store an image and its thumbnail. Both are admitted before either is
/// written, so a refusal leaves nothing half-stored. `policy` plans both
/// under one revision the caller already read.
pub fn store_image(
    service: &StorageService,
    image: &StoredImage<'_>,
    policy: Option<&StoragePolicy>,
) -> Result<(Artifact, Artifact)> {
    let snapshot;
    let policy = match policy {
        Some(policy) => policy,
        None => {
            snapshot = service.get_policy()?;
            &snapshot
        }
    };
    let admit = |kind| {
        service.admit(
            kind,
            &AdmitOptions {
                camera_id: image.camera_id,
                expected_bytes: image_bound(image.size.0, image.size.1),
                policy_snapshot: Some(policy),
                ..AdmitOptions::default()
            },
        )
    };
    let plan = admit(image.kind)?;
    let thumb_plan = admit(ContentKind::Thumbnail)?;
    let options = |parent_id: Option<String>| ArtifactOptions {
        camera_id: image.camera_id.to_string(),
        metadata: image.metadata.clone(),
        parent_id,
        mime_type: "image/jpeg".to_string(),
        ..ArtifactOptions::default()
    };
    let artifact = service.put_bytes(image.kind, image.jpeg, Some(&plan), &options(None))?;
    let thumb = service.put_bytes(
        ContentKind::Thumbnail,
        image.thumbnail,
        Some(&thumb_plan),
        &options(Some(artifact.artifact_id.clone())),
    )?;
    Ok((artifact, thumb))
}

/// What a job says about one artifact it publishes.
#[derive(Default)]
pub struct Details<'a> {
    /// `None` leaves the type unstated: a download, never shown in place.
    pub mime_type: Option<&'a str>,
    pub metadata: Map<String, Value>,
    /// The artifact this one was derived from, such as a clip for its
    /// thumbnail.
    pub parent_id: Option<&'a str>,
}

/// One job's destinations and its scratch space, both settled before the
/// job starts.
pub struct ProducerWorkspace {
    pub service: Arc<StorageService>,
    plans: HashMap<ContentKind, Admission>,
    pub lease: WorkspaceLease,
    pub max_bytes: i64,
    camera_id: String,
    /// The node whose camera this is, when this node captures for a peer.
    origin_node_id: Option<String>,
}

impl ProducerWorkspace {
    /// Admit one artifact of each kind in `kinds` and reserve a workspace.
    /// The first kind is the one the workspace is accounted to.
    pub fn new(
        service: &Arc<StorageService>,
        kinds: &[ContentKind],
        camera_id: &str,
        origin_node_id: Option<&str>,
    ) -> Result<Self> {
        let policy = service.get_policy()?;
        // Four jobs at once can each reserve a share; the service enforces
        // the total, including what failed jobs still hold.
        let max_bytes = (policy.workspace_max_bytes / 4).min(policy.artifact_max_bytes);
        let mut plans = HashMap::new();
        for kind in kinds {
            let plan = service.admit(
                *kind,
                &AdmitOptions {
                    origin_node_id,
                    camera_id,
                    requires_workspace: true,
                    policy_snapshot: Some(&policy),
                    ..AdmitOptions::default()
                },
            )?;
            plans.insert(*kind, plan);
        }
        // The workspace is admitted on its own, beside the artifacts.
        let first = kinds[0];
        let lease = service.workspace(
            first,
            max_bytes,
            &AdmitOptions { origin_node_id, camera_id, ..AdmitOptions::default() },
            plans.get(&first),
        )?;
        Ok(Self {
            service: service.clone(),
            plans,
            lease,
            max_bytes,
            camera_id: camera_id.to_string(),
            origin_node_id: origin_node_id.map(str::to_string),
        })
    }

    pub fn path(&self) -> &Path {
        &self.lease.path
    }

    /// The bytes in use. Fails if `additional` more would not fit.
    pub fn check(&self, additional: i64) -> Result<i64> {
        let used = self.lease.check()?;
        if i128::from(used) + i128::from(additional) > i128::from(self.max_bytes) {
            return Err(refused(
                "workspace_full",
                "The job's temporary workspace budget is exhausted",
            ));
        }
        Ok(used)
    }

    /// Write a file of the workspace, if it fits.
    pub fn write(&self, path: &Path, data: &[u8]) -> Result<()> {
        self.check(data.len() as i64)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Ok(std::fs::write(path, data)?)
    }

    fn options(&self, details: Details<'_>) -> ArtifactOptions {
        let mut options = ArtifactOptions {
            origin_node_id: self.origin_node_id.clone(),
            camera_id: self.camera_id.clone(),
            metadata: details.metadata,
            parent_id: details.parent_id.map(str::to_string),
            ..ArtifactOptions::default()
        };
        if let Some(mime_type) = details.mime_type {
            options.mime_type = mime_type.to_string();
        }
        options
    }

    /// Publish a finished file of the workspace as the artifact admitted
    /// for `kind`.
    pub fn finish(&self, path: &Path, kind: ContentKind, details: Details<'_>) -> Result<Artifact> {
        self.check(0)?;
        self.service.finalize(path, kind, self.plans.get(&kind), false, &self.options(details))
    }

    /// Publish bytes that never were a file as the artifact admitted for
    /// `kind`.
    pub fn put(&self, kind: ContentKind, data: &[u8], details: Details<'_>) -> Result<Artifact> {
        self.service.put_bytes(kind, data, self.plans.get(&kind), &self.options(details))
    }

    /// Give the workspace back, files and all.
    pub fn release(&self) -> Result<()> {
        self.lease.release(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnails_never_enlarge() {
        assert_eq!(thumbnail_size(100, 50, 240), (100, 50));
        assert_eq!(thumbnail_size(1280, 720, 240), (240, 135));
        assert_eq!(thumbnail_size(1280, 720, 320), (320, 180));
        assert_eq!(thumbnail_size(1000, 3, 240), (240, 1));
        assert_eq!(thumbnail_size(0, 0, 240), (1, 1));
        // The size comes from the full picture, whatever size the pixels at
        // hand were decoded at.
        let decoded_small = RgbImage::new(320, 180);
        let thumb = thumbnail_bytes(&decoded_small, thumbnail_size(1280, 720, 240), 75).unwrap();
        assert_eq!(jpeg::dimensions(&thumb), Some((240, 135)));
        assert_eq!(image_bound(1280, 720), 1280 * 720 * 6 + 65536);
    }
}
