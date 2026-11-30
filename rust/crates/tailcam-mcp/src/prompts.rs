//! MCP prompts: reusable TailCam workflows for clients that expose them.
//!
//! Each prompt returns a single user message that frames a task and points
//! the agent at the right tools/resources. Prompts are static templates with
//! optional arguments interpolated into the text.

use serde_json::{json, Value};

use crate::py;

pub struct Argument {
    pub name: &'static str,
    pub description: &'static str,
    pub required: bool,
}

pub struct Prompt {
    pub name: &'static str,
    pub description: &'static str,
    pub arguments: &'static [Argument],
    /// Text with `{argument}` placeholders.
    pub template: &'static str,
}

pub const PROMPTS: [Prompt; 6] = [
    Prompt {
        name: "tailcam_fleet_triage",
        description: "Guide a fleet health review and safe next actions.",
        arguments: &[],
        template: "Review the TailCam fleet. Start with the `tailcam://fleet` resource and the \
            `summarize_fleet_health` tool, then `find_offline_cameras` and \
            `check_fleet_version_drift`. Report errors first, then warnings. Propose next \
            actions but do NOT change state without explaining the confirm string each \
            action needs.",
    },
    Prompt {
        name: "tailcam_motion_investigation",
        description: "Investigate a motion event and suggest next steps.",
        arguments: &[Argument {
            name: "event_id",
            description: "Motion event id to investigate.",
            required: true,
        }],
        template: "Investigate TailCam motion event #{event_id}. Use `investigate_motion_event`, \
            examine the thumbnail/recording links and the camera's current state, summarize \
            the evidence, and recommend follow-up. Capture a fresh snapshot only if useful.",
    },
    Prompt {
        name: "tailcam_camera_tuning",
        description:
            "Tune a camera's motion, resolution, FPS, transform, and recording for a goal.",
        arguments: &[
            Argument { name: "camera_id", description: "Camera to tune.", required: true },
            Argument {
                name: "goal",
                description: "What the user wants (e.g. 'reduce false motion at night').",
                required: false,
            },
        ],
        template: "Tune TailCam camera {camera_id} for this goal: {goal}. Inspect it with \
            `inspect_camera`, then propose changes via `update_camera_settings` and \
            `set_motion_detection`. Explain trade-offs (bandwidth, storage, false positives) \
            before applying anything.",
    },
    Prompt {
        name: "tailcam_tailscale_debug",
        description: "Diagnose Tailscale Serve, app capabilities, access URLs, and peer discovery.",
        arguments: &[],
        template:
            "Diagnose TailCam's Tailscale integration. Read `tailcam://system` and each node's \
            health, check tailscale_installed/running/served and access URLs, and confirm peer \
            discovery via `list_fleet_nodes`. Explain any unreachable peers and how app \
            capabilities affect remote roles.",
    },
    Prompt {
        name: "tailcam_ai_setup",
        description: "Configure local Ollama/model analysis and explain fleet analyzer choices.",
        arguments: &[],
        template:
            "Help configure TailCam AI analysis. Use `get_ai_status` and `test_ai_connection`, \
            then guide model/base_url choices with `set_ai_config` (confirm=true). Explain \
            when one tailnet host should analyze the whole fleet's events.",
    },
    Prompt {
        name: "tailcam_admin_change_plan",
        description: "Draft a safe change plan before any fleetwide action.",
        arguments: &[Argument {
            name: "goal",
            description: "The administrative goal.",
            required: true,
        }],
        template:
            "Draft a safe TailCam change plan for: {goal}. Use `prepare_fleet_admin_plan` to \
            enumerate target nodes and the exact confirm strings. Present the plan for \
            approval; execute only after the operator confirms scope.",
    },
];

/// The `prompts/list` entries.
pub fn listing() -> Vec<Value> {
    PROMPTS
        .iter()
        .map(|prompt| {
            let arguments: Vec<Value> = prompt
                .arguments
                .iter()
                .map(|argument| {
                    json!({
                        "name": argument.name,
                        "description": argument.description,
                        "required": argument.required,
                    })
                })
                .collect();
            json!({
                "name": prompt.name,
                "description": prompt.description,
                "arguments": arguments,
            })
        })
        .collect()
}

