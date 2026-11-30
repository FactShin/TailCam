//! Label a frame with an Ollama vision model.
//!
//! Ported from `src/tailcam/ai/analyzer.py`. One JPEG goes to Ollama's
//! `/api/generate` with `format=json`, and the constrained answer is parsed.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use parking_lot::RwLock;
use serde_json::{json, Value};
use tailcam_core::config::AppConfig;
use tailcam_imaging::{jpeg, ops, RgbImage};

use crate::http::Http;
use crate::openai::{self, OpenAiEndpoint};
use crate::Analysis;

const VALID_LABELS: [&str; 6] = ["person", "animal", "vehicle", "package", "plant", "nothing"];

/// Model downloads can be large; allow a generous window for `/api/pull`.
const PULL_TIMEOUT: Duration = Duration::from_secs(1800);

/// Python's `str()` of a JSON value, for the few shapes a model can answer in.
pub(crate) fn py_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        other => other.to_string(),
    }
}

/// Normalize the model's JSON into a safe answer, or nothing if unusable.
pub(crate) fn coerce(data: &Value) -> Option<Analysis> {
    let data = data.as_object()?;
    let mut label = data.get("label").map(py_str).unwrap_or_default().trim().to_lowercase();
    if !VALID_LABELS.contains(&label.as_str()) {
        // Models sometimes answer "a person": take the first known word.
        label = label
            .replace(',', " ")
            .split_whitespace()
            .find(|word| VALID_LABELS.contains(word))
            .unwrap_or("")
            .to_string();
    }
    if label.is_empty() {
        return None;
    }
    let confidence = match data.get("confidence") {
        Some(Value::Number(number)) => number.as_f64().unwrap_or(0.0),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(0.0),
        Some(Value::Bool(flag)) => f64::from(u8::from(*flag)),
        _ => 0.0,
    };
    let confidence = if confidence.is_nan() { 0.0 } else { confidence.clamp(0.0, 1.0) };
    let description: String =
        data.get("description").map(py_str).unwrap_or_default().trim().chars().take(200).collect();
    Some(Analysis { label, description, confidence })
}

/// Reads the OpenAI-compatible endpoint's settings as they are right now.
pub type OpenAiSettings = Arc<dyn Fn() -> OpenAiEndpoint + Send + Sync>;

/// Runs the plugin analyzer with the given provider id on a frame.
pub type RunPluginAnalyzer = Arc<dyn Fn(&str, &RgbImage) -> Option<Analysis> + Send + Sync>;

/// Analyzers that Python plugins contribute: the provider ids on offer, and
/// the call that runs one of them.
#[derive(Clone)]
pub struct PluginAnalyzers {
    pub ids: Vec<String>,
    pub run: RunPluginAnalyzer,
}

/// The vision model that puts a label on a frame: Ollama, unless `[ai]
/// provider` names another one that is installed (the OpenAI-compatible
/// endpoint, or an analyzer from a Python plugin).
pub struct OllamaAnalyzer {
    config: Arc<RwLock<AppConfig>>,
    http: Http,
    /// Present while the OpenAI-compatible provider is installed.
    openai: RwLock<Option<OpenAiSettings>>,
    plugins: RwLock<Option<PluginAnalyzers>>,
}

impl OllamaAnalyzer {
    pub fn new(config: Arc<RwLock<AppConfig>>, http: Http) -> Self {
        Self { config, http, openai: RwLock::new(None), plugins: RwLock::new(None) }
    }

    /// Make the analyzers of Python plugins available, or take them away.
    pub fn set_plugins(&self, plugins: Option<PluginAnalyzers>) {
        *self.plugins.write() = plugins;
    }

    /// The plugin analyzer that answers: the one `[ai] provider` names, if a
    /// loaded plugin offers it.
    pub fn plugin_provider(&self) -> Option<String> {
        if self.openai().is_some() {
            return None;
        }
        let provider = self.config.read().ai.provider.clone();
        let plugins = self.plugins.read();
        plugins.as_ref()?.ids.contains(&provider).then_some(provider)
    }

    pub fn enabled(&self) -> bool {
        self.config.read().ai.enabled
    }

    /// Make the OpenAI-compatible provider available, or take it away.
    /// Which provider answers is still `[ai] provider`.
    pub fn set_openai(&self, settings: Option<OpenAiSettings>) {
        *self.openai.write() = settings;
    }

    /// The OpenAI-compatible endpoint, while it is the one that answers.
    /// A provider that is chosen but not installed falls back to Ollama.
    pub fn openai(&self) -> Option<OpenAiEndpoint> {
        if self.config.read().ai.provider != "openai" {
            return None;
        }
        self.openai.read().as_ref().map(|settings| settings())
    }

    /// The model that answers.
    pub fn model(&self) -> String {
        match self.openai() {
            Some(endpoint) => endpoint.model,
            None => self.config.read().ai.model.clone(),
        }
    }

    fn base(&self) -> String {
        self.config.read().ai.base_url.trim_end_matches('/').to_string()
    }

