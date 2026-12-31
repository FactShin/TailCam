//! Linux cameras through Video4Linux2.
//!
//! Ported from the V4L2 half of `src/tailcam/camera/source.py` and
//! `enumerate.py`, without OpenCV in between: the device is asked for Motion
//! JPEG and its frames are passed on as they arrive.

pub mod device;
pub mod sys;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tailcam_imaging::{jpeg, yuv};

use crate::frame::Pixels;
use crate::source::{
    control_key, CameraDescriptor, CameraProperties, CameraSource, ControlOption, Delivering,
    DeviceCapabilities, DeviceControl, DeviceFormat, DeviceSize, FormatPreference,
};
use device::{Control, Device, Format, Mode};
use sys::*;

/// How long a freshly started stream has to produce its first frame.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_millis(2500);
/// How long a read waits before reporting a failure. Short enough that a
/// stop request is noticed promptly.
const READ_TIMEOUT: Duration = Duration::from_secs(1);
/// Driver buffers to map. Reads always take the newest, so more buffers only
/// add tolerance for a busy moment, not latency.
const BUFFER_COUNT: u32 = 4;

/// One step of the open ladder: a pixel format (`None` is "raw, whatever the
/// device prefers") and a size (`None` is the device's default).
type Attempt = (Option<u32>, Option<(u32, u32)>);

/// The formats tried, in order, when opening a camera.
///
/// Every attempt sets the format before the stream starts. That is the whole
/// point: a camera left on its default streams raw 640x480, and on a
/// Raspberry Pi with two webcams on one USB 2.0 bus the second stream is
/// then refused for lack of bandwidth, which looks like "can't open device".
/// Motion JPEG at the wanted size needs a tenth of the bandwidth; if even
/// that is refused, step down to 640x480 rather than leave the camera
/// offline.
fn attempts(
    props: &CameraProperties,
    raw_only: bool,
    preference: FormatPreference,
) -> Vec<Attempt> {
    let size = (props.width > 0 && props.height > 0).then_some((props.width, props.height));
    if raw_only {
        return vec![(None, size), (None, None)];
    }
    if preference == FormatPreference::Raw {
        // Uncompressed was asked for. The camera's JPEG stays as the last
        // resort: a camera that cannot do raw at this size should still work.
        return vec![(None, size), (Some(PIX_FMT_MJPEG), size), (None, None)];
    }
    let mut ladder = vec![(Some(PIX_FMT_MJPEG), size)];
    if size != Some((640, 480)) {
        ladder.push((Some(PIX_FMT_MJPEG), Some((640, 480))));
    }
    ladder.push((None, size));
    ladder.push((None, None));
    ladder
}

fn is_jpeg(pixelformat: u32) -> bool {
    pixelformat == PIX_FMT_MJPEG || pixelformat == PIX_FMT_JPEG
}

fn convertible(pixelformat: u32) -> bool {
    is_jpeg(pixelformat)
        || [PIX_FMT_YUYV, PIX_FMT_UYVY, PIX_FMT_NV12, PIX_FMT_RGB24, PIX_FMT_BGR24, PIX_FMT_GREY]
            .contains(&pixelformat)
}

/// Turn one driver buffer into a frame. `None` for a damaged frame, which
/// cameras do produce now and then, especially just after starting.
fn to_pixels(format: &Format, data: &[u8]) -> Option<Pixels> {
    let (w, h) = (format.width, format.height);
    if is_jpeg(format.pixelformat) {
        return jpeg::normalize_camera_frame(data).map(|frame| Pixels::Jpeg(Bytes::from(frame)));
    }
    let image = match format.pixelformat {
        PIX_FMT_YUYV => yuv::yuyv_to_rgb(data, w, h),
        PIX_FMT_UYVY => yuv::uyvy_to_rgb(data, w, h),
        PIX_FMT_NV12 => yuv::nv12_to_rgb(data, w, h),
        PIX_FMT_RGB24 => yuv::rgb_from_raw(data, w, h),
        PIX_FMT_BGR24 => yuv::bgr_to_rgb(data, w, h),
        PIX_FMT_GREY => yuv::gray_to_rgb(data, w, h),
        _ => None,
    }?;
    Some(Pixels::Rgb(std::sync::Arc::new(image)))
}

