use std::sync::Arc;

use serde_json::{json, Map, Value};
use tailcam_core::config::McpConfig;

use super::*;
use crate::client::testing::{block_on, Call, Scripted};
use crate::client::{BackendError, TailcamClient};
use crate::toolctx::testing::{principal, Recorded};
use crate::toolctx::{AuditSink, Transport};
use crate::{PROTOCOL_VERSION, RECOMMENDED_TOOLS, SUPPORTED_PROTOCOL_VERSIONS};

/// What the Python server's registry looked like when the contract was cut.
fn golden() -> Value {
    serde_json::from_str(include_str!("../../../../../contract/golden/mcp.json")).unwrap()
}

fn role_named(name: &str) -> Role {
    match name {
        "viewer" => Role::Viewer,
        "operator" => Role::Operator,
        "admin" => Role::Admin,
        other => panic!("unknown role {other}"),
    }
}

/// Compact JSON text: equal text means equal values *and* equal key order.
fn text(value: &Value) -> String {
    serde_json::to_string(value).unwrap()
}

// -- the registry against the golden file ------------------------------------

#[test]
fn protocol_constants_match_the_golden_file() {
    let golden = golden();
    assert_eq!(golden["protocol_version"], PROTOCOL_VERSION);
    assert_eq!(golden["supported_protocol_versions"], json!(SUPPORTED_PROTOCOL_VERSIONS));
    assert_eq!(golden["server_name"], SERVER_NAME);
    assert_eq!(golden["recommended_tools"], json!(RECOMMENDED_TOOLS));
    assert_eq!(golden["instructions"], INSTRUCTIONS);
    // Every recommended tool exists and needs no more than a viewer.
    for name in RECOMMENDED_TOOLS {
        assert_eq!(tools::find(name).map(|tool| tool.min_role), Some(Role::Viewer), "{name}");
    }
}

#[test]
fn every_tool_matches_its_golden_definition_in_order() {
    let golden = golden();
    let expected = golden["tools"].as_array().unwrap();
    let ours = tools::registry();
    for (index, (expected, tool)) in expected.iter().zip(ours).enumerate() {
        let name = expected["name"].as_str().unwrap();
        assert_eq!(tool.name, name, "tool {index}");
        assert_eq!(expected["title"], tool.title, "{name}");
        assert_eq!(expected["description"], tool.description, "{name}");
        assert_eq!(role_named(expected["min_role"].as_str().unwrap()), tool.min_role, "{name}");
        assert_eq!(expected["write"], tool.write, "{name}");
        // As values, and as text: the schema's key order is contract too.
        assert_eq!(expected["inputSchema"], tool.input_schema, "{name}");
        assert_eq!(text(&expected["inputSchema"]), text(&tool.input_schema), "{name}");
    }
    assert_eq!(expected.len(), ours.len());
    assert_eq!(tools::tool_count(), 47);
}

#[test]
fn tool_names_are_unique() {
    let mut names: Vec<&str> = tools::registry().iter().map(|tool| tool.name).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), tools::registry().len());
}

#[test]
fn resources_and_templates_match_the_golden_lists() {
    let golden = golden();
    let with_mime = |entries: &Value| -> Vec<Value> {
        entries
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                let mut entry = entry.as_object().unwrap().clone();
                entry.insert("mimeType".to_string(), json!("application/json"));
                Value::Object(entry)
            })
            .collect()
    };
    assert_eq!(text(&json!(resources::listing())), text(&json!(with_mime(&golden["resources"]))));
    assert_eq!(
        text(&json!(resources::template_listing())),
        text(&json!(with_mime(&golden["resource_templates"])))
    );
}

#[test]
fn prompts_match_the_golden_list() {
    let golden = golden();
    let expected = golden["prompts"].as_array().unwrap();
    let listed = prompts::listing();
    for (index, (expected, (prompt, listed))) in
        expected.iter().zip(prompts::PROMPTS.iter().zip(&listed)).enumerate()
    {
        assert_eq!(expected["name"], prompt.name, "prompt {index}");
        assert_eq!(expected["template"], prompt.template, "{}", prompt.name);
        let listing = json!({
            "name": expected["name"],
            "description": expected["description"],
            "arguments": expected["arguments"],
        });
        assert_eq!(text(&listing), text(listed), "{}", prompt.name);
    }
    assert_eq!(expected.len(), listed.len());
}

// -- a server over a scripted node ---------------------------------------------

struct Harness {
    backend: Arc<Scripted>,
    audit: Arc<Recorded>,
    server: McpServer,
}

