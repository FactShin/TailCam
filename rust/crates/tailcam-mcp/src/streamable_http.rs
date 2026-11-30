//! The Streamable HTTP transport, minus the web server.
//!
//! Remote agents (Claude API MCP connector, remote Codex, remote
//! Hermes/OpenClaw) connect over Tailscale Serve. The endpoint is
//! **stateless**: it never issues an `Mcp-Session-Id`, holds nothing between
//! requests, and treats every POST as a self-contained exchange. Concretely:
//!
//! - There is no session to create, resume, or expire. A node restart, a
//!   config reload, or two requests served in any order change nothing, and
//!   an agent may call `tools/call` without replaying `initialize` first.
//! - The revision a request belongs to travels in the `MCP-Protocol-Version`
//!   header instead of being remembered from the handshake. Absent, it is
//!   assumed to be `2025-03-26` (the spec's backwards-compatibility rule, and
//!   the case for `initialize` itself); unsupported, it is rejected with 400
//!   rather than silently mis-served.
//! - An `Mcp-Session-Id` sent by a client written against a stateful server
//!   is ignored, not rejected, so those clients keep working unchanged.
//! - No server-initiated streams and no session teardown: GET and DELETE
//!   answer 405 `Allow: POST`.
//! - The caller's name for the audit trail is resolved per request (from this
//!   request's `initialize`, else its `User-Agent`) rather than from a
//!   handshake that happened on some earlier connection.
//!
//! Responses are JSON by default and switch to a single Server-Sent-Events
//! frame when the client only accepts `text/event-stream`.
//!
//! What is here is every decision the transport makes that does not need a
//! request or response type; the route in the web server supplies those, the
//! enabled check and the caller's identity.

use serde_json::Value;
use tailcam_core::pyjson;

use crate::protocol::{
    client_name_from, error_response, supported_version, ASSUMED_PROTOCOL_VERSION, INVALID_REQUEST,
    PROTOCOL_VERSION_HEADER,
};
use crate::server::McpServer;
use crate::{py, SUPPORTED_PROTOCOL_VERSIONS};

pub const DISABLED_MESSAGE: &str =
    "the MCP HTTP endpoint is disabled on this node (enable it on the MCP page)";
pub const UNVERIFIED_MESSAGE: &str = "a verified Tailscale principal is required";
pub const NOT_AN_OBJECT_MESSAGE: &str = "expected a JSON-RPC object";

/// The revision a request belongs to, from its `MCP-Protocol-Version` header.
/// `Err` carries the message for the 400 an unsupported revision gets.
pub fn request_version(header: Option<&str>) -> Result<&'static str, String> {
    // No header means a pre-2025-06-18 client, or the initialize that has not
    // negotiated yet. Either way the request still carries its own revision.
    let Some(requested) = header else { return Ok(ASSUMED_PROTOCOL_VERSION) };
    supported_version(requested).ok_or_else(|| {
        format!(
            "unsupported {PROTOCOL_VERSION_HEADER}: {} (this server speaks {})",
            py::repr_str(requested),
            SUPPORTED_PROTOCOL_VERSIONS.join(", ")
        )
    })
}

/// Name the caller for the audit trail without consulting any session.
///
/// An `initialize` in *this* request is authoritative. Otherwise fall back to
/// the User-Agent: a stateless server never saw the handshake, so that header
/// is the only per-request identity a client offers.
pub fn client_name(body: &Value, user_agent: Option<&str>) -> Option<String> {
    let messages = match body {
        Value::Array(messages) => messages.as_slice(),
        single => std::slice::from_ref(single),
    };
    messages.iter().filter_map(Value::as_object).find_map(client_name_from).or_else(|| {
        let agent = user_agent.unwrap_or("").trim();
        (!agent.is_empty()).then(|| agent.to_string())
    })
}