pub struct V4l2Source {
    path: PathBuf,
    props: CameraProperties,
    preference: FormatPreference,
    device: Option<Device>,
    format: Option<Format>,
    /// The open device's controls by key: `(id, is an integer)`.
    controls: HashMap<String, (u32, bool)>,
    last_error: String,
    reopen: bool,
    captured_at: Option<Instant>,
}

impl V4l2Source {
    pub fn new(descriptor: &CameraDescriptor, props: &CameraProperties) -> Self {
        Self {
            path: PathBuf::from(&descriptor.id),
            props: props.clone(),
            preference: FormatPreference::default(),
            device: None,
            format: None,
            controls: HashMap::new(),
            last_error: String::new(),
            reopen: false,
            captured_at: None,
        }
    }

    /// What the driver agreed to: `(format name, width, height)`.
    pub fn negotiated(&self) -> Option<(String, u32, u32)> {
        self.format.map(|format| (fourcc_name(format.pixelformat), format.width, format.height))
    }

    fn try_open(&self, attempt: Attempt) -> Option<(Device, Format)> {
        // A fresh handle per attempt: some drivers refuse a second format
        // negotiation on a handle whose stream failed to start.
        let mut device = Device::open(&self.path, true).ok()?;
        let caps = device.capabilities().ok()?;
        if !caps.can_capture() || !caps.can_stream() {
            return None;
        }
        let (wanted, size) = attempt;
        let mut format = device.set_format(wanted, size).ok()?;
        if let Some(code) = wanted {
            if format.pixelformat != code {
                return None; // the driver substituted another format
            }
        } else if !convertible(format.pixelformat) || is_jpeg(format.pixelformat) && size.is_some()
        {
            // "Raw" means uncompressed. Ask for YUYV, which every UVC camera
            // has; accept the device's own choice only as the last resort.
            format = device.set_format(Some(PIX_FMT_YUYV), size).ok()?;
            if !convertible(format.pixelformat) {
                return None;
            }
        }
        if self.props.fps > 0 {
            device.set_frame_rate(self.props.fps);
        }
        device.start(BUFFER_COUNT).ok()?;
        // Opening is not proof of a working camera; a delivered frame is.
        let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match device.read_frame(remaining, |data| to_pixels(&format, data).is_some()) {
                Ok(Some(true)) => return Some((device, format)),
                Ok(_) => continue, // a timeout slice or a damaged first frame
                Err(_) => return None,
            }
        }
        None
    }

    fn apply_properties(&self, device: &Device) {
        for (id, value) in [
            (CID_BRIGHTNESS, self.props.brightness),
            (CID_CONTRAST, self.props.contrast),
            (CID_SATURATION, self.props.saturation),
        ] {
            if let Some(value) = value {
                set_control_clamped(device, id, value);
            }
        }
    }
}

/// Set a control to the nearest value the device accepts.
fn set_control_clamped(device: &Device, id: u32, value: f64) {
    let Some(control) = device.query_control(id) else { return };
    if control.read_only {
        return;
    }
    let clamped =
        value.round().clamp(f64::from(control.minimum), f64::from(control.maximum)) as i32;
    if let Err(err) = device.set_control(id, clamped) {
        tracing::debug!("control {} rejected value {clamped}: {err}", control.name);
    }
}

impl CameraSource for V4l2Source {
    fn open(&mut self) -> bool {
        self.last_error.clear();
        self.reopen = false;
        let raw_only = std::env::var("TAILCAM_RAW_V4L2").as_deref() == Ok("1");
        let wanted = (self.props.width, self.props.height);
        for attempt in attempts(&self.props, raw_only, self.preference) {
            let Some((device, format)) = self.try_open(attempt) else { continue };
            let name = fourcc_name(format.pixelformat);
            tracing::info!(
                "Camera {} pixel format: {name} {}x{}",
                self.path.display(),
                format.width,
                format.height
            );
            if wanted.0 > 0 && (format.width, format.height) != wanted {
                tracing::warn!(
                    "Camera {} refused {}x{} (USB bandwidth?) — running at {}x{}. Move it to another \
                     USB port or see `tailcam doctor` for the uvcvideo bandwidth fix.",
                    self.path.display(),
                    wanted.0,
                    wanted.1,
                    format.width,
                    format.height
                );
                self.last_error = format!(
                    "running at {}x{}: {}x{} refused (USB bandwidth?)",
                    format.width, format.height, wanted.0, wanted.1
                );
            }
            self.apply_properties(&device);
            self.controls = keyed(&device.controls())
                .into_iter()
                .map(|(key, control)| (key, (control.id, control.kind == "integer")))
                .collect();
            self.device = Some(device);
            self.format = Some(format);
            return true;
        }
        self.last_error = open_diagnosis(&self.path);
        tracing::warn!("Failed to open camera {}: {}", self.path.display(), self.last_error);
        false
    }

