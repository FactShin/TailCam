//! Turn a YOLO network's raw output into boxes.
//!
//! This reproduces what OpenCV's `DetectionModel.detect` did for 1.x (the
//! region-layer decode, the whole-pixel boxes clamped to the frame, and
//! per-class non-maximum suppression) so the same picture gives the same
//! boxes to within rounding.

use crate::darknet::Head;
use crate::Detection;

/// OpenCV's Darknet importer gives `[yolo]` layers this floor: a class score
/// below it is reported as zero whatever the caller's threshold.
const LAYER_THRESHOLD: f32 = 0.2;

/// Boxes of one class that overlap more than this are one object.
pub const NMS_THRESHOLD: f32 = 0.4;

fn sigmoid(x: f32) -> f32 {
    1.0 / (1.0 + (-x).exp())
}

/// A candidate box in whole pixels of the original frame.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Candidate {
    class: usize,
    score: f32,
    left: i64,
    top: i64,
    width: i64,
    height: i64,
}

impl Candidate {
    fn overlap(&self, other: &Candidate) -> f64 {
        let (area_a, area_b) = (self.width * self.height, other.width * other.height);
        if area_a + area_b <= 0 {
            return 1.0;
        }
        let w = (self.left + self.width).min(other.left + other.width) - self.left.max(other.left);
        let h = (self.top + self.height).min(other.top + other.height) - self.top.max(other.top);
        let shared = if w > 0 && h > 0 { w * h } else { 0 };
        shared as f64 / (area_a + area_b - shared) as f64
    }
}

/// Decode one head's output (`anchors * (5 + classes)` channels, row-major
/// over a `grid_h` by `grid_w` grid) into candidates above `confidence`.
fn decode(
    head: &Head,
    data: &[f32],
    net: (usize, usize),
    frame: (usize, usize),
    confidence: f32,
    out: &mut Vec<Candidate>,
) {
    let cells = head.grid_w * head.grid_h;
    let fields = 5 + head.classes;
    if data.len() != head.anchors.len() * fields * cells {
        return;
    }
    let (frame_w, frame_h) = (frame.0 as i64, frame.1 as i64);
    let threshold = confidence.max(LAYER_THRESHOLD);
    for (a, &(anchor_w, anchor_h)) in head.anchors.iter().enumerate() {
        let plane = |field: usize| &data[(a * fields + field) * cells..][..cells];
        for (cell, &objectness) in plane(4).iter().enumerate() {
            let object = sigmoid(objectness);
            // No class can beat the threshold once objectness is below it.
            if object <= threshold {
                continue;
            }
            let (mut best, mut best_score) = (0, 0.0f32);
            for class in 0..head.classes {
                let score = object * sigmoid(plane(5 + class)[cell]);
                if score > best_score {
                    (best, best_score) = (class, score);
                }
            }
            if best_score <= LAYER_THRESHOLD || best_score < confidence {
                continue;
            }
            let (col, row) = ((cell % head.grid_w) as f32, (cell / head.grid_w) as f32);
            let shift = 0.5 * (head.scale_x_y - 1.0);
            let cx = (col + sigmoid(plane(0)[cell]) * head.scale_x_y - shift) / head.grid_w as f32;
            let cy = (row + sigmoid(plane(1)[cell]) * head.scale_x_y - shift) / head.grid_h as f32;
            let w = plane(2)[cell].exp() * anchor_w / net.0 as f32;
            let h = plane(3)[cell].exp() * anchor_h / net.1 as f32;

            // Whole pixels, clamped to the frame, exactly as OpenCV does it.
            let center_x = (cx * frame.0 as f32) as i64;
            let center_y = (cy * frame.1 as f32) as i64;
            let width = (w * frame.0 as f32) as i64;
            let height = (h * frame.1 as f32) as i64;
            let left = (center_x - width / 2).min(frame_w - 1).max(0);
            let top = (center_y - height / 2).min(frame_h - 1).max(0);
            out.push(Candidate {
                class: best,
                score: best_score,
                left,
                top,
                width: width.min(frame_w - left).max(1),
                height: height.min(frame_h - top).max(1),
            });
        }
    }
}

/// Keep the best box of each cluster, class by class.
fn suppress(mut candidates: Vec<Candidate>) -> Vec<Candidate> {
    // Classes in ascending order, best score first within a class: the order
    // OpenCV returned them in.
    candidates.sort_by(|a, b| a.class.cmp(&b.class).then(b.score.total_cmp(&a.score)));
    let mut kept: Vec<Candidate> = Vec::new();
    for candidate in candidates {
        let duplicate = kept.iter().any(|k| {
            k.class == candidate.class && k.overlap(&candidate) > f64::from(NMS_THRESHOLD)
        });
        if !duplicate {
            kept.push(candidate);
        }
    }
    kept
}