/// What one POST comes to.
#[derive(Debug, PartialEq)]
pub enum Exchange {
    /// A response to send: one object, or the list answering a batch.
    Reply(Value),
    /// Only notifications were sent: acknowledge with 202 and no body.
    Accepted,
    /// The body is JSON but neither an object nor a list: 400.
    NotAnObject,
}

/// Handle the body of one POST: a single message, or a batch whose requests
/// are answered in order and whose notifications are skipped.
pub async fn exchange(server: &McpServer, body: &Value) -> Exchange {
    match body {
        Value::Array(messages) => {
            let mut responses = Vec::new();
            for message in messages {
                let response = match message {
                    Value::Object(message) => server.handle(message).await,
                    _ => Some(error_response(
                        &Value::Null,
                        INVALID_REQUEST,
                        NOT_AN_OBJECT_MESSAGE,
                        None,
                    )),
                };
                responses.extend(response);
            }
            if responses.is_empty() {
                Exchange::Accepted
            } else {
                Exchange::Reply(Value::Array(responses))
            }
        }
        Value::Object(message) => {
            server.handle(message).await.map_or(Exchange::Accepted, Exchange::Reply)
        }
        _ => Exchange::NotAnObject,
    }
}

/// The revision this response actually speaks.
///
/// For everything but `initialize` that is the revision the request declared.
/// An `initialize` result carries the freshly negotiated one, which is what
/// the client will send back in the header from then on; echo that instead.
pub fn answered_version<'a>(payload: Option<&'a Value>, fallback: &'a str) -> &'a str {
    let messages = match payload {
        Some(Value::Array(messages)) => messages.as_slice(),
        Some(single) => std::slice::from_ref(single),
        None => &[],
    };
    messages
        .iter()
        .find_map(|message| {
            message.as_object()?.get("result")?.as_object()?.get("protocolVersion")?.as_str()
        })
        .unwrap_or(fallback)
}

/// Whether the reply must be a Server-Sent-Events frame: the client accepts
/// that and does not accept JSON.
pub fn wants_sse_only(accept: &str) -> bool {
    accept.contains("text/event-stream") && !accept.contains("application/json")
}

pub const SSE_CONTENT_TYPE: &str = "text/event-stream; charset=utf-8";

