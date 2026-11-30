//! Discover connected cameras.
//!
//! Ported from `src/tailcam/camera/enumerate.py`.

use std::collections::BTreeMap;

use crate::source::{CameraDescriptor, CameraProperties, CameraSource, DeviceCapabilities};
use crate::synthetic::SyntheticSource;

/// `TAILCAM_SYNTHETIC=1` replaces every real camera with the test pattern.
pub fn use_synthetic() -> bool {
    std::env::var("TAILCAM_SYNTHETIC").as_deref() == Ok("1")
}

/// The synthetic camera. `TAILCAM_SYNTHETIC_ID` renames it, which the
/// conformance suite uses to give it a Linux device path: real camera ids
/// contain slashes, and every route must cope with them.
pub fn synthetic_descriptor() -> CameraDescriptor {
    let id = std::env::var("TAILCAM_SYNTHETIC_ID").ok().filter(|id| !id.is_empty());
    CameraDescriptor {
        id: id.unwrap_or_else(|| "synthetic-0".to_string()),
        name: "Synthetic Camera".to_string(),
        backend: "synthetic".to_string(),
    }
}

#[cfg(target_os = "linux")]
fn physical() -> Vec<CameraDescriptor> {
    crate::v4l2::enumerate()
}

#[cfg(any(windows, target_os = "macos"))]
fn physical() -> Vec<CameraDescriptor> {
    crate::native::enumerate()
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn physical() -> Vec<CameraDescriptor> {
    Vec::new()
}

/// Every camera on this host. With none, the synthetic camera is offered so
/// a new install has something to look at.
pub fn discover() -> Vec<CameraDescriptor> {
    if use_synthetic() {
        return vec![synthetic_descriptor()];
    }
    let found = physical();
    if found.is_empty() {
        tracing::info!("No physical cameras detected; offering synthetic camera.");
        return vec![synthetic_descriptor()];
    }
    found
}

/// Open the right kind of source for a descriptor.
pub fn create_source(
    descriptor: &CameraDescriptor,
    props: &CameraProperties,
) -> Box<dyn CameraSource> {
    #[cfg(target_os = "linux")]
    if descriptor.backend == "v4l2" && !use_synthetic() {
        return Box::new(crate::v4l2::V4l2Source::new(descriptor, props));
    }
    #[cfg(any(windows, target_os = "macos"))]
    if descriptor.backend != "synthetic" && !use_synthetic() {
        return Box::new(crate::native::NativeSource::new(descriptor, props));
    }
    let _ = descriptor;
    Box::new(SyntheticSource::new(props.clone()))
}

/// What a camera's device offers: formats, sizes and controls. `controls`
/// are the values this node has set, for a device that cannot report its
/// own. `None` if the device cannot be asked right now.
pub fn capabilities(
    descriptor: &CameraDescriptor,
    controls: &BTreeMap<String, i64>,
) -> Option<DeviceCapabilities> {
    #[cfg(target_os = "linux")]
    if descriptor.backend == "v4l2" && !use_synthetic() {
        let probe = crate::v4l2::probe(std::path::Path::new(&descriptor.id)).ok()?;
        return Some(crate::v4l2::describe(&probe));
    }
    (descriptor.backend == "synthetic" || use_synthetic())
        .then(|| crate::synthetic::capabilities(controls))
}
