"""Timelapse capture and encoding on one node.

Source: src/tailcam/timelapse/, web/routes_api.py:610-790.
"""

from __future__ import annotations

from collections.abc import Callable

import pytest
from harness import mjpeg
from harness.client import error_detail
from harness.node import Node, wait_for

pytestmark = pytest.mark.ffmpeg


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
