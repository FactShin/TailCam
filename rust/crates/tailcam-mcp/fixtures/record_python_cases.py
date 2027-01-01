"""Record what the Python MCP server answers, as test vectors for the Rust port.

Each case is one JSON-RPC message served by the 1.x server core
(``tailcam.mcp.server.McpServer``) over the real ``TailcamClient``, with the
node's HTTP API replaced by canned responses. What is recorded: the response,
every request the tools made (method, path as sent, query, body) and every
audit record. ``src/server/tests.rs`` replays the same cases against the Rust
core and compares all three.

Run from the repository root with the Python package importable::

    python rust/crates/tailcam-mcp/fixtures/record_python_cases.py

It rewrites ``python_cases.json`` next to this file. Nothing here depends on
the clock: events are dated 1970 or 2100.
"""

from __future__ import annotations

import asyncio
import json
import sys
from pathlib import Path
from typing import Any
from urllib.parse import parse_qsl

import httpx

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parents[3] / "src"))

from tailcam.config import MCPConfig  # noqa: E402
from tailcam.mcp.client import TailcamClient  # noqa: E402
from tailcam.mcp.server import McpServer  # noqa: E402
from tailcam.security.principal import RequestPrincipal, TailCamRole  # noqa: E402

FAR_FUTURE = 4102444800.0  # 2100-01-01

SYSTEM = {
    "host": "hub",
    "version": "1.10.0",
    "tailscale_running": True,
    "media_bytes": 5368709,
    "access_url": "https://hub.tail1.ts.net:8443/",
}

HOSTS = [
    {
        "host": "hub",
        "node_key": "local",
        "kind": "local",
        "online": True,
        "version": "1.10.0",
        "camera_count": 2,
        "proxy_prefix": "",
    },
    {
        "host": "garage.tail1.ts.net",
        "node_key": "garage",
        "kind": "peer",
        "online": True,
        "version": "1.9.2",
        "camera_count": 1,
        "proxy_prefix": "/proxy/garage",
    },
    {
        "host": "attic",
        "node_key": "attic",
        "kind": "peer",
        "online": False,
        "version": None,
        "proxy_prefix": "/proxy/attic",
    },
    {
        "host": "shed",
        "node_key": "shed",
        "kind": "peer",
        "online": True,
        "version": "1.10.0-rc.1",
        "camera_count": 0,
        "proxy_prefix": "/proxy/shed",
    },
]

CAMERAS = [
    {
        "id": "0",
        "name": "Front door",
        "status": "online",
        "fps": 15.0,
        "width": 1280,
        "height": 720,
        "recording": True,
        "motion_enabled": True,
        "last_error": None,
        "host": "hub",
        "proxy_prefix": "",
    },
    {
        "id": "/dev/video2",
        "name": 'Yard "north"',
        "status": "degraded",
        "fps": 4.875,
        "width": 640,
        "height": 480,
        "recording": False,
        "motion_enabled": False,
        "last_error": "no frames for 12s",
        "host": "",
        "proxy_prefix": "",
    },
    {
        "id": "0",
        "name": "Garage",
        "status": "online",
        "fps": 30.0,
        "width": 1920,
        "height": 1080,
        "recording": False,
        "motion_enabled": True,
        "last_error": None,
        "host": "garage.tail1.ts.net",
        "proxy_prefix": "/proxy/garage",
    },
    {
        "id": "usb cam#1",
        "name": "Café",
        "status": "offline",
        "fps": 0.0,
        "width": 0,
        "height": 0,
        "recording": False,
        "motion_enabled": False,
        "last_error": None,
        "host": "garage.tail1.ts.net",
        "proxy_prefix": "/proxy/garage",
    },
]

