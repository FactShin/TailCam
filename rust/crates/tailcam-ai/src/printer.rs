//! Watch a 3D print through its timelapse frames.
//!
//! Ported from `src/tailcam/timelapse/analyzer.py`. A timelapse started with
//! analysis on sends some of its frames here; each goes to the local Ollama
//! model with a fixed question, and the answer is one of four states. This
//! always asks Ollama itself, whatever provider labels motion events.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use parking_lot::RwLock;
use serde_json::{json, Value};
use tailcam_core::config::AppConfig;
use tailcam_imaging::{jpeg, ops, RgbImage};

use crate::analyzer::py_str;
use crate::http::Http;

const VALID_STATES: [&str; 4] = ["healthy", "possible_failure", "failure", "uncertain"];

const PROMPT: &str = "You are monitoring a 3D printer. Inspect this frame for spaghetti, a \
detached print, layer shift, or other visible print failure. Respond ONLY with JSON: {\"state\": \
one of [healthy, possible_failure, failure, uncertain], \"confidence\": a number 0-1, \
\"description\": a short factual phrase}.";

/// The widest picture sent to the model.
const MAX_WIDTH: u32 = 1024;

/// What the model said about one frame.
#[derive(Debug, Clone, PartialEq)]
pub struct PrinterAnalysis {
    pub state: String,
    pub confidence: f64,
    pub description: String,
}

/// The model's JSON as an answer, or nothing if it names no known state. A
/// model may answer with valid JSON that is not an object; that is nothing
/// too.
pub fn coerce(data: &Value) -> Option<PrinterAnalysis> {
    let data = data.as_object()?;
    let state = data.get("state").map(py_str).unwrap_or_default().trim().to_lowercase();
    if !VALID_STATES.contains(&state.as_str()) {
        return None;
    }
    // Python's float(): numbers, numeric text and booleans; anything else is 0.
    let confidence = match data.get("confidence") {
        Some(Value::Number(number)) => number.as_f64().unwrap_or(0.0),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(0.0),
        Some(Value::Bool(flag)) => f64::from(u8::from(*flag)),
        _ => 0.0,
    };
    // max(0.0, min(1.0, x)), which takes "nan" to 1.
    let confidence = if confidence.is_nan() { 1.0 } else { confidence.clamp(0.0, 1.0) };
    let description: String =
        data.get("description").map(py_str).unwrap_or_default().trim().chars().take(240).collect();
    Some(PrinterAnalysis { state, confidence, description })
}

pub struct PrinterAnalyzer {
    config: Arc<RwLock<AppConfig>>,
    http: Http,
    /// Whether this node runs the analysis role.
    role_enabled: bool,
}

impl PrinterAnalyzer {
    pub fn new(config: Arc<RwLock<AppConfig>>, http: Http, role_enabled: bool) -> Self {
        Self { config, http, role_enabled }
    }

    /// Analyze the picture in a file. Blocking; nothing on any failure,
    /// which includes a file that is not there or is not a picture.
    pub fn analyze_path(&self, path: &Path) -> Option<PrinterAnalysis> {
        if !self.role_enabled {
            return None;
        }
        let image = jpeg::decode(&std::fs::read(path).ok()?).ok()?;
        self.analyze(&image)
    }

    fn encode(image: &RgbImage) -> Option<String> {
        let resized;
        let image = if image.width > MAX_WIDTH {
            let height =
                (u64::from(image.height) * u64::from(MAX_WIDTH) / u64::from(image.width)).max(1);
            resized = ops::resize_exact(image, MAX_WIDTH, height as u32).ok()?;
            &resized
        } else {
            image
        };
        let bytes = jpeg::encode(image, 85).ok()?;
        Some(base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    /// Blocking; call from a worker thread. Nothing on any failure.
    pub fn analyze(&self, image: &RgbImage) -> Option<PrinterAnalysis> {
        let (enabled, model, base, timeout) = {
            let config = self.config.read();
            (
                config.ai.enabled,
                config.ai.model.clone(),
                config.ai.base_url.trim_end_matches('/').to_string(),
                config.ai.timeout,
            )
        };
        if !self.role_enabled || !enabled {
            return None;
        }
        let payload = json!({
            "model": model,
            "prompt": PROMPT,
            "images": [Self::encode(image)?],
            "stream": false,
            "format": "json",
            "options": {"temperature": 0},
        });
        let url = format!("{base}/api/generate");
        let timeout = Duration::try_from_secs_f64(timeout).unwrap_or(Duration::from_secs(30));
        let answer: Result<Value, reqwest::Error> = self.http.block(async {
            let response = self.http.api.post(&url).json(&payload).timeout(timeout).send().await?;
            response.error_for_status()?.json().await
        });
        match answer {
            Ok(body) => {
                let text = body.get("response").and_then(Value::as_str).unwrap_or("");
                serde_json::from_str::<Value>(text).ok().and_then(|data| coerce(&data))
            }
            Err(error) => {
                tracing::debug!("Printer analysis failed: {error}");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_normalized() {
        let answer = coerce(&json!({
            "state": " Possible_Failure ",
            "confidence": "0.8",
            "description": "  strands above the bed  ",
        }))
        .unwrap();
        assert_eq!(answer.state, "possible_failure");
        assert_eq!(answer.confidence, 0.8);
        assert_eq!(answer.description, "strands above the bed");

        // Out of range is clamped; missing or unusable is zero.
        assert_eq!(coerce(&json!({"state": "failure", "confidence": 7})).unwrap().confidence, 1.0);
        assert_eq!(coerce(&json!({"state": "failure", "confidence": -1})).unwrap().confidence, 0.0);
        assert_eq!(coerce(&json!({"state": "healthy"})).unwrap().confidence, 0.0);
        assert_eq!(coerce(&json!({"state": "healthy", "confidence": []})).unwrap().confidence, 0.0);
        assert_eq!(
            coerce(&json!({"state": "healthy", "confidence": true})).unwrap().confidence,
            1.0
        );
        assert_eq!(
            coerce(&json!({"state": "healthy", "confidence": "nan"})).unwrap().confidence,
            1.0
        );

        let long = "x".repeat(400);
        let answer = coerce(&json!({"state": "uncertain", "description": long})).unwrap();
        assert_eq!(answer.description.chars().count(), 240);
    }

    #[test]
    fn unknown_states_and_other_shapes_are_nothing() {
        assert_eq!(coerce(&json!({"state": "fine"})), None);
        assert_eq!(coerce(&json!({"state": "a failure"})), None);
        assert_eq!(coerce(&json!({})), None);
        assert_eq!(coerce(&json!("healthy")), None);
        assert_eq!(coerce(&json!(["healthy"])), None);
        assert_eq!(coerce(&Value::Null), None);
    }

    #[test]
    fn the_question_is_the_one_1x_asks() {
        // The whole text, so a change to it is a decision and not an accident.
        assert_eq!(
            PROMPT,
            "You are monitoring a 3D printer. Inspect this frame for spaghetti, a detached print, \
             layer shift, or other visible print failure. Respond ONLY with JSON: {\"state\": one \
             of [healthy, possible_failure, failure, uncertain], \"confidence\": a number 0-1, \
             \"description\": a short factual phrase}."
        );
    }
}
