"""Workload roles: what a node does, independent of who is calling.

A node runs any subset of capture, storage, analysis, training. Peers rely on
two rules: read endpoints always answer (with empty lists if need be), and
only work entry points answer 503 ``role_disabled``. A 409 would be read by a
capturing peer as "already recording" and adopted as success.
Source: src/tailcam/node.py, web/app.py:52-59, web/routes_node_v1.py.
"""

from __future__ import annotations

from collections.abc import Callable

import pytest
from harness import mjpeg
from harness.client import error_detail
from harness.node import Node

CONFIG = "/api/v1/node/config"


def assert_role_disabled(response, role: str) -> None:
    assert response.status_code == 503, response.text
    body = response.json()
    assert body["code"] == "role_disabled"
    assert body["role"] == role
    assert body["detail"] == (
        f"The {role} role is disabled on this node; configure roles and restart."
    )


@pytest.fixture(scope="module")
def hub(make_module_node: Callable[..., Node]) -> Node:
    return make_module_node("hub", preset="hub")


@pytest.fixture(scope="module")
def capture_only(make_module_node: Callable[..., Node]) -> Node:
    return make_module_node("capture", roles=["capture"])


@pytest.fixture(scope="module")
def storage_only(make_module_node: Callable[..., Node]) -> Node:
    return make_module_node("storage", roles=["storage"])


def test_presets_map_to_roles(make_node) -> None:
    expected = {
        "hub": [],
        "camera": ["capture", "storage"],
        "storage": ["storage"],
        "compute": ["analysis", "training"],
        "all-in-one": ["capture", "storage", "analysis", "training"],
    }
    for preset, roles in expected.items():
        node = make_node(f"preset-{preset}", preset=preset, start=False)
        node.configure()
        assert node.read_config()["node"]["roles"] == roles, preset


def test_hub_reads_answer_with_empty_results(hub: Node) -> None:
    assert hub.system()["node_roles"] == []
    for path in ("/api/cameras", "/api/media", "/api/events", "/api/timelapse"):
        assert hub.client.get(path, params={"scope": "local"}, expect=200).json() == [], path
    config = hub.client.get(CONFIG, expect=200).json()
    assert config["configured_roles"] == [] and config["active_roles"] == []
    capabilities = hub.client.get("/api/v1/node/capabilities", expect=200).json()
    assert not [name for name in capabilities["capabilities"] if name.startswith("camera.")]
    assert "node.health" in capabilities["capabilities"]


def test_hub_refuses_work_with_role_disabled(hub: Node) -> None:
    client = hub.client
    assert_role_disabled(client.post("/api/cameras/any/snapshot", validate=False), "capture")
    assert_role_disabled(client.post("/api/cameras/any/recording/start", validate=False), "capture")
    assert_role_disabled(client.post("/api/cameras/any/restart", validate=False), "capture")
    assert_role_disabled(client.post("/api/cameras/any/detect", validate=False), "capture")
    assert_role_disabled(
        client.post("/api/cameras/any/timelapse/start", json={}, validate=False), "capture"
    )
    assert_role_disabled(
        client.post(
            "/api/detect-image",
            content=b"x",
            headers={"content-type": "image/jpeg"},
            validate=False,
        ),
        "analysis",
    )
    assert_role_disabled(
        client.post("/api/datasets", json={"name": "x"}, validate=False), "training"
    )
    assert_role_disabled(
        client.post(
            "/api/remote/peer/cameras/cam0/recording/start",
            json={"fps": 10, "trigger": "manual"},
            validate=False,
        ),
        "storage",
    )


def test_hub_has_no_stream_for_a_camera_it_does_not_own(hub: Node) -> None:
    # Reading must not lazily open a local camera just because one exists.
    assert hub.client.get("/stream/synthetic-0/snapshot.jpg", expect=404).json() == {
        "detail": "camera not found"
    }


def test_capture_only_node_streams_but_does_not_store(capture_only: Node) -> None:
    camera = capture_only.camera_id()
    frame = capture_only.client.get(f"/stream/{camera}/snapshot.jpg", expect=200)
    assert mjpeg.jpeg_size(frame.content) == (1280, 720)
    client = capture_only.client
    assert_role_disabled(client.post(f"/api/cameras/{camera}/snapshot", validate=False), "storage")
    # With no storage node configured there is nowhere to record to.
    assert_role_disabled(
        client.post(f"/api/cameras/{camera}/recording/start", validate=False), "storage"
    )
    assert (
        client.get("/api/storage", params={"scope": "local"}, expect=200).json()["storage_enabled"]
        is False
    )
    # Nothing was written to this node's media directory.
    media = capture_only.data_dir / "media"
    assert not [path for path in media.rglob("*") if path.is_file()] if media.exists() else True


