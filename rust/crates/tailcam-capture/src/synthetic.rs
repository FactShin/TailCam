//! A deterministic moving test pattern, for hosts with no camera.
//!
//! Lets the whole stack run headless (CI, containers, a first look at the
//! dashboard). The pattern is the one 1.x drew: a gradient that drifts
//! sideways and a white square on a slow orbit, so motion detection has
//! something to find.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use tailcam_imaging::{jpeg, ops, RgbImage};

use crate::frame::Pixels;
use crate::source::{
    CameraProperties, CameraSource, Delivering, DeviceCapabilities, DeviceControl, DeviceFormat,
    DeviceSize,
};

pub struct SyntheticSource {
    props: CameraProperties,
    opened: bool,
    frame_index: u64,
    next_due: Option<Instant>,
    /// Added to every channel: the test camera's one "picture" control.
    brightness: i64,
    /// Whether the white square is drawn: motion on demand.
    moving_square: bool,
    scene: Scene,
}

/// A photograph for the test camera to look at, instead of its gradient.
///
/// For tests of what happens to a picture after it is captured (finding a
/// face in a motion event, say), which a gradient cannot exercise. Named by
/// `TAILCAM_SYNTHETIC_IMAGE`, a JPEG file; the file is looked at again twice a
/// second, so replacing it changes the scene. The moving square still moves,
/// along the bottom edge, so there is still motion to detect.
#[derive(Default)]
struct Scene {
    path: Option<PathBuf>,
    stamp: Option<SystemTime>,
    /// The photograph fitted to the frame, and the frame size it was fitted to.
    fitted: Option<(Arc<RgbImage>, (u32, u32))>,
    /// When the file was last looked at.
    checked: Option<Instant>,
}

/// How long a photograph is shown before its file is looked at again.
const SCENE_RECHECK: Duration = Duration::from_millis(500);

impl Scene {
    fn from_env() -> Self {
        let path = std::env::var_os("TAILCAM_SYNTHETIC_IMAGE")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        Self { path, ..Self::default() }
    }

    /// The photograph centred on a black frame of the given size, keeping
    /// its shape.
    fn fit(picture: &RgbImage, width: u32, height: u32) -> Option<RgbImage> {
        let scale = (f64::from(width) / f64::from(picture.width))
            .min(f64::from(height) / f64::from(picture.height));
        let w = ((f64::from(picture.width) * scale) as u32).clamp(1, width);
        let h = ((f64::from(picture.height) * scale) as u32).clamp(1, height);
        let scaled = ops::resize_exact(picture, w, h).ok()?;
        let mut frame = RgbImage::new(width, height);
        let (left, top) = (((width - w) / 2) as usize, (height - h) / 2);
        for y in 0..h {
            frame.row_mut(top + y)[left * 3..(left + w as usize) * 3]
                .copy_from_slice(scaled.row(y));
        }
        Some(frame)
    }

    /// Load the photograph, again if the file or the frame size changed.
    ///
    /// Called for every frame read. By the clock, not by counting frames:
    /// a camera nobody is watching skips frames without reading them, so a
    /// count would look at the file at no particular time, or never.
    fn refresh(&mut self, width: u32, height: u32) {
        let Some(path) = &self.path else { return };
        let current = self.fitted.as_ref().is_some_and(|(_, size)| *size == (width, height));
        if current && self.checked.is_some_and(|at| at.elapsed() < SCENE_RECHECK) {
            return;
        }
        self.checked = Some(Instant::now());
        let stamp = std::fs::metadata(path).and_then(|meta| meta.modified()).ok();
        if stamp == self.stamp && (current || stamp.is_none()) {
            return;
        }
        self.stamp = stamp;
        self.fitted = std::fs::read(path)
            .ok()
            .and_then(|bytes| jpeg::decode(&bytes).ok())
            .and_then(|picture| Self::fit(&picture, width, height))
            .map(|frame| (Arc::new(frame), (width, height)));
    }
}

/// The sizes the test camera offers, so a size picker has something to show.
const SIZES: [(u32, u32); 4] = [(1920, 1080), (1280, 720), (640, 480), (320, 240)];

/// What the test camera offers. Its two controls really change the picture,
/// so camera controls can be tried, and tested, with no hardware.
pub fn capabilities(controls: &BTreeMap<String, i64>) -> DeviceCapabilities {
    let control = |name: &str, label: &str, kind: &str, min, max, default| DeviceControl {
        name: name.to_string(),
        label: label.to_string(),
        kind: kind.to_string(),
        min,
        max,
        step: 1,
        default,
        value: Some(controls.get(name).copied().unwrap_or(default)),
        active: true,
        read_only: false,
        options: Vec::new(),
    };
    DeviceCapabilities {
        formats: vec![DeviceFormat {
            format: "RGB3".to_string(),
            description: "Test pattern".to_string(),
            compressed: false,
            sizes: SIZES
                .iter()
                .map(|&(width, height)| DeviceSize { width, height, fps: vec![30.0, 15.0, 5.0] })
                .collect(),
        }],
        controls: vec![
            control("brightness", "Brightness", "integer", -100, 100, 0),
            control("moving_square", "Moving square", "boolean", 0, 1, 1),
        ],
    }
}