fn harness_with(
    who: Principal,
    config: McpConfig,
    answer: impl Fn(&Call) -> Result<(u16, Value), BackendError> + Send + Sync + 'static,
) -> Harness {
    let backend = Scripted::new(answer);
    let audit = Arc::new(Recorded::default());
    let sink: Arc<dyn AuditSink> = audit.clone();
    let server = McpServer::new(ToolContext {
        client: TailcamClient::new(backend.clone()),
        principal: who,
        config,
        transport: Transport::StreamableHttp,
        client_name: Some("unit-test".to_string()),
        protocol_version: "2025-03-26".to_string(),
        audit: Some(sink),
    });
    Harness { backend, audit, server }
}

/// A one-camera node, as far as the tools under test look.
fn node(call: &Call) -> Result<(u16, Value), BackendError> {
    let camera = json!({
        "id": "synthetic-0", "name": "Synthetic Camera", "status": "online", "fps": 15.0,
        "width": 1280, "height": 720, "recording": false, "motion_enabled": true,
        "last_error": null, "host": "cam", "proxy_prefix": "",
    });
    Ok(match (call.method.as_str(), call.path.as_str()) {
        ("GET", "/api/system") => (
            200,
            json!({"host": "cam", "version": "2.0.0", "tailscale_running": false,
                   "media_bytes": 3145728, "access_url": ""}),
        ),
        ("GET", "/api/cameras") => (200, json!([camera])),
        ("GET", "/api/cameras/synthetic-0") => (200, camera),
        ("POST", "/api/cameras/synthetic-0/snapshot") => (200, json!({"ok": true, "media_id": 7})),
        ("POST", "/api/cameras/synthetic-0/restart") => (200, json!({"ok": true})),
        ("GET", "/api/v1/fleet/nodes/local/audit") => (200, json!([])),
        ("GET", "/api/ai") => (
            501,
            json!({"detail": "AI settings is not available in this TailCam build yet",
                   "code": "not_implemented"}),
        ),
        ("GET", path) if path.starts_with("/api/cameras/") => {
            (404, json!({"detail": "Camera not found"}))
        }
        _ => (404, json!({"detail": "not found"})),
    })
}

fn over_node(who: Principal) -> Harness {
    harness_with(who, McpConfig::default(), node)
}

fn admin() -> Principal {
    principal(true, &[Role::Viewer, Role::Operator, Role::Admin])
}

fn object(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap()
}

fn rpc(server: &McpServer, method: &str, params: Value) -> Value {
    let message = object(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}));
    block_on(server.handle(&message)).unwrap()
}

fn call(server: &McpServer, tool: &str, arguments: Value) -> Value {
    let reply = rpc(server, "tools/call", json!({"name": tool, "arguments": arguments}));
    reply["result"].clone()
}

fn error_code(result: &Value) -> &str {
    assert_eq!(result["isError"], true, "{result}");
    result["structuredContent"]["error"]["code"].as_str().unwrap()
}

fn visible(who: Principal) -> Vec<&'static str> {
    let listed = rpc(&over_node(who).server, "tools/list", json!({}));
    let names: Vec<String> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_string())
        .collect();
    tools::registry()
        .iter()
        .map(|tool| tool.name)
        .filter(|name| names.iter().any(|listed| listed == name))
        .collect()
}

fn tools_up_to(rank: u8) -> Vec<&'static str> {
    tools::registry()
        .iter()
        .filter(|tool| tool.min_role.rank() <= rank)
        .map(|tool| tool.name)
        .collect()
}

// -- the role gate -------------------------------------------------------------

#[test]
fn the_role_check_is_by_rank() {
    let cases: [(&[Role], [bool; 3]); 7] = [
        (&[], [false, false, false]),
        (&[Role::Viewer], [true, false, false]),
        (&[Role::Operator], [true, true, false]),
        (&[Role::Viewer, Role::Operator], [true, true, false]),
        // An admin-only grant may use viewer and operator tools here, unlike
        // on the HTTP routes.
        (&[Role::Admin], [true, true, true]),
        (&[Role::Admin, Role::Viewer], [true, true, true]),
        (&[Role::Viewer, Role::Operator, Role::Admin], [true, true, true]),
    ];
    for (roles, expected) in cases {
        let who = principal(true, roles);
        let got = [Role::Viewer, Role::Operator, Role::Admin].map(|min| authorized(&who, min));
        assert_eq!(got, expected, "{roles:?}");
    }
}

#[test]
fn an_unverified_principal_is_authorized_for_nothing() {
    let who = principal(false, &[Role::Viewer, Role::Operator, Role::Admin]);
    for min in [Role::Viewer, Role::Operator, Role::Admin] {
        assert!(!authorized(&who, min));
    }
}

