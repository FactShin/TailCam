//! Faces: find them in a picture, and tell whose they are.
//!
//! New in 2.0. Two small open models do the work, on the same pure-Rust
//! engine as the built-in detector, so nothing needs installing and nothing
//! leaves the machine:
//!
//! * **YuNet** finds faces, and five points on each: the eyes, the tip of
//!   the nose and the corners of the mouth.
//! * **SFace** reads a face, turned upright by those points, into 128
//!   numbers: a signature that is close for two pictures of one person and
//!   far apart for two people.
//!
//! Both are from the OpenCV model zoo (MIT and Apache-2.0), and what is done
//! with them here follows OpenCV's own `FaceDetectorYN` and
//! `FaceRecognizerSF`, which the results are checked against.
//!
//! Telling whose a face is, is comparing its signature with the signatures
//! of people enrolled on this node. Nothing here knows any names.

use std::io::Cursor;

use tailcam_imaging::ops::{self, Affine};
use tailcam_imaging::RgbImage;
use tract_onnx::prelude::*;

use crate::ModelError;

type Plan = SimplePlan<TypedFact, Box<dyn TypedOp>, Graph<TypedFact, Box<dyn TypedOp>>>;

/// The side of the square YuNet looks at.
const FIND_SIZE: usize = 640;
/// YuNet answers on three grids, one cell per this many pixels.
const STRIDES: [usize; 3] = [8, 16, 32];
/// Boxes overlapping a better one by more than this are the same face.
const OVERLAP: f32 = 0.3;
/// The side of the upright face SFace reads.
pub const FACE_SIZE: u32 = 112;
pub const SIGNATURE_LEN: usize = 128;
/// Where SFace expects the five points in its 112-pixel picture.
const TEMPLATE: [(f64, f64); 5] = [
    (38.2946, 51.6963),
    (73.5318, 51.5014),
    (56.0252, 71.7366),
    (41.5493, 92.3655),
    (70.7299, 92.2041),
];

/// A face's signature, scaled to length one.
pub type Signature = [f32; SIGNATURE_LEN];

/// One face found in a picture, in that picture's pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct Face {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// Right eye, left eye, nose tip, right and left corner of the mouth:
    /// the person's right, which is the picture's left.
    pub points: [(f32, f32); 5],
    pub score: f32,
}

fn engine(error: impl std::fmt::Display) -> ModelError {
    ModelError::Engine(error.to_string())
}

fn load(onnx: &[u8]) -> Result<Plan, ModelError> {
    tract_onnx::onnx()
        .model_for_read(&mut Cursor::new(onnx))
        .and_then(|model| model.into_optimized())
        .and_then(|model| model.into_runnable())
        .map_err(|error| ModelError::Engine(format!("{error:#}")))
}

fn run(plan: &Plan, input: Tensor) -> Result<Vec<Vec<f32>>, ModelError> {
    let outputs = plan.run(tvec!(input.into())).map_err(|error| engine(format!("{error:#}")))?;
    outputs
        .iter()
        .map(|output| {
            output
                .as_slice::<f32>()
                .map(<[f32]>::to_vec)
                .map_err(|error| engine(format!("{error:#}")))
        })
        .collect()
}

/// Colour planes of a picture as the network wants them: values 0 to 255,
/// in the order given (0 is red, 2 is blue).
fn planes(image: &RgbImage, order: [usize; 3]) -> Vec<f32> {
    let plane = image.width as usize * image.height as usize;
    let mut out = vec![0.0f32; 3 * plane];
    for (index, pixel) in image.data.chunks_exact(3).enumerate() {
        for (slot, channel) in order.iter().enumerate() {
            out[slot * plane + index] = f32::from(pixel[*channel]);
        }
    }
    out
}

