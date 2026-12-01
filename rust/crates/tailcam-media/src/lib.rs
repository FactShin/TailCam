//! Capture products: recordings, snapshots and their thumbnails.
//!
//! Ported from `src/tailcam/media/`. Each producer writes plain files into
//! the media folder, as 1.x always did, until a storage policy is applied on
//! the node. From then on it stores what it makes as artifacts through
//! [`storage`], and the policy decides where they live.

pub mod ffmpeg;
pub mod recorder;
pub mod sink;
pub mod snapshot;
pub mod storage;
pub mod timelapse;

#[cfg(test)]
mod tests;

use tailcam_core::node::RoleDisabledError;

pub use recorder::{RecordingService, StartOptions};
pub use snapshot::{safe_filename, write_thumbnail, SnapshotService};
pub use timelapse::{TimelapseService, TimelapseStart};

#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error(transparent)]
    RoleDisabled(#[from] RoleDisabledError),
    /// A configured media folder that is not there right now: an unplugged
    /// drive. Nothing is written elsewhere in its place.
    #[error("{0}")]
    MediaRootUnavailable(String),
    #[error("Recording encoder has not stopped; its files were kept")]
    EncoderStuck,
    /// Asked to smooth a timelapse that is still capturing.
    #[error("Stop timelapse capture before smoothing its frames")]
    CaptureBusy,
    /// A refusal or failure of unified storage: the destination is full or
    /// away, the policy forbids the work, the workspace budget is spent.
    #[error(transparent)]
    Storage(#[from] tailcam_storage::Error),
    #[error("{0}")]
    Store(#[from] tailcam_store::StoreError),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl MediaError {
    /// Whether this is the kind of failure a delete reports as "could not
    /// delete" rather than as a fault: a storage refusal or a file error.
    pub(crate) fn is_refusal_or_io(&self) -> bool {
        matches!(
            self,
            Self::Io(_)
                | Self::Storage(tailcam_storage::Error::Storage(_) | tailcam_storage::Error::Io(_))
        )
    }
}