impl SyntheticSource {
    pub fn new(props: CameraProperties) -> Self {
        Self {
            props,
            opened: false,
            frame_index: 0,
            next_due: None,
            brightness: 0,
            moving_square: true,
            scene: Scene::from_env(),
        }
    }

    /// Hold the configured frame rate, so consumers behave as with a camera.
    fn pace(&mut self) {
        let interval = Duration::from_secs_f64(1.0 / f64::from(self.props.fps.max(1)));
        let now = Instant::now();
        let due = self.next_due.unwrap_or(now);
        if due > now {
            std::thread::sleep(due - now);
        }
        // After a stall, resume from now instead of bursting to catch up.
        self.next_due = Some(due.max(now) + interval);
    }

    pub fn render(&self) -> RgbImage {
        let (w, h) = (self.props.width.max(1) as usize, self.props.height.max(1) as usize);
        let index = self.frame_index;
        let photograph = self
            .scene
            .fitted
            .as_ref()
            .filter(|(_, size)| *size == (w as u32, h as u32))
            .map(|(frame, _)| frame);
        let mut image = match photograph {
            Some(frame) => (**frame).clone(),
            None => {
                let mut image = RgbImage::new(w as u32, h as u32);
                let shift = (index as usize * 4) % w;
                // One row of the sideways gradient, reused for every line.
                let blue: Vec<u8> = (0..w).map(|x| (((x + shift) % w) * 255 / w) as u8).collect();
                for y in 0..h {
                    let green = (y * 255 / h) as u8;
                    let row = image.row_mut(y as u32);
                    for (pixel, &b) in row.chunks_exact_mut(3).zip(&blue) {
                        pixel[1] = green;
                        pixel[2] = b;
                    }
                }
                image
            }
        };
        if self.moving_square {
            let size = (w / 12).max(20).min(w).min(h);
            let cx = ((w - size) as f64 * (0.5 + 0.5 * (index as f64 / 15.0).sin())) as usize;
            let cy = if photograph.is_some() {
                // Out of the photograph's way.
                h - size
            } else {
                ((h - size) as f64 * (0.5 + 0.5 * (index as f64 / 23.0).cos())) as usize
            };
            for y in cy..(cy + size).min(h) {
                let row = image.row_mut(y as u32);
                row[cx * 3..(cx + size).min(w) * 3].fill(255);
            }
        }
        if self.brightness != 0 {
            let shift = self.brightness.clamp(-255, 255) as i16;
            for value in &mut image.data {
                *value = (i16::from(*value) + shift).clamp(0, 255) as u8;
            }
        }
        image
    }
}

impl CameraSource for SyntheticSource {
    fn open(&mut self) -> bool {
        self.opened = true;
        true
    }

    fn read(&mut self) -> Option<Pixels> {
        if !self.opened {
            return None;
        }
        self.scene.refresh(self.props.width.max(1), self.props.height.max(1));
        let image = self.render();
        self.frame_index += 1;
        self.pace();
        Some(Pixels::Rgb(Arc::new(image)))
    }

    fn grab(&mut self) -> bool {
        if !self.opened {
            return false;
        }
        self.frame_index += 1;
        self.pace();
        true
    }

    fn set_property(&mut self, name: &str, value: f64) {
        self.props.set(name, value);
    }

    fn set_control(&mut self, name: &str, value: i64) -> Result<(), String> {
        match name {
            "brightness" => self.brightness = value.clamp(-100, 100),
            "moving_square" => self.moving_square = value != 0,
            _ => return Err("this camera has no such control".to_string()),
        }
        Ok(())
    }

    fn delivering(&self) -> Option<Delivering> {
        self.opened.then(|| Delivering {
            format: "RGB3".to_string(),
            width: self.props.width.max(1),
            height: self.props.height.max(1),
        })
    }

