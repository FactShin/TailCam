"""Deliberately broken variants of the Python reference server.

A suite that passes against the reference proves nothing by itself: it would
also pass if it asserted nothing. Each mutant here changes one behaviour a
Rust port could plausibly get wrong. ``check_sensitivity.py`` runs the suite
against every mutant and fails if any of them goes unnoticed.

Mutants are applied inside the reference process as an ASGI wrapper (see
``pyref.py``), selected by ``CONFORMANCE_MUTANT``. They never ship: nothing
under ``src/`` knows about them.
"""

from __future__ import annotations

import json
from collections.abc import Callable
from dataclasses import dataclass, field
from typing import Any

Headers = list[tuple[bytes, bytes]]


def _path(scope: dict) -> str:
    return scope.get("path", "")


def _without(headers: Headers, name: bytes) -> Headers:
    return [(key, value) for key, value in headers if key.lower() != name]


@dataclass
class Mutant:
    description: str
    # Test files expected to notice. Keeps the check fast and makes "who
    # guards this behaviour" explicit.
    caught_by: list[str]
    request: Callable[[dict], dict] | None = None
    start: Callable[[dict, int, Headers], tuple[int, Headers]] | None = None
    body: Callable[[dict, int, Any], Any] | None = None  # parsed JSON in, JSON out
    chunk: Callable[[dict, bytes], bytes] | None = None  # non-JSON bytes
    # A change inside the server, for behaviour no rewriting of replies can fake.
    patch: Callable[[], None] | None = None
    # The first release that has what this mutant breaks. Against an older
    # reference the tests that would notice are skipped, so it is not run.
    since: tuple[int, int] = (0, 0)
    extra: dict[str, Any] = field(default_factory=dict)


# -- request-side helpers ------------------------------------------------------
def _drop_request_header(name: bytes) -> Callable[[dict], dict]:
    def apply(scope: dict) -> dict:
        return {**scope, "headers": _without(list(scope["headers"]), name)}

    return apply


def _trust_any_host(scope: dict) -> dict:
    headers = _without(list(scope["headers"]), b"host") + [(b"host", b"localhost")]
    return {**scope, "headers": headers}


def _drop_width(scope: dict) -> dict:
    if not _path(scope).startswith("/stream/"):
        return scope
    query = b"&".join(
        part for part in scope.get("query_string", b"").split(b"&") if not part.startswith(b"w=")
    )
    return {**scope, "query_string": query}


# -- response-side helpers -----------------------------------------------------
def _drop_camera_field(scope: dict, status: int, data: Any) -> Any:
    if _path(scope) == "/api/cameras" and isinstance(data, list):
        return [{k: v for k, v in item.items() if k != "proxy_prefix"} for item in data]
    return data


def _system_version_number(scope: dict, status: int, data: Any) -> Any:
    if _path(scope) == "/api/system" and isinstance(data, dict):
        return {**data, "version": 1.1}
    return data


def _role_disabled_as_conflict(scope: dict, status: int, headers: Headers) -> tuple[int, Headers]:
    return (409 if status == 503 else status), headers


def _reword_cross_origin(scope: dict, status: int, data: Any) -> Any:
    if isinstance(data, dict) and data.get("detail") == "cross-origin request blocked":
        return {"detail": "forbidden"}
    return data


def _drop_csp(scope: dict, status: int, headers: Headers) -> tuple[int, Headers]:
    return status, _without(headers, b"content-security-policy")


def _mjpeg_boundary(scope: dict, data: bytes) -> bytes:
    return data.replace(b"--frame\r\n", b"--frm\r\n") if _path(scope).endswith(".mjpg") else data


def _mjpeg_no_length(scope: dict, data: bytes) -> bytes:
    if not _path(scope).endswith(".mjpg") or not data.startswith(b"--frame\r\n"):
        return data
    head, separator, rest = data.partition(b"\r\n\r\n")
    lines = [line for line in head.split(b"\r\n") if not line.startswith(b"Content-Length")]
    return b"\r\n".join(lines) + separator + rest


def _html_for_unknown_api(scope: dict, status: int, data: Any) -> Any:
    if isinstance(data, dict) and data.get("detail") == "not found":
        return {"message": "not found"}
    return data


def _mcp_drop_tool(scope: dict, status: int, data: Any) -> Any:
    if _path(scope) == "/mcp" and isinstance(data, dict):
        tools = (data.get("result") or {}).get("tools")
        if isinstance(tools, list) and tools:
            return {**data, "result": {**data["result"], "tools": tools[:-1]}}
    return data


def _mcp_session(scope: dict, status: int, headers: Headers) -> tuple[int, Headers]:
    if _path(scope) == "/mcp":
        headers = [*headers, (b"mcp-session-id", b"0123456789abcdef")]
    return status, headers


