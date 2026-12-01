//! Smart alerts: look at a motion event properly before saying what it is.
//!
//! New in 2.0, and off unless `[watch]` switches it on. 1.x labels the first
//! frame of a motion event, which is usually the worst one: whatever moved is
//! only half in view. Here the local model is shown several frames, one after
//! another, until it has seen something worth an alert in enough of them or
//! the time is up. The best of those frames becomes the event's picture, and
//! the alert says whether the event was confirmed.
//!
//! Everything here runs on the event's own thread. Detection never waits for
//! it, and a failure costs only the label or the picture.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tailcam_ai::{DetectOptions, Detection};
use tailcam_capture::{Frame, FrameConsumer};
use tailcam_core::config::WatchConfig;
use tailcam_imaging::StreamTransform;
use tailcam_notify::MotionEventData;
use tailcam_store::EventInsight;

use crate::ai::analysis_pixels;
use crate::context::AppContext;
use crate::people::Recognised;
use crate::routes::v2::detection_settings;

/// The most frames one event is looked at through.
const MAX_FRAMES: u32 = 8;
/// Frames are looked at no closer together than this, so the looks span a
/// moment of movement even when the model is very fast.
const MIN_GAP: Duration = Duration::from_millis(120);
/// How many frames the vision model is shown to say what is happening,
/// and how far apart they are taken.
const STORY_FRAMES: usize = 4;
const STORY_GAP: Duration = Duration::from_millis(700);
/// The widest picture attached to an alert.
const ALERT_WIDTH: u32 = 1280;
const ALERT_QUALITY: u8 = 85;

/// What settles an event, read once when it starts.
#[derive(Debug, Clone, PartialEq)]
pub struct Rules {
    /// Lower-case labels worth an alert; empty means any.
    pub classes: Vec<String>,
    pub frames_required: u32,
    pub window: Duration,
    pub min_confidence: f64,
}

impl Rules {
    pub fn from_config(config: &WatchConfig) -> Self {
        Self::watching(config, &config.classes)
    }

    /// The node's rules, watching for `classes`: a camera's own list.
    pub fn watching(config: &WatchConfig, classes: &[String]) -> Self {
        Self {
            classes: classes
                .iter()
                .map(|class| class.trim().to_lowercase())
                .filter(|class| !class.is_empty())
                .collect(),
            frames_required: config.frames_required.clamp(1, i64::from(MAX_FRAMES)) as u32,
            window: Duration::try_from_secs_f64(config.window_seconds.clamp(0.0, 30.0))
                .unwrap_or(Duration::from_secs(2)),
            min_confidence: config.min_confidence.clamp(0.0, 1.0),
        }
    }

    fn watched(&self, found: Vec<Detection>) -> Vec<Detection> {
        found
            .into_iter()
            .filter(|d| d.confidence >= self.min_confidence)
            .filter(|d| {
                self.classes.is_empty()
                    || self.classes.iter().any(|class| class.eq_ignore_ascii_case(&d.label))
            })
            .collect()
    }
}

/// Whatever looks at frames: the detector in production, a script in tests.
pub trait Looker {
    /// What is in the frame, which may be nothing. `None` when nothing on
    /// this node can look at a frame at all.
    fn look(&self, frame: &Frame) -> Option<Vec<Detection>>;

    /// A looker that takes seconds per frame (a vision model asked for a
    /// label) is believed after one sighting and asked at most twice.
    fn slow(&self) -> bool {
        false
    }
}

/// A frame in which something watched was seen.
#[derive(Clone)]
pub struct Sighting {
    pub frame: Arc<Frame>,
    /// The watched things in it, most confident first.
    pub found: Vec<Detection>,
    score: f64,
}

pub struct Verdict {
    /// `None` when nothing could look: the event was not judged at all.
    pub confirmed: Option<bool>,
    pub frames_seen: u32,
    pub frames_with: u32,
    pub best: Option<Sighting>,
    pub elapsed: Duration,
}

/// How good a frame is as the event's picture: sure of what it shows, and
/// showing it large.
fn score(found: &[Detection]) -> f64 {
    found.iter().map(|d| d.confidence * (d.w * d.h).max(0.0).sqrt()).fold(0.0, f64::max)
}

