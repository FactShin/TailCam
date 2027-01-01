//! Read a Darknet network (`.cfg` + `.weights`) and express it as ONNX.
//!
//! The built-in detector is YOLOv4-tiny, published by its authors in
//! Darknet's own format. 1.x loaded those files with OpenCV; this build
//! converts them once at load time and runs the result on a pure-Rust
//! engine, so the node uses the same official download and needs no OpenCV.
//!
//! Only the layer types small YOLO networks use are understood
//! (`convolutional`, `maxpool`, `route`, `upsample`, `yolo`); anything else
//! is refused with its name rather than skipped, because a silently skipped
//! layer produces confident nonsense.

use crate::onnx::{Attr, Graph};
use crate::ModelError;

/// One `[yolo]` output: which tensor to read and how to turn it into boxes.
#[derive(Debug, Clone, PartialEq)]
pub struct Head {
    /// Index of this head among the model's outputs.
    pub output: usize,
    pub grid_w: usize,
    pub grid_h: usize,
    /// Anchor sizes in network-input pixels, already selected by `mask`.
    pub anchors: Vec<(f32, f32)>,
    pub classes: usize,
    pub scale_x_y: f32,
}

/// A network converted to ONNX, with what is needed to read its outputs.
pub struct Converted {
    pub onnx: Vec<u8>,
    pub width: usize,
    pub height: usize,
    pub heads: Vec<Head>,
}

#[derive(Debug, Clone, PartialEq)]
enum Activation {
    Linear,
    Leaky,
    Relu,
}

#[derive(Debug, Clone, PartialEq)]
enum Layer {
    Conv {
        filters: usize,
        size: usize,
        stride: usize,
        padding: usize,
        batch_normalize: bool,
        activation: Activation,
    },
    MaxPool {
        size: usize,
        stride: usize,
        padding: usize,
    },
    Route {
        layers: Vec<i64>,
        groups: usize,
        group_id: usize,
    },
    Upsample {
        stride: usize,
    },
    Yolo {
        mask: Vec<usize>,
        anchors: Vec<(f32, f32)>,
        classes: usize,
        scale_x_y: f32,
    },
}

#[derive(Debug, PartialEq)]
struct Network {
    width: usize,
    height: usize,
    channels: usize,
    layers: Vec<Layer>,
}

struct Section<'a> {
    name: &'a str,
    options: Vec<(&'a str, &'a str)>,
}

impl Section<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        // Darknet lets a later line override an earlier one.
        self.options.iter().rev().find(|(k, _)| *k == key).map(|(_, v)| *v)
    }

    fn number<T: std::str::FromStr>(&self, key: &str, default: T) -> Result<T, ModelError> {
        match self.get(key) {
            None => Ok(default),
            Some(text) => text.parse().map_err(|_| {
                ModelError::Description(format!("[{}] {key}={text} is not a number", self.name))
            }),
        }
    }

    fn list<T: std::str::FromStr>(&self, key: &str) -> Result<Vec<T>, ModelError> {
        let Some(text) = self.get(key) else { return Ok(Vec::new()) };
        text.split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(|part| {
                part.parse().map_err(|_| {
                    ModelError::Description(format!(
                        "[{}] {key} has a bad entry {part:?}",
                        self.name
                    ))
                })
            })
            .collect()
    }
}

fn sections(text: &str) -> Result<Vec<Section<'_>>, ModelError> {
    let mut out: Vec<Section<'_>> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
            out.push(Section { name: name.trim(), options: Vec::new() });
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(ModelError::Description(format!("unreadable line {line:?}")));
        };
        match out.last_mut() {
            Some(section) => section.options.push((key.trim(), value.trim())),
            None => return Err(ModelError::Description("option before any [section]".into())),
        }
    }
    Ok(out)
}

