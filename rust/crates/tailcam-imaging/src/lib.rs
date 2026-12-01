//! Pixel work: JPEG encode and decode, resize, rotate, zoom.
//!
//! Pure Rust, no OpenCV. Everything here is a plain function over byte
//! buffers; nothing touches a device, a file or the network.

pub mod jpeg;
pub mod motion;
pub mod ops;
pub mod transform;
pub mod yuv;

pub use transform::{CameraTransform, StreamTransform};

#[derive(Debug, thiserror::Error)]
pub enum ImagingError {
    #[error("JPEG decode failed: {0}")]
    Decode(String),
    #[error("JPEG encode failed: {0}")]
    Encode(String),
    #[error("image is {width}x{height}; JPEG allows at most 65535 on a side")]
    TooLarge { width: u32, height: u32 },
    #[error("resize failed: {0}")]
    Resize(String),
}

/// An 8-bit RGB image, rows top to bottom, three bytes per pixel.
#[derive(Clone, PartialEq, Eq)]
pub struct RgbImage {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl std::fmt::Debug for RgbImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RgbImage({}x{})", self.width, self.height)
    }
}

impl RgbImage {
    /// A black image.
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height, data: vec![0; width as usize * height as usize * 3] }
    }

    /// Wrap existing pixels. `None` if the buffer is not `width * height * 3` bytes.
    pub fn from_raw(width: u32, height: u32, data: Vec<u8>) -> Option<Self> {
        (data.len() == width as usize * height as usize * 3).then_some(Self { width, height, data })
    }

    pub fn pixel(&self, x: u32, y: u32) -> [u8; 3] {
        let at = (y as usize * self.width as usize + x as usize) * 3;
        [self.data[at], self.data[at + 1], self.data[at + 2]]
    }

    pub fn row(&self, y: u32) -> &[u8] {
        let stride = self.width as usize * 3;
        &self.data[y as usize * stride..(y as usize + 1) * stride]
    }

    pub fn row_mut(&mut self, y: u32) -> &mut [u8] {
        let stride = self.width as usize * 3;
        &mut self.data[y as usize * stride..(y as usize + 1) * stride]
    }
}
