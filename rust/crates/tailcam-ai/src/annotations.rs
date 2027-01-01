//! The one annotation format, and its converters to and from Label Studio
//! and each model's training format.
//!
//! Ported from `src/tailcam/activelearning/annotations.py`, with the pure
//! halves of `florence.py` and `qwen.py`: turning what those models say into
//! boxes. A region is a box given by its centre and size as fractions of the
//! frame, the layout stored annotations and YOLO labels already use, so every
//! conversion here is arithmetic and no image is ever decoded.
//!
//! Label Studio rectangles are a top-left corner and a size in percent of
//! the image.

use serde_json::{json, Value};
use tailcam_core::pyjson;

use crate::Detection;

/// Who produced a label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Machine,
    Human,
}

/// One labelled region.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameAnnotation {
    pub label: String,
    pub cx: f64,
    pub cy: f64,
    pub w: f64,
    pub h: f64,
    pub confidence: Option<f64>,
    pub source: Source,
}

impl FrameAnnotation {
    /// A box a model found.
    pub fn machine(detection: &Detection) -> Self {
        Self {
            label: detection.label.clone(),
            cx: detection.cx,
            cy: detection.cy,
            w: detection.w,
            h: detection.h,
            confidence: Some(detection.confidence),
            source: Source::Machine,
        }
    }

    /// A box a person drew or confirmed.
    pub fn human(label: &str, cx: f64, cy: f64, w: f64, h: f64) -> Self {
        Self { label: label.to_string(), cx, cy, w, h, confidence: None, source: Source::Human }
    }
}

/// A frame and what is known about it: what travels between capture, Label
/// Studio and a training export.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AnnotatedFrame {
    /// The key a completed review is matched back to its sample by.
    pub image_path: String,
    pub annotations: Vec<FrameAnnotation>,
    /// Blank for a frame that came from a dataset file.
    pub camera_id: String,
    pub source_video: String,
    pub timestamp: f64,
    pub frame_number: i64,
    /// The backend that labelled the frame first.
    pub labeling_model: String,
}

/// Into 0..1. Not-a-number becomes 0, as Python's `min(1.0, max(0.0, x))`
/// makes it.
pub fn clamp01(value: f64) -> f64 {
    if value.is_nan() {
        0.0
    } else {
        value.clamp(0.0, 1.0)
    }
}

// -- Label Studio ------------------------------------------------------------

const LS_FROM_NAME: &str = "label";
const LS_TO_NAME: &str = "image";

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The labelling configuration of a new project: any number of rectangles on
/// an image, one class each. A project can be extended in Label Studio
/// afterwards; regions that are not rectangles are ignored on the way back.
pub fn label_config_xml(labels: &[String]) -> String {
    let tags: Vec<String> = labels
        .iter()
        .filter(|label| !label.trim().is_empty())
        .map(|label| format!("    <Label value=\"{}\"/>", xml_escape(label)))
        .collect();
    format!(
        "<View>\n  <Image name=\"{LS_TO_NAME}\" value=\"$image\" zoom=\"true\"/>\n  \
         <RectangleLabels name=\"{LS_FROM_NAME}\" toName=\"{LS_TO_NAME}\">\n{}\n  \
         </RectangleLabels>\n</View>",
        tags.join("\n")
    )
}

/// The `predictions` entry of a task, so the reviewer starts from the
/// model's boxes instead of a blank image.
pub fn to_label_studio_predictions(annotations: &[FrameAnnotation], model_id: &str) -> Value {
    let results: Vec<Value> = annotations
        .iter()
        .enumerate()
        .map(|(index, a)| {
            let x = clamp01(a.cx - a.w / 2.0) * 100.0;
            let y = clamp01(a.cy - a.h / 2.0) * 100.0;
            json!({
                "id": format!("pred-{index}"),
                "type": "rectanglelabels",
                "from_name": LS_FROM_NAME,
                "to_name": LS_TO_NAME,
                "original_width": 100,
                "original_height": 100,
                "value": {
                    "x": x,
                    "y": y,
                    "width": (a.w * 100.0).min(100.0 - x),
                    "height": (a.h * 100.0).min(100.0 - y),
                    "rotation": 0,
                    "rectanglelabels": [a.label],
                },
                "score": a.confidence,
            })
        })
        .collect();
    // The least certain box speaks for the frame.
    let score = annotations.iter().filter_map(|a| a.confidence).reduce(f64::min);
    json!({ "model_version": model_id, "score": score, "result": results })
}

