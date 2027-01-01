"""The Model Context Protocol endpoint for agents.

Stateless Streamable HTTP: no session id, every POST self-contained, identity
and roles re-derived on each request.
Source: src/tailcam/mcp/ (server.py, transport_http.py, tools.py).
"""

from __future__ import annotations

import json
from collections.abc import Callable
from typing import Any

import pytest
from harness import openapi
from harness.client import identity
from harness.node import Node

GOLDEN = json.loads((openapi.CONTRACT_DIR / "golden" / "mcp.json").read_text(encoding="utf-8"))
VERSION_HEADER = "mcp-protocol-version"


@pytest.fixture(scope="module")
def node(make_module_node: Callable[..., Node]) -> Node:
    return make_module_node("mcp", config={"mcp": {"enabled": True, "http_enabled": True}})


def rpc(node: Node, body: Any, **kwargs: Any):
    return node.client.request("POST", "/mcp", json=body, **kwargs)


def call(node: Node, method: str, params: dict | None = None, **kwargs: Any) -> dict:
    message: dict[str, Any] = {"jsonrpc": "2.0", "id": 1, "method": method}
    if params is not None:
        message["params"] = params
    response = rpc(node, message, expect=200, **kwargs)
    body = response.json()
    assert body["jsonrpc"] == "2.0" and body["id"] == 1
    return body


def test_disabled_by_default_and_toggled_without_a_restart(make_node) -> None:
    node = make_node("mcp-off")
    settings = node.client.get("/api/mcp", expect=200).json()
    assert settings["enabled"] is True and settings["http_enabled"] is False
    assert settings["tools_count"] == len(GOLDEN["tools"])
    disabled = rpc(node, {"jsonrpc": "2.0", "id": 1, "method": "ping"}, expect=404)
    assert disabled.json()["error"]["code"] == -32600
    assert rpc(node, {}, expect=404)
    assert node.client.request("GET", "/mcp", expect=404).json()["error"]["code"] == -32600

    enabled = node.client.post("/api/mcp", json={"http_enabled": True}, expect=200).json()
    assert enabled["http_live"] is True
    assert (
        rpc(node, {"jsonrpc": "2.0", "id": 1, "method": "ping"}, expect=200).json()["result"] == {}
    )


def test_initialize_negotiates_and_describes_the_server(node: Node) -> None:
    response = rpc(
        node,
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"protocolVersion": "2025-03-26", "clientInfo": {"name": "conformance"}},
        },
        expect=200,
    )
    result = response.json()["result"]
    assert result["protocolVersion"] == "2025-03-26"  # echoed because it is supported
    assert response.headers[VERSION_HEADER] == "2025-03-26"
    assert response.headers["cache-control"] == "no-store"
    assert "mcp-session-id" not in response.headers
    assert result["capabilities"] == {
        "tools": {"listChanged": False},
        "resources": {"listChanged": False, "subscribe": False},
        "prompts": {"listChanged": False},
    }
    assert result["serverInfo"]["name"] == GOLDEN["server_name"]
    assert result["serverInfo"]["version"] == node.system()["version"]
    assert result["instructions"] == GOLDEN["instructions"]

    unknown = call(node, "initialize", {"protocolVersion": "1999-01-01"})
    assert unknown["result"]["protocolVersion"] == GOLDEN["protocol_version"]


def test_every_request_states_its_own_protocol_revision(node: Node) -> None:
    ping = {"jsonrpc": "2.0", "id": 1, "method": "ping"}
    for version in GOLDEN["supported_protocol_versions"]:
        response = rpc(node, ping, headers={"MCP-Protocol-Version": version}, expect=200)
        assert response.headers[VERSION_HEADER] == version
    # No header: the spec's backwards-compatibility default.
    assert rpc(node, ping, expect=200).headers[VERSION_HEADER] == "2025-03-26"
    rejected = rpc(node, ping, headers={"MCP-Protocol-Version": "1999-01-01"}, expect=400)
    assert rejected.json()["error"]["code"] == -32600
    # A session id from a client written for a stateful server is ignored.
    assert rpc(node, ping, headers={"Mcp-Session-Id": "abc"}, expect=200).json()["result"] == {}


def test_tools_can_be_called_without_initializing_first(node: Node) -> None:
    result = call(node, "tools/call", {"name": "get_system_status", "arguments": {}})["result"]
    assert result["isError"] is False
    assert result["content"][0]["type"] == "text"
    assert result["structuredContent"]["system"]["host"] == node.name


