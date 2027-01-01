//! Run detection and frame analysis on another TailCam node.
//!
//! Ported from `src/tailcam/ai/remote.py`. A Raspberry Pi streaming two
//! cameras has no CPU to spare for a detection model, but the bigger machine
//! on the same tailnet does. With `[detection] node` set, every detection or
//! motion-label request ships one JPEG to that node's `POST
//! /api/detect-image` and gets boxes or a label back; the peer runs its own
//! full pipeline, so the powerful box decides what it sees.
//!
//! Frames are downscaled before upload (detection models work at 416 to 640
//! pixels), so a request is about 50 KB. Any failure degrades to "no boxes"
//! and is throttled so a dead peer cannot stall the caller.

use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::Value;
use tailcam_imaging::{jpeg, ops, RgbImage};

use crate::http::Http;
use crate::{Analysis, Detection};

const UPLOAD_MAX_WIDTH: u32 = 640;
const UPLOAD_QUALITY: u8 = 80;
const TIMEOUT: Duration = Duration::from_secs(6);
/// How long to stay quiet after the peer could not be reached.
const FAILURE_BACKOFF: Duration = Duration::from_secs(15);

/// Where the peer is right now, or nothing while it is unknown. Peers are
/// discovered in the background and can move, so this is asked every time.
pub type ResolveBase = Arc<dyn Fn() -> Option<String> + Send + Sync>;

fn to_jpeg(image: &RgbImage) -> Result<Vec<u8>, String> {
    let resized;
    let image = if image.width > UPLOAD_MAX_WIDTH {
        let scale = f64::from(UPLOAD_MAX_WIDTH) / f64::from(image.width);
        let height = ((f64::from(image.height) * scale) as u32).max(1);
        resized = ops::resize_exact(image, UPLOAD_MAX_WIDTH, height).map_err(|e| e.to_string())?;
        &resized
    } else {
        image
    };
    jpeg::encode(image, UPLOAD_QUALITY).map_err(|_| "JPEG encode failed".to_string())
}

#[derive(Default)]
struct Health {
    down_until: Option<Instant>,
    last_error: String,
}

/// What the dashboard shows about the detection node.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteStatus {
    pub node: String,
    pub base_url: String,
    pub reachable: bool,
    pub error: String,
}

pub struct RemoteDetector {
    resolve_base: ResolveBase,
    label: String,
    http: Http,
    health: Mutex<Health>,
}

impl RemoteDetector {
    pub fn new(resolve_base: ResolveBase, label: &str, http: Http) -> Self {
        Self { resolve_base, label: label.to_string(), http, health: Mutex::default() }
    }

    /// The configured node reference this detector was built for.
    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn last_error(&self) -> String {
        self.health.lock().last_error.clone()
    }

    fn backing_off(&self) -> bool {
        self.health.lock().down_until.is_some_and(|until| Instant::now() < until)
    }

    pub fn available(&self) -> bool {
        !self.backing_off() && (self.resolve_base)().is_some()
    }

    pub fn status(&self) -> RemoteStatus {
        let base = (self.resolve_base)();
        RemoteStatus {
            node: self.label.clone(),
            reachable: base.is_some() && !self.backing_off(),
            base_url: base.unwrap_or_default(),
            error: self.last_error(),
        }
    }

    fn post(&self, image: &RgbImage, mode: &str) -> Option<Value> {
        self.send("/api/detect-image", &[("mode", mode)], || to_jpeg(image))
    }

    /// Ask the peer whose faces are in a picture (`/api/v2/recognize`). The
    /// picture goes as it is: faces need the detail a shrunk upload loses.
    /// Nothing when the peer is unavailable or is a 1.x node.
    ///
    /// The peer is asked to keep a face that is nobody's, under the
    /// camera's id: that is where the people are, and where it can be named.
    pub fn recognize(&self, jpeg: &[u8], camera_id: &str) -> Option<Value> {
        let query = [("keep", "true"), ("camera_id", camera_id)];
        self.send("/api/v2/recognize", &query, || Ok(jpeg.to_vec()))
    }

