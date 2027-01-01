//! JSON-RPC 2.0 plumbing for the MCP server core.
//!
//! The MCP wire protocol is line-delimited JSON-RPC 2.0 over stdio and POSTed
//! JSON-RPC over Streamable HTTP. This module owns the small set of framing
//! helpers and the protocol method names so the rest of the crate never
//! hand-builds envelopes.
//!
//! It also owns the two pieces a *stateless* server needs to read off each
//! request instead of off a remembered handshake: the negotiated protocol
//! revision (the `MCP-Protocol-Version` header) and the client's announced
//! name.

use serde_json::{json, Map, Value};

use crate::{PROTOCOL_VERSION, SUPPORTED_PROTOCOL_VERSIONS};

// JSON-RPC 2.0 reserved error codes.
pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;

// MCP methods this server implements.
pub const INITIALIZE: &str = "initialize";
pub const INITIALIZED: &str = "notifications/initialized";
pub const PING: &str = "ping";
pub const TOOLS_LIST: &str = "tools/list";
pub const TOOLS_CALL: &str = "tools/call";
pub const RESOURCES_LIST: &str = "resources/list";
pub const RESOURCES_TEMPLATES_LIST: &str = "resources/templates/list";
pub const RESOURCES_READ: &str = "resources/read";
pub const PROMPTS_LIST: &str = "prompts/list";
pub const PROMPTS_GET: &str = "prompts/get";

// Streamable HTTP headers. A stateless server never issues SESSION_ID_HEADER;
// it is named here only so the transport can document what it deliberately
// ignores. PROTOCOL_VERSION_HEADER is what replaces the remembered handshake:
// every request states the revision it belongs to.
pub const PROTOCOL_VERSION_HEADER: &str = "MCP-Protocol-Version";
pub const SESSION_ID_HEADER: &str = "Mcp-Session-Id";

/// Revision to assume for a request that carries no PROTOCOL_VERSION_HEADER.
/// The spec pins this to 2025-03-26 for backwards compatibility (the header
/// did not exist before 2025-06-18), and `initialize` legitimately arrives
/// without it.
pub const ASSUMED_PROTOCOL_VERSION: &str = "2025-03-26";

/// The supported revision equal to `requested`, if there is one.
pub fn supported_version(requested: &str) -> Option<&'static str> {
    SUPPORTED_PROTOCOL_VERSIONS.into_iter().find(|version| *version == requested)
}

/// Revision to answer an `initialize` with.
///
/// Echo what the client asked for when we speak it; otherwise answer with our
/// latest and let the client accept or disconnect (spec: version negotiation).
pub fn negotiate_protocol_version(requested: &Value) -> &'static str {
    requested.as_str().and_then(supported_version).unwrap_or(PROTOCOL_VERSION)
}

/// The client name an `initialize` message announces, if any.
///
/// Stateless transports read this per request rather than remembering it from
/// a prior handshake, so the audit trail still names the caller.
pub fn client_name_from(message: &Map<String, Value>) -> Option<String> {
    if message.get("method").and_then(Value::as_str) != Some(INITIALIZE) {
        return None;
    }
    let name = message.get("params")?.as_object()?.get("clientInfo")?.as_object()?.get("name")?;
    let name = name.as_str()?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// Raised inside dispatch to produce a JSON-RPC error response.
#[derive(Debug, Clone, PartialEq)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl JsonRpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), data: None }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

pub fn result_response(request_id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": request_id, "result": result })
}

pub fn error_response(request_id: &Value, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut error = json!({ "code": code, "message": message });
    if let Some(data) = data.filter(|data| !data.is_null()) {
        error["data"] = data;
    }
    json!({ "jsonrpc": "2.0", "id": request_id, "error": error })
}

/// A JSON-RPC message with no `id` is a notification (no response). An `id`
/// of `null` is still a request.
pub fn is_notification(message: &Map<String, Value>) -> bool {
    !message.contains_key("id")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn a_supported_revision_is_echoed_and_anything_else_gets_the_latest() {
        assert_eq!(negotiate_protocol_version(&json!("2025-03-26")), "2025-03-26");
        assert_eq!(negotiate_protocol_version(&json!("2024-11-05")), "2024-11-05");
        assert_eq!(negotiate_protocol_version(&json!("1999-01-01")), PROTOCOL_VERSION);
        assert_eq!(negotiate_protocol_version(&json!(null)), PROTOCOL_VERSION);
        assert_eq!(negotiate_protocol_version(&json!(20250326)), PROTOCOL_VERSION);
    }

    #[test]
    fn only_an_initialize_names_the_client() {
        let named = |value: Value| client_name_from(&object(value));
        assert_eq!(
            named(json!({"method": "initialize", "params": {"clientInfo": {"name": " codex "}}})),
            Some("codex".to_string())
        );
        assert_eq!(
            named(json!({"method": "tools/list", "params": {"clientInfo": {"name": "codex"}}})),
            None
        );
        assert_eq!(
            named(json!({"method": "initialize", "params": {"clientInfo": {"name": "  "}}})),
            None
        );
        assert_eq!(
            named(json!({"method": "initialize", "params": {"clientInfo": {"name": 7}}})),
            None
        );
        assert_eq!(named(json!({"method": "initialize", "params": [1]})), None);
        assert_eq!(named(json!({"method": "initialize"})), None);
    }

    #[test]
    fn envelopes_keep_their_key_order_and_omit_absent_data() {
        assert_eq!(
            serde_json::to_string(&result_response(&json!(1), json!({}))).unwrap(),
            r#"{"jsonrpc":"2.0","id":1,"result":{}}"#
        );
        assert_eq!(
            serde_json::to_string(&error_response(&json!(null), PARSE_ERROR, "parse error", None))
                .unwrap(),
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error"}}"#
        );
        assert_eq!(
            error_response(&json!("a"), INTERNAL_ERROR, "x", Some(json!({"code": "c"})))["error"]
                ["data"],
            json!({"code": "c"})
        );
    }

    #[test]
    fn a_null_id_is_a_request_and_a_missing_id_is_a_notification() {
        assert!(is_notification(&object(json!({"method": "ping"}))));
        assert!(!is_notification(&object(json!({"method": "ping", "id": null}))));
    }
}
