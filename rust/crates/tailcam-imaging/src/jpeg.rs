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

// The standard Huffman tables of the JPEG specification (Annex K). Motion
// JPEG streams are allowed to leave them out; every decoder that reads such
// streams assumes exactly these.
const DC_LUMA_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const DC_CHROMA_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const DC_VALUES: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const AC_LUMA_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d];
const AC_LUMA_VALUES: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7,
    0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5,
    0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2,
    0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];
const AC_CHROMA_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77];
const AC_CHROMA_VALUES: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0,
    0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26,
    0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5,
    0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3,
    0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda,
    0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];

fn standard_huffman_segment() -> Vec<u8> {
    let tables: [(u8, &[u8; 16], &[u8]); 4] = [
        (0x00, &DC_LUMA_BITS, &DC_VALUES),
        (0x10, &AC_LUMA_BITS, &AC_LUMA_VALUES),
        (0x01, &DC_CHROMA_BITS, &DC_VALUES),
        (0x11, &AC_CHROMA_BITS, &AC_CHROMA_VALUES),
    ];
    let length: usize = 2 + tables.iter().map(|(_, _, values)| 17 + values.len()).sum::<usize>();
    let mut segment = vec![0xFF, 0xC4, (length >> 8) as u8, length as u8];
    for (id, bits, values) in tables {
        segment.push(id);
        segment.extend_from_slice(bits);
        segment.extend_from_slice(values);
    }
    segment
}

/// Where the first scan starts, and whether a Huffman table precedes it.
fn scan_start(data: &[u8]) -> Option<(usize, bool)> {
    if data.len() < 4 || data[..2] != [0xFF, 0xD8] {
        return None;
    }
    let (mut at, mut has_tables) = (2, false);
    while at + 4 <= data.len() {
        if data[at] != 0xFF {
            return None;
        }
        match data[at + 1] {
            0xFF => at += 1,
            0xDA => return Some((at, has_tables)),
            0xD8 | 0x01 | 0xD0..=0xD7 => at += 2,
            marker => {
                has_tables |= marker == 0xC4;
                at += 2 + u16::from_be_bytes([data[at + 2], data[at + 3]]) as usize;
            }
        }
    }
    None
}

/// Make a webcam's Motion JPEG frame a JPEG any decoder accepts.
///
/// Many UVC cameras omit the Huffman tables, relying on the reader to assume
/// the standard ones. Capture libraries do; browsers do not, and show a
/// broken image. Frames are sent to browsers as they are, so the tables are
/// spliced in here. Padding after the end-of-image marker is dropped.
/// `None` if this is not one whole JPEG image (a truncated frame).
pub fn normalize_camera_frame(data: &[u8]) -> Option<Vec<u8>> {
    let end = data.windows(2).rposition(|pair| pair == [0xFF, 0xD9])? + 2;
    let data = &data[..end];
    let (scan, has_tables) = scan_start(data)?;
    if has_tables {
        return Some(data.to_vec());
    }
    let tables = standard_huffman_segment();
    let mut out = Vec::with_capacity(data.len() + tables.len());
    out.extend_from_slice(&data[..scan]);
    out.extend_from_slice(&tables);
    out.extend_from_slice(&data[scan..]);
    Some(out)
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

    /// Remove every Huffman table segment, as a webcam's encoder would.
    fn without_tables(jpeg: &[u8]) -> Vec<u8> {
        let mut out = jpeg[..2].to_vec();
        let mut at = 2;
        while jpeg[at + 1] != 0xDA {
            let length = 2 + u16::from_be_bytes([jpeg[at + 2], jpeg[at + 3]]) as usize;
            if jpeg[at + 1] != 0xC4 {
                out.extend_from_slice(&jpeg[at..at + length]);
            }
            at += length;
        }
        out.extend_from_slice(&jpeg[at..]);
        out
    }

    #[test]
    fn a_frame_without_huffman_tables_gets_the_standard_ones() {
        let original = encode(&gradient(160, 96), 80).unwrap();
        let stripped = without_tables(&original);
        assert!(stripped.len() < original.len());
        assert_eq!(scan_start(&stripped).map(|(_, tables)| tables), Some(false));
        // Padded as cameras pad: zeros after the end-of-image marker.
        let mut padded = stripped.clone();
        padded.extend_from_slice(&[0; 37]);
        let repaired = normalize_camera_frame(&padded).unwrap();
        assert!(is_complete(&repaired));
        // The encoder used the standard tables, so the repaired frame must
        // decode to exactly the picture the original decodes to. Any wrong
        // byte in the tables above would fail here.
        assert!(decode(&repaired).unwrap() == decode(&original).unwrap(), "pictures differ");
    }

    #[test]
    fn a_complete_frame_is_left_alone_and_a_broken_one_refused() {
        let original = encode(&gradient(64, 48), 80).unwrap();
        assert_eq!(normalize_camera_frame(&original).unwrap(), original);
        assert!(normalize_camera_frame(&original[..original.len() / 2]).is_none());
        assert!(normalize_camera_frame(b"not a frame").is_none());
        assert!(normalize_camera_frame(&[]).is_none());
    }

    #[test]
    fn oversized_images_are_refused() {
        let image = RgbImage { width: 70_000, height: 1, data: vec![0; 210_000] };
        assert!(matches!(encode(&image, 80), Err(ImagingError::TooLarge { .. })));
    }
}