/// The reply as one SSE frame.
pub fn sse_frame(payload: &Value) -> String {
    format!("event: message\ndata: {}\n\n", pyjson::dumps_ascii(payload))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use tailcam_core::config::McpConfig;

    use super::*;
    use crate::client::testing::{block_on, Scripted};
    use crate::client::TailcamClient;
    use crate::toolctx::{Principal, ToolContext, Transport};

    fn server() -> (McpServer, Arc<Scripted>) {
        let backend = Scripted::new(|_| Ok((200, json!({"host": "cam"}))));
        let server = McpServer::new(ToolContext {
            client: TailcamClient::new(backend.clone()),
            principal: Principal::local_stdio(),
            config: McpConfig::default(),
            transport: Transport::StreamableHttp,
            client_name: None,
            protocol_version: ASSUMED_PROTOCOL_VERSION.to_string(),
            audit: None,
        });
        (server, backend)
    }

    #[test]
    fn every_request_states_its_own_revision() {
        for version in SUPPORTED_PROTOCOL_VERSIONS {
            assert_eq!(request_version(Some(version)), Ok(version));
        }
        // No header: the spec's backwards-compatibility default.
        assert_eq!(request_version(None), Ok("2025-03-26"));
        assert_eq!(
            request_version(Some("1999-01-01")),
            Err("unsupported MCP-Protocol-Version: '1999-01-01' \
                 (this server speaks 2025-06-18, 2025-03-26, 2024-11-05)"
                .to_string())
        );
        // A header that is present but empty is not the absent case.
        assert!(request_version(Some("")).is_err());
        assert!(request_version(Some(" 2025-06-18")).is_err());
    }

    #[test]
    fn the_client_is_named_by_this_requests_initialize_or_its_user_agent() {
        let initialize =
            json!({"method": "initialize", "params": {"clientInfo": {"name": "conformance"}}});
        assert_eq!(client_name(&initialize, Some("curl/8")), Some("conformance".to_string()));
        let batch = json!([{"method": "ping"}, 7, initialize]);
        assert_eq!(client_name(&batch, Some("curl/8")), Some("conformance".to_string()));
        assert_eq!(
            client_name(&json!({"method": "ping"}), Some(" curl/8 ")),
            Some("curl/8".to_string())
        );
        assert_eq!(client_name(&json!({"method": "ping"}), Some("  ")), None);
        assert_eq!(client_name(&json!("hello"), None), None);
    }

    #[test]
    fn a_batch_answers_requests_in_order_and_skips_notifications() {
        let (server, _) = server();
        let batch = json!([
            {"jsonrpc": "2.0", "id": 1, "method": "ping"},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "nope"},
            "stray",
        ]);
        assert_eq!(
            block_on(exchange(&server, &batch)),
            Exchange::Reply(json!([
                {"jsonrpc": "2.0", "id": 1, "result": {}},
                {"jsonrpc": "2.0", "id": 2,
                 "error": {"code": -32601, "message": "method not found: nope"}},
                {"jsonrpc": "2.0", "id": null,
                 "error": {"code": -32600, "message": "expected a JSON-RPC object"}},
            ]))
        );
    }

    #[test]
    fn notifications_alone_are_only_acknowledged() {
        let (server, backend) = server();
        let notification = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        assert_eq!(block_on(exchange(&server, &notification)), Exchange::Accepted);
        assert_eq!(block_on(exchange(&server, &json!([notification]))), Exchange::Accepted);
        assert_eq!(block_on(exchange(&server, &json!([]))), Exchange::Accepted);
        assert!(backend.calls().is_empty());
    }

    #[test]
    fn a_body_that_is_neither_an_object_nor_a_list_is_refused() {
        let (server, _) = server();
        for body in [json!("hello"), json!(7), json!(null), json!(true)] {
            assert_eq!(block_on(exchange(&server, &body)), Exchange::NotAnObject, "{body}");
        }
        assert_eq!(
            block_on(exchange(&server, &json!({"jsonrpc": "2.0", "id": null, "method": "ping"}))),
            Exchange::Reply(json!({"jsonrpc": "2.0", "id": null, "result": {}}))
        );
    }

    #[test]
    fn the_answered_revision_is_the_negotiated_one_for_an_initialize() {
        let initialized = json!({"id": 1, "result": {"protocolVersion": "2025-06-18"}});
        assert_eq!(answered_version(Some(&initialized), "2025-03-26"), "2025-06-18");
        let batch = json!([{"id": 1, "result": {}}, 5, initialized]);
        assert_eq!(answered_version(Some(&batch), "2025-03-26"), "2025-06-18");
        assert_eq!(
            answered_version(Some(&json!({"id": 1, "result": {}})), "2024-11-05"),
            "2024-11-05"
        );
        assert_eq!(
            answered_version(Some(&json!({"result": {"protocolVersion": 3}})), "2024-11-05"),
            "2024-11-05"
        );
        assert_eq!(answered_version(None, "2025-03-26"), "2025-03-26");
    }

    #[test]
    fn sse_is_used_only_when_json_is_not_acceptable() {
        assert!(wants_sse_only("text/event-stream"));
        assert!(!wants_sse_only("application/json, text/event-stream"));
        assert!(!wants_sse_only("application/json"));
        assert!(!wants_sse_only("*/*"));
        assert!(!wants_sse_only(""));
        assert_eq!(
            sse_frame(&json!({"jsonrpc": "2.0", "id": 3, "result": {"name": "é"}})),
            "event: message\ndata: {\"jsonrpc\": \"2.0\", \"id\": 3, \"result\": {\"name\": \"\\u00e9\"}}\n\n"
        );
    }
}