/// The picture scaled to fit the square, top left, the rest black; and the
/// scale it was shrunk or grown by.
fn boxed(image: &RgbImage) -> Result<(RgbImage, f32), ModelError> {
    let side = FIND_SIZE as f64;
    let scale = (side / f64::from(image.width)).min(side / f64::from(image.height));
    let width = ((f64::from(image.width) * scale).round() as u32).clamp(1, FIND_SIZE as u32);
    let height = ((f64::from(image.height) * scale).round() as u32).clamp(1, FIND_SIZE as u32);
    let fitted = ops::resize_exact(image, width, height).map_err(engine)?;
    let mut canvas = RgbImage::new(FIND_SIZE as u32, FIND_SIZE as u32);
    let stride = width as usize * 3;
    for y in 0..height {
        canvas.row_mut(y)[..stride].copy_from_slice(fitted.row(y));
    }
    Ok((canvas, scale as f32))
}

fn overlap(a: &Face, b: &Face) -> f32 {
    let left = a.x.max(b.x);
    let top = a.y.max(b.y);
    let right = (a.x + a.w).min(b.x + b.w);
    let bottom = (a.y + a.h).min(b.y + b.h);
    let shared = (right - left).max(0.0) * (bottom - top).max(0.0);
    let total = a.w * a.h + b.w * b.h - shared;
    if total <= 0.0 {
        0.0
    } else {
        shared / total
    }
}

/// Turn YuNet's twelve outputs (class, objectness, box and points for each
/// of the three grids) into faces in the square's pixels, best first, with
/// overlapping answers for one face merged into the best of them.
fn decode(outputs: &[Vec<f32>], min_score: f32) -> Result<Vec<Face>, ModelError> {
    if outputs.len() != 4 * STRIDES.len() {
        return Err(engine("the face finder answered in a shape this build does not know"));
    }
    let mut faces = Vec::new();
    for (level, stride) in STRIDES.iter().enumerate() {
        let (cols, rows) = (FIND_SIZE / stride, FIND_SIZE / stride);
        let cells = cols * rows;
        let (class, object) = (&outputs[level], &outputs[level + 3]);
        let (boxes, points) = (&outputs[level + 6], &outputs[level + 9]);
        if class.len() < cells || object.len() < cells || boxes.len() < cells * 4 {
            return Err(engine("the face finder's answer is shorter than its grid"));
        }
        if points.len() < cells * 10 {
            return Err(engine("the face finder's answer is shorter than its grid"));
        }
        let stride = *stride as f32;
        for row in 0..rows {
            for col in 0..cols {
                let cell = row * cols + col;
                let score = (class[cell].clamp(0.0, 1.0) * object[cell].clamp(0.0, 1.0)).sqrt();
                if score < min_score {
                    continue;
                }
                let (col_f, row_f) = (col as f32, row as f32);
                let cx = (col_f + boxes[cell * 4]) * stride;
                let cy = (row_f + boxes[cell * 4 + 1]) * stride;
                let w = boxes[cell * 4 + 2].exp() * stride;
                let h = boxes[cell * 4 + 3].exp() * stride;
                let mut marks = [(0.0f32, 0.0f32); 5];
                for (n, mark) in marks.iter_mut().enumerate() {
                    *mark = (
                        (points[cell * 10 + 2 * n] + col_f) * stride,
                        (points[cell * 10 + 2 * n + 1] + row_f) * stride,
                    );
                }
                faces.push(Face { x: cx - w / 2.0, y: cy - h / 2.0, w, h, points: marks, score });
            }
        }
    }
    faces.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<Face> = Vec::new();
    for face in faces {
        if kept.iter().all(|better| overlap(better, &face) <= OVERLAP) {
            kept.push(face);
        }
    }
    Ok(kept)
}

