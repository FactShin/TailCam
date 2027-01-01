//! Motion detection by frame differencing.
//!
//! Ported from `src/tailcam/motion/detector.py`. Pure and deterministic: no
//! threads, no I/O. Feed it frames; it answers whether something moved,
//! how much of the picture changed, and where.
//!
//! The steps are OpenCV's, done here directly: grey, a 21x21 Gaussian blur
//! to ignore sensor noise, difference from the previous frame, threshold,
//! two rounds of dilation to join nearby specks, then one box per connected
//! region large enough to matter. Boxes are equivalent to OpenCV's, not
//! bit-identical: region size is measured from the pixels of the region
//! rather than from a traced outline.

use crate::RgbImage;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct MotionResult {
    pub motion: bool,
    /// Fraction of pixels that changed, 0 to 1.
    pub score: f64,
    /// `(x, y, width, height)` of each moving region.
    pub boxes: Vec<(u32, u32, u32, u32)>,
}

struct Gray {
    width: usize,
    height: usize,
    data: Vec<u8>,
}

/// The blur's standard deviation for a 21-pixel kernel, by OpenCV's rule for
/// "choose it for me": 0.3 * ((size - 1) / 2 - 1) + 0.8.
const SIGMA: f64 = 3.5;
const RADIUS: usize = 10;

fn kernel() -> [u32; 2 * RADIUS + 1] {
    // 16-bit fixed-point weights that sum to exactly 65536.
    let raw: Vec<f64> = (0..=2 * RADIUS)
        .map(|i| (-((i as f64 - RADIUS as f64).powi(2)) / (2.0 * SIGMA * SIGMA)).exp())
        .collect();
    let total: f64 = raw.iter().sum();
    let mut weights = [0u32; 2 * RADIUS + 1];
    for (weight, value) in weights.iter_mut().zip(&raw) {
        *weight = (value / total * 65536.0).round() as u32;
    }
    let sum: u32 = weights.iter().sum();
    weights[RADIUS] = weights[RADIUS] + 65536 - sum;
    weights
}

/// Mirror an index into range without repeating the edge pixel, as OpenCV's
/// default border does.
fn reflect(index: isize, length: usize) -> usize {
    if length == 1 {
        return 0;
    }
    let period = 2 * (length as isize - 1);
    let wrapped = index.rem_euclid(period);
    (if wrapped >= length as isize { period - wrapped } else { wrapped }) as usize
}

fn gray(image: &RgbImage) -> Gray {
    let data = image
        .data
        .chunks_exact(3)
        .map(|p| {
            ((u32::from(p[0]) * 19_595
                + u32::from(p[1]) * 38_470
                + u32::from(p[2]) * 7_471
                + 32_768)
                >> 16) as u8
        })
        .collect();
    Gray { width: image.width as usize, height: image.height as usize, data }
}

fn blur(image: &Gray) -> Gray {
    let (w, h) = (image.width, image.height);
    let weights = kernel();
    let mut across = vec![0u8; w * h];
    for y in 0..h {
        let row = &image.data[y * w..(y + 1) * w];
        for x in 0..w {
            let mut sum = 0u32;
            for (k, weight) in weights.iter().enumerate() {
                sum +=
                    u32::from(row[reflect(x as isize + k as isize - RADIUS as isize, w)]) * weight;
            }
            across[y * w + x] = ((sum + 32_768) >> 16) as u8;
        }
    }
    let mut out = vec![0u8; w * h];
    for y in 0..h {
        let rows: Vec<usize> = (0..weights.len())
            .map(|k| reflect(y as isize + k as isize - RADIUS as isize, h))
            .collect();
        for x in 0..w {
            let mut sum = 0u32;
            for (source, weight) in rows.iter().zip(&weights) {
                sum += u32::from(across[source * w + x]) * weight;
            }
            out[y * w + x] = ((sum + 32_768) >> 16) as u8;
        }
    }
    Gray { width: w, height: h, data: out }
}

/// Grow every set pixel into its 3x3 neighbourhood.
fn dilate(mask: &[bool], w: usize, h: usize) -> Vec<bool> {
    let mut out = vec![false; mask.len()];
    for y in 0..h {
        for x in 0..w {
            if !mask[y * w + x] {
                continue;
            }
            for ny in y.saturating_sub(1)..=(y + 1).min(h - 1) {
                for nx in x.saturating_sub(1)..=(x + 1).min(w - 1) {
                    out[ny * w + nx] = true;
                }
            }
        }
    }
    out
}