    fn read(&mut self) -> Option<Pixels> {
        let (device, format) = (self.device.as_ref()?, self.format?);
        // Taken before the pixels are converted, which is not instant.
        let mut captured_at = None;
        let pixels = device.read_frame(READ_TIMEOUT, |data| {
            captured_at = Some(Instant::now());
            to_pixels(&format, data)
        });
        self.captured_at = captured_at;
        pixels.ok().flatten().flatten()
    }

    fn captured_at(&self) -> Option<Instant> {
        self.captured_at
    }

    fn grab(&mut self) -> bool {
        self.device.as_ref().is_some_and(|device| device.skip_frame(READ_TIMEOUT).unwrap_or(false))
    }

    fn set_property(&mut self, name: &str, value: f64) {
        let before = (self.props.width, self.props.height, self.props.fps);
        self.props.set(name, value);
        // A size or rate change cannot be made on a running stream.
        if (self.props.width, self.props.height, self.props.fps) != before {
            self.reopen = true;
            return;
        }
        let id = match name {
            "brightness" => CID_BRIGHTNESS,
            "contrast" => CID_CONTRAST,
            "saturation" => CID_SATURATION,
            _ => return,
        };
        if let Some(device) = self.device.as_ref() {
            set_control_clamped(device, id, value);
        }
    }

    fn needs_reopen(&self) -> bool {
        self.reopen
    }

    fn set_format_preference(&mut self, preference: FormatPreference) {
        if preference != self.preference {
            self.preference = preference;
            // Only a fresh negotiation can change the pixel format.
            self.reopen = self.device.is_some();
        }
    }

    fn set_control(&mut self, name: &str, value: i64) -> Result<(), String> {
        let device = self.device.as_ref().ok_or("the camera is not open")?;
        let (id, _) = *self.controls.get(name).ok_or("this camera has no such control")?;
        let value = i32::try_from(value).map_err(|_| "value out of range".to_string())?;
        device.set_control(id, value).map_err(|error| error.to_string())
    }

    fn apply_controls(&mut self, controls: &BTreeMap<String, i64>) {
        // Modes and switches before numbers: a manual exposure or white
        // balance value is refused while its "auto" mode is still on.
        let integer = |name: &String| self.controls.get(name).is_some_and(|(_, integer)| *integer);
        let mut ordered: Vec<(&String, &i64)> = controls.iter().collect();
        ordered.sort_by_key(|(name, _)| integer(name));
        let ordered: Vec<(String, i64)> =
            ordered.into_iter().map(|(name, value)| (name.clone(), *value)).collect();
        for (name, value) in ordered {
            if let Err(error) = self.set_control(&name, value) {
                tracing::debug!(
                    "{}: control {name}={value} not applied: {error}",
                    self.path.display()
                );
            }
        }
    }

    fn delivering(&self) -> Option<Delivering> {
        self.format.map(|format| Delivering {
            format: fourcc_name(format.pixelformat),
            width: format.width,
            height: format.height,
        })
    }

    fn last_error(&self) -> String {
        self.last_error.clone()
    }

    fn close(&mut self) {
        self.device = None; // stops the stream and unmaps the buffers
        self.format = None;
    }
}

/// Why a camera could not be opened, in words a user can act on.
///
/// Distinguishes the failures the operating system reports (unplugged,
/// permission, busy) from the one that looks the same but is not: the node
/// opens fine and only streaming is refused, which on a Raspberry Pi is USB
/// bandwidth.
pub fn open_diagnosis(path: &Path) -> String {
    match Device::open(path, true) {
        Ok(_) => "device opens but refuses to stream — usually USB bandwidth (two cameras on one \
                  USB 2.0 bus). Move a camera to another USB port, lower its resolution, or apply \
                  the uvcvideo bandwidth fix (`tailcam doctor`)."
            .to_string(),
        Err(error) => match error.raw_os_error() {
            Some(libc::ENOENT) => {
                "device is gone (unplugged?) — it comes back automatically when reconnected".to_string()
            }
            Some(libc::EACCES) | Some(libc::EPERM) => {
                "permission denied — add your user to the video group: sudo usermod -aG video $USER \
                 (then log out and back in)"
                    .to_string()
            }
            Some(libc::EBUSY) => "device is in use by another program".to_string(),
            _ => format!("can't open device ({error})"),
        },
    }
}