/// One task Label Studio can import. `image_data` is what it displays: a
/// data URI (sent inline, so no shared storage is needed) or a URL.
pub fn to_label_studio_task(frame: &AnnotatedFrame, image_data: &str, model_id: &str) -> Value {
    let mut task = json!({
        "data": {
            "image": image_data,
            "meta": {
                "tailcam_image_path": frame.image_path,
                "camera_id": frame.camera_id,
                "source_video": frame.source_video,
                "timestamp": frame.timestamp,
                "frame_number": frame.frame_number,
                "labeling_model": frame.labeling_model,
            },
        }
    });
    if !frame.annotations.is_empty() {
        task["predictions"] = json!([to_label_studio_predictions(&frame.annotations, model_id)]);
    }
    task
}

/// A number, or text that reads as one, as Python's `float()` takes it.
fn number(value: Option<&Value>) -> Option<f64> {
    match value {
        None => Some(0.0),
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.trim().parse().ok(),
        Some(Value::Bool(flag)) => Some(f64::from(u8::from(*flag))),
        Some(_) => None,
    }
}

/// `str(value)` for the scalars a label can arrive as. `None` for a list or
/// an object, which is no label.
fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Null => Some("None".to_string()),
        Value::Bool(flag) => Some(if *flag { "True" } else { "False" }.to_string()),
        Value::Number(number) => Some(match number.as_i64() {
            Some(int) => int.to_string(),
            None => pyjson::float_repr(number.as_f64().unwrap_or(0.0)),
        }),
        Value::Array(_) | Value::Object(_) => None,
    }
}

/// The boxes in the `result` list of one completed Label Studio annotation.
/// Regions that are not labelled rectangles (relations, classifications
/// added to a customized project) have no box and are skipped, as is a
/// rectangle whose numbers cannot be read.
pub fn from_label_studio_result(result: &[Value]) -> Vec<FrameAnnotation> {
    let mut boxes = Vec::new();
    for item in result {
        if item.get("type").and_then(Value::as_str) != Some("rectanglelabels") {
            continue;
        }
        let value = item.get("value").unwrap_or(&Value::Null);
        let label = value
            .get("rectanglelabels")
            .and_then(Value::as_array)
            .and_then(|labels| labels.first())
            .and_then(scalar_text);
        let Some(label) = label else { continue };
        let read = |key: &str| number(value.get(key)).map(|percent| clamp01(percent / 100.0));
        let (Some(w), Some(h), Some(x), Some(y)) =
            (read("width"), read("height"), read("x"), read("y"))
        else {
            continue;
        };
        if w <= 0.0 || h <= 0.0 {
            continue;
        }
        boxes.push(FrameAnnotation::human(
            &label,
            clamp01(x + w / 2.0),
            clamp01(y + h / 2.0),
            w,
            h,
        ));
    }
    boxes
}

// -- model training formats --------------------------------------------------

/// One YOLO detection label line: `<class> cx cy w h`, all fractions.
pub fn yolo_line(class_index: usize, cx: f64, cy: f64, w: f64, h: f64) -> String {
    format!("{class_index} {cx:.6} {cy:.6} {w:.6} {h:.6}")
}

/// YOLO label lines for the boxes whose class is in `classes`, which gives
/// each class its index by position.
pub fn to_yolo_lines(annotations: &[FrameAnnotation], classes: &[String]) -> Vec<String> {
    annotations
        .iter()
        .filter_map(|a| {
            let index = classes.iter().position(|class| *class == a.label)?;
            Some(yolo_line(index, a.cx, a.cy, a.w, a.h))
        })
        .collect()
}

/// The text Florence-2 is trained to produce for object detection:
/// `label<loc_x1><loc_y1><loc_x2><loc_y2>` per box, coordinates binned to
/// 0..999, the model's location vocabulary.
pub fn to_florence_od_string(annotations: &[FrameAnnotation]) -> String {
    const BINS: f64 = 999.0;
    let bin = |fraction: f64| (clamp01(fraction) * BINS) as i64;
    annotations
        .iter()
        .map(|a| {
            format!(
                "{}<loc_{}><loc_{}><loc_{}><loc_{}>",
                a.label,
                bin(a.cx - a.w / 2.0),
                bin(a.cy - a.h / 2.0),
                bin(a.cx + a.w / 2.0),
                bin(a.cy + a.h / 2.0)
            )
        })
        .collect()
}

