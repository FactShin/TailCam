//! The camera source abstraction: the only code that touches a device.

use serde::{Deserialize, Deserializer, Serialize};

use crate::frame::Pixels;

/// Stable, persistable identity for a camera device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraDescriptor {
    /// Linux: the `/dev/videoN` path. macOS and Windows: an index. Synthetic:
    /// `synthetic-0`.
    pub id: String,
    pub name: String,
    /// `v4l2`, `avfoundation`, `dshow` or `synthetic`.
    pub backend: String,
}

fn lenient_u32<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    // 1.x stored these as floats ("width": 1280.0) after any settings change.
    let value = f64::deserialize(deserializer)?;
    Ok(if value.is_finite() && value > 0.0 { value.min(f64::from(u32::MAX)) as u32 } else { 0 })
}

/// Hardware-level capture properties applied to the device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CameraProperties {
    #[serde(deserialize_with = "lenient_u32")]
    pub width: u32,
    #[serde(deserialize_with = "lenient_u32")]
    pub height: u32,
    #[serde(deserialize_with = "lenient_u32")]
    pub fps: u32,
    pub brightness: Option<f64>,
    pub contrast: Option<f64>,
    pub saturation: Option<f64>,
}

impl Default for CameraProperties {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps: 30,
            brightness: None,
            contrast: None,
            saturation: None,
        }
    }
}

impl CameraProperties {
    /// The properties that have a value, in the order they are applied.
    pub fn values(&self) -> Vec<(&'static str, f64)> {
        let mut out = vec![
            ("width", f64::from(self.width)),
            ("height", f64::from(self.height)),
            ("fps", f64::from(self.fps)),
        ];
        for (name, value) in [
            ("brightness", self.brightness),
            ("contrast", self.contrast),
            ("saturation", self.saturation),
        ] {
            if let Some(value) = value {
                out.push((name, value));
            }
        }
        out
    }

    pub fn set(&mut self, name: &str, value: f64) {
        let whole = if value.is_finite() && value > 0.0 { value as u32 } else { 0 };
        match name {
            "width" => self.width = whole,
            "height" => self.height = whole,
            "fps" => self.fps = whole,
            "brightness" => self.brightness = Some(value),
            "contrast" => self.contrast = Some(value),
            "saturation" => self.saturation = Some(value),
            _ => {}
        }
    }
}

/// One open device. Every method is called on the camera's capture thread
/// only, so an implementation never needs its own locking.
pub trait CameraSource: Send {
    /// Open the device and start it streaming. Success means frames can be
    /// read, not merely that the device opened.
    fn open(&mut self) -> bool;

    /// The next frame, or `None` if the read failed.
    fn read(&mut self) -> Option<Pixels>;

    /// Advance the device by one frame without handing it on. Keeps a camera
    /// streaming while nobody consumes frames.
    fn grab(&mut self) -> bool {
        self.read().is_some()
    }

    fn set_property(&mut self, name: &str, value: f64);

    /// True when a property change can only take effect by closing and
    /// opening the device again (a new frame size on a running stream).
    fn needs_reopen(&self) -> bool {
        false
    }

    /// Why the last `open` failed, or a note about a downgraded open (720p
    /// refused, running at 480p), in words a user can act on.
    fn last_error(&self) -> String {
        String::new()
    }

    fn close(&mut self);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn properties_read_what_python_wrote() {
        let stored = r#"{"width": 1280.0, "height": 720.0, "fps": 30.0, "brightness": null, "contrast": 0.5, "saturation": null, "future": 1}"#;
        let props: CameraProperties = serde_json::from_str(stored).unwrap();
        assert_eq!((props.width, props.height, props.fps), (1280, 720, 30));
        assert_eq!(props.contrast, Some(0.5));
        // Missing keys take the defaults, as a partial update did in 1.x.
        let partial: CameraProperties = serde_json::from_str(r#"{"width": 640}"#).unwrap();
        assert_eq!((partial.width, partial.height, partial.fps), (640, 720, 30));
    }

    #[test]
    fn properties_serialize_with_every_key() {
        let json = serde_json::to_string(&CameraProperties::default()).unwrap();
        assert_eq!(
            json,
            r#"{"width":1280,"height":720,"fps":30,"brightness":null,"contrast":null,"saturation":null}"#
        );
    }
}
