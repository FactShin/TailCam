//! `/api/v2/watch` and `/api/v2/events`: smart alerts and what they learn.
//!
//! New in 2.0. The settings are this node's `[watch]` section. The events
//! are this node's own, each with its insight: whether the local model
//! confirmed it, what it saw, who was there and what they were doing. A
//! dashboard showing a fleet's events asks each node for the insights of
//! the events that node owns.

use serde_json::{json, Map, Value};
use tailcam_core::config::WatchConfig;
use tailcam_store::EventInsight;

use crate::api::{json as reply, ApiError, HandlerResult, Req};
use crate::context::AppContext;
use crate::principal::{self, Role};
use crate::validate::{float, int, text, Fields, Problems};

/// The most events one request may ask the insights of.
const MAX_IDS: usize = 500;

/// A JSON list stored as text, or an empty list if it is not one.
fn list(text: &str) -> Value {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Array(items)) => Value::Array(items),
        _ => json!([]),
    }
}

pub fn insight_json(insight: &EventInsight) -> Value {
    json!({
        "state": insight.state,
        "source": insight.source,
        "objects": list(&insight.objects),
        "people": list(&insight.people),
        "activity": insight.activity,
        "has_evidence": insight.has_evidence,
        "frames_seen": insight.frames_seen,
        "frames_with": insight.frames_with,
        "confirm_ms": insight.confirm_ms,
        "notified": insight.notified_ts.is_some(),
    })
}

/// What looks at frames, in words, and what to do when nothing does.
fn status(ctx: &AppContext, config: &WatchConfig) -> Value {
    let looks = crate::watch::looks_with(ctx);
    // Cameras with a switch of their own that differs from the node's.
    let differing = ctx
        .manager
        .list()
        .iter()
        .filter(|camera| camera.watch.enabled.is_some_and(|own| own != config.enabled))
        .count();
    let cameras =
        |count: usize| if count == 1 { "1 camera".to_string() } else { format!("{count} cameras") };
    let (note, next_step) = if !config.enabled && differing > 0 {
        (
            format!(
                "Smart alerts are off for this node, and on for {} of its own choosing.",
                cameras(differing)
            ),
            "",
        )
    } else if !config.enabled {
        (
            "Smart alerts are off. Motion is labelled from its first frame, as in TailCam 1."
                .to_string(),
            "Switch smart alerts on to have motion confirmed before it raises an alert.",
        )
    } else if looks.is_empty() {
        (
            "Nothing on this node can look at a frame, so no event is judged and every one \
             raises an alert."
                .to_string(),
            "Switch on the built-in detector, point this node at a detection node, or set up \
             a vision model in AI setup.",
        )
    } else {
        let who = match looks.as_str() {
            "builtin" => "the built-in detector",
            "model" => "your trained model",
            "node" => "the detection node",
            "ollama" => "the vision model",
            _ => "the configured analyzer",
        };
        let wanted = if config.classes.is_empty() {
            "anything it can name".to_string()
        } else {
            config.classes.join(", ")
        };
        let slow = !matches!(looks.as_str(), "builtin" | "model" | "node");
        (
            format!(
                "Motion is looked at by {who} for {wanted} before it raises an alert{}.",
                if slow {
                    "; it answers in seconds, so one sighting is taken as enough"
                } else {
                    ""
                }
            ) + &if differing > 0 {
                format!(" {} switched off individually.", cameras(differing))
            } else {
                String::new()
            },
            "",
        )
    };
    json!({
        "looks_with": looks,
        "ready": config.enabled && !looks.is_empty(),
        "note": note,
        "next_step": next_step,
    })
}

fn document(ctx: &AppContext) -> Value {
    let config = ctx.config.read().watch.clone();
    json!({
        "enabled": config.enabled,
        "classes": config.classes,
        "frames_required": config.frames_required,
        "window_seconds": config.window_seconds,
        "min_confidence": config.min_confidence,
        "only_confirmed": config.only_confirmed,
        "recognize": config.recognize,
        "match_threshold": config.match_threshold,
        "keep_unknown_days": config.keep_unknown_days,
        "describe": config.describe,
        "follow_up": config.follow_up,
        "push": {
            "server": config.push.server,
            "topic": config.push.topic,
            // The token is a secret: only whether one is set is told.
            "token_set": !config.push.token.is_empty(),
            "link_base": config.push.link_base,
        },
        "status": status(ctx, &config),
    })
}

