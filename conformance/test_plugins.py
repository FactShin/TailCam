"""The published marketplace plugins: ntfy, Slack, the motion event log and
the OpenAI-compatible analyzer.

Each is one file in ``<config-dir>/plugins/``. The reference loads the Python
in it. Another implementation may run its own code for the same four files, as
long as an install behaves the same: same listing, same settings, same
requests on the wire.
Source: marketplace/plugins/*.py, src/tailcam/plugins/registry.py,
web/context.py:95-125 and 483-498, web/routes_api.py:1416-1600.
"""

from __future__ import annotations

import json
import threading
from collections.abc import Callable, Iterator
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import pytest
from harness.node import Node, is_reference, wait_for

PUBLISHED = Path(__file__).resolve().parent.parent / "marketplace" / "plugins"

ANSWER = {"label": "Dog", "confidence": 0.82, "description": " a dog on the lawn "}


class Sink:
    """Stands in for ntfy and for an OpenAI-compatible endpoint, and keeps
    every request it is sent."""

    def __init__(self) -> None:
        self.requests: list[dict[str, Any]] = []
        sink = self

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self) -> None:
                body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                sink.requests.append(
                    {
                        "path": self.path,
                        # Header bytes arrive as Latin-1; a UTF-8 title is put back together.
                        "headers": {
                            key.lower(): value.encode("latin-1").decode("utf-8", "replace")
                            for key, value in self.headers.items()
                        },
                        "body": body,
                    }
                )
                reply = b"ok"
                if self.path.endswith("/chat/completions"):
                    content = "```json\n" + json.dumps(ANSWER) + "\n```"
                    reply = json.dumps({"choices": [{"message": {"content": content}}]}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(reply)))
                self.end_headers()
                self.wfile.write(reply)

            def log_message(self, *args: Any) -> None:
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_port}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def to(self, path: str) -> list[dict[str, Any]]:
        return [request for request in self.requests if request["path"] == path]

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


@pytest.fixture(scope="module")
def sink() -> Iterator[Sink]:
    sink = Sink()
    yield sink
    sink.close()


@pytest.fixture(scope="module")
def node(make_module_node: Callable[..., Node], sink: Sink) -> Node:
    node = make_module_node(
        "plugins",
        start=False,
        config={
            "motion": {"cooldown_seconds": 1.0, "record_tail_seconds": 0.2, "auto_record": False},
            "notifications": {"enabled": True, "cooldown_seconds": 0.0},
            "ai": {"enabled": True, "provider": "openai"},
            "plugins": {
                # Not https, so the registry is refused before any request is made.
                "registry_url": "http://127.0.0.1:1/index.json",
                "settings": {
                    "ntfy": {"topic": "cams", "server": f"{sink.url}/", "priority": "high"},
                    "openai_analyzer": {"base_url": f"{sink.url}/v1/", "model": "tiny-vision"},
                },
            },
        },
    )
    node.configure()
    folder = node.config_dir / "plugins"
    folder.mkdir(parents=True, exist_ok=True)
    for file in sorted(PUBLISHED.glob("*.py")):
        # Byte for byte: an install is the published file, whatever the checkout did to it.
        (folder / file.name).write_bytes(file.read_bytes().replace(b"\r\n", b"\n"))
    return node.start()


def ids(entries: list[dict[str, Any]]) -> list[str]:
    return [entry["id"] for entry in entries]


def test_installed_plugins_are_listed_with_what_they_add(node: Node) -> None:
    info = node.client.get("/api/plugins", expect=200).json()
    # Plugins come before what is built in, last file first.
    assert ids(info["plugins"]) == [
        "slack_notifier",
        "openai_analyzer",
        "ntfy_notifier",
        "event_logger",
        "builtin-channels",
        "builtin-ollama",
    ]
    assert [(plugin["kind"], plugin["builtin"]) for plugin in info["plugins"]] == [
        ("notification", False),
        ("ai", False),
        ("notification", False),
        ("other", False),
        ("notification", True),
        ("ai", True),
    ]
    assert ids(info["analyzer_providers"]) == ["openai", "ollama"]
    assert ids(info["notification_channels"]) == ["slack", "ntfy", "discord", "telegram", "webhook"]
    assert info["active_provider"] == "openai"
    assert info["errors"] == []

    market = node.client.get("/api/plugins/market", expect=200).json()
    assert market["error"] == "registry_url must be https://"
    assert [(entry["id"], entry["enabled"], entry["loaded"]) for entry in market["installed"]] == [
        ("event_logger", True, True),
        ("ntfy_notifier", True, True),
        ("openai_analyzer", True, True),
        ("slack_notifier", True, True),
    ]
    assert market["load_errors"] == []


def test_a_test_alert_goes_to_ntfy_as_the_plugin_sends_it(node: Node, sink: Sink) -> None:
    # Slack has no webhook set, so ntfy is the only configured channel.
    assert node.client.get("/api/notifications", expect=200).json()["channels"] == ["ntfy"]
    sent = node.client.post("/api/notifications/test", expect=200).json()
    assert sent["detail"] == "Test sent to ntfy"
    (request,) = sink.to("/cams")
    assert request["headers"]["title"] == "TailCam test notification"
    assert request["headers"]["priority"] == "high"
    assert request["headers"]["tags"] == "movie_camera"
    assert "authorization" not in request["headers"]
    assert request["body"].decode() == (
        "If you can read this, your TailCam notifications are wired up. 🎉"
    )