#[test]
fn the_tool_list_is_filtered_by_rank() {
    assert_eq!(visible(principal(true, &[])), Vec::<&str>::new());
    assert_eq!(visible(principal(false, &[Role::Admin])), Vec::<&str>::new());
    assert_eq!(visible(principal(true, &[Role::Viewer])), tools_up_to(1));
    assert_eq!(visible(principal(true, &[Role::Viewer, Role::Operator])), tools_up_to(2));
    assert_eq!(visible(principal(true, &[Role::Operator])), tools_up_to(2));
    assert_eq!(visible(principal(true, &[Role::Admin])), tools_up_to(3));
    assert_eq!(tools_up_to(3).len(), tools::registry().len());
    assert!(tools_up_to(1).len() < tools_up_to(2).len());
    assert!(tools_up_to(2).len() < tools_up_to(3).len());
}

#[test]
fn every_tool_refuses_a_caller_below_its_role_before_reaching_the_node() {
    for (who, rank) in [
        (principal(true, &[]), 0),
        (principal(true, &[Role::Viewer]), 1),
        (principal(true, &[Role::Viewer, Role::Operator]), 2),
        (principal(false, &[Role::Admin]), 0),
    ] {
        let verified = who.verified;
        let harness = over_node(who);
        for tool in tools::registry().iter().filter(|tool| tool.min_role.rank() > rank) {
            let result = call(&harness.server, tool.name, json!({"confirm": true}));
            let error = &result["structuredContent"]["error"];
            assert_eq!(result["isError"], true, "{}", tool.name);
            let (code, message) = if !verified {
                (errors::UNAUTHORIZED, "a verified principal is required".to_string())
            } else if tool.min_role == Role::Admin {
                (errors::ADMIN_REQUIRED, format!("'{}' requires the admin role", tool.name))
            } else {
                let role = tool.min_role.as_str();
                (errors::UNAUTHORIZED, format!("'{}' requires the {role} role", tool.name))
            };
            assert_eq!(error["code"], code, "{}", tool.name);
            assert_eq!(error["message"], message, "{}", tool.name);
            assert_eq!(error["retryable"], false);
        }
        assert!(harness.backend.calls().is_empty(), "a refused tool reached the node");
        assert!(harness.audit.0.lock().unwrap().is_empty());
    }
}

#[test]
fn a_refusal_is_a_result_with_the_exact_envelope() {
    let harness = over_node(principal(true, &[Role::Viewer]));
    let result = call(&harness.server, "get_audit_log", json!({}));
    assert_eq!(
        text(&result),
        concat!(
            r#"{"content":[{"type":"text","text":"Error [tailcam.admin_required]: "#,
            r#"'get_audit_log' requires the admin role"}],"structuredContent":{"ok":false,"#,
            r#""error":{"code":"tailcam.admin_required","message":"#,
            r#""'get_audit_log' requires the admin role","retryable":false}},"isError":true}"#
        )
    );
}

#[test]
fn resources_and_prompts_ask_for_no_role_except_the_audit_resource() {
    // Preserved from 1.x: a verified caller with no role at all can read
    // resources and prompts.
    let harness = over_node(principal(true, &[]));
    let read = rpc(&harness.server, "resources/read", json!({"uri": "tailcam://system"}));
    assert_eq!(read["result"]["contents"][0]["mimeType"], "application/json");
    assert_eq!(
        rpc(&harness.server, "resources/list", json!({}))["result"]["resources"][0]["uri"],
        "tailcam://system"
    );
    assert!(rpc(&harness.server, "prompts/get", json!({"name": "tailcam_fleet_triage"}))["result"]
        ["messages"][0]["content"]["text"]
        .is_string());

    for who in [
        principal(true, &[]),
        principal(true, &[Role::Viewer, Role::Operator]),
        principal(false, &[Role::Admin]),
    ] {
        let harness = over_node(who);
        let denied =
            rpc(&harness.server, "resources/read", json!({"uri": "tailcam://audit/recent"}));
        assert_eq!(denied["error"]["code"], protocol::INTERNAL_ERROR);
        assert_eq!(denied["error"]["message"], "audit resource requires admin role");
        assert_eq!(denied["error"]["data"]["code"], errors::ADMIN_REQUIRED);
        assert!(harness.backend.calls().is_empty());
    }
    let allowed =
        rpc(&over_node(admin()).server, "resources/read", json!({"uri": "tailcam://audit/recent"}));
    assert_eq!(allowed["result"]["contents"][0]["text"], "{\n  \"audit\": []\n}");
}

// -- protocol ------------------------------------------------------------------

#[test]
fn initialize_is_pure_and_negotiates() {
    let harness = over_node(admin());
    let reply = rpc(&harness.server, "initialize", json!({"protocolVersion": "2024-11-05"}));
    assert_eq!(
        text(&reply["result"]),
        text(&json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {
                "tools": {"listChanged": false},
                "resources": {"listChanged": false, "subscribe": false},
                "prompts": {"listChanged": false},
            },
            "serverInfo": {"name": "tailcam", "title": "TailCam", "version": tailcam_core::VERSION},
            "instructions": INSTRUCTIONS,
        }))
    );
    let unknown = rpc(&harness.server, "initialize", json!({"protocolVersion": "1999-01-01"}));
    assert_eq!(unknown["result"]["protocolVersion"], PROTOCOL_VERSION);
    assert!(harness.backend.calls().is_empty());
}