/// Boxes for one frame from every head's output.
pub fn detections(
    heads: &[Head],
    outputs: &[&[f32]],
    net: (usize, usize),
    frame: (usize, usize),
    confidence: f32,
    labels: &[&str],
) -> Vec<Detection> {
    let mut candidates = Vec::new();
    for head in heads {
        if let Some(data) = outputs.get(head.output) {
            decode(head, data, net, frame, confidence, &mut candidates);
        }
    }
    let (frame_w, frame_h) = (frame.0.max(1) as f64, frame.1.max(1) as f64);
    suppress(candidates)
        .into_iter()
        .map(|c| Detection {
            label: labels.get(c.class).map_or_else(|| c.class.to_string(), |l| (*l).to_string()),
            confidence: f64::from(c.score),
            cx: (c.left as f64 + c.width as f64 / 2.0) / frame_w,
            cy: (c.top as f64 + c.height as f64 / 2.0) / frame_h,
            w: c.width as f64 / frame_w,
            h: c.height as f64 / frame_h,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn logit(p: f32) -> f32 {
        (p / (1.0 - p)).ln()
    }

    fn head() -> Head {
        Head {
            output: 0,
            grid_w: 2,
            grid_h: 2,
            anchors: vec![(40.0, 80.0)],
            classes: 2,
            scale_x_y: 1.0,
        }
    }

    /// One anchor on a 2x2 grid: seven planes of four cells.
    fn output(cell: usize, object: f32, class_scores: [f32; 2]) -> Vec<f32> {
        let mut data = vec![logit(0.001); 7 * 4];
        data[cell] = 0.0; // x offset 0.5
        data[4 + cell] = 0.0; // y offset 0.5
        data[8 + cell] = 0.0; // width = anchor
        data[12 + cell] = 0.0; // height = anchor
        data[16 + cell] = logit(object);
        data[20 + cell] = logit(class_scores[0]);
        data[24 + cell] = logit(class_scores[1]);
        data
    }

    #[test]
    fn a_confident_cell_becomes_one_box() {
        let data = output(3, 0.9, [0.1, 0.8]);
        let found = detections(&[head()], &[&data], (160, 160), (320, 160), 0.45, &["cat", "dog"]);
        assert_eq!(found.len(), 1);
        let d = &found[0];
        assert_eq!(d.label, "dog");
        assert!((d.confidence - 0.72).abs() < 1e-4);
        // Cell (1, 1) of a 2x2 grid, centred: 0.75 of the way across and down.
        assert!((d.cx - 0.75).abs() < 0.01 && (d.cy - 0.75).abs() < 0.01, "{d:?}");
        // The anchor is a quarter of the network's width and half its height.
        assert!((d.w - 0.25).abs() < 0.01 && (d.h - 0.5).abs() < 0.01, "{d:?}");
    }

    #[test]
    fn weak_cells_are_dropped() {
        let data = output(0, 0.5, [0.5, 0.5]);
        assert!(detections(&[head()], &[&data], (160, 160), (160, 160), 0.45, &[]).is_empty());
        // Below the layer's own floor nothing is reported however low the
        // caller's threshold.
        let data = output(0, 0.3, [0.6, 0.1]);
        assert!(detections(&[head()], &[&data], (160, 160), (160, 160), 0.05, &[]).is_empty());
    }

    #[test]
    fn unknown_classes_are_numbered() {
        let data = output(0, 0.9, [0.9, 0.1]);
        let found = detections(&[head()], &[&data], (160, 160), (160, 160), 0.45, &[]);
        assert_eq!(found[0].label, "0");
    }

    #[test]
    fn overlapping_boxes_of_one_class_collapse() {
        let a = Candidate { class: 1, score: 0.9, left: 10, top: 10, width: 100, height: 100 };
        let near = Candidate { score: 0.8, left: 20, ..a };
        let far = Candidate { score: 0.7, left: 200, ..a };
        let other_class = Candidate { class: 0, score: 0.6, ..a };
        let kept = suppress(vec![near, far, other_class, a]);
        assert_eq!(kept, vec![other_class, a, far]);
    }

    #[test]
    fn boxes_are_clamped_to_the_frame() {
        let mut data = output(0, 0.9, [0.9, 0.1]);
        data[8] = 3.0; // far wider than the frame
        let found = detections(&[head()], &[&data], (160, 160), (160, 160), 0.45, &["x"]);
        assert!(found[0].w <= 1.0 && found[0].cx > 0.0 && found[0].cx < 1.0, "{:?}", found[0]);
    }

    #[test]
    fn a_mis_sized_output_is_ignored() {
        assert!(detections(&[head()], &[&[0.0; 5]], (160, 160), (160, 160), 0.1, &[]).is_empty());
    }
}
