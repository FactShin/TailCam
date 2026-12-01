//! Capture products: recordings, snapshots and their thumbnails.
//!
//! Ported from `src/tailcam/media/`.

pub mod ffmpeg;
pub mod recorder;
pub mod sink;
pub mod snapshot;
pub mod storage;
pub mod timelapse;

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
    #[error("{0}")]
    Store(#[from] tailcam_store::StoreError),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}
