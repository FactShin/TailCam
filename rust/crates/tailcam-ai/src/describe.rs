//! What is happening: one sentence about a moment of movement.
//!
//! New in 2.0. A label says a person is there; this asks the vision model
//! what they are doing. One frame cannot show movement, so several frames,
//! taken about a second apart, are tiled into one picture in reading order,
//! which is something every vision model can be shown, and the model is
//! asked for one sentence.
//!
//! The model is told not to say who anyone is. Names come only from faces
//! the node's owner enrolled (`people`), never from a model's guess.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use parking_lot::RwLock;
use serde_json::{json, Value};
use tailcam_core::config::AppConfig;
use tailcam_imaging::{jpeg, ops, RgbImage};

use crate::analyzer::{py_str, OllamaAnalyzer};
use crate::http::Http;

/// The widest one frame is drawn in the tiled picture.
const CELL_WIDTH: u32 = 640;
/// Black pixels between the frames.
const GAP: u32 = 6;
const QUALITY: u8 = 82;
/// The longest sentence kept.
const MAX_CHARS: usize = 160;

/// The question, for `frames` frames in one picture.
pub fn prompt(frames: usize) -> String {
    let scene = if frames > 1 {
        format!(
            "This picture shows {frames} frames from a security camera, in order from left to \
             right and top to bottom, about a second apart."
        )
    } else {
        "This picture is a frame from a security camera.".to_string()
    };
    format!(
        "{scene} In one short sentence, say what the person is doing and where: for example \
         \"walking down the hallway towards the door\", \"looking through a drawer\" or \
         \"standing at the window\". Say only what can be seen. Do not say who the person is, \
         and do not guess their age or anything else about them. If nobody is in view, say what \
         is moving. Respond ONLY with JSON: {{\"activity\": the sentence, \"confidence\": a \
         number 0-1}}."
    )
}

/// Tile frames into one picture, two across, in reading order. Each is
/// drawn no wider than 640 pixels; the first frame's shape sets the cells.
pub fn sheet(frames: &[Arc<RgbImage>]) -> Option<RgbImage> {
    let first = frames.first()?;
    if first.width == 0 || first.height == 0 {
        return None;
    }
    let cell_w = first.width.min(CELL_WIDTH);
    let cell_h =
        ((u64::from(first.height) * u64::from(cell_w)) / u64::from(first.width)).max(1) as u32;
    if frames.len() == 1 {
        return ops::resize_exact(first, cell_w, cell_h).ok();
    }
    let columns = 2u32;
    let rows = (frames.len() as u32).div_ceil(columns);
    let mut out =
        RgbImage::new(columns * cell_w + (columns - 1) * GAP, rows * cell_h + (rows - 1) * GAP);
    for (index, frame) in frames.iter().enumerate() {
        let cell = ops::resize_exact(frame, cell_w, cell_h).ok()?;
        let left = (index as u32 % columns) * (cell_w + GAP);
        let top = (index as u32 / columns) * (cell_h + GAP);
        let stride = cell_w as usize * 3;
        for y in 0..cell_h {
            out.row_mut(top + y)[left as usize * 3..left as usize * 3 + stride]
                .copy_from_slice(cell.row(y));
        }
    }
    Some(out)
}

/// The sentence in the model's reply, tidied, or nothing if there is none.
pub fn sentence(reply: &str) -> Option<String> {
    // Models sometimes wrap the JSON in a code fence.
    let reply = reply.trim();
    let reply = reply.strip_prefix("```json").unwrap_or(reply);
    let reply = reply.strip_prefix("```").unwrap_or(reply);
    let reply = reply.strip_suffix("```").unwrap_or(reply);
    let data: Value = serde_json::from_str(reply.trim()).ok()?;
    let text = py_str(data.as_object()?.get("activity")?);
    // One line, single spaces, no full stop: it is shown as a phrase.
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = text.trim_end_matches('.').trim();
    let plain = text.to_lowercase();
    if text.is_empty() || matches!(plain.as_str(), "none" | "nothing" | "unknown" | "n/a") {
        return None;
    }
    Some(text.chars().take(MAX_CHARS).collect())
}

/// Asks the vision model the node is set up with: Ollama, or the
/// OpenAI-compatible endpoint when that is the provider.
pub struct Describer {
    config: Arc<RwLock<AppConfig>>,
    analyzer: Arc<OllamaAnalyzer>,
    http: Http,
    role_enabled: bool,
}

impl Describer {
    pub fn new(
        config: Arc<RwLock<AppConfig>>,
        analyzer: Arc<OllamaAnalyzer>,
        http: Http,
        role_enabled: bool,
    ) -> Self {
        Self { config, analyzer, http, role_enabled }
    }

    /// Whether there is a model to ask: the analysis role, and the vision
    /// model switched on. An analyzer from a Python plugin answers only its
    /// own question, so it cannot be asked this one.
    pub fn available(&self) -> bool {
        self.role_enabled
            && self.config.read().ai.enabled
            && (self.analyzer.openai().is_some() || self.analyzer.plugin_provider().is_none())
    }