    /// Downscale large frames: the model does not need full resolution, and
    /// it keeps the request small and fast.
    fn encode(image: &RgbImage) -> Option<String> {
        let resized;
        let image = if image.width > 768 {
            let height = (u64::from(image.height) * 768 / u64::from(image.width)).max(1) as u32;
            resized = ops::resize_exact(image, 768, height).ok()?;
            &resized
        } else {
            image
        };
        let bytes = jpeg::encode(image, 80).ok()?;
        Some(base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    /// Blocking; call from a worker thread. Nothing on any failure.
    pub fn analyze(&self, image: &RgbImage) -> Option<Analysis> {
        let (enabled, model, prompt, timeout) = {
            let config = self.config.read();
            (
                config.ai.enabled,
                config.ai.model.clone(),
                config.ai.prompt.clone(),
                config.ai.timeout,
            )
        };
        if !enabled {
            return None;
        }
        if let Some(endpoint) = self.openai() {
            return openai::analyze(&self.http, &endpoint, image);
        }
        if let Some(provider) = self.plugin_provider() {
            // Cloned out first: the call can take as long as a model does.
            let run = self.plugins.read().as_ref().map(|plugins| plugins.run.clone());
            return run.and_then(|run| run(&provider, image));
        }
        let image = Self::encode(image)?;
        let payload = json!({
            "model": model,
            "prompt": prompt,
            "images": [image],
            "stream": false,
            "format": "json",
            "options": {"temperature": 0},
        });
        let url = format!("{}/api/generate", self.base());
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
                tracing::debug!("Ollama analyze failed: {error}");
                None
            }
        }
    }

    fn tags(&self) -> Option<Vec<String>> {
        let url = format!("{}/api/tags", self.base());
        let body: Result<Value, reqwest::Error> = self.http.block(async {
            let request = self.http.api.get(&url).timeout(Duration::from_secs(4));
            request.send().await?.error_for_status()?.json().await
        });
        let body = body.ok()?;
        let models = body.get("models").and_then(Value::as_array).cloned().unwrap_or_default();
        Some(
            models
                .iter()
                .map(|model| model.get("name").and_then(Value::as_str).unwrap_or("").to_string())
                .collect(),
        )
    }

    /// (reachable, the configured model if Ollama has it). Never fails.
    ///
    /// Reachability is reported whatever the enabled flag says: "analysis is
    /// off" and "Ollama is down" are different states and the dashboard shows
    /// both.
    pub fn health(&self) -> (bool, Option<String>) {
        let Some(models) = self.tags() else { return (false, None) };
        let want = self.model();
        let prefix = format!("{want}:");
        let present = models.iter().any(|name| *name == want || name.starts_with(&prefix));
        (true, present.then_some(want))
    }

    /// (reachable, installed model names). Independent of the enabled flag so
    /// an agent can inspect Ollama before turning analysis on.
    pub fn installed_models(&self) -> (bool, Vec<String>) {
        match self.tags() {
            Some(mut names) => {
                names.retain(|name| !name.is_empty());
                names.sort();
                (true, names)
            }
            None => (false, Vec::new()),
        }
    }

    /// Download a model into Ollama (blocking; can take minutes).
    pub fn pull(&self, model: &str) -> Result<String, String> {
        let url = format!("{}/api/pull", self.base());
        let payload = json!({"model": model, "stream": false});
        let body: Result<Value, reqwest::Error> = self.http.block(async {
            let request = self.http.api.post(&url).json(&payload).timeout(PULL_TIMEOUT);
            let response = request.send().await?.error_for_status()?;
            let bytes = response.bytes().await?;
            Ok(serde_json::from_slice(&bytes).unwrap_or(Value::Null))
        });
        match body {
            Ok(body) => {
                let status = body.get("status").and_then(Value::as_str).unwrap_or("");
                Ok(if status.is_empty() { "success" } else { status }.to_string())
            }
            Err(error) => {
                tracing::debug!("Ollama pull failed: {error}");
                Err(error.to_string())
            }
        }
    }

    /// Warm a model into memory with an empty generate. False if Ollama is
    /// unreachable or the model is absent.
    pub fn load(&self, model: &str) -> bool {
        let url = format!("{}/api/generate", self.base());
        let payload = json!({"model": model, "prompt": "", "stream": false, "keep_alive": "10m"});
        let sent: Result<(), reqwest::Error> = self.http.block(async {
            let request = self.http.api.post(&url).json(&payload).timeout(Duration::from_secs(60));
            request.send().await?.error_for_status()?;
            Ok(())
        });
        if let Err(error) = &sent {
            tracing::debug!("Ollama load failed: {error}");
        }
        sent.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_normalized() {
        let got = coerce(&json!({"label": " Person ", "confidence": "0.8", "description": " hi "}));
        assert_eq!(
            got,
            Some(Analysis { label: "person".into(), description: "hi".into(), confidence: 0.8 })
        );
        let wordy = coerce(&json!({"label": "a small animal, maybe", "confidence": 7})).unwrap();
        assert_eq!((wordy.label.as_str(), wordy.confidence), ("animal", 1.0));
        let negative = coerce(&json!({"label": "nothing", "confidence": -3})).unwrap();
        assert_eq!(negative.confidence, 0.0);
    }

    #[test]
    fn unusable_answers_are_dropped() {
        for answer in [
            json!({"label": "spaceship"}),
            json!({"label": null}),
            json!({}),
            json!(["person"]),
            json!("person"),
        ] {
            assert_eq!(coerce(&answer), None, "{answer}");
        }
    }

    #[test]
    fn odd_field_types_do_not_break_parsing() {
        let got =
            coerce(&json!({"label": "plant", "confidence": null, "description": 42})).unwrap();
        assert_eq!((got.confidence, got.description.as_str()), (0.0, "42"));
        let long = coerce(&json!({"label": "plant", "description": "é".repeat(300)})).unwrap();
        assert_eq!(long.description.chars().count(), 200);
    }
}
