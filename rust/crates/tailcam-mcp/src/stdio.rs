//! Local stdio transport: line-delimited JSON-RPC on stdin/stdout.
//!
//! This is the mode local Codex, Claude Desktop, and Hermes/OpenClaw agents
//! launch via `tailcam mcp stdio`. It connects to a running TailCam node over
//! HTTP (`TAILCAM_URL` or `http://127.0.0.1:8088`) and follows TailCam's
//! personal-computer trust model: whoever can launch the process acts as the
//! local admin. The node still audits privileged v1 actions on its own side.
//!
//! The server core is stateless, so one is built per message. stdio *is* a
//! single long-lived connection, though, so the one genuinely
//! connection-scoped fact (the client name the peer announced at
//! `initialize`) is remembered here, at the transport, rather than inside the
//! core.

use std::io;

use serde_json::Value;
use tailcam_core::config::McpConfig;
use tailcam_core::pyjson;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::client::TailcamClient;
use crate::protocol::{client_name_from, error_response, PARSE_ERROR};
use crate::server::McpServer;
use crate::toolctx::{Principal, ToolContext, Transport};
use crate::PROTOCOL_VERSION;

/// One line out: the JSON exactly as Python's `json.dumps` wrote it.
async fn write<W: AsyncWrite + Unpin>(output: &mut W, message: &Value) -> io::Result<()> {
    let mut line = pyjson::dumps_ascii(message);
    line.push('\n');
    output.write_all(line.as_bytes()).await?;
    output.flush().await
}

/// Read JSON-RPC lines from `input` and write responses until EOF.
///
/// `new_server` builds the server for one message, given the client name
/// seen so far. A line that is not a JSON object is answered with a parse
/// error: batches are not accepted here.
pub async fn serve<R, W, F>(mut input: R, mut output: W, new_server: F) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
    F: Fn(Option<String>) -> McpServer,
{
    let mut client_name: Option<String> = None;
    let mut line = Vec::new();
    loop {
        line.clear();
        if input.read_until(b'\n', &mut line).await? == 0 {
            break; // EOF
        }
        let parse_error = |reason: &str| error_response(&Value::Null, PARSE_ERROR, reason, None);
        // Bytes that are not UTF-8 cannot be JSON; say so and carry on.
        let Ok(text) = std::str::from_utf8(&line) else {
            write(&mut output, &parse_error("parse error")).await?;
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let message = match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(message)) => message,
            Ok(_) => {
                write(&mut output, &parse_error("expected a JSON-RPC object")).await?;
                continue;
            }
            Err(_) => {
                write(&mut output, &parse_error("parse error")).await?;
                continue;
            }
        };
        if let Some(name) = client_name_from(&message) {
            client_name = Some(name);
        }
        if let Some(response) = new_server(client_name.clone()).handle(&message).await {
            write(&mut output, &response).await?;
        }
    }
    Ok(())
}