/// `GET /api/v2/watch`
pub fn get(ctx: &AppContext, _req: &Req) -> HandlerResult {
    Ok(reply(&document(ctx)))
}

/// `PATCH /api/v2/watch`: change any of the settings; what is left out stays.
pub fn update(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Admin)?;
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    body.forbid_extra(&[
        "enabled",
        "classes",
        "frames_required",
        "window_seconds",
        "min_confidence",
        "only_confirmed",
        "recognize",
        "match_threshold",
        "keep_unknown_days",
        "describe",
        "follow_up",
        "push",
    ]);
    let enabled = body.opt_bool("enabled");
    let classes = body.str_list("classes", false);
    let frames_required = body.opt_int("frames_required", int().ge(1).le(8));
    let window_seconds = body.opt_float("window_seconds", float().ge(0.2).le(30.0));
    let min_confidence = body.opt_float("min_confidence", float().ge(0.05).le(0.99));
    let only_confirmed = body.opt_bool("only_confirmed");
    let recognize = body.opt_bool("recognize");
    let match_threshold = body.opt_float("match_threshold", float().ge(0.1).le(0.9));
    let keep_unknown_days = body.opt_int("keep_unknown_days", int().ge(0).le(365));
    let describe = body.opt_bool("describe");
    let follow_up = body.opt_bool("follow_up");
    let (mut server, mut topic, mut token, mut link_base) = (None, None, None, None);
    if let Some(push) = body.opt_object("push") {
        push.forbid_extra(&["server", "topic", "token", "link_base"]);
        // Addresses are http or https, or empty for "none".
        let address = || text().max(300).pattern(r"^(https?://\S+)?$");
        server = push.opt_str("server", address());
        topic = push.opt_str("topic", text().max(64).pattern(r"^[A-Za-z0-9_-]*$"));
        token = push.opt_str("token", text().max(300));
        link_base = push.opt_str("link_base", address());
    }
    problems.finish()?;

    let switched_on = {
        let mut config = ctx.config.write();
        let before = config.watch.enabled;
        macro_rules! set {
            ($($target:expr => $value:expr),* $(,)?) => {$(
                if let Some(value) = $value {
                    $target = value;
                }
            )*};
        }
        set!(
            config.watch.enabled => enabled,
            config.watch.frames_required => frames_required,
            config.watch.window_seconds => window_seconds,
            config.watch.min_confidence => min_confidence,
            config.watch.only_confirmed => only_confirmed,
            config.watch.recognize => recognize,
            config.watch.match_threshold => match_threshold,
            config.watch.keep_unknown_days => keep_unknown_days,
            config.watch.describe => describe,
            config.watch.follow_up => follow_up,
            config.watch.push.token => token,
        );
        if let Some(classes) = classes {
            let mut cleaned: Vec<String> = Vec::new();
            for class in classes {
                let class = class.trim().to_lowercase();
                if !class.is_empty() && !cleaned.contains(&class) {
                    cleaned.push(class);
                }
            }
            config.watch.classes = cleaned;
        }
        if let Some(server) = server {
            config.watch.push.server = server.trim_end_matches('/').to_string();
        }
        if let Some(topic) = topic {
            config.watch.push.topic = topic;
        }
        if let Some(link_base) = link_base {
            config.watch.push.link_base = link_base.trim_end_matches('/').to_string();
        }
        config.save().map_err(ApiError::internal)?;
        config.watch.enabled && !before
    };
    if switched_on {
        // Have the detector ready before the first event needs it.
        let local = {
            let config = ctx.config.read();
            config.detection.enabled && config.detection.node.trim().is_empty()
        };
        if local && ctx.has_role("analysis") {
            ctx.ai.detector.ensure_ready();
        }
    }
    get(ctx, req)
}

/// `GET /api/v2/events`: this node's motion events, newest first, each with
/// its insight (or null where there is none: smart alerts were off, or the
/// event is older than them).
pub fn events(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let query = Fields::query(req, &problems);
    let camera_id = query.opt_str("camera_id", text());
    let limit = query.int_or("limit", 50, int().ge(1).le(500));
    let offset = query.int_or("offset", 0, int().ge(0));
    problems.finish()?;
    let records = ctx.store.list_motion_events(
        camera_id.as_deref().filter(|id| !id.is_empty()),
        limit,
        offset,
    )?;
    let ids: Vec<i64> = records.iter().map(|record| record.id).collect();
    let insights = ctx.store.event_insights(&ids)?;
    let items: Vec<Value> = records
        .into_iter()
        .map(|record| {
            let insight = insights.get(&record.id).map_or(Value::Null, insight_json);
            let mut item = serde_json::to_value(crate::routes::media::event_info(ctx, record))
                .unwrap_or_else(|_| json!({}));
            if let Value::Object(map) = &mut item {
                map.insert("insight".to_string(), insight);
            }
            item
        })
        .collect();
    Ok(reply(&items))
}