/// Look at `first`, then at newer frames from `next`, until the rules are
/// met or the window closes. `next` waits up to the given time for a frame
/// newer than the last and answers `None` when there is none.
pub fn confirm(
    first: Arc<Frame>,
    mut next: impl FnMut(Duration) -> Option<Arc<Frame>>,
    looker: &dyn Looker,
    rules: &Rules,
) -> Verdict {
    let started = Instant::now();
    let deadline = started + rules.window;
    let (needed, most) = if looker.slow() { (1, 2) } else { (rules.frames_required, MAX_FRAMES) };
    let (mut seen, mut with) = (0u32, 0u32);
    let mut best: Option<Sighting> = None;
    let mut frame = Some(first);
    while let Some(current) = frame.take() {
        let looked_at = Instant::now();
        let Some(found) = looker.look(&current) else {
            if seen == 0 {
                // Nothing here can look at a frame. Not a "no": unjudged.
                return Verdict {
                    confirmed: None,
                    frames_seen: 0,
                    frames_with: 0,
                    best: None,
                    elapsed: started.elapsed(),
                };
            }
            break;
        };
        seen += 1;
        let mut watched = rules.watched(found);
        if !watched.is_empty() {
            with += 1;
            watched.sort_by(|a, b| b.confidence.total_cmp(&a.confidence));
            let score = score(&watched);
            if best.as_ref().is_none_or(|kept| score > kept.score) {
                best = Some(Sighting { frame: current, found: watched, score });
            }
        }
        if with >= needed || seen >= most {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let gap = MIN_GAP.saturating_sub(now - looked_at);
        if !gap.is_zero() {
            std::thread::sleep(gap.min(deadline - now));
        }
        frame = next(deadline.saturating_duration_since(Instant::now()));
    }
    Verdict {
        confirmed: Some(with >= needed),
        frames_seen: seen,
        frames_with: with,
        best,
        elapsed: started.elapsed(),
    }
}

/// The detector or, where a node has no source of boxes, whatever labels
/// frames (a vision model). Which of the two is decided by the first look.
struct NodeLooker<'a> {
    ctx: &'a AppContext,
    confidence: Option<f64>,
    classes: Option<Vec<String>>,
    labels_only: bool,
}

impl Looker for NodeLooker<'_> {
    fn look(&self, frame: &Frame) -> Option<Vec<Detection>> {
        let image = analysis_pixels(frame)?;
        let inference = &self.ctx.ai.inference;
        if !self.labels_only {
            let options =
                DetectOptions { confidence: self.confidence, classes: self.classes.as_deref() };
            return inference.detect_with(&image, &options);
        }
        // A label covers the whole frame: there is no box to report.
        let answer = inference.analyze(&image)?;
        Some(if answer.label.is_empty() || answer.label == "nothing" {
            Vec::new()
        } else {
            vec![Detection {
                label: answer.label,
                confidence: answer.confidence,
                cx: 0.5,
                cy: 0.5,
                w: 1.0,
                h: 1.0,
            }]
        })
    }

    fn slow(&self) -> bool {
        self.labels_only
    }
}

/// What looks at frames on this node right now, by name: `model`, `node`,
/// `builtin`, the labelling pipeline's own name, or nothing.
pub fn looks_with(ctx: &AppContext) -> String {
    let inference = &ctx.ai.inference;
    let boxes = inference.box_source();
    if !boxes.is_empty() {
        return boxes.to_string();
    }
    if inference.enabled() {
        let mode = inference.describe().mode;
        if mode != "off" {
            return mode.to_string();
        }
    }
    String::new()
}

fn percent(value: f64) -> String {
    format!("{}%", (value * 100.0).round() as i64)
}

/// The label, description and confidence 1.x's columns get, so that 1.x
/// hubs, the MCP tools and Home Assistant read something they understand.
fn summary(verdict: &Verdict) -> Option<(String, String, f64)> {
    match (&verdict.confirmed, &verdict.best) {
        (None, _) => None,
        (Some(_), Some(sighting)) => {
            let top = &sighting.found[0];
            let mut others: Vec<&str> = sighting
                .found
                .iter()
                .map(|d| d.label.as_str())
                .filter(|label| *label != top.label)
                .collect();
            others.sort_unstable();
            others.dedup();
            let extra = if others.is_empty() {
                String::new()
            } else {
                format!(" (+ {})", others.join(", "))
            };
            Some((
                top.label.clone(),
                format!("{} ({}){extra}", top.label, percent(top.confidence)),
                top.confidence,
            ))
        }
        // Looked, and saw nothing worth naming.
        (Some(_), None) => Some(("nothing".to_string(), "no objects".to_string(), 0.0)),
    }
}

