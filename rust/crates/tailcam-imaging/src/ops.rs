//! Pure, stateless image operations.
//!
//! Ported from `src/tailcam/camera/transforms.py`. Sizes are rounded exactly
//! as Python rounded them (half to even), so a 1280-wide frame shown at
//! `w=320` is 320x180 here too.

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};

use crate::{ImagingError, RgbImage};

fn round_half_even(value: f64) -> i64 {
    value.round_ties_even() as i64
}

/// Rotate clockwise by a multiple of 90 degrees. `None` for any other angle.
pub fn rotate(image: &RgbImage, degrees: i32) -> Option<RgbImage> {
    let (w, h) = (image.width as usize, image.height as usize);
    match degrees.rem_euclid(360) {
        0 => Some(image.clone()),
        180 => {
            let mut out = RgbImage::new(image.width, image.height);
            for (dst, src) in out.data.chunks_exact_mut(3).zip(image.data.chunks_exact(3).rev()) {
                dst.copy_from_slice(src);
            }
            Some(out)
        }
        turn @ (90 | 270) => {
            let mut out = RgbImage::new(image.height, image.width);
            for y in 0..w {
                let row = &mut out.data[y * h * 3..(y + 1) * h * 3];
                for (x, dst) in row.chunks_exact_mut(3).enumerate() {
                    // Clockwise: the top row comes from the left column, bottom up.
                    let (sx, sy) = if turn == 90 { (y, h - 1 - x) } else { (w - 1 - y, x) };
                    let at = (sy * w + sx) * 3;
                    dst.copy_from_slice(&image.data[at..at + 3]);
                }
            }
            Some(out)
        }
        _ => None,
    }
}

pub fn flip(image: &RgbImage, horizontal: bool, vertical: bool) -> RgbImage {
    if !horizontal && !vertical {
        return image.clone();
    }
    let mut out = RgbImage::new(image.width, image.height);
    for y in 0..image.height {
        let src = image.row(if vertical { image.height - 1 - y } else { y });
        let dst = out.row_mut(y);
        if horizontal {
            for (to, from) in dst.chunks_exact_mut(3).zip(src.chunks_exact(3).rev()) {
                to.copy_from_slice(from);
            }
        } else {
            dst.copy_from_slice(src);
        }
    }
    out
}

fn resample(
    image: &RgbImage,
    crop: Option<(u32, u32, u32, u32)>,
    width: u32,
    height: u32,
    algorithm: ResizeAlg,
) -> Result<RgbImage, ImagingError> {
    let failed = |err: &dyn std::fmt::Display| ImagingError::Resize(err.to_string());
    let src = ImageRef::new(image.width, image.height, &image.data, PixelType::U8x3)
        .map_err(|err| failed(&err))?;
    let mut dst = Image::new(width, height, PixelType::U8x3);
    let mut options = ResizeOptions::new().resize_alg(algorithm);
    if let Some((left, top, crop_w, crop_h)) = crop {
        options =
            options.crop(f64::from(left), f64::from(top), f64::from(crop_w), f64::from(crop_h));
    }
    Resizer::new().resize(&src, &mut dst, &options).map_err(|err| failed(&err))?;
    RgbImage::from_raw(width, height, dst.into_vec())
        .ok_or_else(|| ImagingError::Resize("unexpected output size".to_string()))
}

/// The crop window for a zoom and pan, as `(left, top, width, height)`, or
/// `None` when there is nothing to crop.
pub fn zoom_window(
    width: u32,
    height: u32,
    zoom: f64,
    pan_x: f64,
    pan_y: f64,
) -> Option<(u32, u32, u32, u32)> {
    if zoom.is_nan() || zoom <= 1.0 || width == 0 || height == 0 {
        return None;
    }
    let (w, h) = (i64::from(width), i64::from(height));
    let crop_w = round_half_even(w as f64 / zoom).clamp(1, w);
    let crop_h = round_half_even(h as f64 / zoom).clamp(1, h);
    let cx = round_half_even(pan_x.clamp(0.0, 1.0) * w as f64);
    let cy = round_half_even(pan_y.clamp(0.0, 1.0) * h as f64);
    let left = (cx - crop_w / 2).max(0).min(w - crop_w);
    let top = (cy - crop_h / 2).max(0).min(h - crop_h);
    Some((left as u32, top as u32, crop_w as u32, crop_h as u32))
}

/// Digital zoom: crop a window, then scale it back to the original size.
///
/// `zoom` of 1.0 or less is no zoom. `pan_x` and `pan_y` in 0..=1 choose the
/// centre of the window.
pub fn crop_zoom_pan(
    image: &RgbImage,
    zoom: f64,
    pan_x: f64,
    pan_y: f64,
) -> Result<RgbImage, ImagingError> {
    match zoom_window(image.width, image.height, zoom, pan_x, pan_y) {
        None => Ok(image.clone()),
        Some(window) => resample(
            image,
            Some(window),
            image.width,
            image.height,
            ResizeAlg::Interpolation(FilterType::Bilinear),
        ),
    }
}