#[test]
fn protocol_errors_have_their_codes_and_messages() {
    let harness = over_node(admin());
    let error = |method: &str, params: Value| rpc(&harness.server, method, params)["error"].clone();
    assert_eq!(
        error("no/such/method", json!({})),
        json!({"code": -32601, "message": "method not found: no/such/method"})
    );
    assert_eq!(
        error("tools/call", json!({"name": "nope"})),
        json!({"code": -32602, "message": "unknown tool: nope"})
    );
    assert_eq!(
        error("tools/call", json!({})),
        json!({"code": -32602, "message": "tools/call requires a string 'name'"})
    );
    assert_eq!(
        error("tools/call", json!({"name": "get_system_status", "arguments": [1]})),
        json!({"code": -32602, "message": "'arguments' must be an object"})
    );
    assert_eq!(
        error("prompts/get", json!({"name": "nope"})),
        json!({"code": -32602, "message": "unknown prompt: nope"})
    );
    assert_eq!(
        error("prompts/get", json!({})),
        json!({"code": -32602, "message": "prompts/get requires a string 'name'"})
    );
    assert_eq!(
        error("resources/read", json!({})),
        json!({"code": -32602, "message": "resources/read requires a string 'uri'"})
    );
    let missing = error("resources/read", json!({"uri": "tailcam://cameras/nope"}));
    assert_eq!(missing["code"], RESOURCE_NOT_FOUND);
    assert_eq!(
        missing["data"],
        json!({"code": "tailcam.camera_unknown", "message": "Camera not found",
               "retryable": false, "status_code": 404})
    );
    let unknown = error("resources/read", json!({"uri": "tailcam://nope"}));
    assert_eq!(unknown["code"], RESOURCE_NOT_FOUND);
    assert_eq!(unknown["message"], "Unknown resource: tailcam://nope");
}

#[test]
fn falsy_arguments_and_params_read_as_empty() {
    let harness = over_node(admin());
    for arguments in [json!(null), json!(0), json!(""), json!([]), json!(false), json!({})] {
        let reply = rpc(
            &harness.server,
            "tools/call",
            json!({"name": "get_system_status", "arguments": arguments}),
        );
        assert_eq!(reply["result"]["isError"], false, "{arguments}");
    }
    for params in [json!(null), json!([1, 2]), json!("x"), json!(7)] {
        assert_eq!(rpc(&harness.server, "ping", params.clone())["result"], json!({}), "{params}");
        assert_eq!(rpc(&harness.server, "tools/call", params)["error"]["code"], -32602);
    }
}

#[test]
fn a_message_without_an_id_is_carried_out_but_not_answered() {
    let harness = over_node(admin());
    let handle = |message: Value| block_on(harness.server.handle(&object(message)));
    assert_eq!(handle(json!({"jsonrpc": "2.0", "method": "notifications/initialized"})), None);
    assert_eq!(handle(json!({"jsonrpc": "2.0", "method": "no/such/method"})), None);
    assert_eq!(handle(json!({"jsonrpc": "2.0"})), None);
    assert_eq!(
        handle(json!({"jsonrpc": "2.0", "id": null, "method": "ping"})),
        Some(json!({"jsonrpc": "2.0", "id": null, "result": {}}))
    );
    assert_eq!(
        handle(json!({"jsonrpc": "2.0", "id": 7})),
        Some(json!({"jsonrpc": "2.0", "id": 7,
                    "error": {"code": -32600, "message": "missing or invalid 'method'"}}))
    );
    assert_eq!(
        handle(json!({"id": "a", "method": 5})).map(|reply| reply["error"]["code"].clone()),
        Some(json!(-32600))
    );
    // The tool ran even though nothing was sent back.
    assert!(harness.backend.calls().is_empty());
    let silent = json!({"method": "tools/call", "params": {"name": "get_system_status"}});
    assert_eq!(handle(silent), None);
    assert_eq!(harness.backend.lines(), ["GET /api/system"]);
}

// -- tools -----------------------------------------------------------------------

#[test]
fn a_tool_result_is_a_summary_and_the_data() {
    let harness = over_node(principal(true, &[Role::Viewer]));
    let result = call(&harness.server, "get_system_status", json!({}));
    assert_eq!(result["isError"], false);
    assert_eq!(
        result["content"],
        json!([{"type": "text",
                "text": "cam v2.0.0 · tailscale stopped · 3 MB media · access n/a"}])
    );
    assert_eq!(result["structuredContent"]["ok"], true);
    assert_eq!(result["structuredContent"]["system"]["host"], "cam");
    assert_eq!(text(&result).find("\"content\""), Some(1));
}