/// Whether the uvcvideo driver runs with its bandwidth fix (quirk 0x80), the
/// kernel setting that lets two USB webcams share a Raspberry Pi's USB bus.
pub fn uvc_bandwidth_quirk_active() -> bool {
    let parse = |raw: &str| {
        let raw = raw.trim();
        match raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
            Some(hex) => u32::from_str_radix(hex, 16).ok(),
            None => raw.parse().ok(),
        }
    };
    if let Some(quirks) = std::fs::read_to_string("/sys/module/uvcvideo/parameters/quirks")
        .ok()
        .and_then(|raw| parse(&raw))
    {
        return quirks & 0x80 != 0;
    }
    let Ok(entries) = std::fs::read_dir("/etc/modprobe.d") else { return false };
    for entry in entries.flatten() {
        if entry.path().extension().and_then(|ext| ext.to_str()) != Some("conf") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
        for line in text.lines().map(str::trim) {
            if line.starts_with("options") && line.contains("uvcvideo") {
                if let Some(value) =
                    line.split("quirks=").nth(1).and_then(|rest| rest.split_whitespace().next())
                {
                    return parse(value).is_some_and(|quirks| quirks & 0x80 != 0);
                }
            }
        }
    }
    false
}

fn video_number(path: &Path) -> Option<u32> {
    path.file_name()?.to_str()?.strip_prefix("video")?.parse().ok()
}

fn node_name(path: &Path) -> String {
    let node = path.file_name().and_then(|name| name.to_str()).unwrap_or("video");
    std::fs::read_to_string(format!("/sys/class/video4linux/{node}/name"))
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| node.to_string())
}

/// Whether a `/dev/video*` node can actually capture video.
///
/// A Raspberry Pi exposes many nodes (codec, ISP, metadata) that are not
/// cameras; opening them as cameras produces phantom offline cameras. A node
/// that is busy is held by a capture already running, so it is a camera.
fn is_capture_node(path: &Path) -> bool {
    match Device::open(path, false) {
        Ok(device) => device.capabilities().is_ok_and(|caps| caps.can_capture()),
        Err(error) => error.raw_os_error() == Some(libc::EBUSY),
    }
}

/// Every capture-capable camera node, in device-number order.
pub fn enumerate() -> Vec<CameraDescriptor> {
    let Ok(entries) = std::fs::read_dir("/dev") else { return Vec::new() };
    let mut nodes: Vec<(u32, PathBuf)> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter_map(|path| video_number(&path).map(|number| (number, path)))
        .collect();
    nodes.sort();
    nodes
        .into_iter()
        .filter(|(_, path)| is_capture_node(path))
        .map(|(_, path)| CameraDescriptor {
            name: node_name(&path),
            id: path.display().to_string(),
            backend: "v4l2".to_string(),
        })
        .collect()
}

/// What a camera can do: its formats, sizes, frame rates and controls.
pub struct Probe {
    pub card: String,
    pub driver: String,
    pub bus_info: String,
    pub modes: Vec<Mode>,
    pub controls: Vec<Control>,
}

/// Controls by their key. Two controls whose labels collapse to one key are
/// told apart by a numeric suffix, in the driver's order.
fn keyed(controls: &[Control]) -> Vec<(String, &Control)> {
    let mut seen: HashMap<String, u32> = HashMap::new();
    controls
        .iter()
        .map(|control| {
            let base = control_key(&control.name);
            let count = seen.entry(base.clone()).or_insert(0);
            *count += 1;
            let key = if *count == 1 { base } else { format!("{base}_{count}") };
            (key, control)
        })
        .collect()
}