struct Region {
    min_x: usize,
    min_y: usize,
    max_x: usize,
    max_y: usize,
    pixels: usize,
    edge: usize,
}

/// Connected regions of a mask (diagonal neighbours connect).
fn regions(mask: &[bool], w: usize, h: usize) -> Vec<Region> {
    let mut seen = vec![false; mask.len()];
    let mut found = Vec::new();
    let mut stack = Vec::new();
    for start in 0..mask.len() {
        if !mask[start] || seen[start] {
            continue;
        }
        let mut region =
            Region { min_x: usize::MAX, min_y: usize::MAX, max_x: 0, max_y: 0, pixels: 0, edge: 0 };
        seen[start] = true;
        stack.push(start);
        while let Some(at) = stack.pop() {
            let (x, y) = (at % w, at / w);
            region.pixels += 1;
            region.min_x = region.min_x.min(x);
            region.max_x = region.max_x.max(x);
            region.min_y = region.min_y.min(y);
            region.max_y = region.max_y.max(y);
            let inside = |nx: usize, ny: usize| mask[ny * w + nx];
            let interior = x > 0
                && y > 0
                && x + 1 < w
                && y + 1 < h
                && inside(x - 1, y)
                && inside(x + 1, y)
                && inside(x, y - 1)
                && inside(x, y + 1);
            if !interior {
                region.edge += 1;
            }
            for ny in y.saturating_sub(1)..=(y + 1).min(h - 1) {
                for nx in x.saturating_sub(1)..=(x + 1).min(w - 1) {
                    let next = ny * w + nx;
                    if mask[next] && !seen[next] {
                        seen[next] = true;
                        stack.push(next);
                    }
                }
            }
        }
        found.push(region);
    }
    found
}

impl Region {
    /// The area enclosed by the region's outline, which is what OpenCV
    /// compares with the minimum: the outline runs through the centres of
    /// the edge pixels, so it encloses less than the pixel count (Pick's
    /// theorem: pixels - edge / 2 - 1).
    fn outline_area(&self) -> f64 {
        (self.pixels as f64 - self.edge as f64 / 2.0 - 1.0).max(0.0)
    }
}

pub struct MotionDetector {
    sensitivity: i64,
    /// Smallest region, in pixels of the frames given, that counts.
    pub min_area: i64,
    previous: Option<Gray>,
}

impl MotionDetector {
    pub fn new(sensitivity: i64, min_area: i64) -> Self {
        Self { sensitivity: sensitivity.clamp(1, 100), min_area, previous: None }
    }

    /// The brightness change a pixel needs to count as changed. Higher
    /// sensitivity means a lower threshold: 1 gives 59, 100 gives 5.
    pub fn threshold(&self) -> u8 {
        (60.0 - (self.sensitivity as f64 / 100.0) * 55.0) as u8
    }

    pub fn reset(&mut self) {
        self.previous = None;
    }

    pub fn process(&mut self, image: &RgbImage) -> MotionResult {
        let current = blur(&gray(image));
        let previous = match self.previous.take() {
            Some(previous)
                if previous.data.len() == current.data.len() && previous.width == current.width =>
            {
                previous
            }
            // The first frame, or the frame size changed: nothing to compare.
            _ => {
                self.previous = Some(current);
                return MotionResult::default();
            }
        };
        let (w, h) = (current.width, current.height);
        let threshold = self.threshold();
        let changed: Vec<bool> = previous
            .data
            .iter()
            .zip(&current.data)
            .map(|(a, b)| a.abs_diff(*b) > threshold)
            .collect();
        self.previous = Some(current);
        let mask = dilate(&dilate(&changed, w, h), w, h);
        let total = mask.len();
        let score = if total == 0 {
            0.0
        } else {
            mask.iter().filter(|set| **set).count() as f64 / total as f64
        };
        let boxes: Vec<(u32, u32, u32, u32)> = regions(&mask, w, h)
            .into_iter()
            .filter(|region| region.outline_area() >= self.min_area as f64)
            .map(|region| {
                (
                    region.min_x as u32,
                    region.min_y as u32,
                    (region.max_x - region.min_x + 1) as u32,
                    (region.max_y - region.min_y + 1) as u32,
                )
            })
            .collect();
        MotionResult { motion: !boxes.is_empty(), score, boxes }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u32, height: u32, square: Option<(u32, u32, u32)>) -> RgbImage {
        let mut image = RgbImage { width, height, data: vec![40; (width * height * 3) as usize] };
        if let Some((x0, y0, size)) = square {
            for y in y0..y0 + size {
                image.row_mut(y)[(x0 * 3) as usize..((x0 + size) * 3) as usize].fill(255);
            }
        }
        image
    }