def test_storage_only_node_has_no_cameras(storage_only: Node) -> None:
    assert storage_only.client.get("/api/cameras", params={"scope": "local"}).json() == []
    assert (
        storage_only.client.get("/api/storage", params={"scope": "local"}).json()["storage_enabled"]
        is True
    )
    assert_role_disabled(
        storage_only.client.post("/api/cameras/any/snapshot", validate=False), "capture"
    )


def test_role_changes_are_saved_now_and_applied_on_restart(make_node) -> None:
    node = make_node("reroll")
    node.camera_id()
    patched = node.client.patch(CONFIG, json={"roles": ["storage", "capture"]}, expect=200).json()
    # Stored in canonical order; the running process keeps the roles it booted with.
    assert patched["configured_roles"] == ["capture", "storage"]
    assert patched["active_roles"] == ["capture", "storage", "analysis", "training"]
    assert patched["restart_required"] is True
    assert node.read_config()["node"]["roles"] == ["capture", "storage"]
    assert node.system()["node_roles"] == ["analysis", "capture", "storage", "training"]

    node.restart()
    after = node.client.get(CONFIG, expect=200).json()
    assert after["active_roles"] == ["capture", "storage"]
    assert after["restart_required"] is False
    assert after["node_id"] == patched["node_id"]


def test_node_name_is_trimmed_and_an_omitted_field_is_left_alone(make_node) -> None:
    node = make_node("rename", roles=["capture"])
    renamed = node.client.patch(CONFIG, json={"name": "  Workshop  "}, expect=200).json()
    assert renamed["name"] == "Workshop"
    assert renamed["configured_roles"] == ["capture"]  # roles were not sent, so not reset
    assert node.system()["node_name"] == "Workshop"


@pytest.mark.parametrize(
    "body",
    [
        {"roles": ["capture"], "unknown": 1},
        {"roles": ["capture", "capture"]},
        {"roles": ["capture", "everything"]},
        {"roles": "capture"},
        {"name": "x" * 65},
        {"name": "bad\u0007name"},
        {"name": 5},
    ],
)
def test_node_config_is_strictly_validated(hub: Node, body: dict) -> None:
    before = hub.client.get(CONFIG).json()
    response = hub.client.patch(CONFIG, json=body, expect=422)
    assert isinstance(error_detail(response), list)
    assert hub.client.get(CONFIG).json() == before


def test_node_config_changes_are_audited(make_node) -> None:
    node = make_node("audit", roles=["capture"])
    node.client.patch(CONFIG, json={"name": "Audited"}, expect=200)
    (entry,) = node.client.get("/api/v1/node/audit", expect=200).json()
    assert entry["action"] == "node.config"
    assert entry["actor"] == "local" and entry["source"] == "local"
    assert entry["result"] == "success"
    assert entry["target"] == node.system()["node_id"]
    assert entry["metadata"]["configured_roles"] == ["capture"]


@pytest.mark.parametrize(
    ("label", "text"),
    [
        (
            "unknown role",
            'config_version = 3\n[node]\nname = ""\nroles = ["capture", "everything"]\n',
        ),
        (
            "unknown node key",
            'config_version = 3\n[node]\nname = ""\nroles = []\npurpose = "hub"\n',
        ),
        ("broken TOML", "config_version = 3\n[node\nroles = [\n"),
    ],
)
def test_invalid_config_stops_the_node_and_is_left_untouched(
    make_node, label: str, text: str
) -> None:
    # Falling back to defaults would silently turn a hub into a node that
    # captures, stores and analyzes. The node must refuse to start instead.
    node = make_node("broken", start=False, setup=False)
    node.config_dir.mkdir(parents=True)
    node.config_path.write_text(text, encoding="utf-8")
    node.start(wait=False)
    assert node.process is not None
    code = node.process.wait(timeout=60)
    node.stop()
    assert code != 0, label
    assert node.config_path.read_text(encoding="utf-8") == text, label