def _mcp_tool_error_as_rpc_error(scope: dict, status: int, data: Any) -> Any:
    if _path(scope) == "/mcp" and isinstance(data, dict):
        result = data.get("result")
        if isinstance(result, dict) and result.get("isError") is True:
            return {
                "jsonrpc": "2.0",
                "id": data.get("id"),
                "error": {"code": -32000, "message": "x"},
            }
    return data


def _transfer_offset(scope: dict, status: int, data: Any) -> Any:
    if (
        _path(scope).startswith("/api/v1/transfers/")
        and isinstance(data, dict)
        and "offset" in data
    ):
        return {**data, "offset": data["offset"] + 1}
    return data


def _media_forgets_source(scope: dict, status: int, data: Any) -> Any:
    if _path(scope) == "/api/media" and isinstance(data, list):
        return [{**item, "source_host": ""} for item in data]
    return data


def _widen_grant(scope: dict, status: int, data: Any) -> Any:
    if _path(scope) == "/api/v1/node/capabilities" and isinstance(data, dict):
        principal = data.get("principal")
        if isinstance(principal, dict) and principal.get("verified"):
            return {**data, "principal": {**principal, "roles": ["admin", "operator", "viewer"]}}
    return data


def _health_without_runtime(scope: dict, status: int, data: Any) -> Any:
    if _path(scope).endswith("/health") and isinstance(data, dict):
        return {k: v for k, v in data.items() if k != "python_version"}
    return data


def _events_oldest_first(scope: dict, status: int, data: Any) -> Any:
    if _path(scope) == "/api/events" and isinstance(data, list):
        return sorted(data, key=lambda event: event.get("start_ts", 0))
    return data


def _node_roles_canonical(scope: dict, status: int, data: Any) -> Any:
    if _path(scope) == "/api/system" and isinstance(data, dict):
        order = ["capture", "storage", "analysis", "training"]
        roles = data.get("node_roles") or []
        return {**data, "node_roles": [role for role in order if role in roles]}
    return data


def _peer_key_uppercase(scope: dict, status: int, data: Any) -> Any:
    if _path(scope) == "/api/hosts" and isinstance(data, list):
        return [
            {**host, "proxy_prefix": host["proxy_prefix"].upper()}
            if host.get("kind") == "peer"
            else host
            for host in data
        ]
    return data


# -- inside the server ---------------------------------------------------------
def _one_shot_reads_take_what_is_there() -> None:
    """What 1.10.0 did: a one-shot read took the newest frame in the buffer, and
    with nobody watching, capture had stopped filling it seconds or minutes ago."""
    from tailcam.camera.frame import FrameBuffer

    def await_fresh(self: Any, timeout: float = 3.0) -> Any:
        return self.await_latest(-1, timeout)

    FrameBuffer.await_fresh = await_fresh  # type: ignore[method-assign]


# -- Home Assistant (1.11): things a port must not get wrong ----------------------
def _feed_takes_any_password() -> None:
    import types

    from tailcam.integrations import ha_feed

    ha_feed.hmac = types.SimpleNamespace(compare_digest=lambda a, b: True)  # type: ignore[attr-defined]


def _approval_from_anywhere() -> None:
    from urllib.parse import urlsplit

    from tailcam.integrations import ha_link

    def check(origin: str, host_header: str) -> str:
        parts = urlsplit(origin)
        return f"{parts.scheme}://{parts.netloc}"

    ha_link._check_origin = check


def _token_in_the_status() -> None:
    from tailcam.integrations.ha_link import HomeAssistantLink

    original = HomeAssistantLink.status

    def status(self: Any) -> dict[str, Any]:
        out = original(self)
        out["problem"] = out["problem"] or self._state.get("refresh_token", "")
        return out

    HomeAssistantLink.status = status  # type: ignore[method-assign]


def _deleted_cameras_come_back() -> None:
    from tailcam.integrations.ha_link import HomeAssistantLink

    original = HomeAssistantLink._sync_cameras

    def sync_cameras(self: Any, api: Any, entries: Any, restore: bool) -> None:
        original(self, api, entries, True)

    HomeAssistantLink._sync_cameras = sync_cameras  # type: ignore[method-assign]


def _unwatched_motion_reads_clear() -> None:
    from tailcam.integrations.ha_sensors import SensorSender

    original = SensorSender._set

    def set_state(self: Any, sensor: str, state: Any, attributes: Any = None) -> None:
        original(self, sensor, False if state is None else state, attributes)

    SensorSender._set = set_state  # type: ignore[method-assign]


def _homekit_takes_any_port() -> None:
    """The first start keeps the port it was given, whoever has it."""
    from tailcam.integrations import homekit

    homekit._port_taken = lambda address, port: False  # type: ignore[attr-defined]