    #[test]
    fn thresholds_follow_sensitivity() {
        assert_eq!(MotionDetector::new(1, 800).threshold(), 59);
        assert_eq!(MotionDetector::new(50, 800).threshold(), 32);
        assert_eq!(MotionDetector::new(100, 800).threshold(), 5);
        assert_eq!(MotionDetector::new(500, 800).threshold(), 5);
        assert_eq!(MotionDetector::new(-3, 800).threshold(), 59);
    }

    #[test]
    fn the_blur_kernel_is_normalized_and_symmetric() {
        let weights = kernel();
        assert_eq!(weights.iter().sum::<u32>(), 65_536);
        assert_eq!(weights[0], weights[20]);
        assert!(weights[10] > weights[9] && weights[9] > weights[0]);
        assert_eq!(
            [reflect(-1, 5), reflect(-2, 5), reflect(5, 5), reflect(6, 5), reflect(0, 1)],
            [1, 2, 3, 2, 0]
        );
    }

    #[test]
    fn a_still_scene_has_no_motion() {
        let mut detector = MotionDetector::new(50, 50);
        let still = frame(160, 90, Some((40, 30, 20)));
        assert_eq!(
            detector.process(&still),
            MotionResult::default(),
            "the first frame only primes"
        );
        let result = detector.process(&still);
        assert!(!result.motion);
        assert_eq!(result.score, 0.0);
        // A flat grey frame stays flat after blurring.
        let blurred = blur(&gray(&frame(32, 32, None)));
        assert!(blurred.data.iter().all(|v| *v == 40));
    }

    #[test]
    fn a_moving_square_is_boxed_where_it_was_and_where_it_is() {
        let mut detector = MotionDetector::new(50, 50);
        detector.process(&frame(160, 90, Some((20, 30, 20))));
        let result = detector.process(&frame(160, 90, Some((100, 30, 20))));
        assert!(result.motion);
        assert!(result.score > 0.02 && result.score < 0.6, "{}", result.score);
        assert_eq!(result.boxes.len(), 2, "{:?}", result.boxes);
        let mut boxes = result.boxes.clone();
        boxes.sort();
        // Each box covers its square, grown by the blur and the dilation.
        for ((x, y, w, h), square_x) in boxes.into_iter().zip([20u32, 100]) {
            assert!(x <= square_x && x + w >= square_x + 20, "x {x} w {w}");
            assert!(y <= 30 && y + h >= 50, "y {y} h {h}");
            assert!(w < 60 && h < 60);
        }
    }

    #[test]
    fn small_changes_are_ignored_and_a_size_change_starts_over() {
        let mut detector = MotionDetector::new(50, 5_000);
        detector.process(&frame(160, 90, Some((20, 30, 20))));
        let small = detector.process(&frame(160, 90, Some((100, 30, 20))));
        assert!(!small.motion && small.boxes.is_empty());
        assert!(small.score > 0.0, "the score still reports the change");
        assert_eq!(detector.process(&frame(80, 45, None)), MotionResult::default());
        detector.reset();
        assert_eq!(detector.process(&frame(80, 45, None)), MotionResult::default());
    }

    #[test]
    fn outline_area_is_smaller_than_the_pixel_count() {
        // A filled 10x10 block: OpenCV's contour area is 9 * 9 = 81.
        let (w, h) = (20, 20);
        let mut mask = vec![false; w * h];
        for y in 5..15 {
            for x in 5..15 {
                mask[y * w + x] = true;
            }
        }
        let found = regions(&mask, w, h);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].pixels, found[0].edge), (100, 36));
        assert_eq!(found[0].outline_area(), 81.0);
    }
}