def test_motion_is_labelled_by_the_endpoint_and_written_to_the_log(
    node: Node, sink: Sink, camera: str
) -> None:
    log = node.data_dir / "motion-events.jsonl"
    node.client.patch(f"/api/cameras/{camera}", json={"motion_enabled": True}, expect=200)
    try:

        def labelled() -> dict[str, Any] | None:
            if not log.is_file():
                return None
            lines = [json.loads(line) for line in log.read_text(encoding="utf-8").splitlines()]
            return next((line for line in lines if line["label"]), None)

        line = wait_for(labelled, timeout=30, what="a labelled line in the motion event log")
    finally:
        node.client.patch(f"/api/cameras/{camera}", json={"motion_enabled": False}, expect=200)

    assert list(line) == [
        "ts",
        "camera_id",
        "label",
        "confidence",
        "description",
        "event_id",
        "image_path",
    ]
    # The reply was fenced and oddly cased; the label is free text, not one of Ollama's six.
    assert (line["camera_id"], line["label"], line["confidence"]) == (camera, "dog", 0.82)
    assert line["description"] == "a dog on the lawn"
    assert isinstance(line["ts"], float)
    assert Path(line["image_path"]).is_file()
    events = node.client.get("/api/events", params={"scope": "local"}, expect=200).json()
    assert line["event_id"] in [event["id"] for event in events]
    assert next(event for event in events if event["id"] == line["event_id"])["label"] == "dog"

    (asked, *_) = sink.to("/v1/chat/completions")
    body = json.loads(asked["body"])
    assert body["model"] == "tiny-vision"
    assert body["max_tokens"] == 120
    (message,) = body["messages"]
    assert [part["type"] for part in message["content"]] == ["text", "image_url"]
    assert message["content"][1]["image_url"]["url"].startswith("data:image/jpeg;base64,/9j/")
    assert "authorization" not in asked["headers"]


@pytest.mark.v2
def test_a_motion_alert_reaches_ntfy_with_its_full_title(
    node: Node, sink: Sink, camera: str
) -> None:
    # The reference cannot send this one: its HTTP client refuses a header
    # that is not ASCII, and every motion title has a "·" in it.
    before = len(sink.to("/cams"))
    node.client.patch(f"/api/cameras/{camera}", json={"motion_enabled": True}, expect=200)
    try:
        alert = wait_for(
            lambda: next(iter(sink.to("/cams")[before:]), None),
            timeout=30,
            what="a motion alert at ntfy",
        )
    finally:
        node.client.patch(f"/api/cameras/{camera}", json={"motion_enabled": False}, expect=200)
    assert alert["headers"]["title"] == f"Dog · {camera}"
    assert alert["headers"]["tags"] == "warning"
    assert alert["body"].decode() == "a dog on the lawn"

    # The setup view names the endpoint that is doing the labelling.
    view = node.client.get("/api/v2/ai", expect=200).json()
    assert view["labels"]["source"] == "ollama"
    assert "OpenAI-compatible" in view["summary"]
    vision = view["sources"]["ollama"]
    assert (vision["provider"], vision["state"], vision["model"]) == (
        "openai",
        "ready",
        "tiny-vision",
    )
    assert vision["base_url"] == f"{sink.url}/v1/"


def test_disabling_a_plugin_takes_effect_without_a_restart(node: Node) -> None:
    toggle = "/api/plugins/installed/ntfy_notifier/toggle"
    try:
        market = node.client.post(toggle, json={"enabled": False}, expect=200).json()
        states = {entry["id"]: (entry["enabled"], entry["loaded"]) for entry in market["installed"]}
        assert states["ntfy_notifier"] == (False, False)
        assert states["event_logger"] == (True, True)
        info = node.client.get("/api/plugins", expect=200).json()
        assert "ntfy" not in ids(info["notification_channels"])
        assert "ntfy_notifier" not in ids(info["plugins"])
        assert node.read_config()["plugins"]["disabled"] == ["ntfy_notifier"]
        # With its only channel gone, a test alert has nowhere to go.
        node.client.post("/api/notifications/test", expect=400)
    finally:
        market = node.client.post(toggle, json={"enabled": True}, expect=200).json()
    states = {entry["id"]: (entry["enabled"], entry["loaded"]) for entry in market["installed"]}
    assert states["ntfy_notifier"] == (True, True)
    assert "ntfy" in ids(node.client.get("/api/plugins").json()["notification_channels"])
    assert node.read_config()["plugins"]["disabled"] == []


@pytest.mark.v2
def test_any_other_plugin_is_kept_but_not_run(node: Node) -> None:
    # An edited copy of a published plugin is somebody's own code. The
    # reference would run it; a build with no Python says that it does not.
    folder = node.config_dir / "plugins"
    mine = folder / "mine.py"
    edited = folder / "slack_notifier.py"
    original = edited.read_bytes()
    try:
        mine.write_text("raise SystemExit('never run')\n", encoding="utf-8")
        edited.write_bytes(original + b"\n# changed\n")
        market = node.client.post("/api/plugins/reload", expect=200).json()
        states = {entry["id"]: entry["loaded"] for entry in market["installed"]}
        assert states == {
            "event_logger": True,
            "mine": False,
            "ntfy_notifier": True,
            "openai_analyzer": True,
            "slack_notifier": False,
        }
        assert [error.split(":")[0] for error in market["load_errors"]] == [
            "mine.py",
            "slack_notifier.py",
        ]
        info = node.client.get("/api/plugins", expect=200).json()
        assert "slack" not in ids(info["notification_channels"])
        assert info["errors"] == market["load_errors"]
    finally:
        mine.unlink(missing_ok=True)
        edited.write_bytes(original)
        market = node.client.post("/api/plugins/reload", expect=200).json()
    assert all(entry["loaded"] for entry in market["installed"])
    assert not is_reference()