fn objects(sighting: Option<&Sighting>) -> Value {
    let found = sighting.map(|sighting| sighting.found.as_slice()).unwrap_or_default();
    Value::Array(
        found
            .iter()
            .map(|d| {
                json!({
                    "label": d.label,
                    "confidence": (d.confidence * 1000.0).round() / 1000.0,
                    "cx": d.cx, "cy": d.cy, "w": d.w, "h": d.h,
                })
            })
            .collect(),
    )
}

/// The picture an alert carries: the frame as the camera sent it when that
/// is a JPEG of a sensible size, else re-encoded no wider than the limit.
fn alert_picture(frame: &Frame) -> Option<Arc<Vec<u8>>> {
    let view = StreamTransform {
        max_width: if frame.width > ALERT_WIDTH { ALERT_WIDTH } else { 0 },
        ..StreamTransform::default()
    };
    frame.jpeg(&view, ALERT_QUALITY, true).map(|bytes| Arc::new(bytes.to_vec()))
}

/// Where a tap on an alert leads: the events page of this node's dashboard,
/// at the address set for links or, with none set, the one the node is
/// reached at. Worked out only when the phone push is set up, which is the
/// channel that links.
fn event_link(ctx: &AppContext) -> Option<String> {
    let push = ctx.config.read().watch.push.clone();
    if push.topic.trim().is_empty() {
        return None;
    }
    let base = match push.link_base.trim().trim_end_matches('/') {
        "" => ctx.access_url(),
        base => base.to_string(),
    };
    let base = base.trim_end_matches('/');
    (!base.is_empty()).then(|| format!("{base}/events"))
}

fn shows_a_person(sighting: &Sighting) -> bool {
    sighting.found.iter().any(|d| d.label.eq_ignore_ascii_case("person"))
}

/// Say whose faces are in a sighting: with this node's own face models, or
/// through the node that does the analysis for this one. `None` when
/// neither can look right now.
fn recognise(
    ctx: &AppContext,
    camera_id: &str,
    event_id: i64,
    sighting: &Sighting,
) -> Option<Recognised> {
    if ctx.ai.faces.enabled() {
        let image = sighting.frame.rgb()?;
        let seen = crate::people::look(ctx, &image, &sighting.found)?;
        return Some(crate::people::of_event(ctx, camera_id, event_id, &seen));
    }
    // The frame as it is: faces need the detail.
    let remote = ctx.remote_detector()?;
    let jpeg = sighting.frame.jpeg(&StreamTransform::default(), 90, true)?;
    let answer = remote.recognize(&jpeg, camera_id)?;
    if answer.get("ready").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let mut who = Recognised::default();
    let mut people = Vec::new();
    for face in answer.get("faces").and_then(Value::as_array).into_iter().flatten() {
        match face.get("name").and_then(Value::as_str) {
            Some(name) if !who.names.iter().any(|known| known == name) => {
                who.names.push(name.to_string());
                people.push(json!({
                    "person_id": face.get("person_id"),
                    "name": name,
                    "similarity": face.get("similarity"),
                    "face_id": null,
                }));
            }
            Some(_) => {}
            None => {
                who.stranger = true;
                people.push(json!({
                    "person_id": null, "name": "", "similarity": 0.0, "face_id": null,
                }));
            }
        }
    }
    who.people = Value::Array(people);
    Some(who)
}