def test_tool_list_matches_the_golden_definitions(node: Node) -> None:
    tools = call(node, "tools/list")["result"]["tools"]
    expected = [
        {
            "name": tool["name"],
            "title": tool["title"],
            "description": tool["description"],
            "inputSchema": tool["inputSchema"],
            "annotations": {"title": tool["title"], "readOnlyHint": not tool["write"]},
        }
        for tool in GOLDEN["tools"]
    ]
    assert [tool["name"] for tool in tools] == [tool["name"] for tool in expected]
    assert tools == expected


@pytest.mark.parametrize(
    ("roles", "visible"),
    [(["viewer"], {"viewer"}), (["viewer", "operator"], {"viewer", "operator"}), ([], set())],
)
def test_tool_list_is_filtered_by_role(node: Node, roles: list[str], visible: set[str]) -> None:
    tools = call(node, "tools/list", headers=identity("agent@example.com", roles=roles))["result"][
        "tools"
    ]
    assert [tool["name"] for tool in tools] == [
        tool["name"] for tool in GOLDEN["tools"] if tool["min_role"] in visible
    ]


def test_mcp_ranks_roles(node: Node) -> None:
    # Unlike the HTTP routes, an admin-only grant can use viewer tools here.
    tools = call(node, "tools/list", headers=identity("agent@example.com", roles=["admin"]))
    assert len(tools["result"]["tools"]) == len(GOLDEN["tools"])


def test_unverified_callers_are_rejected_before_any_tool_runs(node: Node) -> None:
    response = rpc(
        node,
        {"jsonrpc": "2.0", "id": 1, "method": "tools/list"},
        headers={"Host": "cam.tail1234.ts.net"},
        expect=401,
    )
    assert response.json()["error"] == {
        "code": -32600,
        "message": "a verified Tailscale principal is required",
    }


def test_tool_failures_are_results_not_protocol_errors(node: Node) -> None:
    viewer = identity("agent@example.com", roles=["viewer"])
    denied = call(node, "tools/call", {"name": "get_audit_log", "arguments": {}}, headers=viewer)
    assert denied["result"]["isError"] is True
    assert denied["result"]["structuredContent"] == {
        "ok": False,
        "error": {
            "code": "tailcam.admin_required",
            "message": "'get_audit_log' requires the admin role",
            "retryable": False,
        },
    }
    unconfirmed = call(
        node, "tools/call", {"name": "restart_camera", "arguments": {"camera_id": "synthetic-0"}}
    )
    assert unconfirmed["result"]["isError"] is True
    assert unconfirmed["result"]["structuredContent"]["error"]["code"] == (
        "tailcam.confirmation_required"
    )


def test_write_tools_act_on_the_node_and_are_audited(node: Node) -> None:
    camera = node.camera_id()
    result = call(
        node, "tools/call", {"name": "capture_snapshot", "arguments": {"camera_id": camera}}
    )
    assert result["result"]["isError"] is False, result
    assert node.client.get("/api/media", params={"media_type": "snapshot"}).json()
    actions = [entry["action"] for entry in node.client.get("/api/v1/node/audit").json()]
    assert "mcp.capture_snapshot" in actions


def test_camera_ids_cannot_escape_into_other_endpoints(node: Node) -> None:
    # Tools call the node in-process as a trusted local admin, so the MCP layer
    # is the only role gate. A traversing id must never reach an admin route.
    viewer = identity("agent@example.com", roles=["viewer"])
    result = call(
        node,
        "tools/call",
        {"name": "inspect_camera", "arguments": {"camera_id": "../v1/node/audit"}},
        headers=viewer,
    )["result"]
    assert result["isError"] is True
    assert result["structuredContent"]["error"]["code"] == "tailcam.camera_unknown"


def test_protocol_errors(node: Node) -> None:
    assert call(node, "no/such/method")["error"]["code"] == -32601
    assert call(node, "tools/call", {"name": "nope"})["error"] == {
        "code": -32602,
        "message": "unknown tool: nope",
    }
    assert call(node, "tools/call", {})["error"]["code"] == -32602
    assert call(node, "prompts/get", {"name": "nope"})["error"]["code"] == -32602
    missing = call(node, "resources/read", {"uri": "tailcam://cameras/nope"})["error"]
    assert missing["code"] == -32002
    assert missing["data"]["code"] == "tailcam.camera_unknown"

    parse = node.client.request(
        "POST", "/mcp", content=b"{nope", headers={"content-type": "application/json"}, expect=400
    )
    assert parse.json()["error"] == {"code": -32700, "message": "parse error"}
    not_object = rpc(node, "hello", expect=400)
    assert not_object.json()["error"]["code"] == -32600
    no_method = rpc(node, {"jsonrpc": "2.0", "id": 7}, expect=200).json()
    assert no_method["id"] == 7 and no_method["error"]["code"] == -32600


