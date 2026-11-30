//! Transport-agnostic, stateless MCP server core.
//!
//! One [`McpServer`] handles one exchange. It is *stateless*: nothing a
//! message does is remembered for the next one, so there is no session to
//! create, resume, or expire, and no ordering requirement between messages.
//! `initialize` is a pure function of its params: an agent may call
//! `tools/call` without ever sending one, and two requests may be served by
//! different processes.
//!
//! Everything the core would otherwise have had to remember (the caller's
//! identity, the client's announced name, the negotiated protocol revision)
//! is passed in by the transport at construction, per exchange. Transports
//! own whatever connection state genuinely exists at their layer: stdio
//! remembers the name its single peer announced, and the HTTP transport reads
//! it off each request.
//!
//! The core owns the protocol methods, the tool/resource/prompt registries,
//! role-based authorization, and result shaping.

use serde_json::{json, Map, Value};

use crate::errors::{self, error_envelope, McpError, ToolError};
use crate::prompts::{self, RenderError};
use crate::protocol::{
    self, error_response, is_notification, negotiate_protocol_version, result_response,
    JsonRpcError,
};
use crate::toolctx::{principal_rank, Principal, Role, ToolContext};
use crate::tools::{self, Tool, ToolResult};
use crate::{py, resources, SERVER_NAME};

pub const RESOURCE_NOT_FOUND: i64 = -32002;

pub const INSTRUCTIONS: &str = "TailCam controls cameras over Tailscale. Prefer read tools before write tools. \
    Use resources for status/context, tools for actions, and prompts for workflows. \
    Never attempt arbitrary proxying. Fleet or destructive actions require explicit \
    confirmation strings and are audited. Summarize risks before changing recording, \
    motion, AI, retention, or fleet state.\n\n\
    Triage: read tailcam://fleet, then summarize_fleet_health and find_offline_cameras. \
    Investigation: investigate_motion_event with an event id, then prepare_incident_report. \
    Safe admin: prepare_fleet_admin_plan first, then reload_node/reload_fleet_nodes with the \
    exact confirm_scope it returns. Snapshots are safe; restart_camera, AI, and fleet writes \
    need confirmation. Read tools require a verified principal; admin tools need the admin role.";

/// One MCP exchange. Holds no state across [`McpServer::handle`] calls.
pub struct McpServer {
    ctx: ToolContext,
}

impl McpServer {
    /// `ctx` carries what the transport resolved for this exchange: the
    /// client name and revision are supplied by it, not learned from a
    /// remembered handshake.
    pub fn new(ctx: ToolContext) -> Self {
        Self { ctx }
    }

