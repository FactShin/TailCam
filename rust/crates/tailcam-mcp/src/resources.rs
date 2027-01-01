//! MCP resources: side-effect-free, context-optimized views of TailCam state.
//!
//! Static resources (`tailcam://system`, `tailcam://fleet` …) plus three
//! templated ones for per-node and per-camera detail. `resources/read`
//! returns a single `application/json` text block per URI so agents can pull
//! context cheaply without invoking tools.
//!
//! As in 1.x, reading a resource asks for no role; only the audit resource
//! checks for one.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};
use tailcam_core::pyjson;

use crate::errors::{self, McpError};
use crate::py::NULL;
use crate::toolctx::{principal_rank, Role, ToolContext};

const MIME: &str = "application/json";

pub struct Resource {
    pub uri: &'static str,
    pub name: &'static str,
    pub description: &'static str,
}

pub struct ResourceTemplate {
    pub uri_template: &'static str,
    pub name: &'static str,
    pub description: &'static str,
}

const fn resource(uri: &'static str, name: &'static str, description: &'static str) -> Resource {
    Resource { uri, name, description }
}

pub const STATIC: [Resource; 7] = [
    resource("tailcam://system", "System", "Local node version, host, Tailscale state, media."),
    resource("tailcam://fleet", "Fleet", "Local + peer nodes with status, versions, cameras."),
    resource("tailcam://cameras", "Cameras", "Aggregated camera list across the fleet."),
    resource("tailcam://events/recent", "Recent events", "Recent motion events with labels."),
    resource("tailcam://media/recent", "Recent media", "Recent snapshots and recordings."),
    resource("tailcam://audit/recent", "Recent audit", "Recent audit events (admin only)."),
    resource("tailcam://ai/status", "AI status", "Ollama/model/training/collection status."),
];

pub const TEMPLATES: [ResourceTemplate; 3] = [
    ResourceTemplate {
        uri_template: "tailcam://nodes/{node_key}/health",
        name: "Node health",
        description: "v1 health for a node.",
    },
    ResourceTemplate {
        uri_template: "tailcam://nodes/{node_key}/capabilities",
        name: "Node capabilities",
        description: "v1 capabilities and caller principal for a node.",
    },
    ResourceTemplate {
        uri_template: "tailcam://cameras/{camera_id}",
        name: "Camera",
        description: "One camera's full state.",
    },
];

/// The `resources/list` entries.
pub fn listing() -> Vec<Value> {
    STATIC
        .iter()
        .map(|r| json!({"uri": r.uri, "name": r.name, "description": r.description, "mimeType": MIME}))
        .collect()
}

/// The `resources/templates/list` entries.
pub fn template_listing() -> Vec<Value> {
    TEMPLATES
        .iter()
        .map(|t| {
            json!({
                "uriTemplate": t.uri_template,
                "name": t.name,
                "description": t.description,
                "mimeType": MIME,
            })
        })
        .collect()
}

/// The part of a templated URI a pattern captures, if the URI fits it.
///
/// The patterns end in `\n?$` because Python's `$` also matches before one
/// final newline, and these are the Python patterns.
fn captured<'a>(
    cell: &'static OnceLock<Option<Regex>>,
    pattern: &'static str,
    uri: &'a str,
) -> Option<&'a str> {
    let regex = cell.get_or_init(|| Regex::new(pattern).ok()).as_ref()?;
    regex.captures(uri)?.get(1).map(|found| found.as_str())
}

fn node_health(uri: &str) -> Option<&str> {
    static PATTERN: OnceLock<Option<Regex>> = OnceLock::new();
    captured(&PATTERN, r"^tailcam://nodes/([^/]+)/health\n?$", uri)
}

fn node_capabilities(uri: &str) -> Option<&str> {
    static PATTERN: OnceLock<Option<Regex>> = OnceLock::new();
    captured(&PATTERN, r"^tailcam://nodes/([^/]+)/capabilities\n?$", uri)
}

fn camera(uri: &str) -> Option<&str> {
    static PATTERN: OnceLock<Option<Regex>> = OnceLock::new();
    captured(&PATTERN, r"^tailcam://cameras/(.+)\n?$", uri)
}

/// Return MCP `resources/read` payload for a URI.
pub async fn read_resource(ctx: &ToolContext, uri: &str) -> Result<Value, McpError> {
    let data = resolve(ctx, uri).await?;
    Ok(json!({
        "contents": [
            {"uri": uri, "mimeType": MIME, "text": pyjson::dumps_indent_ascii(&data, 2)}
        ]
    }))
}

async fn resolve(ctx: &ToolContext, uri: &str) -> Result<Value, McpError> {
    let client = &ctx.client;
    let all = json!("all");
    match uri {
        "tailcam://system" => return client.system().await,
        "tailcam://fleet" => return Ok(json!({ "nodes": client.hosts().await? })),
        "tailcam://cameras" => return Ok(json!({ "cameras": client.cameras(&all).await? })),
        "tailcam://events/recent" => {
            let events = client.events(ctx.config.max_events, &NULL, &all).await?;
            return Ok(json!({ "events": events }));
        }
        "tailcam://media/recent" => {
            let media = client.media(ctx.config.max_media, &NULL, &NULL, &all).await?;
            return Ok(json!({ "media": media }));
        }
        "tailcam://ai/status" => {
            let ai = client.ai().await?;
            let training = client.training().await?;
            return Ok(json!({ "ai": ai, "training": training }));
        }
        "tailcam://audit/recent" => {
            if principal_rank(&ctx.principal) < 3 || !ctx.principal.roles.contains(&Role::Admin) {
                return Err(McpError::new(
                    errors::ADMIN_REQUIRED,
                    "audit resource requires admin role",
                ));
            }
            let audit = client.node_audit("local", ctx.config.max_events, 0).await?;
            return Ok(json!({ "audit": audit }));
        }
        _ => {}
    }

    if let Some(key) = node_health(uri) {
        return client.node_health(key).await;
    }
    if let Some(key) = node_capabilities(uri) {
        return client.node_capabilities(key).await;
    }
    if let Some(id) = camera(uri) {
        return client.camera(id, "").await;
    }

    Err(McpError::new(errors::INVALID_REQUEST, format!("Unknown resource: {uri}")).status(404))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templated_uris_capture_their_parameter() {
        assert_eq!(node_health("tailcam://nodes/local/health"), Some("local"));
        assert_eq!(node_health("tailcam://nodes/cam-pi/health"), Some("cam-pi"));
        assert_eq!(node_health("tailcam://nodes/a/b/health"), None);
        assert_eq!(node_health("tailcam://nodes//health"), None);
        assert_eq!(node_health("tailcam://nodes/local/health/x"), None);
        assert_eq!(node_capabilities("tailcam://nodes/local/capabilities"), Some("local"));
        assert_eq!(node_capabilities("tailcam://nodes/local/health"), None);
        // A camera id may contain slashes.
        assert_eq!(camera("tailcam://cameras//dev/video0"), Some("/dev/video0"));
        assert_eq!(camera("tailcam://cameras/../v1/node/audit"), Some("../v1/node/audit"));
        assert_eq!(camera("tailcam://cameras/"), None);
        assert_eq!(camera("tailcam://cameras"), None);
        assert_eq!(camera("x tailcam://cameras/a"), None);
    }

    #[test]
    fn a_final_newline_is_tolerated_as_python_tolerated_it() {
        assert_eq!(camera("tailcam://cameras/abc\n"), Some("abc"));
        assert_eq!(node_health("tailcam://nodes/local/health\n"), Some("local"));
        assert_eq!(camera("tailcam://cameras/a\nb"), None);
    }
}