EVENTS = [
    {
        "id": 31,
        "camera_id": "0",
        "start_ts": FAR_FUTURE,
        "label": "person",
        "confidence": 0.91,
        "peak_score": 22.5,
        "has_thumb": True,
        "recording_id": 12,
        "host": "hub",
        "proxy_prefix": "",
    },
    {
        "id": 30,
        "camera_id": "0",
        "start_ts": FAR_FUTURE - 60,
        "label": None,
        "confidence": None,
        "peak_score": 7.25,
        "has_thumb": False,
        "recording_id": None,
        "host": "hub",
        "proxy_prefix": "",
    },
    {
        "id": 31,
        "camera_id": "0",
        "start_ts": FAR_FUTURE - 120,
        "label": "vehicle",
        "confidence": 0.5,
        "peak_score": 3.0,
        "has_thumb": True,
        "recording_id": 4,
        "recording_proxy_prefix": "/proxy/shed",
        "host": "garage.tail1.ts.net",
        "proxy_prefix": "/proxy/garage",
    },
    {
        "id": 29,
        "camera_id": "0",
        "start_ts": 5.0,
        "label": "person",
        "confidence": 0.99,
        "peak_score": 40.0,
        "has_thumb": True,
        "recording_id": 3,
        "recording_host": "attic",
        "host": "hub",
        "proxy_prefix": "",
    },
    {
        "id": 28,
        "camera_id": "/dev/video2",
        "start_ts": FAR_FUTURE - 5,
        "label": "animal",
        "confidence": 0,
        "peak_score": 9,
        "has_thumb": True,
        "recording_id": 2,
        "host": "hub",
    },
    {
        "id": 27,
        "camera_id": "0",
        "start_ts": FAR_FUTURE - 30,
        "label": "person",
        "confidence": 0.75,
        "has_thumb": False,
        "host": "hub",
        "proxy_prefix": "",
    },
]

MEDIA = [
    {
        "id": 12,
        "camera_id": "0",
        "media_type": "recording",
        "created_ts": 300.5,
        "size_bytes": 52428800,
        "has_thumbnail": True,
        "proxy_prefix": "",
    },
    {
        "id": 11,
        "camera_id": "0",
        "media_type": "snapshot",
        "created_ts": 100.0,
        "size_bytes": 262144,
        "has_thumbnail": False,
        "proxy_prefix": "",
    },
    {
        "id": 4,
        "camera_id": "0",
        "media_type": "recording",
        "created_ts": 200.0,
        "size_bytes": 157286400,
        "has_thumbnail": True,
        "proxy_prefix": "/proxy/shed",
    },
    {
        "id": 9,
        "camera_id": "/dev/video2",
        "media_type": "snapshot",
        "created_ts": 50.25,
        "size_bytes": 1234567,
    },
]

HEALTH = {
    "host": "hub",
    "version": "1.10.0",
    "camera_online": 1,
    "camera_total": 2,
    "issues": [
        {"severity": "warning", "summary": "1 camera degraded", "node_key": "ignored"},
        {"severity": "error", "summary": "disk almost full"},
    ],
}

AUDIT = [
    {
        "id": 2,
        "created_ts": 20.0,
        "actor": "agent@example.com",
        "source": "tailscale-user",
        "action": "mcp.capture_snapshot",
        "target": "0",
        "result": "success",
        "detail": None,
        "metadata": {"mcp_tool": "capture_snapshot"},
    },
    {
        "id": 1,
        "created_ts": 10.0,
        "actor": "local",
        "source": "local",
        "action": "node.reload",
        "target": "hub",
        "result": "success",
        "detail": "capture workers reloaded",
        "metadata": {},
    },
]

AI = {
    "enabled": True,
    "reachable": False,
    "model": "moondream",
    "model_present": False,
    "base_url": "http://127.0.0.1:11434",
}
TRAINING = {"engine_available": True, "collect_enabled": False}
DATASET = {
    "id": 3,
    "name": "Porch",
    "task": "classification",
    "sample_count": 42,
    "label_counts": {"person": 30, "nothing": 12, "it's": 0},
}
RUN = {
    "id": 5,
    "dataset_id": 3,
    "status": "running",
    "epoch": 2,
    "epochs": 10,
    "base_model": "yolov8n-cls.pt",
    "metrics": {"top1": 0.875, "loss": None},
}
MODEL = {"id": 8, "name": "porch-v1", "kind": "trained", "task": "classification", "active": True}
RELOAD = {
    "action": "node.reload",
    "target": "hub",
    "result": "success",
    "detail": "capture workers reloaded",
    "health": {"camera_total": 2},
}

