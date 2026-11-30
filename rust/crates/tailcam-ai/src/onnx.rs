//! Just enough of the ONNX file format to describe a small convolutional
//! network.
//!
//! The built-in detector's weights are published in Darknet's format. Rather
//! than host a converted copy (another download source to trust and keep
//! alive), the node converts the official file to ONNX in memory and hands
//! that to the inference engine. ONNX is protobuf; the handful of message
//! types a convolutional network needs are written out by hand here, which
//! is far smaller than a protobuf code generator and its build step.
//!
//! Field numbers are from `onnx.proto` (`ModelProto`, `GraphProto`,
//! `NodeProto`, `AttributeProto`, `TensorProto`, `ValueInfoProto`).

/// The operator set the generated graphs are written against. 13 is the
/// first where `Resize` takes its `roi` input as optional.
const OPSET: u64 = 13;
/// `ModelProto.ir_version` that introduced opset 13.
const IR_VERSION: u64 = 7;

const FLOAT: u64 = 1;
const INT64: u64 = 7;

fn varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn key(out: &mut Vec<u8>, field: u32, wire_type: u8) {
    varint(out, (u64::from(field) << 3) | u64::from(wire_type));
}

fn int(out: &mut Vec<u8>, field: u32, value: u64) {
    key(out, field, 0);
    varint(out, value);
}

fn bytes(out: &mut Vec<u8>, field: u32, value: &[u8]) {
    key(out, field, 2);
    varint(out, value.len() as u64);
    out.extend_from_slice(value);
}

fn string(out: &mut Vec<u8>, field: u32, value: &str) {
    bytes(out, field, value.as_bytes());
}

/// One attribute of a node.
pub enum Attr<'a> {
    Int(&'a str, i64),
    Float(&'a str, f32),
    Ints(&'a str, &'a [i64]),
    Str(&'a str, &'a str),
}

impl Attr<'_> {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            Attr::Int(name, value) => {
                string(&mut out, 1, name);
                int(&mut out, 3, *value as u64);
                int(&mut out, 20, 2);
            }
            Attr::Float(name, value) => {
                string(&mut out, 1, name);
                key(&mut out, 2, 5);
                out.extend_from_slice(&value.to_le_bytes());
                int(&mut out, 20, 1);
            }
            Attr::Ints(name, values) => {
                string(&mut out, 1, name);
                for value in *values {
                    int(&mut out, 8, *value as u64);
                }
                int(&mut out, 20, 7);
            }
            Attr::Str(name, value) => {
                string(&mut out, 1, name);
                bytes(&mut out, 4, value.as_bytes());
                int(&mut out, 20, 3);
            }
        }
        out
    }
}

fn tensor(name: &str, dims: &[usize], data_type: u64, raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 64);
    for dim in dims {
        int(&mut out, 1, *dim as u64);
    }
    int(&mut out, 2, data_type);
    string(&mut out, 8, name);
    bytes(&mut out, 9, raw);
    out
}

fn value_info(name: &str, shape: &[usize]) -> Vec<u8> {
    let mut dims = Vec::new();
    for dim in shape {
        let mut one = Vec::new();
        int(&mut one, 1, *dim as u64);
        bytes(&mut dims, 1, &one);
    }
    let mut tensor_type = Vec::new();
    int(&mut tensor_type, 1, FLOAT);
    bytes(&mut tensor_type, 2, &dims);
    let mut kind = Vec::new();
    bytes(&mut kind, 1, &tensor_type);
    let mut out = Vec::new();
    string(&mut out, 1, name);
    bytes(&mut out, 2, &kind);
    out
}

/// A computation graph under construction.
#[derive(Default)]
pub struct Graph {
    nodes: Vec<Vec<u8>>,
    initializers: Vec<Vec<u8>>,
    inputs: Vec<Vec<u8>>,
    outputs: Vec<Vec<u8>>,
}

impl Graph {
    pub fn new() -> Self {
        Self::default()
    }

    /// Declare a graph input of 32-bit floats.
    pub fn input(&mut self, name: &str, shape: &[usize]) {
        self.inputs.push(value_info(name, shape));
    }

    /// Declare a graph output of 32-bit floats.
    pub fn output(&mut self, name: &str, shape: &[usize]) {
        self.outputs.push(value_info(name, shape));
    }

    /// A constant tensor of 32-bit floats.
    pub fn floats(&mut self, name: &str, dims: &[usize], data: &[f32]) {
        let mut raw = Vec::with_capacity(data.len() * 4);
        for value in data {
            raw.extend_from_slice(&value.to_le_bytes());
        }
        self.initializers.push(tensor(name, dims, FLOAT, &raw));
    }

    /// A constant vector of 64-bit integers.
    pub fn ints(&mut self, name: &str, data: &[i64]) {
        let mut raw = Vec::with_capacity(data.len() * 8);
        for value in data {
            raw.extend_from_slice(&value.to_le_bytes());
        }
        self.initializers.push(tensor(name, &[data.len()], INT64, &raw));
    }

    /// Add an operator. An empty input name marks an optional input left out.
    pub fn node(&mut self, op: &str, inputs: &[&str], outputs: &[&str], attrs: &[Attr<'_>]) {
        let mut out = Vec::new();
        for input in inputs {
            string(&mut out, 1, input);
        }
        for output in outputs {
            string(&mut out, 2, output);
        }
        if let Some(first) = outputs.first() {
            string(&mut out, 3, &format!("{op}_{first}"));
        }
        string(&mut out, 4, op);
        for attr in attrs {
            bytes(&mut out, 5, &attr.encode());
        }
        self.nodes.push(out);
    }

    /// The finished model file.
    pub fn encode(&self) -> Vec<u8> {
        let mut graph = Vec::new();
        for node in &self.nodes {
            bytes(&mut graph, 1, node);
        }
        string(&mut graph, 2, "tailcam");
        for initializer in &self.initializers {
            bytes(&mut graph, 5, initializer);
        }
        for input in &self.inputs {
            bytes(&mut graph, 11, input);
        }
        for output in &self.outputs {
            bytes(&mut graph, 12, output);
        }

        let mut opset = Vec::new();
        string(&mut opset, 1, "");
        int(&mut opset, 2, OPSET);

        let mut model = Vec::new();
        int(&mut model, 1, IR_VERSION);
        string(&mut model, 2, "tailcam");
        bytes(&mut model, 7, &graph);
        bytes(&mut model, 8, &opset);
        model
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints_use_seven_bits_per_byte() {
        let mut out = Vec::new();
        varint(&mut out, 0);
        varint(&mut out, 127);
        varint(&mut out, 128);
        varint(&mut out, 300);
        assert_eq!(out, [0, 127, 0x80, 1, 0xac, 2]);
    }

    #[test]
    fn negative_integers_are_ten_byte_varints() {
        // protobuf encodes a negative int64 as its two's complement.
        let encoded = Attr::Int("axis", -1).encode();
        assert!(encoded
            .windows(10)
            .any(|w| w == [0xff; 9].iter().chain(&[1]).copied().collect::<Vec<_>>()));
    }

    #[test]
    fn a_model_starts_with_its_ir_version() {
        let mut graph = Graph::new();
        graph.input("x", &[1, 3, 4, 4]);
        graph.output("x", &[1, 3, 4, 4]);
        let model = graph.encode();
        assert_eq!(&model[..2], [0x08, IR_VERSION as u8]);
    }
}
