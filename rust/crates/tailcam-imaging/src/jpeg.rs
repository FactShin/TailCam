//! JPEG encode, decode and header inspection.

use jpeg_encoder::{ColorType, Encoder, SamplingFactor};

use crate::{ImagingError, RgbImage};

/// Width and height from the start-of-frame marker, without decoding.
pub fn dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut at = 2;
    while at + 4 <= data.len() {
        if data[at] != 0xFF {
            at += 1;
            continue;
        }
        let marker = data[at + 1];
        // Fill bytes, standalone markers and restart markers have no length.
        if marker == 0xFF {
            at += 1;
            continue;
        }
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            at += 2;
            continue;
        }
        let length = u16::from_be_bytes([data[at + 2], data[at + 3]]) as usize;
        // SOF0..SOF15, except DHT (C4), JPG (C8) and DAC (CC).
        if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            let frame = data.get(at + 5..at + 9)?;
            let height = u16::from_be_bytes([frame[0], frame[1]]) as u32;
            let width = u16::from_be_bytes([frame[2], frame[3]]) as u32;
            return (width > 0 && height > 0).then_some((width, height));
        }
        if marker == 0xDA {
            return None; // scan data reached without a frame header
        }
        at += 2 + length;
    }
    None
}

/// Whether the bytes look like one complete JPEG image.
pub fn is_complete(data: &[u8]) -> bool {
    data.len() > 4 && data[..2] == [0xFF, 0xD8] && data[data.len() - 2..] == [0xFF, 0xD9]
}

/// Encode as baseline JPEG with 4:2:0 chroma, the layout OpenCV produced.
/// `quality` is clamped to 1..=100.
pub fn encode(image: &RgbImage, quality: u8) -> Result<Vec<u8>, ImagingError> {
    let too_large = || ImagingError::TooLarge { width: image.width, height: image.height };
    let width = u16::try_from(image.width).map_err(|_| too_large())?;
    let height = u16::try_from(image.height).map_err(|_| too_large())?;
    let mut out = Vec::with_capacity(image.data.len() / 8);
    let mut encoder = Encoder::new(&mut out, quality.clamp(1, 100));
    encoder.set_sampling_factor(SamplingFactor::R_4_2_0);
    encoder
        .encode(&image.data, width, height, ColorType::Rgb)
        .map_err(|err| ImagingError::Encode(err.to_string()))?;
    Ok(out)
}

fn gray_to_rgb(gray: &[u8]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(gray.len() * 3);
    for &value in gray {
        rgb.extend_from_slice(&[value, value, value]);
    }
    rgb
}

/// Decode at full size.
pub fn decode(data: &[u8]) -> Result<RgbImage, ImagingError> {
    let failed = |err: &dyn std::fmt::Debug| ImagingError::Decode(format!("{err:?}"));
    let mut decoder = zune_jpeg::JpegDecoder::new(data);
    let pixels = decoder.decode().map_err(|err| failed(&err))?;
    let info = decoder.info().ok_or_else(|| ImagingError::Decode("no image header".to_string()))?;
    let (width, height) = (u32::from(info.width), u32::from(info.height));
    let area = width as usize * height as usize;
    let data = if pixels.len() == area { gray_to_rgb(&pixels) } else { pixels };
    RgbImage::from_raw(width, height, data)
        .ok_or_else(|| ImagingError::Decode("unexpected pixel layout".to_string()))
}

/// Decode at the smallest of the JPEG's built-in scales (1/8, 1/4, 1/2, 1)
/// that is still at least `min_width` wide.
///
/// Scaling happens inside the inverse transform, so a quarter-size decode
/// costs a fraction of a full one. Motion detection and small dashboard tiles
/// never need the full picture.
pub fn decode_at_least(data: &[u8], min_width: u32) -> Result<RgbImage, ImagingError> {
    let failed = |err: jpeg_decoder::Error| ImagingError::Decode(err.to_string());
    let mut decoder = jpeg_decoder::Decoder::new(data);
    decoder.read_info().map_err(failed)?;
    let info = decoder.info().ok_or_else(|| ImagingError::Decode("no image header".to_string()))?;
    let wanted = u16::try_from(min_width.max(1)).unwrap_or(u16::MAX).min(info.width);
    // The decoder accepts a scale once either axis is large enough, so ask
    // for the matching height: then both axes agree on the answer.
    let matching =
        (u32::from(wanted) * u32::from(info.height)).div_ceil(u32::from(info.width).max(1));
    let (width, height) =
        decoder.scale(wanted, u16::try_from(matching).unwrap_or(u16::MAX)).map_err(failed)?;
    let pixels = decoder.decode().map_err(failed)?;
    let format = decoder.info().map(|info| info.pixel_format);
    let data = match format {
        Some(jpeg_decoder::PixelFormat::RGB24) => pixels,
        Some(jpeg_decoder::PixelFormat::L8) => gray_to_rgb(&pixels),
        other => return Err(ImagingError::Decode(format!("unsupported pixel format {other:?}"))),
    };
    RgbImage::from_raw(u32::from(width), u32::from(height), data)
        .ok_or_else(|| ImagingError::Decode("unexpected pixel layout".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient(width: u32, height: u32) -> RgbImage {
        let mut image = RgbImage::new(width, height);
        for y in 0..height {
            for x in 0..width {
                let at = ((y * width + x) * 3) as usize;
                image.data[at] = (x * 255 / width) as u8;
                image.data[at + 1] = (y * 255 / height) as u8;
                image.data[at + 2] = 128;
            }
        }
        image
    }

    #[test]
    fn encode_then_inspect_and_decode() {
        let image = gradient(320, 180);
        let jpeg = encode(&image, 85).unwrap();
        assert!(is_complete(&jpeg));
        assert_eq!(dimensions(&jpeg), Some((320, 180)));
        let back = decode(&jpeg).unwrap();
        assert_eq!((back.width, back.height), (320, 180));
        // Lossy, but close.
        let [r, g, b] = back.pixel(160, 90);
        assert!((i32::from(r) - 127).abs() < 8 && (i32::from(g) - 127).abs() < 8, "{r} {g} {b}");
    }

    #[test]
    fn lower_quality_is_smaller() {
        let image = gradient(640, 360);
        assert!(encode(&image, 10).unwrap().len() < encode(&image, 80).unwrap().len());
    }

    #[test]
    fn scaled_decode_picks_the_smallest_sufficient_size() {
        let jpeg = encode(&gradient(1280, 720), 80).unwrap();
        for (min_width, expected) in [
            (320, (320, 180)),
            (300, (320, 180)),
            (321, (640, 360)),
            (1280, (1280, 720)),
            (5000, (1280, 720)),
            (1, (160, 90)),
        ] {
            let image = decode_at_least(&jpeg, min_width).unwrap();
            assert_eq!((image.width, image.height), expected, "min_width {min_width}");
        }
    }

    #[test]
    fn garbage_is_rejected_not_panicked_on() {
        assert_eq!(dimensions(b"not a jpeg"), None);
        assert_eq!(dimensions(&[0xFF, 0xD8, 0xFF]), None);
        assert!(!is_complete(&[0xFF, 0xD8]));
        assert!(decode(b"\xff\xd8 nope \xff\xd9").is_err());
        assert!(decode_at_least(b"\xff\xd8 nope \xff\xd9", 100).is_err());
    }

    #[test]
    fn oversized_images_are_refused() {
        let image = RgbImage { width: 70_000, height: 1, data: vec![0; 210_000] };
        assert!(matches!(encode(&image, 80), Err(ImagingError::TooLarge { .. })));
    }
}