/// `GET /api/v2/events/insights?ids=1,2,3`: the insights of some of this
/// node's events, by id. Events without one are left out.
pub fn insights(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let query = Fields::query(req, &problems);
    let ids = query.req_str("ids", text().max(8000).pattern(r"^[0-9]+(,[0-9]+)*$"));
    problems.finish()?;
    let ids: Vec<i64> = ids.split(',').filter_map(|id| id.parse().ok()).take(MAX_IDS).collect();
    let mut found = Map::new();
    for (id, insight) in ctx.store.event_insights(&ids)? {
        found.insert(id.to_string(), insight_json(&insight));
    }
    Ok(reply(&Value::Object(found)))
}

/// The bytes of an event's evidence picture, when this node holds them.
fn evidence_bytes(ctx: &AppContext, insight: &EventInsight) -> Option<Vec<u8>> {
    if !insight.evidence_path.is_empty() {
        return std::fs::read(&insight.evidence_path).ok();
    }
    let service = &ctx.storage_service;
    let artifact = service
        .catalog
        .resolve_alias("motion", &insight.event_id.to_string(), "evidence")
        .ok()
        .flatten()?;
    std::fs::read(service.resolve(&artifact.artifact_id).ok()?).ok()
}

/// `POST /api/v2/events/{event_id}/describe`: ask the vision model again what
/// is happening in an event, from its evidence picture. For trying another
/// model on something that really happened.
pub fn describe(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Operator)?;
    let problems = Problems::new();
    let id = Fields::path(req, &problems).req_int("event_id", int());
    problems.finish()?;
    let missing = || ApiError::not_found("event not found");
    let event = ctx.store.get_motion_event(id)?.ok_or_else(missing)?;
    let insight = ctx.store.get_event_insight(id)?.ok_or_else(missing)?;
    if !ctx.ai.describer.available() {
        return Err(ApiError::conflict(
            "No vision model is set up on this node. Set one up in AI setup first.",
        ));
    }
    let picture = evidence_bytes(ctx, &insight)
        .and_then(|bytes| tailcam_imaging::jpeg::decode(&bytes).ok())
        .ok_or_else(|| ApiError::conflict("This node does not hold the event's picture."))?;
    let activity = ctx.ai.describer.describe(&[std::sync::Arc::new(picture)]).ok_or_else(|| {
        ApiError::new(
            http::StatusCode::BAD_GATEWAY,
            "The vision model gave no usable answer. A larger model usually does better.",
        )
    })?;
    ctx.store.set_event_activity(id, &activity)?;
    // The description 1.x reads follows, headed by whoever was recognised.
    let names: Vec<String> = list(&insight.people)
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|person| person.get("name").and_then(Value::as_str))
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect();
    let told = match names.as_slice() {
        [] => activity.clone(),
        names => format!("{} — {activity}", names.join(" & ")),
    };
    if let Some(label) = &event.label {
        ctx.store.set_event_analysis(id, label, Some(&told), event.confidence)?;
    }
    Ok(reply(&json!({ "activity": activity, "description": told })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_insight_reads_as_json_with_its_lists_as_lists() {
        let insight = EventInsight {
            event_id: 4,
            state: "confirmed".to_string(),
            source: "builtin".to_string(),
            objects: r#"[{"label":"person","confidence":0.9}]"#.to_string(),
            people: "not a list".to_string(),
            activity: "walking down the hallway".to_string(),
            frames_seen: 3,
            frames_with: 2,
            confirm_ms: 410,
            notified_ts: Some(5.0),
            ..EventInsight::default()
        };
        assert_eq!(
            insight_json(&insight),
            json!({
                "state": "confirmed",
                "source": "builtin",
                "objects": [{"label": "person", "confidence": 0.9}],
                // Damaged text reads as nobody, never as an error.
                "people": [],
                "activity": "walking down the hallway",
                "has_evidence": false,
                "frames_seen": 3,
                "frames_with": 2,
                "confirm_ms": 410,
                "notified": true,
            })
        );
    }
}