/// The text Qwen2.5-VL is trained to produce for grounding: a JSON list of
/// boxes in whole pixels of a `width` by `height` image.
pub fn to_qwen_json(annotations: &[FrameAnnotation], width: u32, height: u32) -> String {
    let (width, height) = (f64::from(width), f64::from(height));
    let objects: Vec<Value> = annotations
        .iter()
        .map(|a| {
            json!({
                "bbox_2d": [
                    (clamp01(a.cx - a.w / 2.0) * width) as i64,
                    (clamp01(a.cy - a.h / 2.0) * height) as i64,
                    (clamp01(a.cx + a.w / 2.0) * width) as i64,
                    (clamp01(a.cy + a.h / 2.0) * height) as i64,
                ],
                "label": a.label,
            })
        })
        .collect();
    pyjson::dumps_ascii(&objects)
}

// -- what the vision models answer -------------------------------------------

/// Florence-2 does not report a confidence per box. Boxes it commits to are
/// given this one, so that routing by threshold still works.
pub const FLORENCE_CONFIDENCE: f64 = 0.75;
/// The same, for Qwen2.5-VL.
pub const QWEN_CONFIDENCE: f64 = 0.7;

/// The four corners of a box in pixels, if `value` is a list of four numbers.
fn corners(value: &Value) -> Option<[f64; 4]> {
    let items = value.as_array().filter(|items| items.len() == 4)?;
    let mut out = [0.0; 4];
    for (slot, item) in out.iter_mut().zip(items) {
        *slot = number(Some(item))?;
    }
    Some(out)
}

/// Detections from Florence-2's object-detection answer,
/// `{"bboxes": [[x1, y1, x2, y2], ...], "labels": [...]}` in pixels of a
/// `width` by `height` image.
pub fn florence_od_to_detections(od: &Value, width: u32, height: u32) -> Vec<Detection> {
    let (width, height) = (f64::from(width.max(1)), f64::from(height.max(1)));
    let list = |key: &str| od.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
    let mut detections = Vec::new();
    for (corner_list, label) in list("bboxes").iter().zip(list("labels")) {
        let Some([x1, y1, x2, y2]) = corners(corner_list) else { continue };
        let w = (x2 - x1).max(0.0) / width;
        let h = (y2 - y1).max(0.0) / height;
        if w <= 0.0 || h <= 0.0 {
            continue;
        }
        detections.push(Detection {
            label: scalar_text(&label).unwrap_or_default(),
            confidence: FLORENCE_CONFIDENCE,
            cx: (x1 + x2) / 2.0 / width,
            cy: (y1 + y2) / 2.0 / height,
            w,
            h,
        });
    }
    detections
}

