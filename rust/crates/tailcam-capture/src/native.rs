//! Windows and macOS cameras, through Media Foundation and AVFoundation.
//!
//! The device work is done by the `nokhwa` crate. This module adapts it to
//! [`CameraSource`]: the same open ladder as the Linux source (the camera's
//! own JPEG first, then uncompressed), frames handed on in the form the
//! device delivered them, and the device's controls reported with their
//! ranges.
//!
//! Not yet run on a physical camera: it is checked by compiling for both
//! systems. See docs/rust-port/HARDWARE_CHECKLIST.md.

use std::collections::BTreeMap;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use nokhwa::utils::{
    ApiBackend, CameraFormat, CameraIndex, ControlValueDescription, ControlValueSetter,
    FrameFormat, KnownCameraControl, KnownCameraControlFlag, RequestedFormat, RequestedFormatType,
    Resolution,
};
use nokhwa::{Buffer, Camera};
use tailcam_imaging::{jpeg, yuv};

use crate::frame::Pixels;
use crate::source::{
    control_key, CameraDescriptor, CameraProperties, CameraSource, ControlOption, Delivering,
    DeviceCapabilities, DeviceControl, DeviceFormat, DeviceSize, FormatPreference,
};

/// The backend name stored with each camera.
pub const BACKEND: &str = if cfg!(windows) { "msmf" } else { "avfoundation" };

/// How long `open` waits for the first frame. Opening is not proof of a
/// working camera; a delivered frame is.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

const COMPRESSED: &[FrameFormat] = &[FrameFormat::MJPEG];
const RAW: &[FrameFormat] = &[
    FrameFormat::YUYV,
    FrameFormat::NV12,
    FrameFormat::RAWRGB,
    FrameFormat::RAWBGR,
    FrameFormat::GRAY,
];
const ANY: &[FrameFormat] = &[
    FrameFormat::MJPEG,
    FrameFormat::YUYV,
    FrameFormat::NV12,
    FrameFormat::RAWRGB,
    FrameFormat::RAWBGR,
    FrameFormat::GRAY,
];

/// Ask for camera access once. macOS shows its permission prompt the first
/// time; without an answer within a few seconds discovery goes on and finds
/// nothing, and a re-scan after access is granted finds the cameras.
fn ensure_permission() {
    static ASKED: std::sync::Once = std::sync::Once::new();
    ASKED.call_once(|| {
        let (answered, answer) = mpsc::channel();
        nokhwa::nokhwa_initialize(move |granted| {
            let _ = answered.send(granted);
        });
        match answer.recv_timeout(Duration::from_secs(5)) {
            Ok(true) => {}
            Ok(false) => tracing::warn!(
                "Camera access was refused. Allow it in System Settings › Privacy & Security › \
                 Camera, then re-scan."
            ),
            Err(_) => tracing::info!("Waiting for camera access to be allowed; re-scan after."),
        }
    });
}

/// Every camera the system lists. The id is the system's index, as in 1.x.
pub fn enumerate() -> Vec<CameraDescriptor> {
    ensure_permission();
    match nokhwa::query(ApiBackend::Auto) {
        Ok(cameras) => cameras
            .iter()
            .map(|info| CameraDescriptor {
                id: info.index().as_string(),
                name: info.human_name(),
                backend: BACKEND.to_string(),
            })
            .collect(),
        Err(error) => {
            tracing::warn!("Camera discovery failed: {error}");
            Vec::new()
        }
    }
}

fn format_name(format: FrameFormat) -> &'static str {
    match format {
        FrameFormat::MJPEG => "MJPG",
        FrameFormat::YUYV => "YUYV",
        FrameFormat::NV12 => "NV12",
        FrameFormat::GRAY => "GREY",
        FrameFormat::RAWRGB => "RGB3",
        FrameFormat::RAWBGR => "BGR3",
    }
}

/// Turn one delivered buffer into a frame.
///
/// The layout is decided by the bytes, not only by the label on them: some
/// drivers label a two-plane 4:2:0 frame as packed 4:2:2, and a frame decoded
/// with the wrong layout is a green smear rather than an error.
fn to_pixels(buffer: &Buffer) -> Option<Pixels> {
    let data = buffer.buffer();
    let (w, h) = (buffer.resolution().width(), buffer.resolution().height());
    if data.starts_with(&[0xff, 0xd8]) || buffer.source_frame_format() == FrameFormat::MJPEG {
        return jpeg::normalize_camera_frame(data).map(|frame| Pixels::Jpeg(Bytes::from(frame)));
    }
    let pixels = (w as usize).checked_mul(h as usize)?;
    let image = match (buffer.source_frame_format(), data.len()) {
        (_, len) if len == pixels * 3 / 2 => yuv::nv12_to_rgb(data, w, h),
        (FrameFormat::RAWBGR, len) if len == pixels * 3 => yuv::bgr_to_rgb(data, w, h),
        (_, len) if len == pixels * 3 => yuv::rgb_from_raw(data, w, h),
        (_, len) if len == pixels * 2 => yuv::yuyv_to_rgb(data, w, h),
        (_, len) if len == pixels => yuv::gray_to_rgb(data, w, h),
        _ => None,
    }?;
    Some(Pixels::Rgb(Arc::new(image)))
}

