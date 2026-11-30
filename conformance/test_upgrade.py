"""A live 1.x node, upgraded where it stands, and put back.

The fixtures in ``test_compat.py`` are frozen files. This is the same promise
with nothing frozen: the Python reference makes real settings, recordings and
events; the build under test is then started on the very same folders and
must find all of it; and then the reference is started again and must still
be at home, with whatever the new build added.

It needs both implementations: it is skipped when only the reference is being
tested, and where the reference is not installed beside the build under test.
Source: src/tailcam/config.py, persistence/store.py, media/gallery.py.
"""

from __future__ import annotations

import shlex
import sys
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any

import pytest
from harness.node import Node, wait_for

PYREF = Path(__file__).resolve().parent / "pyref.py"
MOTION = {"motion": {"cooldown_seconds": 1.0, "record_tail_seconds": 0.2, "auto_record": False}}


def gallery(node: Node) -> list[dict[str, Any]]:
    return node.client.get("/api/media", params={"scope": "local"}, expect=200).json()


def events(node: Node) -> list[dict[str, Any]]:
    return node.client.get("/api/events", params={"scope": "local"}, expect=200).json()


def snapshot(node: Node, camera: str) -> int:
    return node.client.post(f"/api/cameras/{camera}/snapshot", expect=200).json()["media_id"]


def record(node: Node, camera: str) -> int:
    node.client.post(f"/api/cameras/{camera}/recording/start", expect=200)
    wait_for(
        lambda: node.client.get(f"/api/cameras/{camera}").json()["recording"],
        timeout=20,
        what="recording to start",
    )
    # Long enough for a clip with frames in it.
    time.sleep(1.5)
    return node.client.post(f"/api/cameras/{camera}/recording/stop", expect=200).json()["media_id"]


def one_motion_event(node: Node, camera: str) -> int:
    before = {event["id"] for event in events(node)}
    node.client.patch(f"/api/cameras/{camera}", json={"motion_enabled": True}, expect=200)
    try:
        new = wait_for(
            lambda: [event for event in events(node) if event["id"] not in before],
            timeout=30,
            what="a motion event",
        )
    finally:
        node.client.patch(f"/api/cameras/{camera}", json={"motion_enabled": False}, expect=200)
    return new[0]["id"]


def camera_settings(node: Node, camera: str) -> dict[str, Any]:
    info = node.client.get(f"/api/cameras/{camera}", expect=200).json()
    return {key: info[key] for key in ("name", "transform", "stream_overrides", "motion_enabled")}


def stored(item: dict[str, Any]) -> tuple[Any, ...]:
    """What must not change about a gallery row across implementations."""
    return (item["id"], item["media_type"], item["trigger"], item["camera_id"], item["size_bytes"])


@pytest.mark.v2
@pytest.mark.both
@pytest.mark.ffmpeg
def test_a_live_node_is_upgraded_in_place_and_can_go_back(
    make_node: Callable[..., Node], monkeypatch: pytest.MonkeyPatch
) -> None:
    node = make_node("upgrade", start=False, config=MOTION)
    reference = " ".join(shlex.quote(part) for part in (sys.executable, str(PYREF)))

    # -- 1.x makes a home -------------------------------------------------------
    monkeypatch.setenv("TAILCAM_BIN_UPGRADE", reference)
    node.start()
    camera = node.camera_id()
    identity = node.system()["node_id"]
    assert node.system()["version"].startswith("1.")
    node.client.patch(f"/api/cameras/{camera}", json={"name": "Workshop"}, expect=200)
    node.client.patch(
        f"/api/cameras/{camera}",
        json={"transform": {"rotation": 180, "flip_h": False, "flip_v": True}},
        expect=200,
    )
    node.client.patch(f"/api/cameras/{camera}", json={"stream": {"fps": 12}}, expect=200)
    node.client.post("/api/streaming", json={"fps": 14, "quality": 75}, expect=200)
    old_snapshot = snapshot(node, camera)
    old_clip = record(node, camera)
    old_event = one_motion_event(node, camera)
    settings = camera_settings(node, camera)
    assert settings["name"] == "Workshop"
    before = {item["id"]: stored(item) for item in gallery(node)}
    assert {old_snapshot, old_clip} <= set(before)
    old_bytes = {
        media_id: node.client.get(f"/media/{media_id}/file", expect=200).content
        for media_id in (old_snapshot, old_clip)
    }
    old_config = node.read_config()
    node.stop()

    # -- the new build moves in ---------------------------------------------------
    monkeypatch.delenv("TAILCAM_BIN_UPGRADE")
    node.start()
    assert not node.system()["version"].startswith("1.")
    assert node.system()["node_id"] == identity, "the node kept its identity"
    assert node.camera_id() == camera
    assert camera_settings(node, camera) == settings
    assert node.client.get("/api/streaming", expect=200).json()["fps"] == 14
    # Everything 1.x recorded is listed as it was and served byte for byte.
    listed = {item["id"]: stored(item) for item in gallery(node)}
    assert listed == before
    for media_id, content in old_bytes.items():
        assert node.client.get(f"/media/{media_id}/file", expect=200).content == content
        assert node.client.get(f"/media/{media_id}/thumbnail", expect=200).content
    assert old_event in {event["id"] for event in events(node)}
    # And it carries on from there: new ids follow the old ones.
    new_snapshot = snapshot(node, camera)
    new_clip = record(node, camera)
    new_event = one_motion_event(node, camera)
    assert min(new_snapshot, new_clip) > max(before)
    assert new_event > old_event
    node.client.patch(f"/api/cameras/{camera}", json={"name": "Workshop (upgraded)"}, expect=200)
    after = {item["id"]: stored(item) for item in gallery(node)}
    new_bytes = {
        media_id: node.client.get(f"/media/{media_id}/file", expect=200).content
        for media_id in (new_snapshot, new_clip)
    }
    node.stop()

    # The settings file is still one 1.x reads: nothing it had was dropped.
    new_config = node.read_config()
    for section, values in old_config.items():
        assert section in new_config, f"[{section}] disappeared from the settings"
        if isinstance(values, dict):
            missing = set(values) - set(new_config[section])
            assert not missing, f"[{section}] lost {sorted(missing)}"

    # -- and 1.x comes back ---------------------------------------------------------
    monkeypatch.setenv("TAILCAM_BIN_UPGRADE", reference)
    node.start()
    assert node.system()["version"].startswith("1.")
    assert node.system()["node_id"] == identity
    assert node.camera_id() == camera
    returned = camera_settings(node, camera)
    assert returned == {**settings, "name": "Workshop (upgraded)"}
    # What the new build recorded is in 1.x's gallery, intact, beside its own.
    assert {item["id"]: stored(item) for item in gallery(node)} == after
    for media_id, content in {**old_bytes, **new_bytes}.items():
        assert node.client.get(f"/media/{media_id}/file", expect=200).content == content
    assert {old_event, new_event} <= {event["id"] for event in events(node)}
    # It can go on working there too.
    assert snapshot(node, camera) > max(after)
