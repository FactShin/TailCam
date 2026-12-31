//! The camera source abstraction: the only code that touches a device.

use std::time::Instant;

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

/// One frame size a device offers in one format.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DeviceSize {
    pub width: u32,
    pub height: u32,
    /// Frames per second, highest first. Empty if the driver does not say.
    pub fps: Vec<f64>,
}

/// One pixel format a device can deliver, with the sizes it offers in it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DeviceFormat {
    /// The four-character code: `MJPG`, `YUYV`, ...
    pub format: String,
    pub description: String,
    /// The camera compresses the picture itself. Small on the wire, and
    /// passed through to viewers untouched.
    pub compressed: bool,
    pub sizes: Vec<DeviceSize>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ControlOption {
    pub value: i64,
    pub label: String,
}

/// One adjustable setting of the device itself: brightness, exposure mode,
/// focus and the like.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DeviceControl {
    /// Stable key, e.g. `white_balance_temperature_auto`.
    pub name: String,
    /// The device's own wording.
    pub label: String,
    /// `integer`, `boolean`, `menu` or `button`.
    #[serde(rename = "type")]
    pub kind: String,
    pub min: i64,
    pub max: i64,
    pub step: i64,
    pub default: i64,
    /// What the device reports now; `None` if it cannot be read.
    pub value: Option<i64>,
    /// False while another setting (an "auto" mode) holds this one.
    pub active: bool,
    pub read_only: bool,
    /// For a menu: the values that can be chosen.
    pub options: Vec<ControlOption>,
}

impl DeviceControl {
    /// Why `value` cannot be set on this control, if it cannot.
    pub fn refuses(&self, value: i64) -> Option<String> {
        if self.read_only {
            return Some("this control is read-only".to_string());
        }
        if self.kind == "menu" {
            if self.options.iter().any(|option| option.value == value) {
                return None;
            }
            let choices: Vec<String> =
                self.options.iter().map(|option| option.value.to_string()).collect();
            return Some(format!("choose one of {}", choices.join(", ")));
        }
        if value < self.min || value > self.max {
            return Some(format!("must be between {} and {}", self.min, self.max));
        }
        if self.step > 1 && (value - self.min) % self.step != 0 {
            return Some(format!("must be {} plus a multiple of {}", self.min, self.step));
        }
        None
    }
}

/// What a device offers.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct DeviceCapabilities {
    pub formats: Vec<DeviceFormat>,
    pub controls: Vec<DeviceControl>,
}

/// The key a control is stored and addressed by: its label in lower case
/// with everything else collapsed to underscores (`"Exposure, Auto"` is
/// `exposure_auto`), the convention of `v4l2-ctl`.
pub fn control_key(label: &str) -> String {
    let mut key = String::with_capacity(label.len());
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() {
            key.push(ch.to_ascii_lowercase());
        } else if !key.is_empty() && !key.ends_with('_') {
            key.push('_');
        }
    }
    key.trim_end_matches('_').to_string()
}

/// Which kind of frames to ask a device for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FormatPreference {
    /// The camera's own JPEG first (it fits several cameras on one USB bus
    /// and reaches viewers untouched), then uncompressed.
    #[default]
    Auto,
    /// Uncompressed pixels first: no compression artefacts, at the cost of
    /// USB bandwidth, so usually a lower frame rate at large sizes.
    Raw,
}

impl FormatPreference {
    pub fn as_str(self) -> &'static str {
        match self {
            FormatPreference::Auto => "auto",
            FormatPreference::Raw => "raw",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "auto" => Some(FormatPreference::Auto),
            "raw" => Some(FormatPreference::Raw),
            _ => None,
        }
    }
}

/// What the device is delivering right now.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct Delivering {
    pub format: String,
    pub width: u32,
    pub height: u32,
}

/// One open device. Every method is called on the camera's capture thread
/// only, so an implementation never needs its own locking.
pub trait CameraSource: Send {
    /// Which kind of frames to ask for. Called before `open`.
    fn set_format_preference(&mut self, _preference: FormatPreference) {}

    /// Set one device control by its key. The error says why not, in words
    /// for a log.
    fn set_control(&mut self, _name: &str, _value: i64) -> Result<(), String> {
        Err("this camera has no adjustable controls".to_string())
    }

    /// Apply stored controls after `open`. Order can matter: a manual value
    /// is refused while its "auto" mode is still on.
    fn apply_controls(&mut self, controls: &std::collections::BTreeMap<String, i64>) {
        for (name, value) in controls {
            if let Err(error) = self.set_control(name, *value) {
                tracing::debug!("control {name}={value} not applied: {error}");
            }
        }
    }

    /// The format and size the open device is delivering.
    fn delivering(&self) -> Option<Delivering> {
        None
    }

    /// What the open device offers, for a device that can only be asked
    /// through the handle that is streaming from it. `None` where it can be
    /// asked separately, or not at all.
    fn capabilities(&mut self) -> Option<DeviceCapabilities> {
        None
    }

    /// Open the device and start it streaming. Success means frames can be
    /// read, not merely that the device opened.
    fn open(&mut self) -> bool;

    /// The next frame, or `None` if the read failed.
    fn read(&mut self) -> Option<Pixels>;

    /// When the device delivered the frame `read` last returned. `None` if
    /// the source cannot tell it apart from the moment `read` returned.
    fn captured_at(&self) -> Option<Instant> {
        None
    }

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
    fn control_keys_follow_v4l2_ctl() {
        assert_eq!(control_key("Brightness"), "brightness");
        assert_eq!(
            control_key("White Balance Temperature, Auto"),
            "white_balance_temperature_auto"
        );
        assert_eq!(control_key("Exposure (Absolute)"), "exposure_absolute");
        assert_eq!(control_key("  Zoom, Absolute "), "zoom_absolute");
    }

    #[test]
    fn controls_refuse_values_they_cannot_take() {
        let mut control = DeviceControl {
            name: "focus".into(),
            label: "Focus".into(),
            kind: "integer".into(),
            min: 0,
            max: 250,
            step: 5,
            default: 0,
            value: Some(0),
            active: true,
            read_only: false,
            options: Vec::new(),
        };
        assert_eq!(control.refuses(125), None);
        assert!(control.refuses(251).unwrap().contains("between 0 and 250"));
        assert!(control.refuses(7).unwrap().contains("multiple of 5"));
        control.kind = "menu".into();
        control.options = vec![
            ControlOption { value: 1, label: "Manual".into() },
            ControlOption { value: 3, label: "Aperture priority".into() },
        ];
        assert_eq!(control.refuses(3), None);
        assert!(control.refuses(2).unwrap().contains("1, 3"));
        control.read_only = true;
        assert!(control.refuses(3).is_some());
    }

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
