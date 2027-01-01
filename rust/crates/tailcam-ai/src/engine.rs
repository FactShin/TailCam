//! Run a converted network on a frame.
//!
//! The engine is `tract`, a pure-Rust ONNX runtime: no OpenCV, no Python,
//! nothing to install. Inference runs on the calling thread.

use std::io::Cursor;

use tailcam_imaging::{ops, RgbImage};
use tract_onnx::prelude::*;

use crate::darknet::{self, Head};
use crate::{yolo, Detection, ModelError};

type Plan = SimplePlan<TypedFact, Box<dyn TypedOp>, Graph<TypedFact, Box<dyn TypedOp>>>;

/// A loaded YOLO detector.
pub struct YoloEngine {
    plan: Plan,
    width: usize,
    height: usize,
    heads: Vec<Head>,
    labels: Vec<&'static str>,
}

impl YoloEngine {
    /// Load a Darknet network. Loading doubles as validation: a damaged
    /// download fails here instead of producing nonsense later.
    pub fn from_darknet(
        cfg: &str,
        weights: &[u8],
        labels: &[&'static str],
    ) -> Result<Self, ModelError> {
        let converted = darknet::to_onnx(cfg, weights)?;
        let plan = tract_onnx::onnx()
            .model_for_read(&mut Cursor::new(&converted.onnx))
            .and_then(|model| model.into_optimized())
            .and_then(|model| model.into_runnable())
            .map_err(|error| ModelError::Engine(format!("{error:#}")))?;
        Ok(Self {
            plan,
            width: converted.width,
            height: converted.height,
            heads: converted.heads,
            labels: labels.to_vec(),
        })
    }

    /// The network's input: the frame stretched to its size (aspect ratio is
    /// not preserved, as in 1.x), RGB planes scaled to 0..1.
    fn input(&self, image: &RgbImage) -> Result<Tensor, ModelError> {
        let resized;
        let pixels = if (image.width as usize, image.height as usize) == (self.width, self.height) {
            &image.data
        } else {
            resized = ops::resize_exact(image, self.width as u32, self.height as u32)
                .map_err(|error| ModelError::Engine(error.to_string()))?;
            &resized.data
        };
        let plane = self.width * self.height;
        let mut planes = vec![0.0f32; 3 * plane];
        for (index, pixel) in pixels.chunks_exact(3).enumerate() {
            planes[index] = f32::from(pixel[0]) / 255.0;
            planes[plane + index] = f32::from(pixel[1]) / 255.0;
            planes[2 * plane + index] = f32::from(pixel[2]) / 255.0;
        }
        Tensor::from_shape(&[1, 3, self.height, self.width], &planes)
            .map_err(|error| ModelError::Engine(format!("{error:#}")))
    }

    /// Raw output of every head, in head order.
    fn run(&self, image: &RgbImage) -> Result<Vec<Vec<f32>>, ModelError> {
        let input = self.input(image)?;
        let outputs = self
            .plan
            .run(tvec!(input.into()))
            .map_err(|error| ModelError::Engine(format!("{error:#}")))?;
        outputs
            .iter()
            .map(|output| {
                output
                    .as_slice::<f32>()
                    .map(<[f32]>::to_vec)
                    .map_err(|error| ModelError::Engine(format!("{error:#}")))
            })
            .collect()
    }

    /// Boxes scoring at least `confidence`, in fractions of the frame.
    pub fn detect(&self, image: &RgbImage, confidence: f32) -> Result<Vec<Detection>, ModelError> {
        if image.width == 0 || image.height == 0 {
            return Ok(Vec::new());
        }
        let raw = self.run(image)?;
        let outputs: Vec<&[f32]> = raw.iter().map(Vec::as_slice).collect();
        Ok(yolo::detections(
            &self.heads,
            &outputs,
            (self.width, self.height),
            (image.width as usize, image.height as usize),
            confidence,
            &self.labels,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::darknet::tests::{tiny_weights, TINY};

    /// The same network computed the slow, obvious way, straight from the
    /// Darknet definition of each layer. It shares no code with the converter
    /// beyond reading the weights in file order.
    mod reference {
        pub struct Map {
            pub c: usize,
            pub h: usize,
            pub w: usize,
            pub data: Vec<f32>,
        }

        impl Map {
            pub fn at(&self, c: usize, y: isize, x: isize) -> f32 {
                if y < 0 || x < 0 || y as usize >= self.h || x as usize >= self.w {
                    return 0.0;
                }
                self.data[(c * self.h + y as usize) * self.w + x as usize]
            }
        }

        pub struct Reader<'a>(pub &'a [u8]);

        impl Reader<'_> {
            pub fn take(&mut self, count: usize) -> Vec<f32> {
                let (head, tail) = self.0.split_at(count * 4);
                self.0 = tail;
                head.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect()
            }
        }

        #[allow(clippy::too_many_arguments)]
        pub fn conv(
            input: &Map,
            weights: &mut Reader<'_>,
            filters: usize,
            size: usize,
            stride: usize,
            pad: usize,
            normalize: bool,
            leaky: bool,
        ) -> Map {
            let bias = weights.take(filters);
            let (scales, mean, variance) = if normalize {
                (weights.take(filters), weights.take(filters), weights.take(filters))
            } else {
                (vec![], vec![], vec![])
            };
            let kernel = weights.take(filters * input.c * size * size);
            let h = (input.h + 2 * pad - size) / stride + 1;
            let w = (input.w + 2 * pad - size) / stride + 1;
            let mut data = vec![0.0; filters * h * w];
            for f in 0..filters {
                for y in 0..h {
                    for x in 0..w {
                        let mut sum = 0.0;
                        for c in 0..input.c {
                            for ky in 0..size {
                                for kx in 0..size {
                                    let k = kernel[((f * input.c + c) * size + ky) * size + kx];
                                    let iy = (y * stride + ky) as isize - pad as isize;
                                    let ix = (x * stride + kx) as isize - pad as isize;
                                    sum += k * input.at(c, iy, ix);
                                }
                            }
                        }
                        let mut value = if normalize {
                            (sum - mean[f]) / (variance[f] + 1e-6).sqrt() * scales[f] + bias[f]
                        } else {
                            sum + bias[f]
                        };
                        if leaky && value < 0.0 {
                            value *= 0.1;
                        }
                        data[(f * h + y) * w + x] = value;
                    }
                }
            }
            Map { c: filters, h, w, data }
        }

        pub fn channels(input: &Map, from: usize, to: usize) -> Map {
            let plane = input.h * input.w;
            Map {
                c: to - from,
                h: input.h,
                w: input.w,
                data: input.data[from * plane..to * plane].to_vec(),
            }
        }

        pub fn concat(a: &Map, b: &Map) -> Map {
            let mut data = a.data.clone();
            data.extend_from_slice(&b.data);
            Map { c: a.c + b.c, h: a.h, w: a.w, data }
        }

        pub fn maxpool2(input: &Map) -> Map {
            let (h, w) = (input.h / 2, input.w / 2);
            let mut data = vec![0.0; input.c * h * w];
            for c in 0..input.c {
                for y in 0..h {
                    for x in 0..w {
                        let mut best = f32::MIN;
                        for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                            best =
                                best.max(input.at(c, (2 * y + dy) as isize, (2 * x + dx) as isize));
                        }
                        data[(c * h + y) * w + x] = best;
                    }
                }
            }
            Map { c: input.c, h, w, data }
        }

        pub fn upsample2(input: &Map) -> Map {
            let (h, w) = (input.h * 2, input.w * 2);
            let mut data = vec![0.0; input.c * h * w];
            for c in 0..input.c {
                for y in 0..h {
                    for x in 0..w {
                        data[(c * h + y) * w + x] = input.at(c, (y / 2) as isize, (x / 2) as isize);
                    }
                }
            }
            Map { c: input.c, h, w, data }
        }
    }

    fn picture() -> RgbImage {
        let data = (0..16 * 16 * 3).map(|i| ((i * 53 + 7) % 256) as u8).collect();
        RgbImage { width: 16, height: 16, data }
    }

    #[test]
    fn the_converted_network_computes_what_darknet_defines() {
        use reference::*;

        let weights = tiny_weights();
        let engine = YoloEngine::from_darknet(TINY, &weights, &["thing"]).unwrap();
        let image = picture();
        let got = engine.run(&image).unwrap();

        let mut planes = vec![0.0; 3 * 256];
        for (index, pixel) in image.data.chunks_exact(3).enumerate() {
            for c in 0..3 {
                planes[c * 256 + index] = f32::from(pixel[c]) / 255.0;
            }
        }
        let input = Map { c: 3, h: 16, w: 16, data: planes };
        let mut reader = Reader(&weights[20..]);
        let l0 = conv(&input, &mut reader, 4, 3, 2, 1, true, true);
        let l1 = channels(&l0, 2, 4);
        let l2 = conv(&l1, &mut reader, 2, 3, 1, 1, true, true);
        let l3 = concat(&l2, &l1);
        let l4 = maxpool2(&l3);
        let head_a = conv(&l4, &mut reader, 18, 1, 1, 0, false, false);
        let l8 = upsample2(&l4);
        let l9 = concat(&l8, &l0);
        let head_b = conv(&l9, &mut reader, 18, 1, 1, 0, false, false);

        for (name, got, want) in
            [("first", &got[0], &head_a.data), ("second", &got[1], &head_b.data)]
        {
            assert_eq!(got.len(), want.len(), "{name} head");
            for (index, (g, w)) in got.iter().zip(want).enumerate() {
                assert!(
                    (g - w).abs() <= 1e-3 * w.abs().max(1.0),
                    "{name} head [{index}]: {g} vs {w}"
                );
            }
        }
    }

    #[test]
    fn a_frame_of_another_size_is_stretched_to_fit() {
        let engine = YoloEngine::from_darknet(TINY, &tiny_weights(), &["thing"]).unwrap();
        let image = RgbImage { width: 40, height: 30, data: vec![90; 40 * 30 * 3] };
        // Arbitrary weights: only that it runs and stays inside the frame.
        for d in engine.detect(&image, 0.05).unwrap() {
            assert!(d.cx >= 0.0 && d.cx <= 1.0 && d.cy >= 0.0 && d.cy <= 1.0, "{d:?}");
        }
    }

    #[test]
    fn damaged_weights_fail_to_load() {
        let weights = tiny_weights();
        assert!(YoloEngine::from_darknet(TINY, &weights[..weights.len() / 2], &[]).is_err());
    }
}
