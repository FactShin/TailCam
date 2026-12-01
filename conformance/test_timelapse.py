"""Timelapse capture and encoding on one node.

Source: src/tailcam/timelapse/, web/routes_api.py:610-790.
"""

from __future__ import annotations

import base64
import json
import threading
from collections.abc import Callable, Iterator
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

import pytest
from harness import mjpeg
from harness.client import error_detail
from harness.node import Node, wait_for

pytestmark = pytest.mark.ffmpeg


class Model:
    """Stands in for Ollama: keeps what it is asked, and answers as it is told to."""

    def __init__(self) -> None:
        self.asked: list[dict[str, Any]] = []
        self.answer = "{}"
        model = self

        class Handler(BaseHTTPRequestHandler):
            def reply(self, body: dict[str, Any]) -> None:
                data = json.dumps(body).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self) -> None:
                self.reply({"models": [{"name": "watcher"}]})

            def do_POST(self) -> None:
                body = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)))
                if self.path == "/api/generate":
                    model.asked.append(body)
                    self.reply({"response": model.answer})
                else:
                    self.reply({})

            def log_message(self, *args: Any) -> None:
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_port}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


@pytest.fixture
def model() -> Iterator[Model]:
    model = Model()
    yield model
    model.close()


@pytest.fixture(scope="module")
def node(make_module_node: Callable[..., Node]) -> Node:
    return make_module_node("lapse")


def test_presets_and_capabilities(node: Node) -> None:
    presets = node.client.get("/api/timelapse-presets", expect=200).json()
    assert presets and all({"name", "settings"} <= set(preset) for preset in presets)
    capabilities = node.client.get("/api/timelapse-capabilities", expect=200).json()
    assert capabilities["host"] == node.name
    assert capabilities["capture_enabled"] is True
    engines = {engine["id"]: engine for engine in capabilities["postprocess"]["engines"]}
    assert engines["ffmpeg"]["available"] is True


def test_capture_encode_serve_delete(node: Node, camera: str) -> None:
    started = node.client.post(
        f"/api/cameras/{camera}/timelapse/start",
        json={"name": "bench print", "interval_seconds": 0.2, "output_fps": 10},
        expect=200,
    ).json()
    timelapse = started["id"]
    assert started["state"] == "capturing"
    assert started["name"] == "bench print"
    assert (started["interval_seconds"], started["output_fps"]) == (0.2, 10)
    assert started["host"] == node.name and started["proxy_prefix"] == ""

    wait_for(
        lambda: node.client.get(f"/api/timelapse/{timelapse}").json()["frames_captured"] >= 5,
        timeout=30,
        what="timelapse frames",
    )
    # Source frames are kept as numbered stills while capture runs.
    frame = node.client.get(f"/timelapse/{timelapse}/frame/0", expect=200)
    assert frame.headers["content-type"] == "image/jpeg"
    assert mjpeg.jpeg_size(frame.content) == (1280, 720)
    assert node.client.get(f"/timelapse/{timelapse}/frame/99999", expect=404)
    assert node.client.get(f"/timelapse/{timelapse}/frame/-1", expect=404)

    stopping = node.client.post(f"/api/timelapse/{timelapse}/stop", expect=200).json()
    assert stopping["state"] in ("encoding", "complete")
    done = wait_for(
        lambda: (lambda t: t if t["state"] == "complete" else None)(
            node.client.get(f"/api/timelapse/{timelapse}").json()
        ),
        timeout=60,
        what="timelapse encode",
    )
    assert done["has_video"] is True and done["has_thumb"] is True
    assert (done["width"], done["height"]) == (1280, 720)
    assert done["end_ts"] >= done["start_ts"]
    assert done["size_bytes"] > 0

    video = node.client.get(f"/timelapse/{timelapse}/file", expect=200)
    assert video.headers["content-type"] == "video/mp4"
    assert len(video.content) == done["size_bytes"]
    assert video.content[4:8] == b"ftyp" and b"avc1" in video.content
    thumbnail = node.client.get(f"/timelapse/{timelapse}/thumbnail", expect=200)
    assert mjpeg.jpeg_size(thumbnail.content)[0] == 320
    assert node.client.get(f"/api/timelapse/{timelapse}/analysis-events", expect=200).json() == []
    listed = node.client.get("/api/timelapse", params={"scope": "local"}, expect=200).json()
    assert timelapse in [item["id"] for item in listed]

    # Re-encode from the retained frames, then interpolate to smooth motion.
    assert (
        node.client.post(f"/api/timelapse/{timelapse}/encode", expect=200).json()["id"] == timelapse
    )
    wait_for(
        lambda: node.client.get(f"/api/timelapse/{timelapse}").json()["state"] == "complete",
        timeout=60,
        what="re-encode",
    )
    smoothing = node.client.post(
        f"/api/timelapse/{timelapse}/smooth",
        json={"target_fps": 20, "engine": "ffmpeg", "quality": "standard"},
        expect=200,
    ).json()
    assert smoothing["smooth_state"] in ("processing", "complete")
    smoothed = wait_for(
        lambda: (lambda t: t if t["smooth_state"] in ("complete", "error") else None)(
            node.client.get(f"/api/timelapse/{timelapse}").json()
        ),
        timeout=180,
        what="smoothing",
    )
    assert smoothed["smooth_state"] == "complete" and smoothed["has_smooth"] is True
    assert smoothed["smooth_engine"] == "ffmpeg"
    smooth = node.client.get(f"/timelapse/{timelapse}/smooth", expect=200)
    assert smooth.headers["content-type"] == "video/mp4" and smooth.content[4:8] == b"ftyp"

    assert node.client.delete(f"/api/timelapse/{timelapse}", expect=200).json()["ok"] is True
    assert (
        error_detail(node.client.get(f"/api/timelapse/{timelapse}", expect=404))
        == "timelapse not found"
    )
    assert node.client.get(f"/timelapse/{timelapse}/file", expect=404)


