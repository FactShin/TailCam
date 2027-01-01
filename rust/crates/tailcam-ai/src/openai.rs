//! Label a frame with any OpenAI-compatible vision endpoint: OpenAI itself,
//! OpenRouter, LM Studio, llama.cpp, vLLM, or Ollama's `/v1`.
//!
//! In 1.x this was the marketplace plugin `openai_analyzer.py`. It is built
//! in here, switched on by that plugin being installed and `[ai] provider =
//! "openai"`, and configured by the same `[plugins.settings.openai_analyzer]`
//! table.

use std::time::Duration;

use base64::Engine as _;
use serde_json::{json, Value};
use tailcam_imaging::{jpeg, ops, RgbImage};

use crate::analyzer::py_str;
use crate::http::Http;
use crate::Analysis;

const PROMPT: &str = "You are a security camera analyst. Look at this single frame and respond \
ONLY with JSON: {\"label\": one short lowercase noun for the main subject (e.g. person, dog, car, \
package, nothing), \"confidence\": a number 0-1, \"description\": a short phrase}. No other text.";

pub const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_MODEL: &str = "gpt-4o-mini";

/// Where the endpoint is and what to ask it for.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenAiEndpoint {
    pub base_url: String,
    /// Blank for local servers that do not check.
    pub api_key: String,
    pub model: String,
    /// Seconds.
    pub timeout: f64,
}

impl Default for OpenAiEndpoint {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            api_key: String::new(),
            model: DEFAULT_MODEL.to_string(),
            timeout: 30.0,
        }
    }
}

/// The JPEG as a `data:` address, downscaled first: the model does not need
/// full resolution.
fn data_uri(image: &RgbImage) -> Option<String> {
    let resized;
    let image = if image.width > 768 {
        let height = (u64::from(image.height) * 768 / u64::from(image.width)).max(1) as u32;
        resized = ops::resize_exact(image, 768, height).ok()?;
        &resized
    } else {
        image
    };
    let bytes = jpeg::encode(image, 85).ok()?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Some(format!("data:image/jpeg;base64,{encoded}"))
}

/// The request body for one frame.
pub(crate) fn request(model: &str, image: &str) -> Value {
    json!({
        "model": model,
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": PROMPT},
                {"type": "image_url", "image_url": {"url": image}},
            ],
        }],
        "max_tokens": 120,
    })
}

/// Python's truth test for a JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// The text of a field, or nothing when it is absent or false-like.
fn text_of(data: &serde_json::Map<String, Value>, key: &str) -> String {
    data.get(key).filter(|value| truthy(value)).map(py_str).unwrap_or_default()
}

/// Turn the model's reply into an answer. Unlike the Ollama analyzer the
/// label is free: whatever short noun the model chose.
pub(crate) fn parse(reply: &str) -> Option<Analysis> {
    // Models sometimes wrap the JSON in a code fence.
    let reply = reply.trim();
    let reply = reply.strip_prefix("```json").unwrap_or(reply);
    let reply = reply.strip_prefix("```").unwrap_or(reply);
    let reply = reply.strip_suffix("```").unwrap_or(reply);
    let data: Value = serde_json::from_str(reply.trim()).ok()?;
    let data = data.as_object()?;
    let label: String = text_of(data, "label").trim().to_lowercase().chars().take(40).collect();
    if label.is_empty() {
        return None;
    }
    let confidence = match data.get("confidence").filter(|value| truthy(value)) {
        None => 0.0,
        Some(Value::Number(number)) => number.as_f64()?,
        Some(Value::String(text)) => text.trim().parse::<f64>().ok()?,
        Some(Value::Bool(_)) => 1.0,
        Some(_) => return None,
    };
    let confidence = if confidence.is_nan() { 1.0 } else { confidence.clamp(0.0, 1.0) };
    let description: String = text_of(data, "description").trim().chars().take(200).collect();
    Some(Analysis { label, description, confidence })
}

/// Blocking; call from a worker thread. Nothing on any failure.
pub fn analyze(http: &Http, endpoint: &OpenAiEndpoint, image: &RgbImage) -> Option<Analysis> {
    let body = request(&endpoint.model, &data_uri(image)?);
    let url = format!("{}/chat/completions", endpoint.base_url.trim_end_matches('/'));
    let timeout = Duration::try_from_secs_f64(endpoint.timeout).unwrap_or(Duration::from_secs(30));
    let answer: Result<Value, reqwest::Error> = http.block(async {
        let mut request = http.api.post(&url).json(&body).timeout(timeout);
        if !endpoint.api_key.is_empty() {
            request = request.bearer_auth(&endpoint.api_key);
        }
        request.send().await?.error_for_status()?.json().await
    });
    match answer {
        Ok(body) => {
            let reply = body.pointer("/choices/0/message/content").and_then(Value::as_str);
            let parsed = reply.and_then(parse);
            if parsed.is_none() {
                tracing::warn!("the OpenAI-compatible analyzer returned nothing usable");
            }
            parsed
        }
        Err(error) => {
            // The address may carry a key in its query on some gateways.
            tracing::warn!("OpenAI-compatible analyzer request failed: {}", error.without_url());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(label: &str, description: &str, confidence: f64) -> Option<Analysis> {
        Some(Analysis {
            label: label.to_string(),
            description: description.to_string(),
            confidence,
        })
    }

    #[test]
    fn replies_are_read_as_the_plugin_read_them() {
        let plain = r#"{"label": "Dog", "confidence": 0.82, "description": " a dog on the lawn "}"#;
        assert_eq!(parse(plain), answer("dog", "a dog on the lawn", 0.82));
        // Fenced, with the language tag or without.
        let fenced = "```json\n{\"label\": \"car\", \"confidence\": \"0.5\"}\n```";
        assert_eq!(parse(fenced), answer("car", "", 0.5));
        assert_eq!(parse("```{\"label\": \"cat\"}```"), answer("cat", "", 0.0));
        // Any label is accepted, cut to forty characters; confidence is held to 0..1.
        let long = format!(r#"{{"label": "{}", "confidence": 7}}"#, "x".repeat(60));
        assert_eq!(parse(&long), answer(&"x".repeat(40), "", 1.0));
        assert_eq!(parse(r#"{"label": "bird", "confidence": -2}"#), answer("bird", "", 0.0));
        assert_eq!(parse(r#"{"label": "bird", "confidence": null}"#), answer("bird", "", 0.0));
    }

    #[test]
    fn unusable_replies_are_dropped() {
        for reply in [
            "",
            "I see a dog.",
            "[1, 2]",
            r#"{"label": ""}"#,
            r#"{"label": null, "confidence": 0.9}"#,
            r#"{"confidence": 0.9}"#,
            r#"{"label": "dog", "confidence": "high"}"#,
            r#"{"label": "dog", "confidence": [0.9]}"#,
        ] {
            assert_eq!(parse(reply), None, "{reply}");
        }
    }

    #[test]
    fn the_request_is_one_user_message_with_the_frame_inline() {
        let body = request("gpt-4o-mini", "data:image/jpeg;base64,AAAA");
        assert_eq!(body["model"], "gpt-4o-mini");
        assert_eq!(body["max_tokens"], 120);
        let content = &body["messages"][0]["content"];
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(content[0]["type"], "text");
        assert!(content[0]["text"].as_str().unwrap().starts_with("You are a security camera"));
        assert_eq!(content[1]["image_url"]["url"], "data:image/jpeg;base64,AAAA");
    }
}