/// Detections from Qwen2.5-VL's answer: a JSON list of
/// `{"bbox_2d": [x1, y1, x2, y2], "label": ...}` in pixels, possibly wrapped
/// in a code fence or in prose. An answer that cannot be read gives none.
pub fn parse_qwen_detections(answer: &str, width: u32, height: u32) -> Vec<Detection> {
    // From the first opening bracket to the last closing one.
    let (Some(start), Some(end)) = (answer.find('['), answer.rfind(']')) else {
        return Vec::new();
    };
    if end < start {
        return Vec::new();
    }
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&answer[start..=end]) else {
        return Vec::new();
    };
    let (width, height) = (f64::from(width.max(1)), f64::from(height.max(1)));
    let mut detections = Vec::new();
    for item in items.iter().filter(|item| item.is_object()) {
        // An empty or missing `bbox_2d` gives way to `bbox`.
        let present = |key: &str| {
            item.get(key).filter(|value| match value {
                Value::Array(items) => !items.is_empty(),
                Value::Null => false,
                _ => true,
            })
        };
        let Some(corner_list) = present("bbox_2d").or_else(|| present("bbox")) else { continue };
        let label = match item.get("label") {
            None => String::new(),
            Some(value) => scalar_text(value).unwrap_or_default().trim().to_string(),
        };
        if label.is_empty() {
            continue;
        }
        let Some([x1, y1, x2, y2]) = corners(corner_list) else { continue };
        let w = (x2 - x1).max(0.0) / width;
        let h = (y2 - y1).max(0.0) / height;
        if w <= 0.0 || h <= 0.0 {
            continue;
        }
        detections.push(Detection {
            label,
            confidence: QWEN_CONFIDENCE,
            cx: clamp01((x1 + x2) / 2.0 / width),
            cy: clamp01((y1 + y2) / 2.0 / height),
            w: w.min(1.0),
            h: h.min(1.0),
        });
    }
    detections
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the Python functions return for the same inputs, as written by
    /// `fixtures/record_annotations.py`.
    fn fixture() -> Value {
        serde_json::from_str(include_str!("../fixtures/annotations.json")).unwrap()
    }

    fn boxes() -> Vec<FrameAnnotation> {
        let found = |label: &str, confidence, cx, cy, w, h| FrameAnnotation {
            label: label.to_string(),
            cx,
            cy,
            w,
            h,
            confidence: Some(confidence),
            source: Source::Machine,
        };
        vec![
            found("person", 0.91, 0.5, 0.5, 0.25, 0.5),
            found("dog \"rex\" <1>", 0.42, 0.1, 0.95, 0.4, 0.3),
            FrameAnnotation::human("caf\u{e9}", 1.0 / 3.0, 2.0 / 3.0, 1.0 / 7.0, 0.123456789),
        ]
    }

    #[test]
    fn the_label_studio_project_config() {
        let labels: Vec<String> =
            ["person", "  ", "a&b <c> \"d\"", "caf\u{e9}"].map(str::to_string).to_vec();
        assert_eq!(label_config_xml(&labels), fixture()["label_config_xml"]);
        assert_eq!(label_config_xml(&[]), fixture()["label_config_xml_empty"]);
    }

    #[test]
    fn a_review_task_carries_the_models_boxes() {
        let frame = AnnotatedFrame {
            image_path: "/data/frames/al_cam_1.jpg".to_string(),
            annotations: boxes(),
            camera_id: "/dev/video0".to_string(),
            timestamp: 1790000000.25,
            labeling_model: "builtin".to_string(),
            ..AnnotatedFrame::default()
        };
        let task = to_label_studio_task(&frame, "data:image/jpeg;base64,AAAA", "builtin");
        assert_eq!(task, fixture()["task"]);
        // Byte for byte, key order included.
        assert_eq!(pyjson::dumps_ascii(&task), fixture()["task_text"]);
        let bare = AnnotatedFrame { image_path: "tailcam-sample:7".to_string(), ..frame };
        let bare = AnnotatedFrame { annotations: Vec::new(), ..bare };
        assert_eq!(to_label_studio_task(&bare, "x", "m"), fixture()["task_without_boxes"]);
    }

    #[test]
    fn completed_reviews_become_boxes() {
        let results = fixture()["ls_result"].as_array().unwrap().clone();
        let expected = fixture()["ls_boxes"].as_array().unwrap().clone();
        let boxes = from_label_studio_result(&results);
        assert_eq!(boxes.len(), expected.len());
        for (found, wanted) in boxes.iter().zip(&expected) {
            assert_eq!(found.label, wanted["label"]);
            assert_eq!(json!([found.cx, found.cy, found.w, found.h]), wanted["box"]);
            assert_eq!((found.confidence, found.source), (None, Source::Human));
        }
    }

    #[test]
    fn training_formats() {
        let classes: Vec<String> = ["caf\u{e9}", "person"].map(str::to_string).to_vec();
        assert_eq!(json!(to_yolo_lines(&boxes(), &classes)), fixture()["yolo_lines"]);
        assert_eq!(to_florence_od_string(&boxes()), fixture()["florence_od"]);
        assert_eq!(to_qwen_json(&boxes(), 1280, 720), fixture()["qwen_json"]);
        assert_eq!(to_qwen_json(&[], 1280, 720), "[]");
    }

    fn as_json(detections: &[Detection]) -> Value {
        detections
            .iter()
            .map(|d| json!([d.label, d.confidence, d.cx, d.cy, d.w, d.h]))
            .collect::<Vec<_>>()
            .into()
    }

    #[test]
    fn what_florence_answers() {
        let od = &fixture()["florence_answer"];
        assert_eq!(as_json(&florence_od_to_detections(od, 640, 480)), fixture()["florence_found"]);
        assert!(florence_od_to_detections(&json!({}), 640, 480).is_empty());
    }

    #[test]
    fn what_qwen_answers() {
        for case in fixture()["qwen_cases"].as_array().unwrap() {
            let answer = case["answer"].as_str().unwrap();
            assert_eq!(
                as_json(&parse_qwen_detections(answer, 640, 480)),
                case["found"],
                "{answer}"
            );
        }
    }

    #[test]
    fn clamping() {
        assert_eq!(clamp01(-0.5), 0.0);
        assert_eq!(clamp01(1.5), 1.0);
        assert_eq!(clamp01(0.25), 0.25);
        assert_eq!(clamp01(f64::NAN), 0.0);
    }
}