/// The size an image takes when limited to `max_width`, keeping its shape.
/// `max_width` of 0 means no limit.
pub fn limited_size(width: u32, height: u32, max_width: u32) -> (u32, u32) {
    if max_width == 0 || width <= max_width {
        return (width, height);
    }
    let scaled = round_half_even(f64::from(height) * f64::from(max_width) / f64::from(width));
    (max_width, scaled.max(1) as u32)
}

/// Shrink to at most `max_width`, averaging the pixels each output pixel covers.
pub fn resize_max_width(image: &RgbImage, max_width: u32) -> Result<RgbImage, ImagingError> {
    let (width, height) = limited_size(image.width, image.height, max_width);
    if (width, height) == (image.width, image.height) {
        return Ok(image.clone());
    }
    resample(image, None, width, height, ResizeAlg::Convolution(FilterType::Box))
}

/// Resize to an exact size (thumbnails, detector input).
pub fn resize_exact(image: &RgbImage, width: u32, height: u32) -> Result<RgbImage, ImagingError> {
    if (width, height) == (image.width, image.height) {
        return Ok(image.clone());
    }
    let algorithm = if width < image.width {
        ResizeAlg::Convolution(FilterType::Box)
    } else {
        ResizeAlg::Interpolation(FilterType::Bilinear)
    };
    resample(image, None, width.max(1), height.max(1), algorithm)
}

/// A 2x3 affine map from a point in the source picture to one in the
/// output: `[[a, b, tx], [c, d, ty]]`.
pub type Affine = [[f64; 3]; 2];