/// The map that turns a face upright: the similarity (turn, scale, shift;
/// no skew) that best carries its five points onto SFace's template.
pub fn upright(points: &[(f32, f32); 5]) -> Affine {
    let count = points.len() as f64;
    let mean = |values: &mut dyn Iterator<Item = f64>| values.sum::<f64>() / count;
    let source: Vec<(f64, f64)> = points.iter().map(|p| (f64::from(p.0), f64::from(p.1))).collect();
    let (sx, sy) = (mean(&mut source.iter().map(|p| p.0)), mean(&mut source.iter().map(|p| p.1)));
    let (tx, ty) =
        (mean(&mut TEMPLATE.iter().map(|p| p.0)), mean(&mut TEMPLATE.iter().map(|p| p.1)));
    // Covariance of the template with the points, and the points' spread.
    let (mut a00, mut a01, mut a10, mut a11, mut spread) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for (point, target) in source.iter().zip(TEMPLATE.iter()) {
        let (px, py) = (point.0 - sx, point.1 - sy);
        let (qx, qy) = (target.0 - tx, target.1 - ty);
        a00 += qx * px;
        a01 += qx * py;
        a10 += qy * px;
        a11 += qy * py;
        spread += px * px + py * py;
    }
    // In two dimensions the best turn has a closed form: no decomposition.
    let (along, across) = (a00 + a11, a10 - a01);
    let length = along.hypot(across);
    if length < 1e-12 || spread < 1e-12 {
        // Five points on top of each other: nothing to turn by.
        return [[1.0, 0.0, tx - sx], [0.0, 1.0, ty - sy]];
    }
    let scale = length / spread;
    let (cos, sin) = (along / length * scale, across / length * scale);
    [[cos, -sin, tx - (cos * sx - sin * sy)], [sin, cos, ty - (sin * sx + cos * sy)]]
}

/// The face, upright and filling the 112-pixel picture SFace reads.
pub fn crop(image: &RgbImage, face: &Face) -> RgbImage {
    ops::warp_affine(image, &upright(&face.points), FACE_SIZE, FACE_SIZE)
}

/// How alike two signatures are: 1 for the same, about 0 for unrelated.
/// OpenCV's suggested line between "same person" and "someone else" for
/// this model is 0.363.
pub fn similarity(a: &Signature, b: &Signature) -> f32 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

fn unit(values: &[f32]) -> Option<Signature> {
    let length = values.iter().map(|v| v * v).sum::<f32>().sqrt();
    if values.len() != SIGNATURE_LEN || !length.is_finite() || length <= f32::EPSILON {
        return None;
    }
    let mut signature = [0.0f32; SIGNATURE_LEN];
    for (slot, value) in signature.iter_mut().zip(values) {
        *slot = value / length;
    }
    Some(signature)
}

/// A signature as bytes, for the database, and back.
pub fn to_bytes(signature: &Signature) -> Vec<u8> {
    signature.iter().flat_map(|value| value.to_le_bytes()).collect()
}

pub fn from_bytes(bytes: &[u8]) -> Option<Signature> {
    if bytes.len() != SIGNATURE_LEN * 4 {
        return None;
    }
    let values: Vec<f32> = bytes
        .chunks_exact(4)
        .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect();
    unit(&values)
}

/// Both models, loaded.
pub struct Faces {
    finder: Plan,
    reader: Plan,
}

impl Faces {
    /// Load the two models from their ONNX files. Loading doubles as a
    /// check: a damaged download fails here.
    pub fn load(finder_onnx: &[u8], reader_onnx: &[u8]) -> Result<Self, ModelError> {
        Ok(Self { finder: load(finder_onnx)?, reader: load(reader_onnx)? })
    }

    /// The faces in a picture scoring at least `min_score`, best first, in
    /// the picture's own pixels.
    pub fn find(&self, image: &RgbImage, min_score: f32) -> Result<Vec<Face>, ModelError> {
        if image.width == 0 || image.height == 0 {
            return Ok(Vec::new());
        }
        let (canvas, scale) = boxed(image)?;
        let mut faces = self.find_boxed(&canvas, min_score)?;
        for face in &mut faces {
            face.x /= scale;
            face.y /= scale;
            face.w /= scale;
            face.h /= scale;
            for point in &mut face.points {
                *point = (point.0 / scale, point.1 / scale);
            }
        }
        Ok(faces)
    }