def test_notifications_get_no_body_and_null_id_is_still_a_request(node: Node) -> None:
    accepted = rpc(node, {"jsonrpc": "2.0", "method": "notifications/initialized"}, expect=202)
    assert accepted.content == b""
    assert rpc(node, {"jsonrpc": "2.0", "method": "no/such/method"}, expect=202).content == b""
    null_id = rpc(node, {"jsonrpc": "2.0", "id": None, "method": "ping"}, expect=200).json()
    assert null_id == {"jsonrpc": "2.0", "id": None, "result": {}}


def test_batches_answer_requests_and_skip_notifications(node: Node) -> None:
    response = rpc(
        node,
        [
            {"jsonrpc": "2.0", "id": 1, "method": "ping"},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "nope"},
        ],
        expect=200,
    ).json()
    assert response == [
        {"jsonrpc": "2.0", "id": 1, "result": {}},
        {"jsonrpc": "2.0", "id": 2, "error": {"code": -32601, "message": "method not found: nope"}},
    ]


def test_sse_is_used_only_when_json_is_not_acceptable(node: Node) -> None:
    ping = {"jsonrpc": "2.0", "id": 3, "method": "ping"}
    sse = rpc(node, ping, headers={"Accept": "text/event-stream"}, expect=200)
    assert sse.headers["content-type"].startswith("text/event-stream")
    assert sse.text.startswith("event: message\ndata: ") and sse.text.endswith("\n\n")
    assert json.loads(sse.text.split("data: ", 1)[1]) == {"jsonrpc": "2.0", "id": 3, "result": {}}
    both = rpc(node, ping, headers={"Accept": "application/json, text/event-stream"}, expect=200)
    assert both.headers["content-type"].startswith("application/json")


def test_only_post_is_offered(node: Node) -> None:
    for method in ("GET", "DELETE"):
        response = node.client.request(method, "/mcp", expect=405)
        assert response.headers["allow"] == "POST"


def test_resources_and_prompts_match_the_golden_lists(node: Node) -> None:
    resources = call(node, "resources/list")["result"]["resources"]
    assert resources == [{**r, "mimeType": "application/json"} for r in GOLDEN["resources"]]
    templates = call(node, "resources/templates/list")["result"]["resourceTemplates"]
    assert templates == [
        {**t, "mimeType": "application/json"} for t in GOLDEN["resource_templates"]
    ]
    prompts = call(node, "prompts/list")["result"]["prompts"]
    assert prompts == [
        {"name": p["name"], "description": p["description"], "arguments": p["arguments"]}
        for p in GOLDEN["prompts"]
    ]

    system = call(node, "resources/read", {"uri": "tailcam://system"})["result"]["contents"][0]
    assert system["mimeType"] == "application/json"
    assert json.loads(system["text"])["host"] == node.name

    triage = call(node, "prompts/get", {"name": "tailcam_fleet_triage"})["result"]
    assert triage["messages"][0]["role"] == "user"
    assert triage["messages"][0]["content"]["type"] == "text"


def test_stdio_transport_speaks_the_same_protocol(node: Node) -> None:
    lines = "\n".join(
        json.dumps(message)
        for message in (
            {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
            {
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "get_system_status", "arguments": {}},
            },
        )
    )
    node.extra_env["TAILCAM_URL"] = node.url
    try:
        result = node.cli("mcp", "stdio", stdin=lines + "\n", timeout=60)
    finally:
        node.extra_env.pop("TAILCAM_URL", None)
    assert result.returncode == 0, result.stderr
    replies = [json.loads(line) for line in result.stdout.splitlines() if line.strip()]
    assert [reply["id"] for reply in replies] == [1, 2, 3]  # the notification got no reply
    assert replies[0]["result"]["serverInfo"]["name"] == GOLDEN["server_name"]
    assert len(replies[1]["result"]["tools"]) == len(GOLDEN["tools"])  # stdio is a local admin
    assert replies[2]["result"]["structuredContent"]["system"]["host"] == node.name