    fn close(&mut self) {
        self.opened = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(width: u32, height: u32) -> SyntheticSource {
        SyntheticSource::new(CameraProperties { width, height, fps: 1000, ..Default::default() })
    }

    #[test]
    fn its_controls_change_the_picture() {
        let mut camera = source(64, 36);
        camera.open();
        let plain = camera.render();
        camera.set_control("brightness", 40).unwrap();
        let brighter = camera.render();
        assert!(brighter.data.iter().zip(&plain.data).all(|(b, p)| b >= p));
        assert_ne!(brighter.data, plain.data);

        camera.set_control("brightness", 0).unwrap();
        camera.set_control("moving_square", 0).unwrap();
        assert!(!camera.render().data.chunks_exact(3).any(|pixel| pixel == [255, 255, 255]));
        assert!(camera.set_control("focus", 1).is_err());

        let offered = capabilities(&BTreeMap::from([("brightness".to_string(), 40)]));
        assert_eq!(offered.controls[0].value, Some(40));
        assert_eq!(offered.controls[1].value, Some(1));
        assert_eq!(camera.delivering().unwrap().width, 64);
    }

    #[test]
    fn a_photograph_is_fitted_to_the_frame_and_replaced_when_its_file_is() {
        let dir = std::env::temp_dir().join(format!("tailcam-scene-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("scene.jpg");
        let save = |colour: [u8; 3], width: u32, height: u32| {
            let mut picture = RgbImage::new(width, height);
            for pixel in picture.data.chunks_exact_mut(3) {
                pixel.copy_from_slice(&colour);
            }
            std::fs::write(&file, jpeg::encode(&picture, 95).unwrap()).unwrap();
        };
        // A tall red picture in a wide frame: bars left and right.
        save([200, 30, 30], 40, 80);
        let mut camera = source(160, 80);
        camera.scene.path = Some(file.clone());
        camera.open();
        camera.scene.refresh(160, 80);
        let frame = camera.render();
        assert_eq!((frame.width, frame.height), (160, 80));
        assert_eq!(frame.pixel(5, 10), [0, 0, 0]);
        let middle = frame.pixel(80, 10);
        assert!(middle[0] > 150 && middle[1] < 80, "{middle:?}");
        // The square keeps to the bottom edge, so the picture stays in view.
        assert!(frame.data[..160 * 3 * 40].iter().all(|value| *value < 255));
        assert!(frame.row(79).contains(&255));

        // The file is replaced: the scene follows.
        std::thread::sleep(Duration::from_millis(20));
        save([30, 30, 200], 40, 80);
        let later = SystemTime::now() + Duration::from_secs(5);
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(later).unwrap();
        // Not before it is due to be looked at again; then it is.
        camera.scene.refresh(160, 80);
        assert!(camera.render().pixel(80, 10)[0] > 150);
        camera.scene.checked = None;
        camera.scene.refresh(160, 80);
        let middle = camera.render().pixel(80, 10);
        assert!(middle[2] > 150 && middle[0] < 80, "{middle:?}");
        // No file: the gradient, as always.
        assert!(source(64, 48).scene.fitted.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn frames_have_the_configured_size_and_change() {
        let mut camera = source(320, 180);
        assert!(camera.read().is_none(), "closed sources read nothing");
        assert!(camera.open());
        let Some(Pixels::Rgb(first)) = camera.read() else { panic!() };
        let Some(Pixels::Rgb(second)) = camera.read() else { panic!() };
        assert_eq!((first.width, first.height), (320, 180));
        assert_ne!(first.data, second.data);
        camera.close();
        assert!(!camera.grab());
    }

    #[test]
    fn the_pattern_is_the_python_one() {
        let camera = source(1280, 720);
        let image = camera.render();
        // Frame 0: no drift; red is always zero; green follows the row.
        assert_eq!(image.pixel(0, 0), [0, 0, 0]);
        assert_eq!(image.pixel(640, 0)[2], (640 * 255 / 1280) as u8);
        assert_eq!(image.pixel(0, 360)[1], (360 * 255 / 720) as u8);
        // The square: 1280 / 12 = 106 wide, at x = (1280-106)/2, y = 720-106.
        let (cx, cy) = (((1280 - 106) as f64 * 0.5) as u32, 720 - 106);
        assert_eq!(image.pixel(cx + 5, cy + 5), [255, 255, 255]);
        assert_ne!(image.pixel(cx - 5, cy + 5), [255, 255, 255]);
    }

    #[test]
    fn a_size_change_takes_effect_on_the_next_frame() {
        let mut camera = source(320, 180);
        camera.open();
        camera.set_property("width", 640.0);
        camera.set_property("height", 360.0);
        let Some(Pixels::Rgb(image)) = camera.read() else { panic!() };
        assert_eq!((image.width, image.height), (640, 360));
        // Nonsense sizes never panic.
        camera.set_property("width", 0.0);
        camera.set_property("height", -5.0);
        let Some(Pixels::Rgb(tiny)) = camera.read() else { panic!() };
        assert_eq!((tiny.width, tiny.height), (1, 1));
    }
}