#[test]
fn summaries_print_values_as_python_printed_them() {
    let harness = over_node(principal(true, &[Role::Viewer]));
    let listed = call(&harness.server, "list_cameras", json!({}));
    assert_eq!(
        listed["content"][0]["text"],
        "1 camera(s):\n- synthetic-0 (Synthetic Camera) on cam: online [motion]"
    );
    let inspected = call(&harness.server, "inspect_camera", json!({"camera_id": "synthetic-0"}));
    assert_eq!(
        inspected["content"][0]["text"],
        "synthetic-0 (Synthetic Camera): online 1280x720@15.0fps"
    );
    assert_eq!(
        inspected["structuredContent"]["stream_hints"],
        json!({"snapshot_url": "/stream/synthetic-0/snapshot.jpg",
               "mjpeg_url": "/stream/synthetic-0.mjpg"})
    );
}

#[test]
fn a_traversing_camera_id_is_refused_without_touching_another_endpoint() {
    let harness = over_node(principal(true, &[Role::Viewer]));
    let result = call(&harness.server, "inspect_camera", json!({"camera_id": "../v1/node/audit"}));
    assert_eq!(error_code(&result), errors::CAMERA_UNKNOWN);
    assert_eq!(result["structuredContent"]["error"]["message"], "invalid camera id");
    // Only the camera list was read; no path was ever built from the id.
    assert_eq!(harness.backend.lines(), ["GET /api/cameras"]);

    let read = rpc(
        &harness.server,
        "resources/read",
        json!({"uri": "tailcam://cameras/../v1/node/audit"}),
    );
    assert_eq!(read["error"]["code"], RESOURCE_NOT_FOUND);
    assert_eq!(read["error"]["data"]["code"], errors::CAMERA_UNKNOWN);
    assert_eq!(harness.backend.lines(), ["GET /api/cameras"]);
}

#[test]
fn a_malformed_proxy_prefix_from_a_node_is_never_spliced_into_a_path() {
    let harness = harness_with(admin(), McpConfig::default(), |call| {
        Ok(match call.path.as_str() {
            "/api/cameras" => (
                200,
                json!([{"id": "0", "name": "Peer cam", "proxy_prefix": "/proxy/x/../../api/v1"}]),
            ),
            _ => (200, json!({"ok": true})),
        })
    });
    let result = call(&harness.server, "capture_snapshot", json!({"camera_id": "0"}));
    assert_eq!(error_code(&result), errors::INVALID_RESPONSE);
    assert_eq!(harness.backend.lines(), ["GET /api/cameras"]);
    assert!(harness.audit.0.lock().unwrap().is_empty());
}

#[test]
fn a_peer_camera_is_acted_on_through_its_node_and_the_local_one_wins() {
    let harness = harness_with(admin(), McpConfig::default(), |call| {
        Ok(match call.path.as_str() {
            "/api/cameras" => (
                200,
                json!([
                    {"id": "0", "proxy_prefix": "/proxy/garage"},
                    {"id": "1", "proxy_prefix": "/proxy/garage"},
                    {"id": 0, "proxy_prefix": ""},
                ]),
            ),
            _ => (200, json!({"ok": true, "media_id": 3})),
        })
    });
    let peer = call(&harness.server, "capture_snapshot", json!({"camera_id": "1"}));
    assert_eq!(peer["structuredContent"]["file_url"], "/proxy/garage/media/3/file");
    // Id "0" exists on both; the camera with no prefix is the local one.
    let local = call(&harness.server, "capture_snapshot", json!({"camera_id": "0"}));
    assert_eq!(local["structuredContent"]["file_url"], "/media/3/file");
    assert_eq!(
        harness.backend.lines(),
        [
            "GET /api/cameras",
            "POST /proxy/garage/api/cameras/1/snapshot",
            "GET /api/cameras",
            "POST /api/cameras/0/snapshot",
        ]
    );
}

#[test]
fn write_tools_act_and_are_audited_with_the_callers_identity() {
    let harness = over_node(admin());
    let result = call(&harness.server, "capture_snapshot", json!({"camera_id": "synthetic-0"}));
    assert_eq!(
        result["structuredContent"],
        json!({"ok": true, "media_id": 7, "file_url": "/media/7/file",
               "camera_id": "synthetic-0"})
    );
    assert_eq!(result["content"][0]["text"], "Captured snapshot media #7 from synthetic-0.");
    let entries = harness.audit.0.lock().unwrap().clone();
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(
        (entry.actor.as_str(), entry.source.as_str(), entry.action.as_str()),
        ("agent@example.com", "tailscale-user", "mcp.capture_snapshot")
    );
    assert_eq!((entry.target.as_str(), entry.result.as_str()), ("synthetic-0", "success"));
    assert_eq!(entry.detail.as_deref(), Some("snapshot media #7"));
    assert_eq!(
        entry.metadata,
        json!({"mcp_transport": "streamable_http", "mcp_tool": "capture_snapshot",
               "mcp_protocol": "2025-03-26", "mcp_client": "unit-test"})
    );
}