    /// As [`find`](Self::find), for a picture that is already the 640-pixel
    /// square the model looks at.
    pub fn find_boxed(&self, canvas: &RgbImage, min_score: f32) -> Result<Vec<Face>, ModelError> {
        if (canvas.width as usize, canvas.height as usize) != (FIND_SIZE, FIND_SIZE) {
            return Err(engine("the face finder takes a 640 by 640 picture"));
        }
        // YuNet was trained on blue-green-red pictures.
        let input = Tensor::from_shape(&[1, 3, FIND_SIZE, FIND_SIZE], &planes(canvas, [2, 1, 0]))
            .map_err(|error| engine(format!("{error:#}")))?;
        decode(&run(&self.finder, input)?, min_score)
    }

    /// The signature of an upright face (see [`crop`]).
    pub fn read(&self, upright_face: &RgbImage) -> Result<Signature, ModelError> {
        if (upright_face.width, upright_face.height) != (FACE_SIZE, FACE_SIZE) {
            return Err(engine("the face reader takes a 112 by 112 picture"));
        }
        let side = FACE_SIZE as usize;
        let input = Tensor::from_shape(&[1, 3, side, side], &planes(upright_face, [0, 1, 2]))
            .map_err(|error| engine(format!("{error:#}")))?;
        let outputs = run(&self.reader, input)?;
        outputs
            .first()
            .and_then(|values| unit(values))
            .ok_or_else(|| engine("the face reader gave no usable signature"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Twelve outputs of the right sizes, all saying "nothing here".
    fn silence() -> Vec<Vec<f32>> {
        let mut outputs = Vec::new();
        for width in [1usize, 1, 4, 10] {
            for stride in STRIDES {
                let cells = (FIND_SIZE / stride) * (FIND_SIZE / stride);
                outputs.push(vec![0.0f32; cells * width]);
            }
        }
        outputs
    }

    /// Put a face into the answers of one grid cell.
    fn say(outputs: &mut [Vec<f32>], level: usize, col: usize, row: usize, score: f32, size: f32) {
        let cols = FIND_SIZE / STRIDES[level];
        let cell = row * cols + col;
        outputs[level][cell] = score;
        outputs[level + 3][cell] = score;
        outputs[level + 6][cell * 4..cell * 4 + 4].copy_from_slice(&[
            0.5,
            0.5,
            size.ln(),
            size.ln(),
        ]);
        for n in 0..5 {
            outputs[level + 9][cell * 10 + 2 * n] = n as f32 * 0.1;
            outputs[level + 9][cell * 10 + 2 * n + 1] = 0.25;
        }
    }

    #[test]
    fn answers_become_faces_in_pixels() {
        let mut outputs = silence();
        // Grid of 16-pixel cells, cell (10, 5), a face three cells wide.
        say(&mut outputs, 1, 10, 5, 0.81, 3.0);
        let faces = decode(&outputs, 0.6).unwrap();
        assert_eq!(faces.len(), 1);
        let face = &faces[0];
        // sqrt(0.81 * 0.81)
        assert!((face.score - 0.81).abs() < 1e-6);
        // Centre at (10.5, 5.5) cells, 48 pixels across.
        assert!((face.w - 48.0).abs() < 1e-3 && (face.h - 48.0).abs() < 1e-3);
        assert!((face.x - (168.0 - 24.0)).abs() < 1e-3 && (face.y - (88.0 - 24.0)).abs() < 1e-3);
        assert!((face.points[0].0 - 160.0).abs() < 1e-3 && (face.points[0].1 - 84.0).abs() < 1e-3);
        assert!((face.points[4].0 - (10.4 * 16.0)).abs() < 1e-3);
        // Below the bar, nothing.
        assert!(decode(&outputs, 0.9).unwrap().is_empty());
    }

    #[test]
    fn overlapping_answers_are_one_face_and_separate_ones_stay() {
        let mut outputs = silence();
        say(&mut outputs, 1, 10, 5, 0.7, 3.0);
        // The neighbouring cell sees the same face, a little less surely.
        say(&mut outputs, 1, 11, 5, 0.65, 3.0);
        // A finer grid sees it too, and is surest.
        say(&mut outputs, 0, 21, 10, 0.9, 6.0);
        // Another face, far away.
        say(&mut outputs, 2, 15, 15, 0.8, 2.0);
        let faces = decode(&outputs, 0.6).unwrap();
        let scores: Vec<f32> = faces.iter().map(|face| (face.score * 100.0).round()).collect();
        assert_eq!(scores, [90.0, 80.0]);
        // A wrong number of outputs is an error, not a guess.
        assert!(decode(&outputs[..11], 0.6).is_err());
    }

    #[test]
    fn a_face_already_upright_is_left_where_the_template_wants_it() {
        let points = TEMPLATE.map(|(x, y)| (x as f32, y as f32));
        let map = upright(&points);
        for (got, want) in map.iter().flatten().zip([1.0, 0.0, 0.0, 0.0, 1.0, 0.0]) {
            assert!((got - want).abs() < 1e-4, "{map:?}");
        }
    }

    #[test]
    fn a_turned_shrunk_shifted_face_is_brought_back() {
        // The template turned by 30 degrees, halved, and moved.
        let (cos, sin) = (30f64.to_radians().cos(), 30f64.to_radians().sin());
        let points = TEMPLATE.map(|(x, y)| {
            let (tx, ty) = (0.5 * (cos * x - sin * y) + 200.0, 0.5 * (sin * x + cos * y) + 90.0);
            (tx as f32, ty as f32)
        });
        let map = upright(&points);
        for (point, target) in points.iter().zip(TEMPLATE.iter()) {
            let (x, y) = (f64::from(point.0), f64::from(point.1));
            let back = (
                map[0][0] * x + map[0][1] * y + map[0][2],
                map[1][0] * x + map[1][1] * y + map[1][2],
            );
            assert!((back.0 - target.0).abs() < 0.01 && (back.1 - target.1).abs() < 0.01);
        }
        // Twice the size, turned back by 30 degrees.
        assert!((map[0][0] - 2.0 * cos).abs() < 1e-3 && (map[1][0] + 2.0 * sin).abs() < 1e-3);
        // Five points in one place: shifted to the template's middle, no turn.
        let lump = upright(&[(5.0, 5.0); 5]);
        assert_eq!((lump[0][0], lump[0][1], lump[1][0], lump[1][1]), (1.0, 0.0, 0.0, 1.0));
    }

    #[test]
    fn signatures_compare_and_survive_the_database() {
        let mut raw = [0.0f32; SIGNATURE_LEN];
        raw[0] = 3.0;
        raw[1] = 4.0;
        let a = unit(&raw).unwrap();
        assert!((a[0] - 0.6).abs() < 1e-6 && (a[1] - 0.8).abs() < 1e-6);
        assert!((similarity(&a, &a) - 1.0).abs() < 1e-6);
        let mut other = [0.0f32; SIGNATURE_LEN];
        other[2] = 1.0;
        let b = unit(&other).unwrap();
        assert_eq!(similarity(&a, &b), 0.0);
        let stored = to_bytes(&a);
        assert_eq!(stored.len(), 512);
        assert_eq!(from_bytes(&stored), Some(a));
        // The wrong length, or nothing but zeros, is no signature.
        assert_eq!(from_bytes(&stored[..500]), None);
        assert_eq!(from_bytes(&[0u8; 512]), None);
        assert!(unit(&[1.0; 5]).is_none());
    }

    #[test]
    fn a_picture_is_boxed_top_left_at_its_own_shape() {
        let mut image = RgbImage::new(1280, 720);
        image.data.fill(200);
        let (canvas, scale) = boxed(&image).unwrap();
        assert_eq!((canvas.width, canvas.height), (640, 640));
        assert_eq!(scale, 0.5);
        assert_eq!(canvas.pixel(639, 359), [200, 200, 200]);
        assert_eq!(canvas.pixel(0, 360), [0, 0, 0]);
        // A small picture is grown to fill one side.
        let (_, grown) = boxed(&RgbImage::new(160, 320)).unwrap();
        assert_eq!(grown, 2.0);
    }
}