/// One step of the open ladder: which formats to accept, and what to ask for.
type Attempt = (&'static [FrameFormat], RequestedFormatType);

/// What to try, in order. The camera's own JPEG at the wanted size first:
/// it needs a fraction of the USB bandwidth and reaches viewers untouched.
/// If even that is refused, step down rather than leave the camera offline.
fn attempts(props: &CameraProperties, preference: FormatPreference) -> Vec<Attempt> {
    let fps = props.fps.max(1);
    let wanted = |format, (width, height): (u32, u32)| {
        RequestedFormatType::Closest(CameraFormat::new(Resolution::new(width, height), format, fps))
    };
    let size = (props.width > 0 && props.height > 0).then_some((props.width, props.height));
    let Some(size) = size else {
        return vec![(ANY, RequestedFormatType::AbsoluteHighestFrameRate)];
    };
    let compressed = (COMPRESSED, wanted(FrameFormat::MJPEG, size));
    let raw = (RAW, wanted(FrameFormat::YUYV, size));
    let last = (ANY, RequestedFormatType::AbsoluteHighestFrameRate);
    if preference == FormatPreference::Raw {
        return vec![raw, compressed, last];
    }
    let mut ladder = vec![compressed];
    if size != (640, 480) {
        ladder.push((COMPRESSED, wanted(FrameFormat::MJPEG, (640, 480))));
    }
    ladder.extend([raw, last]);
    ladder
}

pub struct NativeSource {
    index: CameraIndex,
    name: String,
    props: CameraProperties,
    preference: FormatPreference,
    camera: Option<Camera>,
    last_error: String,
    reopen: bool,
    captured_at: Option<Instant>,
}

impl NativeSource {
    pub fn new(descriptor: &CameraDescriptor, props: &CameraProperties) -> Self {
        let index = match descriptor.id.parse::<u32>() {
            Ok(index) => CameraIndex::Index(index),
            Err(_) => CameraIndex::String(descriptor.id.clone()),
        };
        Self {
            index,
            name: descriptor.name.clone(),
            props: props.clone(),
            preference: FormatPreference::default(),
            camera: None,
            last_error: String::new(),
            reopen: false,
            captured_at: None,
        }
    }

    fn try_open(&mut self, attempt: Attempt) -> Result<Camera, String> {
        let (formats, kind) = attempt;
        let requested = RequestedFormat::with_formats(kind, formats);
        let mut camera =
            Camera::new(self.index.clone(), requested).map_err(|error| error.to_string())?;
        camera.open_stream().map_err(|error| error.to_string())?;
        let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
        let mut last = String::from("no frame arrived");
        while Instant::now() < deadline {
            match camera.frame() {
                Ok(buffer) if to_pixels(&buffer).is_some() => return Ok(camera),
                // A damaged first frame: cameras do produce them just after
                // starting.
                Ok(_) => last = "the first frames could not be read".to_string(),
                Err(error) => {
                    last = error.to_string();
                    break;
                }
            }
        }
        let _ = camera.stop_stream();
        Err(last)
    }

    /// The three properties 1.x exposed, on the device's own scale.
    fn apply_properties(&mut self) {
        for (control, value) in [
            (KnownCameraControl::Brightness, self.props.brightness),
            (KnownCameraControl::Contrast, self.props.contrast),
            (KnownCameraControl::Saturation, self.props.saturation),
        ] {
            let (Some(value), Some(camera)) = (value, self.camera.as_mut()) else { continue };
            let Ok(current) = camera.camera_control(control) else { continue };
            if let ControlValueDescription::IntegerRange { min, max, .. } = current.description() {
                let clamped = (value.round() as i64).clamp(*min, *max);
                let _ = camera.set_camera_control(control, ControlValueSetter::Integer(clamped));
            }
        }
    }
}

/// One control in API terms, or nothing for a kind this API has no shape for.
fn describe_control(control: &nokhwa::utils::CameraControl, key: String) -> Option<DeviceControl> {
    let read_only = control.flag().contains(&KnownCameraControlFlag::ReadOnly);
    let base = |kind: &str, min, max, step: i64, default, value| DeviceControl {
        name: key.clone(),
        label: control.name().to_string(),
        kind: kind.to_string(),
        min,
        max,
        step: step.max(1),
        default,
        value: Some(value),
        active: control.active(),
        read_only,
        options: Vec::new(),
    };
    match control.description() {
        ControlValueDescription::IntegerRange { min, max, value, step, default } => {
            Some(base("integer", *min, *max, *step, *default, *value))
        }
        ControlValueDescription::Boolean { value, default } => {
            Some(base("boolean", 0, 1, 1, i64::from(*default), i64::from(*value)))
        }
        ControlValueDescription::Enum { value, possible, default } => {
            let mut described = base(
                "menu",
                possible.iter().copied().min().unwrap_or(0),
                possible.iter().copied().max().unwrap_or(0),
                1,
                *default,
                *value,
            );
            described.options = possible
                .iter()
                .map(|option| ControlOption { value: *option, label: option.to_string() })
                .collect();
            Some(described)
        }
        _ => None,
    }
}

/// The open camera's controls by key, in the driver's order.
fn keyed_controls(camera: &Camera) -> Vec<(String, nokhwa::utils::CameraControl)> {
    let mut seen: BTreeMap<String, u32> = BTreeMap::new();
    camera
        .camera_controls()
        .unwrap_or_default()
        .into_iter()
        .map(|control| {
            let base = control_key(control.name());
            let count = seen.entry(base.clone()).or_insert(0);
            *count += 1;
            let key = if *count == 1 { base } else { format!("{base}_{count}") };
            (key, control)
        })
        .collect()
}

impl CameraSource for NativeSource {
    fn open(&mut self) -> bool {
        self.last_error.clear();
        self.reopen = false;
        let wanted = (self.props.width, self.props.height);
        let mut failure = String::new();
        for attempt in attempts(&self.props, self.preference) {
            match self.try_open(attempt) {
                Ok(camera) => {
                    let format = camera.camera_format();
                    tracing::info!(
                        "Camera {} ({}) pixel format: {} {}x{}",
                        self.name,
                        self.index,
                        format_name(format.format()),
                        format.width(),
                        format.height()
                    );
                    if wanted.0 > 0 && (format.width(), format.height()) != wanted {
                        self.last_error = format!(
                            "running at {}x{}: {}x{} is not offered or was refused",
                            format.width(),
                            format.height(),
                            wanted.0,
                            wanted.1
                        );
                    }
                    self.camera = Some(camera);
                    self.apply_properties();
                    return true;
                }
                Err(error) => failure = error,
            }
        }
        self.last_error = if cfg!(target_os = "macos") {
            format!(
                "can't open the camera ({failure}). If this persists, allow camera access in \
                 System Settings › Privacy & Security › Camera"
            )
        } else {
            format!(
                "no frames from the camera ({failure}). Close other apps using it, and check \
                 Windows Settings › Privacy & security › Camera › “Let desktop apps access your \
                 camera”"
            )
        };
        tracing::warn!("Failed to open camera {}: {}", self.name, self.last_error);
        false
    }

    fn read(&mut self) -> Option<Pixels> {
        let buffer = self.camera.as_mut()?.frame().ok()?;
        self.captured_at = Some(Instant::now()); // before the pixels are converted
        to_pixels(&buffer)
    }

    fn captured_at(&self) -> Option<Instant> {
        self.captured_at
    }

    fn grab(&mut self) -> bool {
        self.camera.as_mut().is_some_and(|camera| camera.frame_raw().is_ok())
    }

    fn set_property(&mut self, name: &str, value: f64) {
        let before = (self.props.width, self.props.height, self.props.fps);
        self.props.set(name, value);
        // A size or rate change cannot be made on a running stream.
        if (self.props.width, self.props.height, self.props.fps) != before {
            self.reopen = self.camera.is_some();
            return;
        }
        if matches!(name, "brightness" | "contrast" | "saturation") {
            self.apply_properties();
        }
    }

    fn needs_reopen(&self) -> bool {
        self.reopen
    }

    fn set_format_preference(&mut self, preference: FormatPreference) {
        if preference != self.preference {
            self.preference = preference;
            self.reopen = self.camera.is_some();
        }
    }

    fn set_control(&mut self, name: &str, value: i64) -> Result<(), String> {
        let camera = self.camera.as_mut().ok_or("the camera is not open")?;
        let (_, control) = keyed_controls(camera)
            .into_iter()
            .find(|(key, _)| key == name)
            .ok_or("this camera has no such control")?;
        let setter = match control.description() {
            ControlValueDescription::Boolean { .. } => ControlValueSetter::Boolean(value != 0),
            ControlValueDescription::Enum { .. } => ControlValueSetter::EnumValue(value),
            _ => ControlValueSetter::Integer(value),
        };
        camera.set_camera_control(control.control(), setter).map_err(|error| error.to_string())
    }

    fn capabilities(&mut self) -> Option<DeviceCapabilities> {
        let camera = self.camera.as_mut()?;
        let mut formats: Vec<DeviceFormat> = Vec::new();
        for offered in camera.compatible_camera_formats().unwrap_or_default() {
            let code = format_name(offered.format());
            let entry = match formats.iter_mut().find(|format| format.format == code) {
                Some(entry) => entry,
                None => {
                    formats.push(DeviceFormat {
                        format: code.to_string(),
                        description: offered.format().to_string(),
                        compressed: offered.format() == FrameFormat::MJPEG,
                        sizes: Vec::new(),
                    });
                    formats.last_mut()?
                }
            };
            let rate = f64::from(offered.frame_rate());
            match entry
                .sizes
                .iter_mut()
                .find(|size| (size.width, size.height) == (offered.width(), offered.height()))
            {
                Some(size) if !size.fps.contains(&rate) => size.fps.push(rate),
                Some(_) => {}
                None => entry.sizes.push(DeviceSize {
                    width: offered.width(),
                    height: offered.height(),
                    fps: vec![rate],
                }),
            }
        }
        for format in &mut formats {
            format.sizes.sort_by_key(|size| std::cmp::Reverse((size.width, size.height)));
            for size in &mut format.sizes {
                size.fps.sort_by(|a, b| b.total_cmp(a));
            }
        }
        let controls = keyed_controls(camera)
            .into_iter()
            .filter_map(|(key, control)| describe_control(&control, key))
            .collect();
        Some(DeviceCapabilities { formats, controls })
    }

    fn delivering(&self) -> Option<Delivering> {
        let format = self.camera.as_ref()?.camera_format();
        Some(Delivering {
            format: format_name(format.format()).to_string(),
            width: format.width(),
            height: format.height(),
        })
    }

    fn last_error(&self) -> String {
        self.last_error.clone()
    }

    fn close(&mut self) {
        if let Some(mut camera) = self.camera.take() {
            let _ = camera.stop_stream();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props(width: u32, height: u32) -> CameraProperties {
        CameraProperties { width, height, ..Default::default() }
    }

    fn accepted(ladder: &[Attempt]) -> Vec<&'static [FrameFormat]> {
        ladder.iter().map(|(formats, _)| *formats).collect()
    }

    #[test]
    fn the_ladder_asks_for_the_cameras_jpeg_first_and_steps_down() {
        let ladder = attempts(&props(1280, 720), FormatPreference::Auto);
        assert_eq!(accepted(&ladder), [COMPRESSED, COMPRESSED, RAW, ANY]);
        // Already at the fallback size: do not try it twice.
        assert_eq!(attempts(&props(640, 480), FormatPreference::Auto).len(), 3);
        // No size configured: whatever the device prefers.
        assert_eq!(accepted(&attempts(&props(0, 0), FormatPreference::Auto)), [ANY]);
        let raw_first = attempts(&props(1920, 1080), FormatPreference::Raw);
        assert_eq!(accepted(&raw_first), [RAW, COMPRESSED, ANY]);
    }

    #[test]
    fn frames_are_read_by_their_layout_whatever_their_label() {
        let size = Resolution::new(4, 2);
        // Two planes of 4:2:0 labelled as packed 4:2:2: 12 bytes, not 16.
        let mislabelled = Buffer::new(size, &[128; 12], FrameFormat::YUYV);
        let Some(Pixels::Rgb(image)) = to_pixels(&mislabelled) else { panic!() };
        assert_eq!((image.width, image.height), (4, 2));
        let packed = Buffer::new(size, &[128; 16], FrameFormat::YUYV);
        assert!(matches!(to_pixels(&packed), Some(Pixels::Rgb(_))));
        let grey = Buffer::new(size, &[9; 8], FrameFormat::GRAY);
        assert!(matches!(to_pixels(&grey), Some(Pixels::Rgb(_))));
        // A length that fits no layout is a damaged frame.
        assert!(to_pixels(&Buffer::new(size, &[0; 5], FrameFormat::YUYV)).is_none());

        let encoded = jpeg::encode(&tailcam_imaging::RgbImage::new(16, 16), 80).unwrap();
        let labelled_raw = Buffer::new(Resolution::new(16, 16), &encoded, FrameFormat::YUYV);
        assert!(matches!(to_pixels(&labelled_raw), Some(Pixels::Jpeg(_))));
    }
}