BASE_ROUTES = [
    ("GET", "/api/system", 200, SYSTEM),
    ("GET", "/api/hosts", 200, HOSTS),
    ("GET", "/api/update", 200, {"latest": "1.11.0", "available": True}),
    ("GET", "/api/cameras", 200, CAMERAS),
    ("GET", "/api/cameras/0", 200, CAMERAS[0]),
    ("GET", "/proxy/garage/api/cameras/0", 200, CAMERAS[2]),
    ("GET", "/api/cameras//dev/video2", 200, CAMERAS[1]),
    ("GET", "/api/events", 200, EVENTS),
    ("GET", "/api/media", 200, MEDIA),
    ("GET", "/api/v1/fleet/nodes/local/health", 200, HEALTH),
    ("GET", "/api/v1/fleet/nodes/garage/health", 502, {"detail": "peer unreachable"}),
    (
        "GET",
        "/api/v1/fleet/nodes/shed/health",
        200,
        {"host": "shed", "version": "1.10.0-rc.1", "camera_online": 0, "camera_total": 0},
    ),
    (
        "GET",
        "/api/v1/fleet/nodes/local/capabilities",
        200,
        {"api_version": "1", "actions": ["reload"]},
    ),
    ("GET", "/api/v1/fleet/nodes/local/audit", 200, AUDIT),
    ("POST", "/api/v1/fleet/nodes/local/actions/reload", 200, RELOAD),
    (
        "POST",
        "/api/v1/fleet/nodes/garage/actions/reload",
        200,
        {"result": "success", "detail": None},
    ),
    ("POST", "/api/v1/fleet/nodes/attic/actions/reload", 502, {"detail": "peer unreachable"}),
    ("POST", "/api/v1/fleet/nodes/shed/actions/reload", 403, {"detail": "admin role required"}),
    ("POST", "/api/cameras/0/snapshot", 200, {"ok": True, "media_id": 13}),
    (
        "POST",
        "/proxy/garage/api/cameras/usb%20cam%231/snapshot",
        200,
        {"ok": True, "media_id": None},
    ),
    ("POST", "/api/cameras/0/recording/start", 409, {"detail": "already recording"}),
    ("POST", "/api/cameras//dev/video2/recording/start", 200, {"ok": True}),
    ("POST", "/api/cameras/0/recording/stop", 200, {"ok": True, "media_id": 14}),
    ("POST", "/api/cameras/0/restart", 200, {"ok": True}),
    ("PATCH", "/api/cameras/0", 200, CAMERAS[0]),
    (
        "PATCH",
        "/api/cameras//dev/video2",
        422,
        {
            "detail": [
                {
                    "type": "int_type",
                    "loc": ["body", "transform", "rotation"],
                    "msg": "Input should be a valid integer",
                    "input": "x",
                }
            ]
        },
    ),
    ("GET", "/api/ai", 200, AI),
    ("POST", "/api/ai", 200, AI),
    ("GET", "/api/training", 200, TRAINING),
    ("POST", "/api/training/collection", 200, TRAINING),
    (
        "GET",
        "/api/ai/models",
        200,
        {
            "reachable": True,
            "base_url": "http://127.0.0.1:11434",
            "installed": ["moondream", "llava"],
            "active_model": "moondream",
        },
    ),
    ("POST", "/api/ai/pull", 200, {"model": "llava", "status": "pulling"}),
    ("POST", "/api/ai/load", 503, {"detail": "Ollama is not reachable"}),
    ("GET", "/api/datasets", 200, [DATASET, {"id": 4, "name": None, "task": "detection"}]),
    ("POST", "/api/datasets", 200, DATASET),
    ("GET", "/api/datasets/3", 200, DATASET),
    ("DELETE", "/api/datasets/3", 200, {"ok": True}),
    ("POST", "/api/datasets/3/import-events", 200, DATASET),
    (
        "GET",
        "/api/datasets/3/samples",
        200,
        [{"id": 1, "label": "person"}, {"id": 2, "label": None}],
    ),
    ("PATCH", "/api/samples/2", 200, {"id": 2, "label": 'it\'s a "cat"'}),
    ("DELETE", "/api/samples/2", 200, None),
    (
        "GET",
        "/api/models",
        200,
        [MODEL, {"id": 9, "name": "base", "kind": "base", "task": "detection", "active": 0}],
    ),
    ("POST", "/api/models", 200, MODEL),
    ("POST", "/api/models/8/activate", 200, MODEL),
    ("POST", "/api/models/deactivate", 200, {"ok": True}),
    ("DELETE", "/api/models/8", 404, {"detail": "Model not found"}),
    ("POST", "/api/training/runs", 200, RUN),
    (
        "GET",
        "/api/training/runs",
        200,
        [RUN, {"id": 4, "dataset_id": 3, "status": "done", "epoch": 10, "epochs": 10}],
    ),
    ("GET", "/api/training/runs/5", 200, RUN),
    ("POST", "/api/training/runs/5/stop", 200, RUN),
]

ALL = ["viewer", "operator", "admin"]