fn parse(text: &str) -> Result<Network, ModelError> {
    let sections = sections(text)?;
    let Some((net, rest)) = sections.split_first() else {
        return Err(ModelError::Description("empty network description".into()));
    };
    if net.name != "net" && net.name != "network" {
        return Err(ModelError::Description("the first section must be [net]".into()));
    }
    let mut layers = Vec::with_capacity(rest.len());
    for section in rest {
        let layer = match section.name {
            "convolutional" => {
                let size: usize = section.number("size", 1)?;
                let activation = match section.get("activation").unwrap_or("logistic") {
                    "linear" => Activation::Linear,
                    "leaky" => Activation::Leaky,
                    "relu" => Activation::Relu,
                    other => {
                        return Err(ModelError::Description(format!(
                            "activation {other:?} is not supported"
                        )))
                    }
                };
                if section.number("groups", 1usize)? != 1 {
                    return Err(ModelError::Description(
                        "grouped convolutions are not supported".into(),
                    ));
                }
                // `pad=1` means "same" padding; `padding=` gives it outright.
                let padding = if section.number("pad", 0usize)? != 0 {
                    size / 2
                } else {
                    section.number("padding", 0)?
                };
                Layer::Conv {
                    filters: section.number("filters", 1)?,
                    size,
                    stride: section.number("stride", 1)?,
                    padding,
                    batch_normalize: section.number("batch_normalize", 0usize)? != 0,
                    activation,
                }
            }
            "maxpool" => {
                let size: usize = section.number("size", 1)?;
                Layer::MaxPool {
                    size,
                    stride: section.number("stride", 1)?,
                    // Darknet's total padding, applied mostly after the data.
                    padding: section.number("padding", size.saturating_sub(1))?,
                }
            }
            "route" => Layer::Route {
                layers: section.list("layers")?,
                groups: section.number("groups", 1)?,
                group_id: section.number("group_id", 0)?,
            },
            "upsample" => Layer::Upsample { stride: section.number("stride", 2)? },
            "yolo" => {
                let flat: Vec<f32> = section.list("anchors")?;
                let anchors: Vec<(f32, f32)> = flat.chunks_exact(2).map(|p| (p[0], p[1])).collect();
                let mask: Vec<usize> = section.list("mask")?;
                if mask.iter().any(|&index| index >= anchors.len()) {
                    return Err(ModelError::Description(
                        "[yolo] mask names a missing anchor".into(),
                    ));
                }
                Layer::Yolo {
                    mask,
                    anchors,
                    classes: section.number("classes", 20)?,
                    scale_x_y: section.number("scale_x_y", 1.0)?,
                }
            }
            other => {
                return Err(ModelError::Description(format!(
                    "layer type [{other}] is not supported"
                )))
            }
        };
        layers.push(layer);
    }
    let network = Network {
        width: net.number("width", 416)?,
        height: net.number("height", 416)?,
        channels: net.number("channels", 3)?,
        layers,
    };
    if network.width == 0 || network.height == 0 || network.channels == 0 {
        return Err(ModelError::Description("the network input has a zero dimension".into()));
    }
    Ok(network)
}

/// Sequential reader over the float payload of a `.weights` file.
struct Weights<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Weights<'a> {
    fn new(data: &'a [u8]) -> Result<Self, ModelError> {
        // Header: major, minor, revision (i32 each), then the number of
        // images seen in training: 64-bit since format 0.2, 32-bit before.
        let word = |at: usize| -> Result<i32, ModelError> {
            let bytes = data.get(at..at + 4).ok_or(ModelError::Truncated)?;
            Ok(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        };
        let (major, minor) = (word(0)?, word(4)?);
        word(8)?;
        let header = if i64::from(major) * 10 + i64::from(minor) >= 2 { 20 } else { 16 };
        if data.len() < header {
            return Err(ModelError::Truncated);
        }
        Ok(Self { data, at: header })
    }

    fn take(&mut self, count: usize) -> Result<Vec<f32>, ModelError> {
        let end = count.checked_mul(4).and_then(|n| n.checked_add(self.at));
        let bytes = end.and_then(|end| self.data.get(self.at..end)).ok_or(ModelError::Truncated)?;
        self.at += count * 4;
        Ok(bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect())
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.at
    }
}

