//! Configuration, on-disk locations, workload roles and the host profile.
//!
//! Ported from `src/tailcam/{config,paths,node,hostinfo}.py`. Nothing here
//! touches the network, the database or a camera.

pub mod config;
pub mod disk;
pub mod hostinfo;
pub mod node;
pub mod paths;
pub mod plugins;
pub mod proc;
pub mod pyjson;
pub mod update;

/// The version this build reports everywhere a version is shown.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