def _homekit_ignores_the_off_switch() -> None:
    """``TAILCAM_HOMEKIT=0`` no longer keeps a bridge from starting."""
    from tailcam.integrations import homekit

    homekit.switched_off_here = lambda: False  # type: ignore[attr-defined]


def _homekit_numbers_not_kept() -> None:
    """Which number belongs to which camera is never written down."""
    from tailcam.integrations import homekit

    homekit.CameraNumbers._save = lambda self: None  # type: ignore[method-assign]


def _homekit_pairing_only_known_while_running() -> None:
    """Whether a home has added the bridge is only known while it runs."""
    from tailcam.integrations import homekit

    def paired(self: Any) -> bool:
        driver = self._driver
        return bool(driver.state.paired) if driver is not None else False

    homekit.HomeKitBridge.paired = property(paired)  # type: ignore[assignment,method-assign]


MUTANTS: dict[str, Mutant] = {
    "identity": Mutant("no change; proves the wrapper itself is harmless", caught_by=[]),
    "camera-missing-field": Mutant(
        "camera list items omit proxy_prefix",
        ["test_cameras.py"],
        body=_drop_camera_field,
    ),
    "system-version-type": Mutant(
        "/api/system reports the version as a number",
        ["test_boot.py"],
        body=_system_version_number,
    ),
    "system-roles-order": Mutant(
        "/api/system lists roles in canonical instead of alphabetical order",
        ["test_boot.py"],
        body=_node_roles_canonical,
    ),
    "role-disabled-is-409": Mutant(
        "a disabled role answers 409, which a capturing peer reads as 'already recording'",
        ["test_roles.py"],
        start=_role_disabled_as_conflict,
    ),
    "cross-origin-wording": Mutant(
        "the cross-origin rejection uses different words (the extension matches them)",
        ["test_security.py"],
        body=_reword_cross_origin,
    ),
    "no-csp": Mutant(
        "responses carry no Content-Security-Policy", ["test_security.py"], start=_drop_csp
    ),
    "host-check-off": Mutant(
        "every Host header is trusted (DNS rebinding)",
        ["test_security.py"],
        request=_trust_any_host,
    ),
    "origin-check-off": Mutant(
        "the Origin header is ignored (drive-by writes)",
        ["test_security.py"],
        request=_drop_request_header(b"origin"),
    ),
    "grant-widened": Mutant(
        "a restricted Tailscale grant is reported as full admin",
        ["test_identity.py"],
        body=_widen_grant,
    ),
    "mjpeg-boundary": Mutant(
        "the MJPEG part boundary changes", ["test_stream.py"], chunk=_mjpeg_boundary
    ),
    "mjpeg-no-content-length": Mutant(
        "MJPEG parts omit Content-Length", ["test_stream.py"], chunk=_mjpeg_no_length
    ),
    "stream-ignores-width": Mutant(
        "the stream ignores the requested width", ["test_stream.py"], request=_drop_width
    ),
    "snapshot-stale": Mutant(
        "one picture of an idle camera is the last frame published, however old (as in 1.10.0)",
        ["test_stream.py"],
        patch=_one_shot_reads_take_what_is_there,
    ),
    "ha-feed-any-password": Mutant(
        "the camera feed for Home Assistant answers whatever password it is given",
        ["test_homeassistant.py"],
        patch=_feed_takes_any_password,
        since=(1, 11),
    ),
    "ha-approval-from-anywhere": Mutant(
        "an approval can be started for a site other than the dashboard itself",
        ["test_homeassistant.py"],
        patch=_approval_from_anywhere,
        since=(1, 11),
    ),
    "ha-token-in-status": Mutant(
        "the approval's token shows up in the status reply",
        ["test_homeassistant.py"],
        patch=_token_in_the_status,
        since=(1, 11),
    ),
    "ha-deleted-camera-returns": Mutant(
        "a camera its owner deleted in Home Assistant is added again",
        ["test_homeassistant.py"],
        patch=_deleted_cameras_come_back,
        since=(1, 11),
    ),
    "ha-unwatched-motion-clear": Mutant(
        'a motion sensor nobody feeds says "clear" when it should say "unknown"',
        ["test_homeassistant.py"],
        patch=_unwatched_motion_reads_clear,
        since=(1, 11),
    ),
    "homekit-takes-any-port": Mutant(
        "the first start of HomeKit takes its port even when another program has it",
        ["test_homekit.py"],
        patch=_homekit_takes_any_port,
        since=(1, 11),
    ),
    "homekit-ignores-off-switch": Mutant(
        "TAILCAM_HOMEKIT=0 does not keep the HomeKit bridge off",
        ["test_homekit.py"],
        patch=_homekit_ignores_the_off_switch,
        since=(1, 11),
    ),
    "homekit-numbers-not-kept": Mutant(
        "the numbers a paired home knows cameras by are not written down",
        ["test_homekit.py"],
        patch=_homekit_numbers_not_kept,
        since=(1, 11),
    ),
    "homekit-pairing-forgotten-when-off": Mutant(
        "a HomeKit bridge that is switched off says no home has added it",
        ["test_homekit.py"],
        patch=_homekit_pairing_only_known_while_running,
        since=(1, 11),
    ),
    "range-ignored": Mutant(
        "file responses ignore Range (video cannot seek)",
        ["test_media.py"],
        request=_drop_request_header(b"range"),
    ),
    "api-404-shape": Mutant(
        "unknown API paths answer without a detail key",
        ["test_router.py"],
        body=_html_for_unknown_api,
    ),
    "mcp-missing-tool": Mutant(
        "tools/list is one tool short", ["test_mcp.py"], body=_mcp_drop_tool
    ),
    "mcp-session-id": Mutant(
        "the MCP endpoint issues a session id", ["test_mcp.py"], start=_mcp_session
    ),
    "mcp-tool-error-shape": Mutant(
        "a failed tool call becomes a JSON-RPC error instead of an isError result",
        ["test_mcp.py"],
        body=_mcp_tool_error_as_rpc_error,
    ),
    "transfer-offset-off-by-one": Mutant(
        "transfer status reports one byte more than was stored",
        ["test_storage.py"],
        body=_transfer_offset,
    ),
    "health-missing-runtime": Mutant(
        "node health omits python_version, which Python hubs require",
        ["test_settings.py"],
        body=_health_without_runtime,
    ),
    "events-oldest-first": Mutant(
        "the event log is returned oldest first", ["test_motion.py"], body=_events_oldest_first
    ),
    "media-forgets-source": Mutant(
        "media recorded for a peer loses the peer's name",
        ["test_fleet.py"],
        body=_media_forgets_source,
    ),
    "peer-prefix-case": Mutant(
        "peer proxy prefixes change case", ["test_fleet.py"], body=_peer_key_uppercase
    ),
}


