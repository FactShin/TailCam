//! Raw camera formats to RGB.
//!
//! Webcams that do not send JPEG send packed or planar YUV. The conversion is
//! ITU-R BT.601 with studio range (luma 16..235), which is what UVC cameras
//! produce and what OpenCV assumed for the same formats.

use crate::RgbImage;

#[inline]
fn pixel(y: u8, u: u8, v: u8) -> [u8; 3] {
    // Fixed point, 16 fractional bits.
    let c = (i32::from(y) - 16) * 76_284; // 1.164
    let d = i32::from(u) - 128;
    let e = i32::from(v) - 128;
    let clamp = |value: i32| ((value + 32_768) >> 16).clamp(0, 255) as u8;
    [
        clamp(c + 104_595 * e),             // + 1.596 V
        clamp(c - 25_624 * d - 53_281 * e), // - 0.391 U - 0.813 V
        clamp(c + 132_252 * d),             // + 2.018 U
    ]
}

fn sized(width: u32, height: u32, needed: usize, data: &[u8]) -> Option<RgbImage> {
    (width > 0 && height > 0 && data.len() >= needed).then(|| RgbImage::new(width, height))
}

/// Packed 4:2:2, bytes `Y0 U Y1 V` (`YUYV`, also called YUY2).
pub fn yuyv_to_rgb(data: &[u8], width: u32, height: u32) -> Option<RgbImage> {
    packed_422(data, width, height, [0, 1, 2, 3])
}

/// Packed 4:2:2, bytes `U Y0 V Y1` (`UYVY`).
pub fn uyvy_to_rgb(data: &[u8], width: u32, height: u32) -> Option<RgbImage> {
    packed_422(data, width, height, [1, 0, 3, 2])
}

/// `order` is where Y0, U, Y1 and V sit inside each four-byte group.
fn packed_422(data: &[u8], width: u32, height: u32, order: [usize; 4]) -> Option<RgbImage> {
    let (w, h) = (width as usize, height as usize);
    // Two bytes per pixel; an odd width still stores whole pairs.
    let stride = w.div_ceil(2) * 4;
    let mut image = sized(width, height, stride * h, data)?;
    let [y0, u, y1, v] = order;
    for (row, out) in data.chunks_exact(stride).zip(image.data.chunks_exact_mut(w * 3)) {
        for (group, pair) in row.chunks_exact(4).zip(out.chunks_mut(6)) {
            pair[..3].copy_from_slice(&pixel(group[y0], group[u], group[v]));
            if pair.len() == 6 {
                pair[3..].copy_from_slice(&pixel(group[y1], group[u], group[v]));
            }
        }
    }
    Some(image)
}

/// Planar luma followed by interleaved half-resolution `U V` pairs (`NV12`).
pub fn nv12_to_rgb(data: &[u8], width: u32, height: u32) -> Option<RgbImage> {
    let (w, h) = (width as usize, height as usize);
    let chroma_rows = h.div_ceil(2);
    let chroma_stride = w.div_ceil(2) * 2;
    let mut image = sized(width, height, w * h + chroma_stride * chroma_rows, data)?;
    let (luma, chroma) = data.split_at(w * h);
    for y in 0..h {
        let uv = &chroma[(y / 2) * chroma_stride..];
        let out = &mut image.data[y * w * 3..(y + 1) * w * 3];
        for x in 0..w {
            let at = (x / 2) * 2;
            out[x * 3..x * 3 + 3].copy_from_slice(&pixel(luma[y * w + x], uv[at], uv[at + 1]));
        }
    }
    Some(image)
}

/// 24-bit `B G R` to `R G B`.
pub fn bgr_to_rgb(data: &[u8], width: u32, height: u32) -> Option<RgbImage> {
    let needed = width as usize * height as usize * 3;
    let mut image = sized(width, height, needed, data)?;
    for (out, bgr) in image.data.chunks_exact_mut(3).zip(data.chunks_exact(3)) {
        out.copy_from_slice(&[bgr[2], bgr[1], bgr[0]]);
    }
    Some(image)
}

pub fn rgb_from_raw(data: &[u8], width: u32, height: u32) -> Option<RgbImage> {
    let needed = width as usize * height as usize * 3;
    (width > 0 && height > 0 && data.len() >= needed).then(|| RgbImage {
        width,
        height,
        data: data[..needed].to_vec(),
    })
}

/// 8-bit grey to RGB.
pub fn gray_to_rgb(data: &[u8], width: u32, height: u32) -> Option<RgbImage> {
    let needed = width as usize * height as usize;
    let mut image = sized(width, height, needed, data)?;
    for (out, &value) in image.data.chunks_exact_mut(3).zip(data) {
        out.fill(value);
    }
    Some(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn studio_range_black_white_and_primaries() {
        assert_eq!(pixel(16, 128, 128), [0, 0, 0]);
        assert_eq!(pixel(235, 128, 128), [255, 255, 255]);
        assert_eq!(pixel(126, 128, 128), [128, 128, 128]);
        // BT.601 red, green, blue.
        let close = |got: [u8; 3], want: [i32; 3]| {
            got.iter().zip(want).all(|(g, w)| (i32::from(*g) - w).abs() <= 2)
        };
        assert!(close(pixel(81, 90, 240), [255, 0, 0]), "{:?}", pixel(81, 90, 240));
        assert!(close(pixel(145, 54, 34), [0, 255, 0]), "{:?}", pixel(145, 54, 34));
        assert!(close(pixel(41, 240, 110), [0, 0, 255]), "{:?}", pixel(41, 240, 110));
        // Out-of-range input clamps instead of wrapping.
        assert_eq!(pixel(255, 128, 128), [255, 255, 255]);
        assert_eq!(pixel(0, 128, 128), [0, 0, 0]);
    }

    #[test]
    fn packed_formats_share_chroma_across_a_pair() {
        // Two pixels: white then black, neutral chroma.
        let yuyv = [235, 128, 16, 128];
        let image = yuyv_to_rgb(&yuyv, 2, 1).unwrap();
        assert_eq!(image.data, [255, 255, 255, 0, 0, 0]);
        let uyvy = [128, 235, 128, 16];
        assert_eq!(uyvy_to_rgb(&uyvy, 2, 1).unwrap().data, image.data);
        // An odd width uses the first half of the last pair.
        assert_eq!(
            yuyv_to_rgb(&[235, 128, 16, 128, 16, 128, 235, 128], 3, 1).unwrap().data.len(),
            9
        );
        // A short buffer is refused, not read past.
        assert!(yuyv_to_rgb(&yuyv, 4, 1).is_none());
        assert!(yuyv_to_rgb(&yuyv, 0, 1).is_none());
    }

    #[test]
    fn planar_and_byte_order_formats() {
        // 2x2 luma, one U V pair.
        let nv12 = [235, 16, 16, 235, 128, 128];
        let image = nv12_to_rgb(&nv12, 2, 2).unwrap();
        assert_eq!(image.pixel(0, 0), [255, 255, 255]);
        assert_eq!(image.pixel(1, 0), [0, 0, 0]);
        assert_eq!(image.pixel(1, 1), [255, 255, 255]);
        assert!(nv12_to_rgb(&nv12[..5], 2, 2).is_none());
        assert_eq!(bgr_to_rgb(&[1, 2, 3], 1, 1).unwrap().data, [3, 2, 1]);
        assert_eq!(gray_to_rgb(&[7, 9], 2, 1).unwrap().data, [7, 7, 7, 9, 9, 9]);
        assert_eq!(rgb_from_raw(&[1, 2, 3, 99], 1, 1).unwrap().data, [1, 2, 3]);
    }
}
