//! Camera capture: sources, the latest-frame buffer, capture workers and the
//! camera registry.
//!
//! Ported from `src/tailcam/camera/`. One thread per camera reads the device
//! and publishes to a [`FrameBuffer`], which only ever holds the newest
//! frame: a slow consumer drops frames and can never stall capture.
//!
//! A frame stays in the form the camera delivered it. A webcam that sends
//! JPEG is not decoded unless a consumer asks for pixels, so a viewer who
//! wants the picture as it is costs a memory copy, and the picture is the
//! camera's own, not a re-compression of it.

pub mod enumerate;
pub mod frame;
pub mod manager;
#[cfg(any(windows, target_os = "macos"))]
pub mod native;
pub mod source;
pub mod synthetic;
#[cfg(target_os = "linux")]
pub mod v4l2;
pub mod worker;

pub use frame::{Frame, FrameBuffer, FrameConsumer, Pixels, ONE_SHOT_TIMEOUT};
pub use manager::{
    CameraManager, CameraSnapshot, DetectionOverrides, MotionOverrides, StreamDefaults,
    StreamOverrides, StreamSettings, WatchOverrides,
};
pub use source::{
    CameraDescriptor, CameraProperties, CameraSource, ControlOption, Delivering,
    DeviceCapabilities, DeviceControl, DeviceFormat, DeviceSize, FormatPreference,
};
pub use worker::{CameraStatus, CameraWorker, DeviceSettings};
