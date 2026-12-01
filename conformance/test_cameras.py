"""Camera registry and settings.

The shared node's camera is named like a Linux device (``/dev/video0``), so
every URL here carries slashes inside the id, as it does on a real install.
Source: src/tailcam/web/routes_api.py:134-288, camera/manager.py.
"""

from __future__ import annotations

from collections.abc import Callable

import pytest
from harness import mjpeg
from harness.client import error_detail
from harness.node import Node, wait_for

CAMERA_ID = "/dev/video0"


@pytest.fixture(scope="module")
def node(make_module_node: Callable[..., Node]) -> Node:
    return make_module_node("cams", synthetic_id=CAMERA_ID)


def snapshot_size(node: Node, camera: str) -> tuple[int, int]:
    response = node.client.get(f"/stream/{camera}/snapshot.jpg", expect=200)
    return mjpeg.jpeg_size(response.content)


def test_list_returns_the_synthetic_camera(node: Node, camera: str) -> None:
    assert camera == CAMERA_ID
    (info,) = node.client.get("/api/cameras", params={"scope": "local"}, expect=200).json()
    assert info["id"] == CAMERA_ID
    assert info["backend"] == "synthetic"
    assert info["status"] == "online"
    assert (info["width"], info["height"]) == (1280, 720)
    assert info["recording"] is False
    assert info["motion_enabled"] is False
    assert info["transform"] == {"rotation": 0, "flip_h": False, "flip_v": False}
    assert info["stream"] == {"fps": 15, "quality": 80, "max_width": 1280}
    assert info["stream_overrides"] == {"fps": None, "quality": None, "max_width": None}
    assert info["host"] == node.name
    assert info["proxy_prefix"] == ""
    # With no peers, the fleet-wide list is the local list.
    assert node.client.get("/api/cameras", expect=200).json()[0]["id"] == CAMERA_ID


def test_scope_is_validated(node: Node) -> None:
    response = node.client.get("/api/cameras", params={"scope": "everything"}, expect=422)
    (problem,) = error_detail(response)
    assert problem["loc"] == ["query", "scope"]


def test_camera_ids_with_slashes_resolve(node: Node, camera: str) -> None:
    # "/api/cameras/" + "/dev/video0": the double slash is part of the URL.
    info = node.client.get(f"/api/cameras/{camera}", expect=200).json()
    assert info["id"] == CAMERA_ID


def test_unknown_camera_is_404(node: Node) -> None:
    response = node.client.get("/api/cameras/dev/video99", expect=404)
    assert response.json() == {"detail": "camera not found"}
    patched = node.client.patch("/api/cameras/dev/video99", json={"name": "x"}, expect=404)
    assert patched.json() == {"detail": "camera not found"}


def test_rename(node: Node, camera: str) -> None:
    renamed = node.client.patch(f"/api/cameras/{camera}", json={"name": "Bench"}, expect=200).json()
    assert renamed["name"] == "Bench"
    assert node.client.get(f"/api/cameras/{camera}").json()["name"] == "Bench"


def test_stream_overrides_distinguish_omitted_from_null(node: Node, camera: str) -> None:
    url = f"/api/cameras/{camera}"
    set_fps = node.client.patch(url, json={"stream": {"fps": 5}}, expect=200).json()
    assert set_fps["stream"]["fps"] == 5
    assert set_fps["stream_overrides"] == {"fps": 5, "quality": None, "max_width": None}

    # A field that is not sent is left alone...
    set_quality = node.client.patch(url, json={"stream": {"quality": 60}}, expect=200).json()
    assert set_quality["stream_overrides"] == {"fps": 5, "quality": 60, "max_width": None}
    assert set_quality["stream"] == {"fps": 5, "quality": 60, "max_width": 1280}

    # ...and an explicit null clears that override back to the node default.
    cleared = node.client.patch(url, json={"stream": {"fps": None}}, expect=200).json()
    assert cleared["stream_overrides"] == {"fps": None, "quality": 60, "max_width": None}
    assert cleared["stream"]["fps"] == 15

    reset = node.client.patch(url, json={"stream": {"quality": None}}, expect=200).json()
    assert reset["stream_overrides"] == {"fps": None, "quality": None, "max_width": None}