    /// One sentence about the frames, oldest first. Blocking, and as slow as
    /// the model: call from a worker thread. Nothing on any failure.
    pub fn describe(&self, frames: &[Arc<RgbImage>]) -> Option<String> {
        if !self.available() || frames.is_empty() {
            return None;
        }
        let picture = sheet(frames)?;
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(jpeg::encode(&picture, QUALITY).ok()?);
        let question = prompt(frames.len());
        let reply = match self.analyzer.openai() {
            Some(endpoint) => {
                let body = json!({
                    "model": endpoint.model,
                    "messages": [{
                        "role": "user",
                        "content": [
                            {"type": "text", "text": question},
                            {"type": "image_url",
                             "image_url": {"url": format!("data:image/jpeg;base64,{encoded}")}},
                        ],
                    }],
                    "max_tokens": 120,
                });
                let url = format!("{}/chat/completions", endpoint.base_url.trim_end_matches('/'));
                let timeout = Duration::try_from_secs_f64(endpoint.timeout)
                    .unwrap_or(Duration::from_secs(30));
                let answer: Result<Value, reqwest::Error> = self.http.block(async {
                    let mut request = self.http.api.post(&url).json(&body).timeout(timeout);
                    if !endpoint.api_key.is_empty() {
                        request = request.bearer_auth(&endpoint.api_key);
                    }
                    request.send().await?.error_for_status()?.json().await
                });
                answer.ok().and_then(|body| {
                    body.pointer("/choices/0/message/content")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
            }
            None => {
                let (model, base, timeout) = {
                    let config = self.config.read();
                    (
                        config.ai.model.clone(),
                        config.ai.base_url.trim_end_matches('/').to_string(),
                        config.ai.timeout,
                    )
                };
                let body = json!({
                    "model": model,
                    "prompt": question,
                    "images": [encoded],
                    "stream": false,
                    "format": "json",
                    "options": {"temperature": 0},
                });
                // A sentence about four frames takes a model longer than a
                // label for one: allow it three times as long.
                let timeout =
                    Duration::try_from_secs_f64(timeout * 3.0).unwrap_or(Duration::from_secs(60));
                let answer: Result<Value, reqwest::Error> = self.http.block(async {
                    let request = self.http.api.post(format!("{base}/api/generate")).json(&body);
                    request.timeout(timeout).send().await?.error_for_status()?.json().await
                });
                answer.ok().and_then(|body| {
                    body.get("response").and_then(Value::as_str).map(str::to_string)
                })
            }
        };
        match reply.as_deref().and_then(sentence) {
            Some(text) => Some(text),
            None => {
                tracing::debug!("the vision model gave no usable sentence");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u32, height: u32, colour: [u8; 3]) -> Arc<RgbImage> {
        let mut image = RgbImage::new(width, height);
        for pixel in image.data.chunks_exact_mut(3) {
            pixel.copy_from_slice(&colour);
        }
        Arc::new(image)
    }

    #[test]
    fn frames_are_tiled_two_across_in_reading_order() {
        let frames = [
            frame(1280, 720, [255, 0, 0]),
            frame(1280, 720, [0, 255, 0]),
            frame(1280, 720, [0, 0, 255]),
            frame(1280, 720, [255, 255, 0]),
        ];
        let picture = sheet(&frames).unwrap();
        assert_eq!((picture.width, picture.height), (2 * 640 + 6, 2 * 360 + 6));
        assert_eq!(picture.pixel(10, 10), [255, 0, 0]);
        assert_eq!(picture.pixel(640 + 6 + 10, 10), [0, 255, 0]);
        assert_eq!(picture.pixel(10, 360 + 6 + 10), [0, 0, 255]);
        assert_eq!(picture.pixel(640 + 6 + 10, 360 + 6 + 10), [255, 255, 0]);
        // The gap between them is black.
        assert_eq!(picture.pixel(642, 10), [0, 0, 0]);

        // Three frames leave the last cell black; one frame is just itself,
        // no wider than a cell; a small frame is not enlarged.
        let three = sheet(&frames[..3]).unwrap();
        assert_eq!((three.width, three.height), (1286, 726));
        assert_eq!(three.pixel(700, 400), [0, 0, 0]);
        let one = sheet(&frames[..1]).unwrap();
        assert_eq!((one.width, one.height), (640, 360));
        let small = sheet(&[frame(320, 240, [9, 9, 9]), frame(320, 240, [9, 9, 9])]).unwrap();
        assert_eq!((small.width, small.height), (646, 240));
        assert!(sheet(&[]).is_none());
    }

    #[test]
    fn the_sentence_is_taken_from_the_reply_and_tidied() {
        assert_eq!(
            sentence(
                r#"{"activity": "  Walking down the\n hallway towards the door. ", "confidence": 0.8}"#
            ),
            Some("Walking down the hallway towards the door".to_string())
        );
        assert_eq!(
            sentence("```json\n{\"activity\": \"looking through a drawer\"}\n```"),
            Some("looking through a drawer".to_string())
        );
        let long = format!(r#"{{"activity": "{}"}}"#, "x".repeat(400));
        assert_eq!(sentence(&long).unwrap().chars().count(), 160);
        // No sentence, a non-answer, or not JSON at all: nothing.
        for reply in [
            r#"{"activity": ""}"#,
            r#"{"activity": "Unknown."}"#,
            r#"{"activity": "nothing"}"#,
            r#"{"label": "person"}"#,
            r#"["walking"]"#,
            "it looks like someone is walking",
            "",
        ] {
            assert_eq!(sentence(reply), None, "{reply}");
        }
    }

    #[test]
    fn the_question_says_how_many_frames_and_forbids_naming_anyone() {
        let several = prompt(4);
        assert!(several.contains("4 frames") && several.contains("left to right"));
        assert!(several.contains("Do not say who the person is"));
        assert!(several.contains("{\"activity\": the sentence"));
        let single = prompt(1);
        assert!(single.starts_with("This picture is a frame from a security camera."));
        assert!(single.contains("Do not say who the person is"));
    }
}
