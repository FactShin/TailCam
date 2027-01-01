//! TailCam's link to Home Assistant (new in 1.11).
//!
//! A node finds Home Assistant on the home network, is approved once on Home
//! Assistant's own page, and from then on keeps its cameras there: each one
//! as one of Home Assistant's own MJPEG cameras, with a motion and an online
//! sensor pushed through Home Assistant's app API. No MQTT broker is needed.
//!
//! This crate knows Home Assistant; it does not know the server. What it
//! needs from the node it runs in is the [`Node`] trait, which the server
//! implements, including the one thing that is the server's to do: serving
//! the camera feed for a Home Assistant that cannot reach the dashboard.

mod client;
mod discovery;
mod link;
pub mod net;
mod sensors;
mod web;

pub use discovery::FoundHome;
pub use link::{
    check_origin, mjpeg_url, slugify, snapshot_url, CameraRef, Feed, HomeAssistantLink, Node,
    CALLBACK,
};
pub use web::LinkError;