def test_camera_keeps_streaming_after_a_settings_change(node: Node, camera: str) -> None:
    # See conformance/pyref.py: Python 1.10 crashes its synthetic capture
    # thread here. The contract is that it must not.
    node.client.patch(f"/api/cameras/{camera}", json={"stream": {"quality": 70}}, expect=200)
    node.client.patch(f"/api/cameras/{camera}", json={"stream": {"quality": None}}, expect=200)
    assert snapshot_size(node, camera) == (1280, 720)
    before = node.client.get(f"/stream/{camera}/snapshot.jpg").content
    wait_for(
        lambda: node.client.get(f"/stream/{camera}/snapshot.jpg").content != before,
        timeout=10,
        what="a new frame after the settings change",
    )


def test_rotation_is_applied_to_every_consumer(node: Node, camera: str) -> None:
    url = f"/api/cameras/{camera}"
    rotated = node.client.patch(
        url, json={"transform": {"rotation": 90, "flip_h": False, "flip_v": False}}, expect=200
    ).json()
    assert rotated["transform"]["rotation"] == 90
    try:
        wait_for(
            lambda: snapshot_size(node, camera) == (720, 1280), timeout=10, what="rotated frame"
        )
        _, parts = mjpeg.read_parts(node.client, f"/stream/{camera}.mjpg", 1)
        assert mjpeg.jpeg_size(parts[0].jpeg) == (720, 1280)
    finally:
        node.client.patch(
            url, json={"transform": {"rotation": 0, "flip_h": False, "flip_v": False}}, expect=200
        )
    wait_for(lambda: snapshot_size(node, camera) == (1280, 720), timeout=10, what="unrotated frame")


def test_restart_brings_the_camera_back(node: Node, camera: str) -> None:
    response = node.client.post(f"/api/cameras/{camera}/restart", expect=200).json()
    assert response["ok"] is True
    assert node.camera_id() == CAMERA_ID
    assert snapshot_size(node, camera) == (1280, 720)


def test_detect_reports_inactive_when_detection_is_off(node: Node, camera: str) -> None:
    # Polled about every 1.5 s per open viewer; "off" must be a cheap 200.
    result = node.client.post(f"/api/cameras/{camera}/detect", expect=200).json()
    assert result["camera_id"] == CAMERA_ID
    assert result["detector_active"] is False
    assert result["boxes"] == []


def test_settings_survive_a_restart(make_node) -> None:
    node = make_node("persist", synthetic_id=CAMERA_ID)
    camera = node.camera_id()
    url = f"/api/cameras/{camera}"
    node.client.patch(url, json={"name": "Garage"}, expect=200)
    node.client.patch(url, json={"stream": {"fps": 7, "max_width": 640}}, expect=200)
    node.client.patch(
        url, json={"transform": {"rotation": 180, "flip_h": True, "flip_v": False}}, expect=200
    )
    node.restart()
    node.camera_id()
    info = node.client.get(url, expect=200).json()
    assert info["name"] == "Garage"
    assert info["stream_overrides"] == {"fps": 7, "quality": None, "max_width": 640}
    assert info["transform"] == {"rotation": 180, "flip_h": True, "flip_v": False}


def test_delete_hides_the_camera_until_restored(make_node) -> None:
    node = make_node("hide", synthetic_id=CAMERA_ID)
    camera = node.camera_id()
    assert node.client.delete(f"/api/cameras/{camera}", expect=200).json()["ok"] is True
    assert node.client.get("/api/cameras", params={"scope": "local"}).json() == []
    assert node.system()["hidden_count"] == 1
    # Discovery must skip a hidden device, or phantom devices would reappear.
    assert node.client.post("/api/cameras/refresh", expect=200).json() == []
    assert node.read_config()["cameras"]["hidden"] == [CAMERA_ID]

    restored = node.client.post("/api/cameras/restore-hidden", expect=200).json()
    assert [item["id"] for item in restored] == [CAMERA_ID]
    assert node.system()["hidden_count"] == 0
