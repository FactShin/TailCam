//! Normalized error model for the TailCam MCP layer.
//!
//! Every tool funnels failures through [`McpError`] so agents see a stable,
//! machine-readable `code` plus a human `message` regardless of whether the
//! failure came from the network, an unreachable peer, or a TailCam REST
//! response.

use serde_json::{json, Value};

// Stable error codes surfaced to agents. Keep in sync with the design doc.
pub const NOT_RUNNING: &str = "tailcam.not_running";
pub const UNAUTHORIZED: &str = "tailcam.unauthorized";
pub const ADMIN_REQUIRED: &str = "tailcam.admin_required";
pub const CONFIRMATION_REQUIRED: &str = "tailcam.confirmation_required";
pub const NODE_UNKNOWN: &str = "tailcam.node_unknown";
pub const CAMERA_UNKNOWN: &str = "tailcam.camera_unknown";
pub const CAMERA_UNAVAILABLE: &str = "tailcam.camera_unavailable";
pub const PEER_UNREACHABLE: &str = "tailcam.peer_unreachable";
pub const INVALID_REQUEST: &str = "tailcam.invalid_request";
pub const INVALID_RESPONSE: &str = "tailcam.invalid_response";
pub const TIMEOUT: &str = "tailcam.timeout";
pub const UNSUPPORTED_TRANSPORT: &str = "tailcam.unsupported_transport";

const RETRYABLE: [&str; 3] = [NOT_RUNNING, PEER_UNREACHABLE, TIMEOUT];

/// A normalized, agent-friendly TailCam error.
///
/// `retryable` defaults from the code but can be overridden explicitly (e.g.
/// a 502 from a fleet relay is retryable even though the generic mapping
/// wouldn't know the upstream was a peer).
#[derive(Debug, Clone, PartialEq)]
pub struct McpError {
    pub code: &'static str,
    pub message: String,
    pub status_code: Option<u16>,
    pub retryable: bool,
}

impl McpError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            status_code: None,
            retryable: RETRYABLE.contains(&code),
        }
    }

    pub fn status(mut self, status_code: u16) -> Self {
        self.status_code = Some(status_code);
        self
    }

    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    pub fn to_payload(&self) -> Value {
        let mut payload = json!({
            "code": self.code,
            "message": self.message,
            "retryable": self.retryable,
        });
        if let Some(status) = self.status_code {
            payload["status_code"] = json!(status);
        }
        payload
    }
}

/// Shape a failed tool result body: `{"ok": false, "error": {...}}`.
pub fn error_envelope(error: &McpError) -> Value {
    json!({ "ok": false, "error": error.to_payload() })
}

/// What a tool, resource or prompt handler can fail with.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolError {
    /// A failure the agent can act on. A tool reports it as a result with
    /// `isError: true`, not as a protocol error.
    Mcp(McpError),
    /// Something the Python server would have raised an unexpected exception
    /// for: a node response of the wrong shape, an argument of a type the
    /// handler cannot use. Answered as JSON-RPC `-32603`.
    Internal(String),
}

impl From<McpError> for ToolError {
    fn from(error: McpError) -> Self {
        Self::Mcp(error)
    }
}

impl ToolError {
    pub(crate) fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryable_follows_the_code_unless_overridden() {
        assert!(McpError::new(TIMEOUT, "slow").retryable);
        assert!(McpError::new(NOT_RUNNING, "down").retryable);
        assert!(!McpError::new(INVALID_REQUEST, "bad").retryable);
        assert!(McpError::new(INVALID_RESPONSE, "bad").retryable(true).retryable);
    }

    #[test]
    fn the_payload_carries_the_status_only_when_there_is_one() {
        assert_eq!(
            serde_json::to_string(&McpError::new(ADMIN_REQUIRED, "no").to_payload()).unwrap(),
            r#"{"code":"tailcam.admin_required","message":"no","retryable":false}"#
        );
        assert_eq!(
            serde_json::to_string(&error_envelope(
                &McpError::new(CAMERA_UNKNOWN, "invalid camera id").status(404)
            ))
            .unwrap(),
            r#"{"ok":false,"error":{"code":"tailcam.camera_unknown","message":"invalid camera id","retryable":false,"status_code":404}}"#
        );
    }
}
