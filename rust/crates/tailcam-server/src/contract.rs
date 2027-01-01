//! The API contract, embedded, and shaping data to fit it.
//!
//! `contract/openapi.json` is the response schema this build is checked
//! against. Items that arrive from peers (cameras, media, events) are passed
//! through [`conform`] before they are served, which does what FastAPI's
//! response models did: fill in fields an older peer does not send, drop
//! fields this version does not declare, and reject an item that lacks a
//! required field or has one of the wrong type.

use std::sync::OnceLock;

use serde_json::{Map, Value};

const DOCUMENT: &str = include_str!("../../../../contract/openapi.json");

fn document() -> &'static Value {
    static PARSED: OnceLock<Value> = OnceLock::new();
    PARSED.get_or_init(|| serde_json::from_str(DOCUMENT).unwrap_or(Value::Null))
}

/// The OpenAPI document with this build's version in it.
pub fn openapi_json() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| {
        let mut value = document().clone();
        if let Some(info) = value.get_mut("info").and_then(Value::as_object_mut) {
            info.insert("version".to_string(), tailcam_core::VERSION.into());
        }
        serde_json::to_vec(&value).unwrap_or_default()
    })
}

fn schema(model: &str) -> Option<&'static Map<String, Value>> {
    document().pointer("/components/schemas")?.get(model)?.as_object()
}

fn referenced(property: &Value) -> Option<&str> {
    property.get("$ref")?.as_str()?.rsplit('/').next()
}

/// The alternatives of a property: itself, or the members of its `anyOf`.
fn alternatives(property: &Value) -> Vec<&Value> {
    match property.get("anyOf").and_then(Value::as_array) {
        Some(options) => options.iter().collect(),
        None => vec![property],
    }
}

fn fit(property: &'static Value, value: &Value) -> Option<Value> {
    for option in alternatives(property) {
        if let Some(model) = referenced(option) {
            if let Some(shaped) = conform(model, value) {
                return Some(shaped);
            }
            continue;
        }
        let fitted = match (option.get("type").and_then(Value::as_str), value) {
            (None, value) => Some(value.clone()),
            (Some("null"), Value::Null) => Some(Value::Null),
            (Some("string"), Value::String(_)) => Some(value.clone()),
            (Some("boolean"), Value::Bool(_)) => Some(value.clone()),
            (Some("number"), Value::Number(_)) => Some(value.clone()),
            (Some("integer"), Value::Number(number)) => match number.as_i64() {
                Some(_) => Some(value.clone()),
                // 3.0 is an integer to every JSON producer that has no ints.
                None => number.as_f64().filter(|f| f.fract() == 0.0).map(|f| Value::from(f as i64)),
            },
            (Some("object"), Value::Object(_)) => Some(value.clone()),
            (Some("array"), Value::Array(items)) => match option.get("items") {
                Some(item) => items
                    .iter()
                    .map(|entry| fit(item, entry))
                    .collect::<Option<Vec<_>>>()
                    .map(Value::Array),
                None => Some(value.clone()),
            },
            _ => None,
        };
        if fitted.is_some() {
            return fitted;
        }
    }
    None
}

fn default_for(property: &'static Value) -> Value {
    if let Some(default) = property.get("default") {
        return default.clone();
    }
    if let Some(model) = referenced(property) {
        return conform(model, &Value::Object(Map::new())).unwrap_or(Value::Null);
    }
    match property.get("type").and_then(Value::as_str) {
        Some("array") => Value::Array(Vec::new()),
        Some("object") => Value::Object(Map::new()),
        _ => Value::Null,
    }
}

/// Shape `value` as the response model `model`. `None` if it cannot be one.
pub fn conform(model: &str, value: &Value) -> Option<Value> {
    let schema = schema(model)?;
    let value = value.as_object()?;
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut out = Map::new();
    for (name, property) in schema.get("properties")?.as_object()? {
        let shaped = match value.get(name) {
            Some(given) => fit(property, given)?,
            None if required.contains(&name.as_str()) => return None,
            None => default_for(property),
        };
        out.insert(name.clone(), shaped);
    }
    Some(Value::Object(out))
}

/// Shape every item of a list, dropping the ones that do not fit. One bad
/// item from one peer must not take the whole list down.
pub fn conform_all(model: &str, items: Vec<Value>) -> Vec<Value> {
    items
        .iter()
        .filter_map(|item| {
            let shaped = conform(model, item);
            if shaped.is_none() {
                tracing::debug!("dropped a peer item that is not a valid {model}");
            }
            shaped
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_contract_is_embedded() {
        assert!(schema("CameraInfo").is_some());
        let document: Value = serde_json::from_slice(openapi_json()).unwrap();
        assert_eq!(document["info"]["version"], tailcam_core::VERSION);
    }

    #[test]
    fn missing_optional_fields_take_their_defaults() {
        let old_peer = json!({
            "id": "/dev/video0", "name": "Bench", "backend": "v4l2", "status": "online", "fps": 30,
            "width": 1280, "height": 720, "recording": false, "motion_enabled": false,
            "properties": {"width": 1280}, "transform": {"rotation": 90},
            "host": "cam", "proxy_prefix": "/proxy/cam", "from_the_future": true
        });
        let camera = conform("CameraInfo", &old_peer).unwrap();
        assert_eq!(camera["stream"], json!({"fps": 15, "quality": 80, "max_width": 1280}));
        assert_eq!(
            camera["stream_overrides"],
            json!({"fps": null, "quality": null, "max_width": null})
        );
        assert_eq!(camera["transform"], json!({"rotation": 90, "flip_h": false, "flip_v": false}));
        assert_eq!(camera["detection_enabled"], json!(false));
        assert_eq!(camera["last_error"], Value::Null);
        assert_eq!(camera["host"], "cam");
        assert!(camera.get("from_the_future").is_none());
        // Key order is the model's, not the peer's.
        assert_eq!(camera.as_object().unwrap().keys().next().unwrap(), "id");
    }

    #[test]
    fn a_missing_required_field_or_a_wrong_type_is_rejected() {
        assert!(conform("MediaInfo", &json!({"id": 1})).is_none());
        let media = json!({"id": 1, "camera_id": "c", "media_type": "snapshot", "created_ts": 5.5,
                           "trigger": "manual", "size_bytes": 10, "has_thumbnail": true});
        assert_eq!(conform("MediaInfo", &media).unwrap()["source_host"], "");
        let mut wrong = media.clone();
        wrong["id"] = json!("one");
        assert!(conform("MediaInfo", &wrong).is_none());
        let mut float_id = media.clone();
        float_id["id"] = json!(3.0);
        assert_eq!(conform("MediaInfo", &float_id).unwrap()["id"], json!(3));
        assert!(conform("MediaInfo", &json!([1, 2])).is_none());
        assert!(conform("NoSuchModel", &media).is_none());
        assert_eq!(conform_all("MediaInfo", vec![media, json!({"id": 2})]).len(), 1);
    }

    #[test]
    fn nullable_fields_accept_null_and_values() {
        let event = json!({"id": 1, "camera_id": "c", "start_ts": 1.0, "end_ts": null,
                           "peak_score": 0.5, "recording_id": 7, "label": "person"});
        let shaped = conform("MotionEventInfo", &event).unwrap();
        assert_eq!(shaped["end_ts"], Value::Null);
        assert_eq!(shaped["recording_id"], 7);
        assert_eq!(shaped["label"], "person");
        assert_eq!(shaped["recording_proxy_prefix"], Value::Null);
        assert_eq!(shaped["has_thumb"], false);
    }
}