    // -- public dispatch ---------------------------------------------------
    /// Dispatch one JSON-RPC message; return a response (or `None` for
    /// notifications).
    pub async fn handle(&self, message: &Map<String, Value>) -> Option<Value> {
        let notification = is_notification(message);
        let id = message.get("id").unwrap_or(&Value::Null);
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            return (!notification).then(|| {
                error_response(
                    id,
                    protocol::INVALID_REQUEST,
                    "missing or invalid 'method'",
                    None,
                )
            });
        };
        // Params that are absent, falsy or not an object read as none at all.
        let empty = Map::new();
        let params = message.get("params").and_then(Value::as_object).unwrap_or(&empty);
        // A notification is still carried out; only its answer is withheld.
        let outcome = self.dispatch(method, params).await;
        if notification {
            return None;
        }
        Some(match outcome {
            Ok(result) => result_response(id, result),
            Err(error) => error_response(id, error.code, &error.message, error.data),
        })
    }

    async fn dispatch(
        &self,
        method: &str,
        params: &Map<String, Value>,
    ) -> Result<Value, JsonRpcError> {
        match method {
            protocol::INITIALIZE => Ok(self.initialize(params)),
            protocol::INITIALIZED | protocol::PING => Ok(json!({})),
            protocol::TOOLS_LIST => {
                let tools: Vec<Value> = self.visible_tools().map(tool_def).collect();
                Ok(json!({ "tools": tools }))
            }
            protocol::TOOLS_CALL => self.call_tool(params).await,
            protocol::RESOURCES_LIST => Ok(json!({ "resources": resources::listing() })),
            protocol::RESOURCES_TEMPLATES_LIST => {
                Ok(json!({ "resourceTemplates": resources::template_listing() }))
            }
            protocol::RESOURCES_READ => self.read_resource(params).await,
            protocol::PROMPTS_LIST => Ok(json!({ "prompts": prompts::listing() })),
            protocol::PROMPTS_GET => get_prompt(params),
            _ => Err(JsonRpcError::new(
                protocol::METHOD_NOT_FOUND,
                format!("method not found: {method}"),
            )),
        }
    }

    // -- handlers ----------------------------------------------------------
    fn initialize(&self, params: &Map<String, Value>) -> Value {
        // Pure: the handshake records nothing. A stateless server cannot rely
        // on having seen an initialize before a tools/call, so it must not
        // need to: the transport carries the client name and revision on
        // every exchange.
        let requested = py::get(params, "protocolVersion");
        let version = negotiate_protocol_version(requested);
        if requested.as_str() != Some(version) {
            tracing::info!(
                "MCP client requested protocol {}; answering with {version}",
                py::repr_of(requested)
            );
        }
        json!({
            "protocolVersion": version,
            "capabilities": {
                "tools": {"listChanged": false},
                "resources": {"listChanged": false, "subscribe": false},
                "prompts": {"listChanged": false},
            },
            "serverInfo": {
                "name": SERVER_NAME,
                "title": "TailCam",
                "version": tailcam_core::VERSION,
            },
            "instructions": INSTRUCTIONS,
        })
    }

    async fn call_tool(&self, params: &Map<String, Value>) -> Result<Value, JsonRpcError> {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return Err(JsonRpcError::new(
                protocol::INVALID_PARAMS,
                "tools/call requires a string 'name'",
            ));
        };
        let Some(tool) = tools::find(name) else {
            return Err(JsonRpcError::new(
                protocol::INVALID_PARAMS,
                format!("unknown tool: {name}"),
            ));
        };
        let empty = Map::new();
        let arguments = match py::get(params, "arguments") {
            Value::Object(arguments) => arguments,
            other if !py::truthy(other) => &empty,
            _ => {
                return Err(JsonRpcError::new(
                    protocol::INVALID_PARAMS,
                    "'arguments' must be an object",
                ))
            }
        };
        if !self.authorized(tool) {
            return Ok(tool_error(&authz_error(tool, &self.ctx.principal)));
        }
        match tool.call(&self.ctx, arguments).await {
            Ok(result) => Ok(tool_ok(result)),
            Err(ToolError::Mcp(error)) => Ok(tool_error(&error)),
            Err(ToolError::Internal(reason)) => Err(internal(&reason)),
        }
    }

    async fn read_resource(&self, params: &Map<String, Value>) -> Result<Value, JsonRpcError> {
        let Some(uri) = params.get("uri").and_then(Value::as_str) else {
            return Err(JsonRpcError::new(
                protocol::INVALID_PARAMS,
                "resources/read requires a string 'uri'",
            ));
        };
        resources::read_resource(&self.ctx, uri).await.map_err(|error| {
            let code = if error.status_code == Some(404) {
                RESOURCE_NOT_FOUND
            } else {
                protocol::INTERNAL_ERROR
            };
            JsonRpcError::new(code, error.message.clone()).with_data(error.to_payload())
        })
    }

    // -- helpers -----------------------------------------------------------
    fn visible_tools(&self) -> impl Iterator<Item = &'static Tool> + '_ {
        tools::registry().iter().filter(|tool| self.authorized(tool))
    }

    /// The only role gate there is for a tool: the node itself is called as
    /// its own local admin.
    fn authorized(&self, tool: &Tool) -> bool {
        authorized(&self.ctx.principal, tool.min_role)
    }
}

/// Whether a principal may use a tool that asks for `min_role`. Ranked: an
/// admin-only grant covers operator and viewer tools.
pub fn authorized(principal: &Principal, min_role: Role) -> bool {
    if !principal.verified {
        return false;
    }
    principal_rank(principal) >= min_role.rank()
}

fn internal(reason: &str) -> JsonRpcError {
    JsonRpcError::new(protocol::INTERNAL_ERROR, format!("internal error: {reason}"))
}

fn get_prompt(params: &Map<String, Value>) -> Result<Value, JsonRpcError> {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return Err(JsonRpcError::new(
            protocol::INVALID_PARAMS,
            "prompts/get requires a string 'name'",
        ));
    };
    prompts::render(name, py::get(params, "arguments")).map_err(|error| match error {
        RenderError::UnknownPrompt => {
            JsonRpcError::new(protocol::INVALID_PARAMS, format!("unknown prompt: {name}"))
        }
        RenderError::Arguments => internal("prompt arguments must be an object"),
    })
}

fn tool_def(tool: &Tool) -> Value {
    json!({
        "name": tool.name,
        "title": tool.title,
        "description": tool.description,
        "inputSchema": tool.input_schema,
        "annotations": {"title": tool.title, "readOnlyHint": !tool.write},
    })
}

fn tool_ok(result: ToolResult) -> Value {
    json!({
        "content": [{"type": "text", "text": result.summary}],
        "structuredContent": result.data,
        "isError": false,
    })
}

fn tool_error(error: &McpError) -> Value {
    json!({
        "content": [{"type": "text", "text": format!("Error [{}]: {}", error.code, error.message)}],
        "structuredContent": error_envelope(error),
        "isError": true,
    })
}

fn authz_error(tool: &Tool, principal: &Principal) -> McpError {
    if !principal.verified {
        return McpError::new(errors::UNAUTHORIZED, "a verified principal is required");
    }
    if tool.min_role == Role::Admin {
        return McpError::new(
            errors::ADMIN_REQUIRED,
            format!("'{}' requires the admin role", tool.name),
        );
    }
    McpError::new(
        errors::UNAUTHORIZED,
        format!("'{}' requires the {} role", tool.name, tool.min_role.as_str()),
    )
}

#[cfg(test)]
mod tests;
