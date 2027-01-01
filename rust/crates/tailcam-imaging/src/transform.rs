//! What is done to a frame for a camera, and for one viewer of it.
//!
//! Per-camera transforms (rotate, flip) apply to every consumer. Per-stream
//! transforms (zoom, pan, resize) are chosen by each viewer.

use crate::{ops, ImagingError, RgbImage};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CameraTransform {
    /// Clockwise degrees: 0, 90, 180 or 270.
    pub rotation: i32,
    pub flip_h: bool,
    pub flip_v: bool,
}

impl CameraTransform {
    pub fn is_identity(&self) -> bool {
        self.rotation.rem_euclid(360) == 0 && !self.flip_h && !self.flip_v
    }

    /// Whether width and height trade places.
    pub fn swaps_axes(&self) -> bool {
        matches!(self.rotation.rem_euclid(360), 90 | 270)
    }

    /// Rotate, then flip. A rotation that is not a multiple of 90 is ignored:
    /// it can only come from a hand-edited database row, and must not stop
    /// the camera.
    pub fn apply(&self, image: &RgbImage) -> RgbImage {
        let rotated = ops::rotate(image, self.rotation).unwrap_or_else(|| image.clone());
        ops::flip(&rotated, self.flip_h, self.flip_v)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamTransform {
    pub zoom: f64,
    pub pan_x: f64,
    pub pan_y: f64,
    /// 0 means no limit.
    pub max_width: u32,
}

impl Default for StreamTransform {
    fn default() -> Self {
        Self { zoom: 1.0, pan_x: 0.5, pan_y: 0.5, max_width: 0 }
    }
}

impl StreamTransform {
    /// Something hashable that is equal exactly when the output is.
    pub fn key(&self) -> (u64, u64, u64, u32) {
        if self.zoom <= 1.0 {
            // Pan has no effect without zoom; do not split the cache on it.
            return (1f64.to_bits(), 0, 0, self.max_width);
        }
        (self.zoom.to_bits(), self.pan_x.to_bits(), self.pan_y.to_bits(), self.max_width)
    }

    /// Whether a frame of this width passes through untouched.
    pub fn is_identity_for(&self, width: u32) -> bool {
        self.zoom <= 1.0 && (self.max_width == 0 || width <= self.max_width)
    }

    pub fn apply(&self, image: &RgbImage) -> Result<RgbImage, ImagingError> {
        let zoomed = ops::crop_zoom_pan(image, self.zoom, self.pan_x, self.pan_y)?;
        ops::resize_max_width(&zoomed, self.max_width)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_checks() {
        assert!(CameraTransform::default().is_identity());
        assert!(CameraTransform { rotation: 360, ..Default::default() }.is_identity());
        assert!(!CameraTransform { flip_h: true, ..Default::default() }.is_identity());
        assert!(CameraTransform { rotation: 270, ..Default::default() }.swaps_axes());
        let view = StreamTransform { max_width: 1280, ..Default::default() };
        assert!(view.is_identity_for(1280) && view.is_identity_for(640));
        assert!(!view.is_identity_for(1920));
        assert!(!StreamTransform { zoom: 2.0, ..Default::default() }.is_identity_for(640));
    }

    #[test]
    fn an_invalid_rotation_does_not_break_the_frame() {
        let image = RgbImage::new(4, 2);
        let out = CameraTransform { rotation: 45, flip_h: false, flip_v: false }.apply(&image);
        assert_eq!((out.width, out.height), (4, 2));
    }

    #[test]
    fn pan_does_not_split_the_cache_without_zoom() {
        let a = StreamTransform { pan_x: 0.1, ..Default::default() };
        let b = StreamTransform { pan_x: 0.9, ..Default::default() };
        assert_eq!(a.key(), b.key());
        let zoomed = StreamTransform { zoom: 2.0, pan_x: 0.1, ..Default::default() };
        assert_ne!(
            zoomed.key(),
            StreamTransform { zoom: 2.0, pan_x: 0.9, ..Default::default() }.key()
        );
    }
}