/// Redraw `image` through an affine map into a picture of the given size,
/// blending the four nearest source pixels. What falls outside the source is
/// black. This is what turns a face upright for recognition.
pub fn warp_affine(image: &RgbImage, map: &Affine, width: u32, height: u32) -> RgbImage {
    let mut out = RgbImage::new(width, height);
    let [[a, b, tx], [c, d, ty]] = *map;
    let det = a * d - b * c;
    if det.abs() < 1e-12 || image.width == 0 || image.height == 0 {
        return out;
    }
    // The inverse map: for each output pixel, where it comes from.
    let (ia, ib, ic, id) = (d / det, -b / det, -c / det, a / det);
    let (itx, ity) = (-(ia * tx + ib * ty), -(ic * tx + id * ty));
    let (source_w, source_h) = (i64::from(image.width), i64::from(image.height));
    let stride = image.width as usize * 3;
    let sample = |x: i64, y: i64, channel: usize| -> f64 {
        if x < 0 || y < 0 || x >= source_w || y >= source_h {
            0.0
        } else {
            f64::from(image.data[y as usize * stride + x as usize * 3 + channel])
        }
    };
    for y in 0..height {
        let row = out.row_mut(y);
        for x in 0..width {
            let sx = ia * f64::from(x) + ib * f64::from(y) + itx;
            let sy = ic * f64::from(x) + id * f64::from(y) + ity;
            let (x0, y0) = (sx.floor(), sy.floor());
            let (fx, fy) = (sx - x0, sy - y0);
            let (x0, y0) = (x0 as i64, y0 as i64);
            for channel in 0..3 {
                let top = sample(x0, y0, channel) * (1.0 - fx) + sample(x0 + 1, y0, channel) * fx;
                let bottom =
                    sample(x0, y0 + 1, channel) * (1.0 - fx) + sample(x0 + 1, y0 + 1, channel) * fx;
                let value = top * (1.0 - fy) + bottom * fy;
                row[x as usize * 3 + channel] = value.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 3x2 image whose pixels are numbered 1..=6 in the red channel.
    fn numbered() -> RgbImage {
        let mut image = RgbImage::new(3, 2);
        for (index, pixel) in image.data.chunks_exact_mut(3).enumerate() {
            pixel[0] = index as u8 + 1;
        }
        image
    }

    fn reds(image: &RgbImage) -> Vec<u8> {
        image.data.chunks_exact(3).map(|pixel| pixel[0]).collect()
    }

    #[test]
    fn rotation_matches_opencv() {
        let image = numbered(); // 1 2 3 / 4 5 6
        let cw = rotate(&image, 90).unwrap();
        assert_eq!((cw.width, cw.height), (2, 3));
        assert_eq!(reds(&cw), [4, 1, 5, 2, 6, 3]);
        assert_eq!(reds(&rotate(&image, 180).unwrap()), [6, 5, 4, 3, 2, 1]);
        let ccw = rotate(&image, 270).unwrap();
        assert_eq!(reds(&ccw), [3, 6, 2, 5, 1, 4]);
        assert_eq!(rotate(&image, 360).unwrap(), image);
        assert_eq!(rotate(&image, -90).unwrap(), ccw);
        assert!(rotate(&image, 45).is_none());
    }

    #[test]
    fn flips() {
        let image = numbered();
        assert_eq!(reds(&flip(&image, true, false)), [3, 2, 1, 6, 5, 4]);
        assert_eq!(reds(&flip(&image, false, true)), [4, 5, 6, 1, 2, 3]);
        assert_eq!(reds(&flip(&image, true, true)), [6, 5, 4, 3, 2, 1]);
        assert_eq!(flip(&image, false, false), image);
    }

    #[test]
    fn sizes_round_like_python() {
        assert_eq!(limited_size(1280, 720, 320), (320, 180));
        assert_eq!(limited_size(1280, 720, 640), (640, 360));
        assert_eq!(limited_size(1280, 720, 0), (1280, 720));
        assert_eq!(limited_size(1280, 720, 3840), (1280, 720));
        assert_eq!(limited_size(720, 1280, 320), (320, 569));
        // 5 * 2 / 4 = 2.5 rounds to even.
        assert_eq!(limited_size(4, 5, 2), (2, 2));
        assert_eq!(limited_size(4000, 1, 2), (2, 1));
    }

    #[test]
    fn an_affine_map_moves_scales_and_turns_a_picture() {
        // One bright pixel at (2, 1) in a 4x3 picture.
        let mut image = RgbImage::new(4, 3);
        image.row_mut(1)[6..9].copy_from_slice(&[200, 100, 50]);

        // Unchanged, then moved right by one and down by one.
        let same = warp_affine(&image, &[[1.0, 0.0, 0.0], [0.0, 1.0, 0.0]], 4, 3);
        assert_eq!(same, image);
        let moved = warp_affine(&image, &[[1.0, 0.0, 1.0], [0.0, 1.0, 1.0]], 5, 4);
        assert_eq!(moved.pixel(3, 2), [200, 100, 50]);
        assert_eq!(moved.pixel(2, 1), [0, 0, 0]);

        // Twice the size: the pixel lands at (4, 2), and halfway to its
        // neighbour is half as bright.
        let doubled = warp_affine(&image, &[[2.0, 0.0, 0.0], [0.0, 2.0, 0.0]], 8, 6);
        assert_eq!(doubled.pixel(4, 2), [200, 100, 50]);
        assert_eq!(doubled.pixel(5, 2), [100, 50, 25]);

        // A quarter turn about the origin, then shifted back into view:
        // (x, y) goes to (-y + 2, x).
        let turned = warp_affine(&image, &[[0.0, -1.0, 2.0], [1.0, 0.0, 0.0]], 3, 4);
        assert_eq!(turned.pixel(1, 2), [200, 100, 50]);

        // A map that cannot be undone draws nothing.
        let flat = warp_affine(&image, &[[1.0, 1.0, 0.0], [1.0, 1.0, 0.0]], 4, 3);
        assert_eq!(flat, RgbImage::new(4, 3));
    }

    #[test]
    fn zoom_windows() {
        assert_eq!(zoom_window(1280, 720, 1.0, 0.5, 0.5), None);
        assert_eq!(zoom_window(1280, 720, 2.0, 0.5, 0.5), Some((320, 180, 640, 360)));
        // Panning past an edge clamps the window inside the frame.
        assert_eq!(zoom_window(1280, 720, 4.0, 0.0, 1.0), Some((0, 540, 320, 180)));
        assert_eq!(zoom_window(1280, 720, 4.0, 5.0, -3.0), Some((960, 0, 320, 180)));
        assert_eq!(zoom_window(1280, 720, f64::NAN, 0.5, 0.5), None);
    }

    #[test]
    fn zoom_keeps_the_frame_size_and_resize_shrinks_it() {
        let mut image = RgbImage::new(64, 36);
        for pixel in image.data.chunks_exact_mut(3) {
            pixel.copy_from_slice(&[10, 200, 30]);
        }
        let zoomed = crop_zoom_pan(&image, 4.0, 0.1, 0.9).unwrap();
        assert_eq!((zoomed.width, zoomed.height), (64, 36));
        assert_eq!(zoomed.pixel(30, 20), [10, 200, 30]);
        let small = resize_max_width(&image, 16).unwrap();
        assert_eq!((small.width, small.height), (16, 9));
        assert_eq!(small.pixel(8, 4), [10, 200, 30]);
        assert_eq!(resize_max_width(&image, 0).unwrap(), image);
        let exact = resize_exact(&image, 100, 10).unwrap();
        assert_eq!((exact.width, exact.height), (100, 10));
    }
}