#[derive(Debug, PartialEq)]
pub enum RenderError {
    UnknownPrompt,
    /// `arguments` was given and is not an object.
    Arguments,
}

/// Fill `{name}` placeholders. `None` if the template names an argument that
/// was not supplied.
fn fill(template: &str, values: &[(String, String)]) -> Option<String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let close = rest[open..].find('}')? + open;
        let name = &rest[open + 1..close];
        // Later values win, as a repeated key does in a Python dict.
        let (_, value) = values.iter().rev().find(|(key, _)| key == name)?;
        out.push_str(value);
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    Some(out)
}

/// The `prompts/get` payload.
pub fn render(name: &str, arguments: &Value) -> Result<Value, RenderError> {
    let prompt = PROMPTS.iter().find(|p| p.name == name).ok_or(RenderError::UnknownPrompt)?;
    // Every declared argument defaults to empty text; whatever the caller
    // sent is printed as text and overrides it.
    let mut values: Vec<(String, String)> =
        prompt.arguments.iter().map(|a| (a.name.to_string(), String::new())).collect();
    match arguments {
        Value::Object(given) => {
            values.extend(given.iter().map(|(key, value)| (key.clone(), py::str_of(value))));
        }
        other if py::truthy(other) => return Err(RenderError::Arguments),
        _ => {}
    }
    let text = fill(prompt.template, &values).unwrap_or_else(|| prompt.template.to_string());
    Ok(json!({
        "description": prompt.description,
        "messages": [{"role": "user", "content": {"type": "text", "text": text}}],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(name: &str, arguments: Value) -> String {
        let rendered = render(name, &arguments).unwrap();
        assert_eq!(rendered["messages"][0]["role"], "user");
        assert_eq!(rendered["messages"][0]["content"]["type"], "text");
        rendered["messages"][0]["content"]["text"].as_str().unwrap().to_string()
    }

    #[test]
    fn arguments_are_interpolated_as_text() {
        assert!(text("tailcam_motion_investigation", json!({"event_id": 42}))
            .starts_with("Investigate TailCam motion event #42. Use"));
        assert!(text("tailcam_camera_tuning", json!({"camera_id": "/dev/video0", "goal": null}))
            .starts_with("Tune TailCam camera /dev/video0 for this goal: None. Inspect"));
        // A value is never read as a template itself.
        assert!(text("tailcam_admin_change_plan", json!({"goal": "{camera_id}"}))
            .starts_with("Draft a safe TailCam change plan for: {camera_id}. Use"));
    }

    #[test]
    fn missing_arguments_are_empty_and_extra_ones_are_ignored() {
        assert!(text("tailcam_camera_tuning", json!(null))
            .starts_with("Tune TailCam camera  for this goal: . Inspect"));
        assert!(text("tailcam_fleet_triage", json!({"anything": 1}))
            .starts_with("Review the TailCam fleet."));
        assert!(text("tailcam_motion_investigation", json!([]))
            .starts_with("Investigate TailCam motion event #. Use"));
    }

    #[test]
    fn unknown_prompts_and_unusable_arguments_are_told_apart() {
        assert_eq!(render("nope", &json!({})), Err(RenderError::UnknownPrompt));
        assert_eq!(render("tailcam_fleet_triage", &json!([1])), Err(RenderError::Arguments));
        assert_eq!(render("tailcam_fleet_triage", &json!("x")), Err(RenderError::Arguments));
    }

    #[test]
    fn every_placeholder_is_a_declared_argument() {
        for prompt in &PROMPTS {
            let values: Vec<(String, String)> =
                prompt.arguments.iter().map(|a| (a.name.to_string(), "x".to_string())).collect();
            assert!(fill(prompt.template, &values).is_some(), "{}", prompt.name);
        }
    }
}
