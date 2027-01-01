//! What a storage operation can fail with.
//!
//! The Python service distinguishes failures by exception class, and several
//! places catch only some classes (a peer that answers nonsense is "owner
//! unavailable", a database error is not). The variants here are those
//! classes, so each `except` clause has an exact counterpart.

use tailcam_core::node::RoleDisabledError;
use thiserror::Error;

/// A refusal with a stable machine code. The HTTP layer answers
/// `{"detail": <detail>, "code": <code>}` with `status_code`.
///
/// Details are fixed strings on purpose: they never carry a peer URL, a file
/// path or the text of an underlying error.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{detail}")]
pub struct StorageError {
    pub code: &'static str,
    pub detail: &'static str,
    pub status_code: u16,
}

impl StorageError {
    /// A refusal answered with 409, the Python default.
    pub fn new(code: &'static str, detail: &'static str) -> Self {
        Self { code, detail, status_code: 409 }
    }

    pub fn with_status(code: &'static str, detail: &'static str, status_code: u16) -> Self {
        Self { code, detail, status_code }
    }
}

#[derive(Debug, Error)]
pub enum Error {
    /// Python `StorageError`.
    #[error("{0}")]
    Storage(#[from] StorageError),
    /// Python `RoleDisabledError`: the storage role is off on this node.
    #[error("{0}")]
    RoleDisabled(#[from] RoleDisabledError),
    /// Python `ValueError` and its relatives (`pydantic.ValidationError`,
    /// `KeyError`, `TypeError`, a JSON decode error): data that does not have
    /// the shape it must have.
    #[error("invalid value: {0}")]
    Value(String),
    /// Python `OSError`.
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// Python `sqlite3.Error`, including "database is locked" after the busy
    /// timeout. Never caught by the service: it surfaces as a 500.
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// Python `httpx.HTTPError`: a peer could not be reached or stopped
    /// answering. The text is for the log only.
    #[error("peer request failed: {0}")]
    Http(String),
    /// Anything else (a Python `RuntimeError`).
    #[error("{0}")]
    Internal(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn value(message: impl Into<String>) -> Self {
        Self::Value(message.into())
    }

    /// The refusal, if this is one.
    pub fn storage(&self) -> Option<&StorageError> {
        match self {
            Self::Storage(err) => Some(err),
            _ => None,
        }
    }

    /// The code of a refusal, if this is one.
    pub fn code(&self) -> Option<&'static str> {
        self.storage().map(|err| err.code)
    }
}

impl From<serde_json::Error> for Error {
    fn from(err: serde_json::Error) -> Self {
        Self::Value(err.to_string())
    }
}

impl From<tailcam_store::StoreError> for Error {
    fn from(err: tailcam_store::StoreError) -> Self {
        match err {
            tailcam_store::StoreError::Sqlite(err) => Self::Sqlite(err),
            tailcam_store::StoreError::Io { source, .. } => Self::Io(source),
            other => Self::Internal(other.to_string()),
        }
    }
}

/// Shorthand for the common `Err(StorageError(...))`.
pub(crate) fn refuse<T>(code: &'static str, detail: &'static str, status_code: u16) -> Result<T> {
    Err(Error::Storage(StorageError::with_status(code, detail, status_code)))
}