/// What a probed device offers, in the terms the API uses.
pub fn describe(probe: &Probe) -> DeviceCapabilities {
    let mut formats: Vec<DeviceFormat> = Vec::new();
    for mode in &probe.modes {
        let code = fourcc_name(mode.pixelformat);
        let size = DeviceSize { width: mode.width, height: mode.height, fps: mode.rates.clone() };
        match formats.iter_mut().find(|format| format.format == code) {
            Some(format) => format.sizes.push(size),
            None => formats.push(DeviceFormat {
                format: code,
                description: mode.description.clone(),
                compressed: is_jpeg(mode.pixelformat),
                sizes: vec![size],
            }),
        }
    }
    for format in &mut formats {
        // Largest first: the order a size picker wants.
        format.sizes.sort_by_key(|size| std::cmp::Reverse((size.width, size.height)));
        format.sizes.dedup_by_key(|size| (size.width, size.height));
    }
    let controls = keyed(&probe.controls)
        .into_iter()
        .filter(|(_, control)| control.kind != "button")
        .map(|(name, control)| DeviceControl {
            name,
            label: control.name.clone(),
            // An integer menu chooses among numbers; to a client it is a menu.
            kind: if control.kind == "integer_menu" { "menu" } else { control.kind }.to_string(),
            min: i64::from(control.minimum),
            max: i64::from(control.maximum),
            step: i64::from(control.step.max(1)),
            default: i64::from(control.default),
            value: control.value.map(i64::from),
            active: control.active,
            read_only: control.read_only,
            options: control
                .menu
                .iter()
                .map(|(value, label)| ControlOption {
                    value: i64::from(*value),
                    label: label.clone(),
                })
                .collect(),
        })
        .collect();
    DeviceCapabilities { formats, controls }
}