/// Settle one motion event: confirm it, record what was concluded, give it
/// its picture and raise the alert. `thumbnail` saves a frame as the
/// event's thumbnail the way this node keeps thumbnails; `evidence` keeps
/// the full picture, answering with its path (empty when unified storage
/// holds it) or `None` when this node keeps nothing.
pub fn settle(
    ctx: &AppContext,
    camera_id: &str,
    event_id: i64,
    first: Arc<Frame>,
    thumbnail: impl FnOnce(&Frame) -> Option<std::path::PathBuf>,
    evidence: impl FnOnce(&[u8]) -> Option<String>,
) {
    let config = ctx.config.read().watch.clone();
    let camera = ctx.manager.get(camera_id);
    // What is worth an alert is the camera's own list where it has one.
    let rules = match camera.as_ref().and_then(|camera| camera.watch.classes.as_ref()) {
        Some(classes) => Rules::watching(&config, classes),
        None => Rules::from_config(&config),
    };
    let (confidence, classes) = match &camera {
        Some(camera) => {
            let settings = detection_settings(ctx, camera);
            (Some(settings.confidence), Some(settings.classes))
        }
        None => (None, None),
    };
    let source = looks_with(ctx);
    let looker = NodeLooker {
        ctx,
        confidence,
        // The camera's own class list narrows boxes for its overlay; what is
        // worth an alert is the watch list's business.
        classes: classes.filter(|_| false),
        labels_only: ctx.ai.inference.box_source().is_empty(),
    };
    let mut consumer = ctx.manager.get_buffer(camera_id).map(FrameConsumer::new);
    let verdict = {
        let next = |wait: Duration| consumer.as_mut()?.next_frame(wait);
        confirm(first.clone(), next, &looker, &rules)
    };

    let shown = verdict.best.as_ref().map_or(&first, |sighting| &sighting.frame);
    let thumbnail = thumbnail(shown);
    let picture = alert_picture(shown);
    // Only an event that was judged has a best frame worth keeping whole.
    let kept = match (&picture, verdict.confirmed) {
        (Some(jpeg), Some(_)) => evidence(jpeg),
        _ => None,
    };
    let mut labelled = summary(&verdict);
    // Who: the faces in the best frame, against the people enrolled.
    let recognised = match &verdict.best {
        Some(sighting) if config.recognize && shows_a_person(sighting) => {
            recognise(ctx, camera_id, event_id, sighting)
        }
        _ => None,
    };
    if let (Some(who), Some((_, description, _))) = (&recognised, &mut labelled) {
        if !who.names.is_empty() {
            *description = format!("{} — {description}", who.names.join(" & "));
        }
    }
    if let Some((label, description, confidence)) = &labelled {
        let saved =
            ctx.store.set_event_analysis(event_id, label, Some(description), Some(*confidence));
        if let Err(error) = saved {
            tracing::debug!("event label failed: {error}");
        }
    }
    let state = match verdict.confirmed {
        Some(true) => "confirmed",
        Some(false) => "unconfirmed",
        None => "unjudged",
    };
    let insight = EventInsight {
        event_id,
        state: state.to_string(),
        source,
        objects: objects(verdict.best.as_ref()).to_string(),
        frames_seen: i64::from(verdict.frames_seen),
        frames_with: i64::from(verdict.frames_with),
        confirm_ms: verdict.elapsed.as_millis().min(i64::MAX as u128) as i64,
        people: recognised.as_ref().map_or_else(|| "[]".to_string(), |who| who.people.to_string()),
        activity: String::new(),
        has_evidence: kept.is_some(),
        evidence_path: kept.unwrap_or_default(),
        notified_ts: None,
        updated_ts: tailcam_store::now(),
    };
    if let Err(error) = ctx.store.save_event_insight(&insight) {
        tracing::debug!("event insight failed: {error}");
    }
    let mut alert = MotionEventData {
        camera_id: camera_id.to_string(),
        label: labelled.as_ref().map(|(label, _, _)| label.clone()),
        confidence: labelled.as_ref().map(|(_, _, confidence)| *confidence),
        description: labelled.as_ref().map(|(_, description, _)| description.clone()),
        event_id: Some(event_id),
        image_path: thumbnail,
        image: picture,
        confirmed: verdict.confirmed,
        link: event_link(ctx),
        people: recognised.as_ref().map(|who| who.names.clone()).unwrap_or_default(),
        stranger: recognised.as_ref().is_some_and(|who| who.stranger),
        ..MotionEventData::default()
    };
    let sent = ctx.alerts.motion(&alert);
    if sent {
        let _ = ctx.store.set_event_notified(event_id, tailcam_store::now());
    }

    // What: a sentence from the vision model about a few seconds of the
    // event. It comes after the alert, which must not wait for a model
    // that answers in seconds.
    if !config.describe || verdict.confirmed != Some(true) {
        return;
    }
    let Some(sighting) = &verdict.best else { return };
    let mut frames = vec![sighting.frame.clone()];
    for _ in 1..STORY_FRAMES {
        std::thread::sleep(STORY_GAP);
        match consumer.as_mut().and_then(|frames| frames.next_frame(STORY_GAP)) {
            Some(frame) => frames.push(frame),
            None => break,
        }
    }
    let pictures: Vec<_> = frames.iter().filter_map(|frame| analysis_pixels(frame)).collect();
    let Some(activity) = ctx.ai.describer.describe(&pictures) else { return };
    let _ = ctx.store.set_event_activity(event_id, &activity);
    if let Some((label, _, confidence)) = &labelled {
        // 1.x's description becomes the sentence, headed by who it is.
        let told = match alert.people.as_slice() {
            [] => activity.clone(),
            names => format!("{} — {activity}", names.join(" & ")),
        };
        let _ = ctx.store.set_event_analysis(event_id, label, Some(&told), Some(*confidence));
    }
    if sent && config.follow_up {
        alert.activity = Some(activity);
        ctx.alerts.follow_up(&alert);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use tailcam_capture::{FrameBuffer, Pixels};
    use tailcam_imaging::{CameraTransform, RgbImage};

    use super::*;

    /// Answers each look from a script; `None` entries mean "cannot look".
    struct Script {
        answers: RefCell<Vec<Option<Vec<Detection>>>>,
        looks: Cell<u32>,
        slow: bool,
    }

    impl Script {
        fn new(answers: Vec<Option<Vec<Detection>>>) -> Self {
            let mut answers = answers;
            answers.reverse();
            Self { answers: RefCell::new(answers), looks: Cell::new(0), slow: false }
        }
    }

    impl Looker for Script {
        fn look(&self, _frame: &Frame) -> Option<Vec<Detection>> {
            self.looks.set(self.looks.get() + 1);
            self.answers.borrow_mut().pop().unwrap_or(Some(Vec::new()))
        }

        fn slow(&self) -> bool {
            self.slow
        }
    }

    fn seen(label: &str, confidence: f64, size: f64) -> Detection {
        Detection { label: label.to_string(), confidence, cx: 0.5, cy: 0.5, w: size, h: size }
    }

    fn frames() -> (Arc<Frame>, impl FnMut(Duration) -> Option<Arc<Frame>>) {
        let buffer = FrameBuffer::new();
        let publish = move || {
            buffer.publish(Pixels::Rgb(Arc::new(RgbImage::new(64, 48))), CameraTransform::default())
        };
        let first = publish().unwrap();
        (first, move |_wait| publish())
    }

    fn rules() -> Rules {
        Rules {
            classes: vec!["person".to_string()],
            frames_required: 2,
            window: Duration::from_secs(5),
            min_confidence: 0.5,
        }
    }

    #[test]
    fn two_sightings_confirm_and_looking_stops_there() {
        let looker = Script::new(vec![
            Some(vec![]),
            Some(vec![seen("person", 0.7, 0.2)]),
            Some(vec![seen("person", 0.9, 0.4), seen("dog", 0.8, 0.3)]),
            Some(vec![seen("person", 0.99, 0.9)]),
        ]);
        let (first, next) = frames();
        let verdict = confirm(first, next, &looker, &rules());
        assert_eq!(verdict.confirmed, Some(true));
        assert_eq!((verdict.frames_seen, verdict.frames_with), (3, 2));
        // The fourth frame was never needed.
        assert_eq!(looker.looks.get(), 3);
        // The better frame is kept, and only what is watched is listed.
        let best = verdict.best.unwrap();
        assert_eq!(best.frame.seq, 2);
        assert_eq!(best.found.len(), 1);
        assert_eq!((best.found[0].label.as_str(), best.found[0].confidence), ("person", 0.9));
    }

    #[test]
    fn one_glimpse_is_not_enough_and_low_confidence_does_not_count() {
        let looker = Script::new(vec![
            Some(vec![seen("person", 0.8, 0.3)]),
            Some(vec![seen("person", 0.3, 0.5)]),
            Some(vec![seen("cat", 0.95, 0.5)]),
        ]);
        let (first, next) = frames();
        let verdict = confirm(first, next, &looker, &rules());
        assert_eq!(verdict.confirmed, Some(false));
        assert_eq!((verdict.frames_seen, verdict.frames_with), (MAX_FRAMES, 1));
        // The glimpse is still the event's best picture.
        assert_eq!(verdict.best.unwrap().frame.seq, 0);
    }

    #[test]
    fn the_window_ends_the_looking() {
        let looker = Script::new(vec![]);
        let (first, next) = frames();
        let brief = Rules { window: Duration::from_millis(250), ..rules() };
        let started = Instant::now();
        let verdict = confirm(first, next, &looker, &brief);
        assert_eq!(verdict.confirmed, Some(false));
        assert!(verdict.best.is_none());
        assert!((2..MAX_FRAMES).contains(&verdict.frames_seen), "{}", verdict.frames_seen);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn no_newer_frame_ends_the_looking() {
        let looker = Script::new(vec![Some(vec![seen("person", 0.9, 0.3)])]);
        let (first, _) = frames();
        let verdict = confirm(first, |_| None, &looker, &rules());
        assert_eq!(verdict.confirmed, Some(false));
        assert_eq!((verdict.frames_seen, verdict.frames_with), (1, 1));
    }

    #[test]
    fn nothing_to_look_with_is_unjudged_not_a_no() {
        let looker = Script::new(vec![None]);
        let (first, next) = frames();
        let verdict = confirm(first, next, &looker, &rules());
        assert_eq!(verdict.confirmed, None);
        assert_eq!(verdict.frames_seen, 0);
        assert!(summary(&verdict).is_none());
    }

    #[test]
    fn a_slow_looker_is_believed_once_and_asked_at_most_twice() {
        let mut looker = Script::new(vec![Some(vec![]), Some(vec![]), Some(vec![])]);
        looker.slow = true;
        let (first, next) = frames();
        let verdict = confirm(first, next, &looker, &rules());
        assert_eq!(verdict.confirmed, Some(false));
        assert_eq!(looker.looks.get(), 2);

        let mut looker = Script::new(vec![Some(vec![seen("person", 0.8, 1.0)])]);
        looker.slow = true;
        let (first, next) = frames();
        let verdict = confirm(first, next, &looker, &rules());
        assert_eq!(verdict.confirmed, Some(true));
        assert_eq!(looker.looks.get(), 1);
    }

    #[test]
    fn any_class_counts_when_none_is_named() {
        let looker =
            Script::new(vec![Some(vec![seen("cat", 0.9, 0.2)]), Some(vec![seen("Cat", 0.8, 0.2)])]);
        let (first, next) = frames();
        let anything = Rules { classes: Vec::new(), ..rules() };
        assert_eq!(confirm(first, next, &looker, &anything).confirmed, Some(true));
    }

    #[test]
    fn the_columns_1x_reads_are_filled_as_it_would_fill_them() {
        let looker = Script::new(vec![
            Some(vec![seen("person", 0.874, 0.4), seen("person", 0.6, 0.1)]),
            Some(vec![seen("person", 0.7, 0.2)]),
        ]);
        let (first, next) = frames();
        let verdict = confirm(first, next, &looker, &rules());
        assert_eq!(
            summary(&verdict),
            Some(("person".to_string(), "person (87%)".to_string(), 0.874))
        );
        let listed = objects(verdict.best.as_ref());
        assert_eq!(listed[0]["label"], "person");
        assert_eq!(listed[0]["confidence"], 0.874);
        assert_eq!(listed.as_array().unwrap().len(), 2);

        // Looked and found nothing: 1.x's own words for that.
        let looker = Script::new(vec![]);
        let (first, _) = frames();
        let verdict = confirm(first, |_| None, &looker, &rules());
        assert_eq!(summary(&verdict), Some(("nothing".to_string(), "no objects".to_string(), 0.0)));
        assert_eq!(objects(None), json!([]));
    }

    #[test]
    fn rules_are_read_from_the_settings_with_sane_bounds() {
        let config = WatchConfig {
            classes: vec![" Person ".to_string(), String::new(), "DOG".to_string()],
            frames_required: 99,
            window_seconds: -3.0,
            min_confidence: 7.0,
            ..WatchConfig::default()
        };
        let rules = Rules::from_config(&config);
        assert_eq!(rules.classes, ["person", "dog"]);
        assert_eq!(rules.frames_required, MAX_FRAMES);
        assert_eq!(rules.window, Duration::ZERO);
        assert_eq!(rules.min_confidence, 1.0);
        assert_eq!(Rules::from_config(&WatchConfig::default()).frames_required, 2);
    }
}