def tool(name: str, arguments: Any = None, **extra: Any) -> dict[str, Any]:
    params: dict[str, Any] = {"name": name}
    if arguments is not None:
        params["arguments"] = arguments
    label = f"{name} {json.dumps(arguments, ensure_ascii=False)}" if arguments else name
    return {"name": extra.pop("label", label), "method": "tools/call", "params": params, **extra}


def read(uri: str, **extra: Any) -> dict[str, Any]:
    return {"name": f"read {uri}", "method": "resources/read", "params": {"uri": uri}, **extra}


CASES: list[dict[str, Any]] = [
    tool("get_system_status"),
    tool(
        "get_system_status",
        label="get_system_status sparse",
        routes=[("GET", "/api/system", 200, {"tailscale_running": 0, "access_url": None})],
    ),
    tool("list_fleet_nodes"),
    tool(
        "list_fleet_nodes", label="list_fleet_nodes empty", routes=[("GET", "/api/hosts", 200, [])]
    ),
    tool("get_node_health", {"node_key": "local"}),
    tool("get_node_health", {"node_key": "shed"}),
    tool("get_node_health", {"node_key": "garage"}),
    tool("get_node_health", {"node_key": "a/b c"}),
    tool("get_node_health", {"node_key": ".."}),
    tool("list_cameras"),
    tool("list_cameras", {"scope": "local", "node_key": "garage"}),
    tool("list_cameras", {"scope": ["a", 1, None, True], "node_key": 0}),
    tool("list_cameras", {"scope": {"k": 1.5}}),
    tool("inspect_camera", {"camera_id": "0"}),
    tool("inspect_camera", {"camera_id": "/dev/video2"}),
    tool("inspect_camera", {"camera_id": "usb cam#1"}),
    tool("inspect_camera", {"camera_id": "missing"}),
    tool("inspect_camera", {"camera_id": "../v1/node/audit"}),
    tool(
        "inspect_camera",
        {"camera_id": "0"},
        label="inspect_camera when the list fails",
        routes=[("GET", "/api/cameras", 500, "Internal Server Error")],
    ),
    tool("list_recent_events"),
    tool("list_recent_events", {"limit": 2.9, "camera_id": "0", "scope": "local"}),
    tool("list_recent_events", {"limit": "500"}, config={"max_events": 7}),
    tool("list_recent_events", {"limit": True, "camera_id": 0}),
    tool("list_recent_media"),
    tool("list_recent_media", {"limit": None, "media_type": "snapshot", "camera_id": ""}),
    tool("get_audit_log"),
    tool("get_audit_log", {"limit": 0, "offset": -5, "node_key": "local"}),
    tool("get_audit_log", {"limit": 99999, "offset": "12"}),
    tool("get_audit_log", roles=["viewer", "operator"], label="get_audit_log as operator"),
    tool("get_ai_status"),
    tool("capture_snapshot", {"camera_id": "0"}),
    tool("capture_snapshot", {"camera_id": "usb cam#1"}),
    tool(
        "capture_snapshot", {"camera_id": "0"}, roles=["viewer"], label="capture_snapshot as viewer"
    ),
    tool(
        "capture_snapshot",
        {"camera_id": "0"},
        roles=ALL,
        verified=False,
        label="capture_snapshot unverified",
    ),
    tool("start_recording", {"camera_id": "0"}),
    tool("start_recording", {"camera_id": "/dev/video2"}),
    tool("stop_recording", {"camera_id": "0"}),
    tool("set_motion_detection", {"camera_id": "0", "enabled": False}),
    tool("set_motion_detection", {"camera_id": "0", "enabled": 1}),
    tool(
        "update_camera_settings",
        {
            "camera_id": "0",
            "transform": {"rotation": 90},
            "name": "Door",
            "properties": None,
            "extra": 1,
        },
    ),
    tool("update_camera_settings", {"camera_id": "/dev/video2", "transform": {"rotation": "x"}}),
    tool("restart_camera", {"camera_id": "0", "confirm": True}),
    tool("restart_camera", {"camera_id": "0", "confirm": "true"}),
    tool(
        "restart_camera",
        {"camera_id": "0"},
        config={"require_confirm_for_writes": False},
        label="restart_camera without the confirm switch",
    ),
    tool("reload_node", {"node_key": "local", "confirm_scope": " reload:local\n"}),
    tool("reload_node", {"node_key": "garage", "confirm_scope": "reload:garage"}),
    tool("reload_node", {"node_key": "shed", "confirm_scope": "reload:shed"}),
    tool("reload_node", {"node_key": "local", "confirm_scope": "reload:garage"}),
    tool(
        "reload_fleet_nodes",
        {"node_keys": ["local", "attic", "garage"], "confirm_scope": "reload:fleet:3"},
    ),
    tool(
        "reload_fleet_nodes",
        {
            "node_keys": ["attic", "garage", 7],
            "continue_on_error": "yes",
            "confirm_scope": "reload:fleet:3",
        },
    ),
    tool("reload_fleet_nodes", {"node_keys": "local"}),
    tool("check_fleet_version_drift"),
    tool(
        "check_fleet_version_drift",
        label="check_fleet_version_drift offline registry",
        routes=[("GET", "/api/update", 502, {"detail": "registry unreachable"})],
    ),
    tool(
        "check_fleet_version_drift",
        label="check_fleet_version_drift no versions",
        routes=[
            ("GET", "/api/hosts", 200, [{"node_key": "local"}]),
            ("GET", "/api/update", 200, {}),
        ],
    ),
    tool("prepare_fleet_admin_plan", {"goal": "restart the fleet's workers"}),
    tool("prepare_fleet_admin_plan", {"goal": "x", "node_filter": "garage.tail1.ts.net"}),
    tool("prepare_fleet_admin_plan", {"goal": "x", "node_filter": "nowhere"}),
    tool("set_ai_config", {"confirm": True, "model": "llava", "enabled": False, "base_url": None}),
    tool("set_ai_config", {"model": "llava"}),
    tool("test_ai_connection"),
    tool("set_training_collection", {"interval_seconds": 2.5, "enabled": True}),
    tool("list_training_datasets"),
    tool("import_events_to_dataset", {"dataset_id": "3", "confirm": True}),
    tool("list_ollama_models"),
    tool("pull_ollama_model", {"model": "llava", "confirm": True}),
    tool("load_ollama_model", {"model": "llava"}),
    tool("create_dataset", {"name": "Porch"}),
    tool("create_dataset", {"name": "Porch", "note": None, "task": "detection"}),
    tool("delete_dataset", {"dataset_id": 3.7, "confirm": True}),
    tool("get_dataset", {"dataset_id": 3}),
    tool("get_dataset", {"dataset_id": 99}),
    tool(
        "list_dataset_samples", {"dataset_id": 3, "label": "person", "limit": 1000, "offset": None}
    ),
    tool("relabel_sample", {"sample_id": 2, "label": 'it\'s a "cat"'}),
    tool("relabel_sample", {"sample_id": 2}),
    tool("delete_sample", {"sample_id": True}),
    tool("list_models"),
    tool("register_model", {"name": "porch-v1", "path": "/models/porch.pt"}),
    tool("register_model", {"name": "porch-v1"}),
    tool("activate_model", {"model_id": 8}),
    tool("deactivate_model"),
    tool("delete_model", {"model_id": 8, "confirm": True}),
    tool(
        "start_training_run", {"dataset_id": 3, "epochs": 10, "image_size": None, "confirm": True}
    ),
    tool("list_training_runs"),
    tool("get_training_run", {"run_id": 5}),
    tool("stop_training_run", {"run_id": 5}),
    tool("summarize_fleet_health"),
    tool("find_offline_cameras"),
    tool(
        "find_offline_cameras",
        label="find_offline_cameras all online",
        routes=[("GET", "/api/cameras", 200, [CAMERAS[0], CAMERAS[2]])],
    ),
    tool("investigate_motion_event", {"event_id": 31}),
    tool("investigate_motion_event", {"event_id": 31, "node_key": "local"}),
    tool("investigate_motion_event", {"event_id": 31, "node_key": "garage"}),
    tool("investigate_motion_event", {"event_id": "29", "node_key": "hub"}),
    tool("investigate_motion_event", {"event_id": 28}),
    tool("investigate_motion_event", {"event_id": 27, "node_key": "nowhere"}),
    tool("investigate_motion_event", {"event_id": 1}),
    tool("prepare_incident_report"),
    tool("prepare_incident_report", {"window_hours": 0.5, "camera_id": "0", "scope": "local"}),
    tool("prepare_incident_report", {"window_hours": True, "camera_id": "/dev/video2"}),
    tool("prepare_incident_report", {"window_hours": 1e12}),
    tool("suggest_retention_cleanup"),
    tool(
        "suggest_retention_cleanup",
        {"scope": "local"},
        label="suggest_retention_cleanup empty",
        routes=[("GET", "/api/media", 200, [])],
    ),
    read("tailcam://system"),
    read("tailcam://fleet"),
    read("tailcam://cameras"),
    read("tailcam://events/recent", config={"max_events": 3}),
    read("tailcam://media/recent"),
    read("tailcam://audit/recent"),
    read("tailcam://audit/recent", roles=["viewer", "operator"], name="read audit as operator"),
    read("tailcam://ai/status"),
    read("tailcam://nodes/local/health"),
    read("tailcam://nodes/garage/health"),
    read("tailcam://nodes/local/capabilities"),
    read("tailcam://cameras//dev/video2"),
    read("tailcam://cameras/usb cam#1"),
    read("tailcam://cameras/../v1/node/audit"),
    read("tailcam://system", roles=[], name="read system with no roles"),
    {
        "name": "prompt with arguments",
        "method": "prompts/get",
        "params": {
            "name": "tailcam_camera_tuning",
            "arguments": {"camera_id": "/dev/video2", "goal": ["quiet", None, 1.5, {"a": "b'c"}]},
        },
    },
    {"name": "tools/list as operator", "method": "tools/list", "roles": ["operator"]},
]