/// Ask a camera what it offers, without starting it. Works while the camera
/// is streaming: these queries do not need the stream.
pub fn probe(path: &Path) -> std::io::Result<Probe> {
    let device = Device::open(path, false)?;
    let caps = device.capabilities()?;
    Ok(Probe {
        card: caps.card,
        driver: caps.driver,
        bus_info: caps.bus_info,
        modes: device.modes(),
        controls: device.controls(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props(width: u32, height: u32) -> CameraProperties {
        CameraProperties { width, height, ..Default::default() }
    }

    #[test]
    fn the_ladder_asks_for_motion_jpeg_first_and_steps_down() {
        assert_eq!(
            attempts(&props(1280, 720), false, FormatPreference::Auto),
            vec![
                (Some(PIX_FMT_MJPEG), Some((1280, 720))),
                (Some(PIX_FMT_MJPEG), Some((640, 480))),
                (None, Some((1280, 720))),
                (None, None),
            ]
        );
        // Already at the fallback size: do not try it twice.
        assert_eq!(attempts(&props(640, 480), false, FormatPreference::Auto).len(), 3);
        // No size configured: the device's own.
        assert_eq!(
            attempts(&props(0, 0), false, FormatPreference::Auto)[0],
            (Some(PIX_FMT_MJPEG), None)
        );
        assert_eq!(
            attempts(&props(1280, 720), true, FormatPreference::Auto),
            vec![(None, Some((1280, 720))), (None, None)]
        );
    }

    #[test]
    fn asking_for_raw_tries_uncompressed_first_and_keeps_a_fallback() {
        assert_eq!(
            attempts(&props(1920, 1080), false, FormatPreference::Raw),
            vec![
                (None, Some((1920, 1080))),
                (Some(PIX_FMT_MJPEG), Some((1920, 1080))),
                (None, None),
            ]
        );
    }

    fn control(name: &str, kind: &'static str) -> Control {
        Control {
            id: 1,
            name: name.to_string(),
            kind,
            minimum: 0,
            maximum: 255,
            step: 0,
            default: 128,
            value: Some(100),
            active: true,
            read_only: false,
            menu: Vec::new(),
        }
    }

    #[test]
    fn a_probe_is_described_in_api_terms() {
        let mode = |pixelformat, description: &str, width, height| Mode {
            pixelformat,
            description: description.to_string(),
            width,
            height,
            rates: vec![30.0, 15.0],
        };
        let mut exposure = control("Exposure, Auto", "menu");
        exposure.menu =
            vec![(1, "Manual Mode".to_string()), (3, "Aperture Priority Mode".to_string())];
        let probe = Probe {
            card: "Cam".into(),
            driver: "uvcvideo".into(),
            bus_info: "usb-1".into(),
            modes: vec![
                mode(PIX_FMT_MJPEG, "Motion-JPEG", 640, 480),
                mode(PIX_FMT_YUYV, "YUYV 4:2:2", 640, 480),
                mode(PIX_FMT_MJPEG, "Motion-JPEG", 1920, 1080),
            ],
            controls: vec![
                control("Brightness", "integer"),
                exposure,
                control("Brightness", "integer"),
                control("Restore Factory Settings", "button"),
            ],
        };
        let described = describe(&probe);
        assert_eq!(described.formats.len(), 2);
        let mjpg = &described.formats[0];
        assert_eq!((mjpg.format.as_str(), mjpg.compressed), ("MJPG", true));
        assert_eq!(
            mjpg.sizes.iter().map(|s| (s.width, s.height)).collect::<Vec<_>>(),
            vec![(1920, 1080), (640, 480)]
        );
        assert!(!described.formats[1].compressed);

        let names: Vec<&str> = described.controls.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["brightness", "exposure_auto", "brightness_2"]);
        let exposure = &described.controls[1];
        assert_eq!(exposure.kind, "menu");
        assert_eq!(
            exposure.options[1],
            ControlOption { value: 3, label: "Aperture Priority Mode".into() }
        );
        // A driver that reports no step means "any whole number".
        assert_eq!(described.controls[0].step, 1);
    }

    #[test]
    fn frames_are_converted_by_format() {
        let jpeg_format =
            Format { pixelformat: PIX_FMT_MJPEG, width: 64, height: 48, bytesperline: 0 };
        let encoded = jpeg::encode(&tailcam_imaging::RgbImage::new(64, 48), 80).unwrap();
        let mut padded = encoded.clone();
        padded.extend_from_slice(&[0; 16]);
        let Some(Pixels::Jpeg(frame)) = to_pixels(&jpeg_format, &padded) else { panic!() };
        assert_eq!(frame.as_ref(), encoded.as_slice());
        // A truncated frame is dropped, not passed to viewers.
        assert!(to_pixels(&jpeg_format, &encoded[..encoded.len() / 2]).is_none());

        let yuyv = Format { pixelformat: PIX_FMT_YUYV, width: 2, height: 1, bytesperline: 4 };
        let Some(Pixels::Rgb(image)) = to_pixels(&yuyv, &[235, 128, 16, 128]) else { panic!() };
        assert_eq!(image.data, [255, 255, 255, 0, 0, 0]);
        assert!(to_pixels(&yuyv, &[235, 128]).is_none());
        let unknown = Format { pixelformat: fourcc(b"H264"), width: 2, height: 1, bytesperline: 0 };
        assert!(to_pixels(&unknown, &[0; 64]).is_none());
        assert!(!convertible(fourcc(b"H264")) && convertible(PIX_FMT_NV12));
    }

    #[test]
    fn diagnosis_names_the_cause() {
        assert!(
            open_diagnosis(Path::new("/dev/video-does-not-exist")).starts_with("device is gone")
        );
    }

    #[test]
    fn a_missing_camera_fails_to_open_with_a_reason() {
        let descriptor = CameraDescriptor {
            id: "/dev/video-does-not-exist".into(),
            name: "gone".into(),
            backend: "v4l2".into(),
        };
        let mut source = V4l2Source::new(&descriptor, &CameraProperties::default());
        assert!(!source.open());
        assert!(source.last_error().starts_with("device is gone"));
        assert!(source.read().is_none());
        assert!(!source.grab());
        source.close();
    }

    #[test]
    fn a_size_change_asks_for_a_reopen_and_a_control_change_does_not() {
        let descriptor =
            CameraDescriptor { id: "/dev/null".into(), name: "x".into(), backend: "v4l2".into() };
        let mut source = V4l2Source::new(&descriptor, &CameraProperties::default());
        source.set_property("brightness", 10.0);
        assert!(!source.needs_reopen());
        source.set_property("width", 1280.0);
        assert!(!source.needs_reopen(), "unchanged value");
        source.set_property("width", 640.0);
        assert!(source.needs_reopen());
    }

    #[test]
    fn device_nodes_sort_by_number() {
        assert_eq!(video_number(Path::new("/dev/video10")), Some(10));
        assert_eq!(video_number(Path::new("/dev/video")), None);
        assert_eq!(video_number(Path::new("/dev/vbi0")), None);
        // On a host without cameras this is simply empty; it must not fail.
        let _ = enumerate();
        assert!(!is_capture_node(Path::new("/dev/null")));
    }
}