class Mutator:
    """Pure ASGI wrapper applying one mutant to every HTTP exchange."""

    def __init__(self, app: Any, mutant: Mutant) -> None:
        self.app = app
        self.mutant = mutant

    async def __call__(self, scope: dict, receive: Any, send: Any) -> None:
        if scope["type"] != "http":
            await self.app(scope, receive, send)
            return
        mutant = self.mutant
        if mutant.request is not None:
            scope = mutant.request(scope)
        state: dict[str, Any] = {"status": 200, "headers": [], "json": False, "parts": []}

        async def wrapped(message: dict) -> None:
            if message["type"] == "http.response.start":
                status, headers = message["status"], list(message.get("headers", []))
                if mutant.start is not None:
                    status, headers = mutant.start(scope, status, headers)
                content_type = dict((k.lower(), v) for k, v in headers).get(b"content-type", b"")
                state.update(
                    status=status,
                    headers=headers,
                    json=mutant.body is not None and content_type.startswith(b"application/json"),
                )
                if not state["json"]:
                    await send({**message, "status": status, "headers": headers})
                return
            if message["type"] == "http.response.body":
                if state["json"]:
                    state["parts"].append(message.get("body", b""))
                    if message.get("more_body"):
                        return
                    raw = b"".join(state["parts"])
                    try:
                        assert mutant.body is not None
                        raw = json.dumps(
                            mutant.body(scope, state["status"], json.loads(raw)),
                            separators=(",", ":"),
                        ).encode()
                    except ValueError:
                        pass
                    headers = _without(state["headers"], b"content-length")
                    headers.append((b"content-length", str(len(raw)).encode()))
                    await send(
                        {
                            "type": "http.response.start",
                            "status": state["status"],
                            "headers": headers,
                        }
                    )
                    await send({"type": "http.response.body", "body": raw})
                    return
                if mutant.chunk is not None:
                    message = {**message, "body": mutant.chunk(scope, message.get("body", b""))}
            await send(message)

        await self.app(scope, receive, wrapped)


def install(name: str) -> None:
    """Wrap every app the reference builds from now on with mutant ``name``."""
    if name not in MUTANTS:
        raise SystemExit(f"unknown CONFORMANCE_MUTANT {name!r}; choose from {sorted(MUTANTS)}")
    patch = MUTANTS[name].patch
    if patch is not None:
        patch()
    from tailcam.web import app as app_module

    original = app_module.create_app

    def create_app(*args: Any, **kwargs: Any) -> Any:
        return Mutator(original(*args, **kwargs), MUTANTS[name])

    app_module.create_app = create_app  # type: ignore[assignment]