#[derive(Clone, Copy)]
struct Shape {
    channels: usize,
    height: usize,
    width: usize,
}

fn pooled(size: usize, input: usize, padding: usize, stride: usize) -> Result<usize, ModelError> {
    if stride == 0 || input + padding < size {
        return Err(ModelError::Description("a layer is larger than its input".into()));
    }
    Ok((input + padding - size) / stride + 1)
}

/// Convert a Darknet network and its weights to an ONNX model.
pub fn to_onnx(cfg: &str, weights: &[u8]) -> Result<Converted, ModelError> {
    let network = parse(cfg)?;
    let mut weights = Weights::new(weights)?;
    let mut graph = Graph::new();
    graph.input("input", &[1, network.channels, network.height, network.width]);

    // Per layer: the tensor holding its output, and that tensor's shape.
    let mut outputs: Vec<(String, Shape)> = Vec::with_capacity(network.layers.len());
    let mut heads = Vec::new();
    let mut previous = (
        "input".to_string(),
        Shape { channels: network.channels, height: network.height, width: network.width },
    );

    for (index, layer) in network.layers.iter().enumerate() {
        let name = format!("l{index}");
        let (input, shape) = previous.clone();
        let produced = match layer {
            Layer::Conv { filters, size, stride, padding, batch_normalize, activation } => {
                let (filters, size) = (*filters, *size);
                let mut bias = weights.take(filters)?;
                let per_filter = shape.channels * size * size;
                let mut kernel;
                if *batch_normalize {
                    let scales = weights.take(filters)?;
                    let mean = weights.take(filters)?;
                    let variance = weights.take(filters)?;
                    kernel = weights.take(filters * per_filter)?;
                    // Fold the normalization into the convolution: at
                    // inference it is a fixed scale and shift per filter.
                    for f in 0..filters {
                        let factor = scales[f] / (variance[f] + 1e-6).sqrt();
                        bias[f] -= mean[f] * factor;
                        for value in &mut kernel[f * per_filter..(f + 1) * per_filter] {
                            *value *= factor;
                        }
                    }
                } else {
                    kernel = weights.take(filters * per_filter)?;
                }
                let (w_name, b_name) = (format!("w{index}"), format!("b{index}"));
                graph.floats(&w_name, &[filters, shape.channels, size, size], &kernel);
                graph.floats(&b_name, &[filters], &bias);
                let conv_out = if *activation == Activation::Linear {
                    name.clone()
                } else {
                    format!("c{index}")
                };
                let (k, s, p) = (size as i64, *stride as i64, *padding as i64);
                graph.node(
                    "Conv",
                    &[&input, &w_name, &b_name],
                    &[&conv_out],
                    &[
                        Attr::Ints("kernel_shape", &[k, k]),
                        Attr::Ints("strides", &[s, s]),
                        Attr::Ints("pads", &[p, p, p, p]),
                    ],
                );
                match activation {
                    Activation::Linear => {}
                    Activation::Leaky => {
                        graph.node(
                            "LeakyRelu",
                            &[&conv_out],
                            &[&name],
                            &[Attr::Float("alpha", 0.1)],
                        );
                    }
                    Activation::Relu => graph.node("Relu", &[&conv_out], &[&name], &[]),
                }
                let out = Shape {
                    channels: filters,
                    height: pooled(size, shape.height, 2 * padding, *stride)?,
                    width: pooled(size, shape.width, 2 * padding, *stride)?,
                };
                (name, out)
            }
            Layer::MaxPool { size, stride, padding } => {
                let (before, after) = ((*padding / 2) as i64, (*padding - *padding / 2) as i64);
                let (k, s) = (*size as i64, *stride as i64);
                graph.node(
                    "MaxPool",
                    &[&input],
                    &[&name],
                    &[
                        Attr::Ints("kernel_shape", &[k, k]),
                        Attr::Ints("strides", &[s, s]),
                        Attr::Ints("pads", &[before, before, after, after]),
                    ],
                );
                let out = Shape {
                    channels: shape.channels,
                    height: pooled(*size, shape.height, *padding, *stride)?,
                    width: pooled(*size, shape.width, *padding, *stride)?,
                };
                (name, out)
            }
            Layer::Route { layers, groups, group_id } => {
                let mut sources = Vec::with_capacity(layers.len());
                for &reference in layers {
                    // Negative references count back from this layer.
                    let target = if reference < 0 { index as i64 + reference } else { reference };
                    let source = usize::try_from(target)
                        .ok()
                        .and_then(|target| outputs.get(target))
                        .ok_or_else(|| {
                            ModelError::Description(format!(
                                "[route] names a missing layer {reference}"
                            ))
                        })?;
                    sources.push(source.clone());
                }
                let Some((first_name, first)) = sources.first().cloned() else {
                    return Err(ModelError::Description("[route] names no layers".into()));
                };
                if sources.iter().any(|(_, s)| (s.height, s.width) != (first.height, first.width)) {
                    return Err(ModelError::Description(
                        "[route] joins layers of different sizes".into(),
                    ));
                }
                let channels: usize = sources.iter().map(|(_, s)| s.channels).sum();
                let joined = if sources.len() == 1 {
                    first_name
                } else {
                    let joined = if *groups > 1 { format!("j{index}") } else { name.clone() };
                    let names: Vec<&str> = sources.iter().map(|(n, _)| n.as_str()).collect();
                    graph.node("Concat", &names, &[&joined], &[Attr::Int("axis", 1)]);
                    joined
                };
                if *groups > 1 {
                    // Keep one slice of the channels (CSP "split" blocks).
                    if *group_id >= *groups || channels % *groups != 0 {
                        return Err(ModelError::Description(
                            "[route] has an impossible group".into(),
                        ));
                    }
                    let part = channels / *groups;
                    let (starts, ends, axes) =
                        (format!("s{index}"), format!("e{index}"), format!("a{index}"));
                    graph.ints(&starts, &[(part * *group_id) as i64]);
                    graph.ints(&ends, &[(part * (*group_id + 1)) as i64]);
                    graph.ints(&axes, &[1]);
                    graph.node("Slice", &[&joined, &starts, &ends, &axes], &[&name], &[]);
                    (name, Shape { channels: part, ..first })
                } else {
                    (joined, Shape { channels, ..first })
                }
            }
            Layer::Upsample { stride } => {
                let scales = format!("u{index}");
                graph.floats(&scales, &[4], &[1.0, 1.0, *stride as f32, *stride as f32]);
                graph.node(
                    "Resize",
                    &[&input, "", &scales],
                    &[&name],
                    &[
                        Attr::Str("mode", "nearest"),
                        Attr::Str("coordinate_transformation_mode", "asymmetric"),
                        Attr::Str("nearest_mode", "floor"),
                    ],
                );
                let out = Shape {
                    channels: shape.channels,
                    height: shape.height * stride,
                    width: shape.width * stride,
                };
                (name, out)
            }
            Layer::Yolo { mask, anchors, classes, scale_x_y } => {
                if shape.channels != mask.len() * (classes + 5) {
                    return Err(ModelError::Description(
                        "[yolo] does not match the layer before it".into(),
                    ));
                }
                graph.output(&input, &[1, shape.channels, shape.height, shape.width]);
                heads.push(Head {
                    output: heads.len(),
                    grid_w: shape.width,
                    grid_h: shape.height,
                    anchors: mask.iter().map(|&index| anchors[index]).collect(),
                    classes: *classes,
                    scale_x_y: *scale_x_y,
                });
                // A detection head passes its input through unchanged.
                (input, shape)
            }
        };
        outputs.push(produced.clone());
        previous = produced;
    }

    if heads.is_empty() {
        return Err(ModelError::Description("the network has no [yolo] output".into()));
    }
    // A leftover means the weights were written for a different network.
    if weights.remaining() != 0 {
        return Err(ModelError::Mismatch);
    }
    Ok(Converted { onnx: graph.encode(), width: network.width, height: network.height, heads })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const TINY: &str = "\
[net]
width=16
height=16
channels=3

[convolutional]
batch_normalize=1
filters=4
size=3
stride=2
pad=1
activation=leaky

[route]
layers=-1
groups=2
group_id=1

[convolutional]
batch_normalize=1
filters=2
size=3
stride=1
pad=1
activation=leaky

[route]
layers=-1,-2

[maxpool]
size=2
stride=2

# 3 anchors x (5 + 1 class) = 18 filters
[convolutional]
size=1
stride=1
pad=1
filters=18
activation=linear

[yolo]
mask=0,1,2
anchors=2,3, 4,5, 6,7
classes=1
scale_x_y=1.05

[route]
layers=-3

[upsample]
stride=2

[route]
layers=-1, 0

[convolutional]
size=1
stride=1
filters=18
activation=linear

[yolo]
mask=1,2,0
anchors=2,3, 4,5, 6,7
classes=1
";

    /// Weights for `TINY`: every value distinct, small and reproducible.
    pub(crate) fn tiny_weights() -> Vec<u8> {
        // conv0: 4 filters over 3 channels, 3x3, normalized.
        // conv2: 2 filters over 2 channels, 3x3, normalized.
        // conv5: 18 filters over 4 channels, 1x1.
        // conv10: 18 filters over 8 channels, 1x1.
        let floats = (4 * 4 + 4 * 27) + (2 * 4 + 2 * 18) + (18 + 18 * 4) + (18 + 18 * 8);
        let mut out = Vec::new();
        for word in [0i32, 2, 5] {
            out.extend_from_slice(&word.to_le_bytes());
        }
        out.extend_from_slice(&0u64.to_le_bytes());
        for index in 0..floats {
            // Positive and well away from zero, so "variance" entries are valid.
            let value = 0.05 + ((index * 37) % 101) as f32 / 150.0;
            out.extend_from_slice(&value.to_le_bytes());
        }
        out
    }

    #[test]
    fn a_small_network_converts() {
        let converted = to_onnx(TINY, &tiny_weights()).unwrap();
        assert_eq!((converted.width, converted.height), (16, 16));
        assert_eq!(
            converted.heads,
            vec![
                Head {
                    output: 0,
                    grid_w: 4,
                    grid_h: 4,
                    anchors: vec![(2.0, 3.0), (4.0, 5.0), (6.0, 7.0)],
                    classes: 1,
                    scale_x_y: 1.05,
                },
                Head {
                    output: 1,
                    grid_w: 8,
                    grid_h: 8,
                    anchors: vec![(4.0, 5.0), (6.0, 7.0), (2.0, 3.0)],
                    classes: 1,
                    scale_x_y: 1.0,
                },
            ]
        );
    }

    #[test]
    fn weights_for_another_network_are_refused() {
        let mut weights = tiny_weights();
        weights.extend_from_slice(&[0; 8]);
        assert!(matches!(to_onnx(TINY, &weights), Err(ModelError::Mismatch)));
        let weights = tiny_weights();
        assert!(matches!(to_onnx(TINY, &weights[..weights.len() - 4]), Err(ModelError::Truncated)));
    }

    #[test]
    fn unknown_layers_are_refused_by_name() {
        let cfg = "[net]\nwidth=8\nheight=8\n[shortcut]\nfrom=-2\n";
        match to_onnx(cfg, &tiny_weights()) {
            Err(ModelError::Description(message)) => assert!(message.contains("[shortcut]")),
            other => panic!("expected a description error, got {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn old_headers_have_a_32_bit_counter() {
        let mut data = Vec::new();
        for word in [0i32, 1, 0, 0] {
            data.extend_from_slice(&word.to_le_bytes());
        }
        data.extend_from_slice(&1.5f32.to_le_bytes());
        let mut weights = Weights::new(&data).unwrap();
        assert_eq!(weights.take(1).unwrap(), [1.5]);
        assert_eq!(weights.remaining(), 0);
    }
}