#[test]
fn confirmation_is_asked_for_before_anything_happens() {
    let harness = over_node(admin());
    let unconfirmed = call(&harness.server, "restart_camera", json!({"camera_id": "synthetic-0"}));
    assert_eq!(error_code(&unconfirmed), errors::CONFIRMATION_REQUIRED);
    assert_eq!(
        unconfirmed["structuredContent"]["error"]["message"],
        "This action changes state; resend with confirm=true."
    );
    // Only the literal `true` confirms.
    for almost in [json!(1), json!("true"), json!(null)] {
        let result = call(
            &harness.server,
            "restart_camera",
            json!({"camera_id": "synthetic-0", "confirm": almost}),
        );
        assert_eq!(error_code(&result), errors::CONFIRMATION_REQUIRED);
    }
    let scope = call(&harness.server, "reload_node", json!({"node_key": "local"}));
    assert_eq!(
        scope["structuredContent"]["error"]["message"],
        "This action requires confirm_scope=\"reload:local\"."
    );
    let fleet = call(
        &harness.server,
        "reload_fleet_nodes",
        json!({"node_keys": ["a", "b"], "confirm_scope": "reload:fleet:1"}),
    );
    assert_eq!(
        fleet["structuredContent"]["error"]["message"],
        "This action requires confirm_scope=\"reload:fleet:2\"."
    );
    assert!(harness.backend.calls().is_empty());
    assert!(harness.audit.0.lock().unwrap().is_empty());

    let confirmed = call(
        &harness.server,
        "restart_camera",
        json!({"camera_id": "synthetic-0", "confirm": true}),
    );
    assert_eq!(confirmed["isError"], false);
    assert_eq!(
        harness.backend.lines(),
        ["GET /api/cameras", "POST /api/cameras/synthetic-0/restart"]
    );
}

#[test]
fn the_confirmation_switches_can_be_turned_off() {
    let config = McpConfig {
        require_confirm_for_writes: false,
        require_confirm_for_fleet_writes: false,
        ..McpConfig::default()
    };
    let harness = harness_with(admin(), config, |call| {
        Ok(match call.path.as_str() {
            "/api/cameras" => (200, json!([])),
            path if path.ends_with("/actions/reload") => {
                (200, json!({"result": "success", "detail": "capture workers reloaded", "ok": 0}))
            }
            _ => (200, json!({"ok": true})),
        })
    });
    assert_eq!(
        call(&harness.server, "restart_camera", json!({"camera_id": "c"}))["isError"],
        false
    );
    let reloaded = call(&harness.server, "reload_node", json!({"node_key": "garage"}));
    assert_eq!(reloaded["content"][0]["text"], "Reloaded node garage: capture workers reloaded");
    // The node's own keys follow `ok`, and win.
    assert_eq!(
        text(&reloaded["structuredContent"]),
        r#"{"ok":0,"result":"success","detail":"capture workers reloaded"}"#
    );
}

#[test]
fn missing_and_mistyped_arguments_are_tool_errors() {
    let harness = over_node(admin());
    let message = |tool: &str, arguments: Value| {
        let result = call(&harness.server, tool, arguments);
        assert_eq!(error_code(&result), errors::INVALID_REQUEST, "{tool}");
        result["structuredContent"]["error"]["message"].as_str().unwrap().to_string()
    };
    assert_eq!(message("inspect_camera", json!({})), "'camera_id' is required.");
    assert_eq!(message("inspect_camera", json!({"camera_id": "  "})), "'camera_id' is required.");
    assert_eq!(message("inspect_camera", json!({"camera_id": 5})), "'camera_id' is required.");
    assert_eq!(message("get_dataset", json!({})), "'dataset_id' must be an integer.");
    assert_eq!(
        message("get_dataset", json!({"dataset_id": "x"})),
        "'dataset_id' must be an integer."
    );
    assert_eq!(
        message("set_motion_detection", json!({"camera_id": "c", "enabled": "yes"})),
        "'enabled' must be true or false."
    );
    assert_eq!(
        message("update_camera_settings", json!({"camera_id": "c", "name": null})),
        "Provide at least one of name, properties, transform."
    );
    assert_eq!(
        message("reload_fleet_nodes", json!({"node_keys": []})),
        "node_keys must be a non-empty list."
    );
    assert_eq!(
        message("set_ai_config", json!({"confirm": true})),
        "Provide enabled, model, or base_url."
    );
    assert!(harness.backend.calls().is_empty());
}