class Audit:
    def __init__(self) -> None:
        self.records: list[dict[str, Any]] = []

    def record(self, **fields: Any) -> int:
        self.records.append(fields)
        return len(self.records)


def routes_for(case: dict[str, Any]) -> list[dict[str, Any]]:
    table = [*case.get("routes", []), *BASE_ROUTES]
    return [
        {"method": method, "path": path, "status": status, "body": body}
        for method, path, status, body in table
    ]


async def record(case: dict[str, Any]) -> dict[str, Any]:
    routes = routes_for(case)
    calls: list[dict[str, Any]] = []

    def respond(request: httpx.Request) -> httpx.Response:
        path = request.url.raw_path.split(b"?")[0].decode("ascii")
        query = parse_qsl(request.url.query.decode("ascii"), keep_blank_values=True)
        body = json.loads(request.content) if request.content else None
        calls.append(
            {
                "method": request.method,
                "path": path,
                "query": [list(pair) for pair in query],
                "body": body,
            }
        )
        for route in routes:
            if route["method"] == request.method and route["path"] == path:
                if route["body"] is None:
                    return httpx.Response(route["status"])
                if isinstance(route["body"], str):  # a body that is not JSON
                    return httpx.Response(route["status"], text=route["body"])
                return httpx.Response(route["status"], json=route["body"])
        return httpx.Response(404, json={"detail": "not found"})

    http = httpx.AsyncClient(transport=httpx.MockTransport(respond), base_url="http://127.0.0.1")
    client = TailcamClient(http, owns_client=True)
    roles = case.get("roles", ALL)
    verified = case.get("verified", True)
    principal = RequestPrincipal(
        actor="agent@example.com",
        display_name=None,
        source="tailscale-user" if verified else "unverified",
        verified=verified,
        roles=frozenset(TailCamRole(role) for role in roles),
    )
    audit = Audit()
    server = McpServer(
        client=client,
        principal=principal,
        config=MCPConfig(**case.get("config", {})),
        transport="streamable_http",
        audit=audit,  # type: ignore[arg-type]
        client_name="unit-test",
        protocol_version="2025-03-26",
    )
    message: dict[str, Any] = {"jsonrpc": "2.0", "id": 1, "method": case["method"]}
    if "params" in case:
        message["params"] = case["params"]
    try:
        response = await server.handle(message)
    finally:
        await client.aclose()
    return {
        "name": case["name"],
        "roles": roles,
        "verified": verified,
        "config": case.get("config", {}),
        "routes": routes[: len(case.get("routes", []))],
        "message": message,
        "response": response,
        "calls": calls,
        "audit": audit.records,
    }


def main() -> None:
    names = [case["name"] for case in CASES]
    assert len(names) == len(set(names)), "case names must be unique"
    recorded = [asyncio.run(record(case)) for case in CASES]
    base = [
        {"method": method, "path": path, "status": status, "body": body}
        for method, path, status, body in BASE_ROUTES
    ]
    out = HERE / "python_cases.json"
    out.write_text(
        json.dumps({"base_routes": base, "cases": recorded}, indent=1, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )
    print(f"recorded {len(recorded)} cases to {out}")


main()