def test_frame_cap_ends_the_capture(node: Node, camera: str) -> None:
    started = node.client.post(
        f"/api/cameras/{camera}/timelapse/start",
        json={"interval_seconds": 0.2, "max_frames": 4},
        expect=200,
    ).json()
    done = wait_for(
        lambda: (lambda t: t if t["state"] == "complete" else None)(
            node.client.get(f"/api/timelapse/{started['id']}").json()
        ),
        timeout=60,
        what="capped timelapse to finish on its own",
    )
    assert done["frames_captured"] == 4
    node.client.delete(f"/api/timelapse/{started['id']}", expect=200)


def test_smoothing_defaults_are_validated(node: Node) -> None:
    current = node.client.get("/api/postprocess", expect=200).json()
    saved = node.client.post(
        "/api/postprocess", json={"default_engine": "ffmpeg"}, expect=200
    ).json()
    assert saved["default_engine"] == "ffmpeg" == current["default_engine"]
    refused = node.client.post("/api/postprocess", json={"default_engine": "magic"}, expect=400)
    assert "ffmpeg" in error_detail(refused)


def test_unknown_timelapse_is_404(node: Node) -> None:
    for method, path in (("GET", "/api/timelapse/999"), ("POST", "/api/timelapse/999/stop")):
        response = node.client.request(method, path, expect=404)
        assert error_detail(response) == "timelapse not found"


def test_a_print_is_watched_by_the_local_model(
    make_node: Callable[..., Node], model: Model
) -> None:
    """A timelapse started with analysis on sends frames to Ollama as it captures.

    Source: timelapse/analyzer.py, timelapse/service.py:280-295.
    """
    node = make_node(
        "watch", config={"ai": {"enabled": True, "base_url": model.url, "model": "watcher"}}
    )
    camera = node.camera_id()
    verdict = {
        "state": "Possible_Failure",
        "confidence": 0.83,
        "description": " strands above the bed ",
    }
    model.answer = json.dumps(verdict)
    started = node.client.post(
        f"/api/cameras/{camera}/timelapse/start",
        # One frame in five is looked at: the first, then every cadence.
        json={"interval_seconds": 0.2, "analysis_enabled": True, "analysis_cadence_seconds": 1},
        expect=200,
    ).json()
    timelapse = started["id"]

    def events() -> list[dict[str, Any]]:
        return node.client.get(f"/api/timelapse/{timelapse}/analysis-events", expect=200).json()

    wait_for(lambda: len(events()) >= 2, timeout=30, what="two frames to be analyzed")
    # A model that does not answer the question leaves a record saying so.
    model.answer = "it looks fine to me"
    wait_for(
        lambda: any(event["state"] == "uncertain" for event in events()),
        timeout=30,
        what="an unusable answer to be recorded",
    )
    node.client.post(f"/api/timelapse/{timelapse}/stop", expect=200)
    done = wait_for(
        lambda: (lambda t: t if t["state"] == "complete" else None)(
            node.client.get(f"/api/timelapse/{timelapse}").json()
        ),
        timeout=60,
        what="timelapse encode",
    )

    recorded = events()
    first = recorded[0]
    assert first["timelapse_id"] == timelapse and first["frame_number"] == 0
    # The state is normalized, the description trimmed.
    assert (first["state"], first["confidence"]) == ("possible_failure", 0.83)
    assert first["description"] == "strands above the bed"
    numbers = [event["frame_number"] for event in recorded]
    assert numbers == sorted(set(numbers)), "one record per frame, in order"
    # Frame 0, then frames 4, 9, 14, ...; a slow model skips some, never others.
    assert all(number == 0 or number % 5 == 4 for number in numbers), numbers
    unusable = [event for event in recorded if event["state"] == "uncertain"]
    assert unusable[0]["confidence"] == 0
    assert unusable[0]["description"] == "Local printer analysis unavailable for this frame"
    assert done["analysis_event_count"] == len(recorded)
    assert done["analysis_latest_state"] == recorded[-1]["state"]

    asked = model.asked[0]
    assert asked["model"] == "watcher"
    assert (asked["stream"], asked["format"]) == (False, "json")
    assert asked["options"] == {"temperature": 0}
    assert "3D printer" in asked["prompt"] and "possible_failure" in asked["prompt"]
    (picture,) = asked["images"]
    # The 1280-wide frame goes out no wider than 1024.
    assert mjpeg.jpeg_size(base64.b64decode(picture)) == (1024, 576)
    assert len(model.asked) == len(recorded)
