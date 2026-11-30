//! Training: datasets, samples, the model registry, training runs and the
//! active-learning loop.
//!
//! Ported from `src/tailcam/training/` and `src/tailcam/activelearning/`.
//! Everything that needs torch, a vision-language model or the Label Studio
//! SDK is reached through the traits in [`tailcam_ai::addon`]; this crate is
//! the bookkeeping around them, and all of it is native.
//!
//! | Module | Python source | What it holds |
//! |---|---|---|
//! | [`training`] | `training/service.py` | Collection, datasets, samples, boxes, models, runs |
//! | [`export`] | `training/runner.py` | Laying a dataset out for the trainer |
//! | [`active`] | `activelearning/service.py` | The watch, label, review, sync, train loop |
//! | [`backends`] | `activelearning/backends.py` | The models that can label frames |
//! | [`managed`] | `media/storage.py` | The same work under unified storage |
//!
//! The services are blocking code, as in Python: they read frames, write
//! files and wait on models. Call them from blocking threads.

use tailcam_ai::addon::LabelStudioError;
use tailcam_core::node::RoleDisabledError;

pub mod active;
pub mod backends;
pub mod export;
pub mod managed;
mod pyrandom;
mod pytext;
pub mod training;

#[cfg(test)]
mod tests;

pub use active::{route_frame, ActiveLearningService, SessionStats};
pub use training::{Roles, TrainingService};

/// Why a training operation did not happen. The variants are the exception
/// classes the Python handlers tell apart, because each maps to its own
/// HTTP status.
#[derive(Debug, thiserror::Error)]
pub enum StudioError {
    #[error(transparent)]
    RoleDisabled(#[from] RoleDisabledError),
    /// Python `ValueError`: something about the request or the data makes
    /// the operation impossible. The message is written for a person.
    #[error("{0}")]
    Invalid(String),
    /// Python `RuntimeError`: the operation is possible, but not now or not
    /// on this machine.
    #[error("{0}")]
    Unavailable(String),
    #[error(transparent)]
    LabelStudio(#[from] LabelStudioError),
    /// A refusal or failure of unified storage.
    #[error(transparent)]
    Storage(#[from] tailcam_storage::Error),
    #[error(transparent)]
    Store(#[from] tailcam_store::StoreError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The settings file could not be written.
    #[error("{0}")]
    Config(String),
}

pub type Result<T> = std::result::Result<T, StudioError>;

impl StudioError {
    /// A refusal of unified storage with a fixed code and message.
    pub(crate) fn refused(code: &'static str, detail: &'static str) -> Self {
        Self::Storage(tailcam_storage::Error::Storage(tailcam_storage::StorageError::new(
            code, detail,
        )))
    }
}