/// Blocking entry point for `tailcam mcp stdio`: serve this process's stdin
/// and stdout against the node at `base_url` until stdin closes.
pub fn run(config: McpConfig, base_url: &str) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(async {
        let client = TailcamClient::for_url(base_url);
        let new_server = |client_name: Option<String>| {
            McpServer::new(ToolContext {
                client: client.clone(),
                principal: Principal::local_stdio(),
                config: config.clone(),
                transport: Transport::Stdio,
                client_name,
                protocol_version: PROTOCOL_VERSION.to_string(),
                // No local store: the node's own v1 endpoints record
                // privileged actions.
                audit: None,
            })
        };
        serve(BufReader::new(tokio::io::stdin()), tokio::io::stdout(), new_server).await
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use super::*;
    use crate::client::testing::{block_on, Scripted};
    use crate::toolctx::testing::Recorded;
    use crate::toolctx::AuditSink;

    /// Run `input` through the transport; return the output lines and the
    /// client name each message was served under.
    fn exchange(input: &str) -> (Vec<Value>, Vec<Option<String>>) {
        let backend = Scripted::new(|_| Ok((200, json!({"host": "cam", "version": "9"}))));
        let names = Arc::new(Mutex::new(Vec::new()));
        let seen = names.clone();
        let audit: Arc<dyn AuditSink> = Arc::new(Recorded::default());
        let new_server = move |client_name: Option<String>| {
            seen.lock().unwrap().push(client_name.clone());
            McpServer::new(ToolContext {
                client: TailcamClient::new(backend.clone()),
                principal: Principal::local_stdio(),
                config: McpConfig::default(),
                transport: Transport::Stdio,
                client_name,
                protocol_version: PROTOCOL_VERSION.to_string(),
                audit: Some(audit.clone()),
            })
        };
        let mut output = Vec::new();
        block_on(serve(input.as_bytes(), &mut output, new_server)).unwrap();
        let lines = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let names = names.lock().unwrap().clone();
        (lines, names)
    }

    #[test]
    fn requests_are_answered_in_order_and_notifications_are_not() {
        let (replies, _) = exchange(concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
            "\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\r\n",
            "  {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}  \n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\"}",
        ));
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[0]["id"], 1);
        assert_eq!(replies[0]["result"]["serverInfo"]["name"], "tailcam");
        assert_eq!(replies[1], json!({"jsonrpc": "2.0", "id": 2, "result": {}}));
        // stdio is the local admin: it sees every tool.
        assert_eq!(
            replies[2]["result"]["tools"].as_array().unwrap().len(),
            crate::tools::tool_count()
        );
    }

    #[test]
    fn lines_that_are_not_a_json_object_get_a_parse_error() {
        let (replies, _) = exchange("{nope\n[1, 2]\n\"hello\"\n");
        let messages: Vec<&str> =
            replies.iter().map(|reply| reply["error"]["message"].as_str().unwrap()).collect();
        assert_eq!(
            messages,
            ["parse error", "expected a JSON-RPC object", "expected a JSON-RPC object"]
        );
        for reply in &replies {
            assert_eq!(reply["error"]["code"], PARSE_ERROR);
            assert_eq!(reply["id"], Value::Null);
        }
    }

    #[test]
    fn the_announced_client_name_is_remembered_for_the_connection() {
        let (_, names) = exchange(concat!(
            "{\"id\":1,\"method\":\"ping\"}\n",
            "{\"id\":2,\"method\":\"initialize\",\"params\":{\"clientInfo\":{\"name\":\"codex\"}}}\n",
            "{\"id\":3,\"method\":\"ping\"}\n",
            "{\"id\":4,\"method\":\"initialize\",\"params\":{}}\n",
        ));
        let codex = Some("codex".to_string());
        assert_eq!(names, [None, codex.clone(), codex.clone(), codex]);
    }

    #[test]
    fn output_is_written_as_python_wrote_it() {
        let backend = Scripted::new(|_| Ok((200, json!({}))));
        let new_server = move |client_name: Option<String>| {
            McpServer::new(ToolContext {
                client: TailcamClient::new(backend.clone()),
                principal: Principal::local_stdio(),
                config: McpConfig::default(),
                transport: Transport::Stdio,
                client_name,
                protocol_version: PROTOCOL_VERSION.to_string(),
                audit: None,
            })
        };
        let mut output = Vec::new();
        let mut bytes =
            "{\"jsonrpc\":\"2.0\",\"id\":\"é\",\"method\":\"ping\"}\n".as_bytes().to_vec();
        // A second line that is not UTF-8 at all.
        bytes.extend_from_slice(&[0xff, 0xfe, b'\n']);
        block_on(serve(bytes.as_slice(), &mut output, new_server)).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            concat!(
                "{\"jsonrpc\": \"2.0\", \"id\": \"\\u00e9\", \"result\": {}}\n",
                "{\"jsonrpc\": \"2.0\", \"id\": null, \"error\": {\"code\": -32700, \"message\": \"parse error\"}}\n",
            )
        );
    }
}
