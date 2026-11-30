//! Download a model into Ollama in the background, with progress.
//!
//! Ported from `src/tailcam/ai/pull.py`. A vision model can take minutes to
//! download, so the dashboard must not block on it: one pull runs on its own
//! thread and streams Ollama's progress into a small shared state the
//! dashboard polls through `GET /api/ai/pull`.

use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use serde_json::{json, Value};
use tailcam_core::config::AppConfig;

use crate::http::Http;

/// The longest silence tolerated mid-download. Never unlimited: a stalled
/// socket would leave the dashboard stuck on "active" for good.
const READ_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, PartialEq)]
pub struct PullState {
    pub model: String,
    /// A pull is in progress.
    pub active: bool,
    /// `idle`, `pulling`, `success` or `error`.
    pub status: String,
    pub completed: i64,
    pub total: i64,
    pub detail: String,
    pub error: Option<String>,
}

impl Default for PullState {
    fn default() -> Self {
        Self {
            model: String::new(),
            active: false,
            status: "idle".to_string(),
            completed: 0,
            total: 0,
            detail: String::new(),
            error: None,
        }
    }
}

impl PullState {
    pub fn percent(&self) -> f64 {
        if self.total > 0 {
            return (1000.0 * self.completed as f64 / self.total as f64).round() / 10.0;
        }
        if self.status == "success" {
            100.0
        } else {
            0.0
        }
    }

    /// Fold one line of Ollama's progress stream into the state.
    fn apply(&mut self, data: &Value) {
        if let Some(error) = data.get("error").filter(|e| !e.is_null() && *e != &json!("")) {
            self.error = Some(error.as_str().map_or_else(|| error.to_string(), str::to_string));
        }
        if let Some(total) = data.get("total").and_then(Value::as_i64) {
            self.total = total;
        }
        if let Some(completed) = data.get("completed").and_then(Value::as_i64) {
            self.completed = completed;
        }
        if let Some(status) = data.get("status").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            self.detail = status.to_string();
        }
    }
}

/// One pull at a time, tracked so the dashboard can show a progress bar.
pub struct ModelPuller {
    config: Arc<RwLock<AppConfig>>,
    http: Http,
    state: Arc<Mutex<PullState>>,
}

impl ModelPuller {
    pub fn new(config: Arc<RwLock<AppConfig>>, http: Http) -> Self {
        Self { config, http, state: Arc::default() }
    }

    pub fn status(&self) -> PullState {
        self.state.lock().clone()
    }

    /// Begin a pull unless one is already running; either way, the state now.
    pub fn start(&self, model: &str) -> PullState {
        let mut state = self.state.lock();
        if state.active {
            return state.clone();
        }
        *state = PullState {
            model: model.to_string(),
            active: true,
            status: "pulling".to_string(),
            detail: "starting…".to_string(),
            ..PullState::default()
        };
        let snapshot = state.clone();
        drop(state);

        let base = self.config.read().ai.base_url.trim_end_matches('/').to_string();
        let (http, shared, model) = (self.http.clone(), self.state.clone(), model.to_string());
        let spawned = std::thread::Builder::new().name("ollama-pull".into()).spawn(move || {
            let outcome = http.block(stream(&http, &base, &model, &shared));
            let mut state = shared.lock();
            match outcome {
                Err(error) => {
                    tracing::debug!("Ollama pull failed: {error}");
                    state.status = "error".to_string();
                    state.error = Some(error);
                }
                Ok(()) if state.error.is_some() => state.status = "error".to_string(),
                Ok(()) => {
                    state.status = "success".to_string();
                    state.detail = "done".to_string();
                    if state.total > 0 {
                        state.completed = state.total;
                    }
                }
            }
            state.active = false;
        });
        if let Err(error) = spawned {
            let mut state = self.state.lock();
            state.status = "error".to_string();
            state.error = Some(error.to_string());
            state.active = false;
            return state.clone();
        }
        snapshot
    }
}

async fn stream(
    http: &Http,
    base: &str,
    model: &str,
    state: &Mutex<PullState>,
) -> Result<(), String> {
    let request =
        http.api.post(format!("{base}/api/pull")).json(&json!({"model": model, "stream": true}));
    let response = request.send().await.map_err(|error| error.to_string())?;
    let mut response = response.error_for_status().map_err(|error| error.to_string())?;
    let mut pending: Vec<u8> = Vec::new();
    loop {
        let chunk = tokio::time::timeout(READ_TIMEOUT, response.chunk())
            .await
            .map_err(|_| "timed out waiting for Ollama".to_string())?
            .map_err(|error| error.to_string())?;
        let Some(chunk) = chunk else { break };
        pending.extend_from_slice(&chunk);
        while let Some(end) = pending.iter().position(|&byte| byte == b'\n') {
            let line: Vec<u8> = pending.drain(..=end).collect();
            if let Ok(data) = serde_json::from_slice::<Value>(&line) {
                state.lock().apply(&data);
            }
        }
    }
    if let Ok(data) = serde_json::from_slice::<Value>(&pending) {
        state.lock().apply(&data);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_lines_update_the_state() {
        let mut state = PullState { status: "pulling".into(), active: true, ..Default::default() };
        state.apply(&json!({"status": "pulling manifest"}));
        state.apply(&json!({"status": "downloading", "total": 2000, "completed": 500}));
        assert_eq!((state.detail.as_str(), state.percent()), ("downloading", 25.0));
        state.apply(&json!({"error": "model not found"}));
        assert_eq!(state.error.as_deref(), Some("model not found"));
    }

    #[test]
    fn percent_without_a_total() {
        let mut state = PullState::default();
        assert_eq!(state.percent(), 0.0);
        state.status = "success".into();
        assert_eq!(state.percent(), 100.0);
        state.total = 3;
        state.completed = 1;
        assert_eq!(state.percent(), 33.3);
    }
}