#[test]
fn a_route_the_node_does_not_serve_yet_is_an_ordinary_tool_error() {
    let harness = over_node(admin());
    let result = call(&harness.server, "get_ai_status", json!({}));
    assert_eq!(
        result["structuredContent"],
        json!({"ok": false, "error": {
            "code": "tailcam.invalid_response",
            "message": "AI settings is not available in this TailCam build yet",
            "retryable": false,
            "status_code": 501,
        }})
    );
}

#[test]
fn a_response_of_the_wrong_shape_is_an_internal_error() {
    let harness = harness_with(admin(), McpConfig::default(), |_| Ok((200, json!([1, 2]))));
    let reply = rpc(&harness.server, "tools/call", json!({"name": "get_system_status"}));
    assert_eq!(reply["error"]["code"], protocol::INTERNAL_ERROR);
    assert!(reply["error"]["message"].as_str().unwrap().starts_with("internal error: "));
}

#[test]
fn limits_are_clamped_to_the_configured_maximum() {
    let config = McpConfig { max_events: 40, max_media: 5, ..McpConfig::default() };
    let harness = harness_with(admin(), config, |_| Ok((200, json!([]))));
    let limit_sent = |tool: &str, arguments: Value| {
        call(&harness.server, tool, arguments);
        let calls = harness.backend.calls();
        let last = calls.last().unwrap();
        last.query.iter().find(|(name, _)| name == "limit").map(|(_, value)| value.clone())
    };
    assert_eq!(limit_sent("list_recent_events", json!({})).as_deref(), Some("25"));
    assert_eq!(limit_sent("list_recent_events", json!({"limit": 500})).as_deref(), Some("40"));
    assert_eq!(limit_sent("list_recent_events", json!({"limit": -3})).as_deref(), Some("1"));
    // Present but not a number is the minimum, not the default.
    assert_eq!(limit_sent("list_recent_events", json!({"limit": null})).as_deref(), Some("1"));
    assert_eq!(limit_sent("list_recent_events", json!({"limit": "7"})).as_deref(), Some("7"));
    assert_eq!(limit_sent("list_recent_media", json!({})).as_deref(), Some("5"));
    assert_eq!(limit_sent("get_audit_log", json!({"limit": 9999})).as_deref(), Some("500"));
    let calls = harness.backend.calls();
    assert_eq!(
        calls[0].query,
        [("limit", "25"), ("offset", "0"), ("scope", "all")]
            .map(|(name, value)| (name.to_string(), value.to_string()))
    );
}

#[test]
fn events_gain_links_only_where_the_owner_can_be_reached() {
    let harness = harness_with(admin(), McpConfig::default(), |_| {
        Ok((
            200,
            json!([
                {"id": 1, "camera_id": "c", "has_thumb": true, "proxy_prefix": "",
                 "recording_id": 9, "label": "person", "confidence": 0.9},
                {"id": 2, "camera_id": "c", "has_thumb": false, "proxy_prefix": "/proxy/p",
                 "recording_id": 4, "recording_proxy_prefix": "/proxy/store", "peak_score": 12.5},
                {"id": 3, "camera_id": "c", "recording_id": 5, "recording_host": "gone"},
                {"id": 4, "camera_id": "c", "recording_id": null},
            ]),
        ))
    });
    let result = call(&harness.server, "list_recent_events", json!({}));
    let events = result["structuredContent"]["events"].as_array().unwrap();
    assert_eq!(events[0]["thumbnail_url"], "/events/1/thumbnail");
    assert_eq!(events[0]["recording_url"], "/media/9/file");
    assert_eq!(events[1].get("thumbnail_url"), None);
    assert_eq!(events[1]["recording_url"], "/proxy/store/media/4/file");
    // A known owner that cannot currently be resolved gets no link.
    assert_eq!(events[2].get("recording_url"), None);
    assert_eq!(events[3].get("recording_url"), None);
    assert_eq!(
        result["content"][0]["text"],
        "4 event(s):\n- #1 c: person (0.9)\n- #2 c: motion (12.5)\n- #3 c: motion (None)\n- #4 c: motion (None)"
    );
}

#[test]
fn version_drift_orders_versions_numerically() {
    let harness = harness_with(admin(), McpConfig::default(), |call| {
        Ok(match call.path.as_str() {
            "/api/hosts" => (
                200,
                json!([
                    {"node_key": "local", "host": "hub", "version": "1.10.0"},
                    {"node_key": "a", "host": "a", "version": "1.9.0"},
                    {"node_key": "b", "host": "b", "version": null},
                    {"node_key": "c", "host": "c", "version": "1.10.0"},
                ]),
            ),
            _ => (501, json!({"detail": "later"})),
        })
    });
    let result = call(&harness.server, "check_fleet_version_drift", json!({}));
    assert_eq!(result["content"][0]["text"], "1 of 4 node(s) behind 1.10.0.");
    assert_eq!(
        result["structuredContent"],
        json!({"ok": true, "latest": "1.10.0", "update_available": false,
               "drift": [{"node_key": "a", "host": "a", "version": "1.9.0"}],
               "versions": ["1.9.0", "1.10.0"]})
    );
}

