//! Unified storage: one catalog of everything a node keeps, wherever it lives.
//!
//! Ported from `src/tailcam/storage/` and `src/tailcam/web/storage_peers.py`.
//!
//! Every stored object (a recording, a snapshot, a timelapse frame, a model)
//! is an *artifact* with a stable id, a checksum and an owner node. A
//! *location* is a registered directory on some node's disk. A *policy* says
//! which node and location each kind of content should go to. Content
//! reaches its owner through a resumable *transfer*, whether the owner is
//! this node or another one, and a *migration* moves existing content
//! between locations under review.
//!
//! | Module | Python source | What it holds |
//! |---|---|---|
//! | [`models`] | `storage/models.py` | The wire contracts and their JSON |
//! | [`catalog`] | `storage/catalog.py` | The artifact journal and change feed |
//! | [`locations`] | `storage/locations.py` | Registered roots, identity checks, reservations |
//! | [`policy`] | `storage/policy.py` | Which destination a piece of content gets |
//! | [`transfers`] | `storage/transfers.py` | The receiving side of a transfer |
//! | [`service`], [`outbound`] | `storage/service.py` | Admission, publication, the delivery queue |
//! | [`migration`] | `storage/migration.py` | Reviewed copy and move jobs |
//! | [`peers`] | `web/storage_peers.py` | Node ids to peer addresses |
//!
//! The service is blocking code, as it is in Python: it reads and writes
//! files, hashes them, and holds database transactions across that work on
//! purpose. Call it from blocking threads, never from an async task.

use std::sync::Arc;

use tailcam_core::node::RoleDisabledError;

pub mod catalog;
pub mod db;
pub mod error;
mod fsx;
pub mod http;
pub mod lax;
pub mod locations;
pub mod migration;
pub mod models;
pub mod outbound;
pub mod peers;
pub mod policy;
pub mod service;
pub mod transfers;

#[cfg(test)]
mod tests;

pub use catalog::{ArtifactCatalog, ArtifactFilter};
pub use error::{Error, Result, StorageError};
pub use locations::{LocationChange, LocationRegistry, Registration};
pub use migration::MigrationService;
pub use peers::{ApprovedPeer, PeerRegistry, StoragePeerDirectory};
pub use service::{AdmitOptions, ArtifactOptions, StorageService, WorkspaceLease};
pub use transfers::TransferReceiver;

/// Asks whether this node runs the storage role. Work that would write
/// content here calls it first and stops with its error.
pub type RoleCheck = Arc<dyn Fn() -> std::result::Result<(), RoleDisabledError> + Send + Sync>;

/// Maps a node id to the base URL that node is reached at, if it is an
/// approved peer and currently online.
pub type ResolvePeer = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
