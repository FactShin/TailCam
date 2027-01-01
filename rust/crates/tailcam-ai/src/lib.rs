//! Analysis: what is in the picture.
//!
//! Ported from `src/tailcam/ai/` and the routing half of
//! `src/tailcam/training/inference.py`. [`addon`] is the seam to everything
//! that needs the optional Python add-on (training, vision-language models,
//! Label Studio), and [`annotations`] the box format they all share.

pub mod addon;
pub mod analyzer;
pub mod annotations;
pub mod darknet;
pub mod describe;
pub mod detector;
pub mod engine;
pub mod faces;
pub mod http;
mod onnx;
pub mod openai;
pub mod people;
pub mod pinned;
pub mod printer;
pub mod pull;
pub mod remote;
pub mod router;
pub mod yolo;

pub use addon::{
    LabelStudio, Labeler, NoEngine, NoLabelStudio, NoVisionModels, TrainingEngine, VisionModels,
};
pub use analyzer::{OllamaAnalyzer, OpenAiSettings, PluginAnalyzers};
pub use detector::{BuiltinDetector, DetectorStatus};
pub use http::Http;
pub use openai::OpenAiEndpoint;
pub use pull::{ModelPuller, PullState};
pub use remote::{RemoteDetector, RemoteStatus};
pub use router::{
    DetectOptions, InferenceRouter, Loaded, LocalModel, ModelLoader, NoLoader, Pipeline,
};

/// One label for a whole frame.
#[derive(Debug, Clone, PartialEq)]
pub struct Analysis {
    pub label: String,
    pub description: String,
    pub confidence: f64,
}

/// One detected object. Coordinates are fractions of the frame in the same
/// centre/size layout as a stored annotation, so the dashboard overlays them
/// directly.
#[derive(Debug, Clone, PartialEq)]
pub struct Detection {
    pub label: String,
    pub confidence: f64,
    pub cx: f64,
    pub cy: f64,
    pub w: f64,
    pub h: f64,
}

/// Why a model could not be loaded or run.
#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    #[error("unreadable network description: {0}")]
    Description(String),
    #[error("the weights file is incomplete")]
    Truncated,
    #[error("the weights do not belong to this network")]
    Mismatch,
    #[error("{0}")]
    Engine(String),
}