    fn send(
        &self,
        path: &str,
        query: &[(&str, &str)],
        payload: impl FnOnce() -> Result<Vec<u8>, String>,
    ) -> Option<Value> {
        if self.backing_off() {
            return None;
        }
        let Some(base) = (self.resolve_base)() else {
            self.health.lock().last_error = "detection node not found on the tailnet".to_string();
            return None;
        };
        let answer = payload().and_then(|payload| {
            self.http.block(async {
                let response = self
                    .http
                    .api
                    .post(format!("{base}{path}"))
                    .query(query)
                    .header("Content-Type", "image/jpeg")
                    .body(payload)
                    .timeout(TIMEOUT)
                    .send()
                    .await
                    .map_err(|error| error.to_string())?;
                let status = response.status();
                let body = response.bytes().await.map_err(|error| error.to_string())?;
                if status.as_u16() != 200 {
                    let text: String = String::from_utf8_lossy(&body).chars().take(120).collect();
                    return Err(format!("HTTP {}: {text}", status.as_u16()));
                }
                self.health.lock().last_error.clear();
                serde_json::from_slice::<Value>(&body).map_err(|error| error.to_string())
            })
        });
        match answer {
            Ok(data) => data.is_object().then_some(data),
            Err(error) => {
                tracing::warn!("remote detection via {base} failed: {error}");
                let mut health = self.health.lock();
                health.down_until = Some(Instant::now() + FAILURE_BACKOFF);
                health.last_error = error;
                None
            }
        }
    }

    /// Boxes from the peer, or nothing when the peer is unavailable.
    pub fn detect(&self, image: &RgbImage) -> Option<Vec<Detection>> {
        let data = self.post(image, "detect")?;
        if data.get("detector_active").is_some_and(|active| !truthy(active)) {
            return Some(Vec::new());
        }
        let boxes = data.get("boxes").and_then(Value::as_array).cloned().unwrap_or_default();
        Some(boxes.iter().filter_map(detection).collect())
    }

    pub fn analyze(&self, image: &RgbImage) -> Option<Analysis> {
        let data = self.post(image, "analyze")?;
        let label = data.get("label").filter(|label| truthy(label))?;
        let label = label.as_str().map_or_else(|| label.to_string(), str::to_string);
        let description = match data.get("description").filter(|d| truthy(d)) {
            Some(Value::String(text)) => text.clone(),
            Some(other) => other.to_string(),
            None => label.clone(),
        };
        let confidence = match data.get("confidence").filter(|c| truthy(c)) {
            Some(value) => number(value)?,
            None => 0.0,
        };
        Some(Analysis { label, description, confidence })
    }

    /// What to call the model in the dashboard.
    pub fn model_name(&self) -> String {
        if self.label.is_empty() {
            "remote node".to_string()
        } else {
            format!("via {}", self.label)
        }
    }
}

/// Python truthiness of a JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Python's `float(value)` for the shapes a peer can send.
fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        Value::Bool(flag) => Some(f64::from(u8::from(*flag))),
        _ => None,
    }
}

fn detection(item: &Value) -> Option<Detection> {
    let label = item.get("label")?;
    Some(Detection {
        label: label.as_str().map_or_else(|| label.to_string(), str::to_string),
        confidence: number(item.get("confidence")?)?,
        cx: number(item.get("cx")?)?,
        cy: number(item.get("cy")?)?,
        w: number(item.get("w")?)?,
        h: number(item.get("h")?)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn malformed_boxes_are_skipped() {
        assert!(detection(&json!({"label": "cat", "confidence": 0.5, "cx": 0.1})).is_none());
        let ok = detection(&json!({
            "label": "cat", "confidence": "0.5", "cx": 0.1, "cy": 0.2, "w": 0.3, "h": 0.4
        }))
        .unwrap();
        assert_eq!((ok.label.as_str(), ok.confidence), ("cat", 0.5));
        assert!(detection(&json!({
            "label": "cat", "confidence": null, "cx": 0.1, "cy": 0.2, "w": 0.3, "h": 0.4
        }))
        .is_none());
    }

    #[test]
    fn wide_frames_are_downscaled_for_upload() {
        let image = RgbImage { width: 1280, height: 720, data: vec![128; 1280 * 720 * 3] };
        let encoded = to_jpeg(&image).unwrap();
        assert_eq!(jpeg::dimensions(&encoded), Some((640, 360)));
        let small = RgbImage { width: 320, height: 180, data: vec![128; 320 * 180 * 3] };
        assert_eq!(jpeg::dimensions(&to_jpeg(&small).unwrap()), Some((320, 180)));
    }
}