#[test]
fn fleet_health_reports_offline_peers_without_calling_them() {
    let harness = harness_with(admin(), McpConfig::default(), |call| {
        Ok(match call.path.as_str() {
            "/api/hosts" => (
                200,
                json!([
                    {"node_key": "local", "online": true},
                    {"node_key": "attic", "online": false},
                    {"node_key": "shed", "online": true},
                ]),
            ),
            "/api/v1/fleet/nodes/local/health" => (
                200,
                json!({"version": "2", "camera_online": 1, "camera_total": 2,
                       "issues": [{"severity": "warning", "summary": "1 camera offline"}]}),
            ),
            _ => (502, json!({"detail": "peer unreachable"})),
        })
    });
    let result = call(&harness.server, "summarize_fleet_health", json!({}));
    assert_eq!(
        result["content"][0]["text"],
        "3 node(s): 1 error(s), 1 warning(s). local: 1 camera offline; attic: node offline"
    );
    assert_eq!(
        harness.backend.lines(),
        [
            "GET /api/hosts",
            "GET /api/v1/fleet/nodes/local/health",
            "GET /api/v1/fleet/nodes/shed/health"
        ]
    );
    let nodes = &result["structuredContent"]["nodes"];
    assert_eq!(nodes[1], json!({"node_key": "attic", "reachable": false}));
    assert_eq!(nodes[2]["error"]["code"], errors::PEER_UNREACHABLE);
    assert_eq!(nodes[2]["error"]["retryable"], true);
}

// -- the Python server's own answers -------------------------------------------

/// Replays `fixtures/python_cases.json`: exchanges recorded from the 1.x
/// server core by `fixtures/record_python_cases.py`, over canned node
/// responses. For each case the response must be the same text (so the same
/// values, key order and number formatting), and the requests made to the
/// node and the audit records written must be the same too.
#[test]
fn recorded_python_exchanges_are_reproduced() {
    let recorded: Value =
        serde_json::from_str(include_str!("../../fixtures/python_cases.json")).unwrap();
    let base = recorded["base_routes"].as_array().unwrap();
    let cases = recorded["cases"].as_array().unwrap();
    let mut failures = Vec::new();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        // A case's own routes are tried before the shared ones.
        let mut routes = case["routes"].as_array().unwrap().clone();
        routes.extend(base.iter().cloned());
        let roles: Vec<Role> = case["roles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|role| role_named(role.as_str().unwrap()))
            .collect();
        let who = principal(case["verified"].as_bool().unwrap(), &roles);
        let config: McpConfig = serde_json::from_value(case["config"].clone()).unwrap();
        let harness = harness_with(who, config, move |call| {
            let route = routes.iter().find(|route| {
                route["method"] == call.method.as_str() && route["path"] == call.path.as_str()
            });
            Ok(match route {
                Some(route) => (route["status"].as_u64().unwrap() as u16, route["body"].clone()),
                None => (404, json!({"detail": "not found"})),
            })
        });

        let message = case["message"].as_object().unwrap();
        let response = block_on(harness.server.handle(message)).unwrap_or(Value::Null);
        if text(&response) != text(&case["response"]) {
            failures.push(format!(
                "{name}: response\n  python: {}\n  rust:   {}",
                text(&case["response"]),
                text(&response)
            ));
        }
        let calls: Vec<Value> = harness
            .backend
            .calls()
            .into_iter()
            .map(|call| {
                let query: Vec<Value> =
                    call.query.iter().map(|(name, value)| json!([name, value])).collect();
                json!({"method": call.method, "path": call.path, "query": query, "body": call.body})
            })
            .collect();
        if json!(calls) != case["calls"] {
            failures.push(format!(
                "{name}: requests\n  python: {}\n  rust:   {}",
                text(&case["calls"]),
                text(&json!(calls))
            ));
        }
        let audit: Vec<Value> = harness
            .audit
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|entry| {
                json!({
                    "actor": entry.actor, "source": entry.source, "action": entry.action,
                    "target": entry.target, "result": entry.result, "detail": entry.detail,
                    "metadata": entry.metadata,
                })
            })
            .collect();
        if json!(audit) != case["audit"] {
            failures.push(format!(
                "{name}: audit\n  python: {}\n  rust:   {}",
                text(&case["audit"]),
                text(&json!(audit))
            ));
        }
    }
    assert!(cases.len() > 100, "the recorded cases went missing");
    assert!(failures.is_empty(), "{} mismatch(es):\n{}", failures.len(), failures.join("\n"));
}
