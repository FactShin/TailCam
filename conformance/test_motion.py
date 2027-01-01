"""Motion detection, the event log, and motion-triggered clips.

The synthetic camera always has a moving square, so motion starts as soon as
detection is enabled and only ends when it is switched off.
Source: src/tailcam/motion/, web/context.py:568-600.
"""

from __future__ import annotations

from collections.abc import Callable

import pytest
from harness import mjpeg
from harness.node import Node, wait_for

MOTION = {"motion": {"cooldown_seconds": 1.0, "record_tail_seconds": 0.2}}


@pytest.fixture(scope="module")
def node(make_module_node: Callable[..., Node]) -> Node:
    return make_module_node("motion", config=MOTION)


def events(node: Node) -> list[dict]:
    return node.client.get("/api/events", params={"scope": "local"}, expect=200).json()


def set_motion(node: Node, camera: str, enabled: bool) -> dict:
    return node.client.patch(
        f"/api/cameras/{camera}", json={"motion_enabled": enabled}, expect=200
    ).json()


@pytest.mark.ffmpeg
def test_motion_opens_an_event_and_closes_it_with_a_clip(node: Node, camera: str) -> None:
    assert events(node) == []
    assert set_motion(node, camera, True)["motion_enabled"] is True

    (opened,) = wait_for(lambda: events(node), timeout=20, what="a motion event")
    assert opened["camera_id"] == camera
    assert opened["end_ts"] is None
    assert opened["host"] == node.name

    # The trigger frame becomes the event thumbnail, off the detection loop.
    wait_for(lambda: events(node)[0]["has_thumb"], timeout=10, what="event thumbnail")
    thumbnail = node.client.get(f"/events/{opened['id']}/thumbnail", expect=200)
    assert mjpeg.jpeg_size(thumbnail.content) == (320, 180)

    # While motion is active the camera is recording (auto_record is on by default).
    wait_for(
        lambda: node.client.get(f"/api/cameras/{camera}").json()["recording"],
        timeout=10,
        what="motion recording",
    )

    assert set_motion(node, camera, False)["motion_enabled"] is False
    (closed,) = wait_for(
        lambda: [e for e in events(node) if e["end_ts"] is not None],
        timeout=20,
        what="event closed",
    )
    assert closed["id"] == opened["id"]
    assert closed["peak_score"] > 0
    # Stopping detection finalizes the clip and links it to the event.
    assert isinstance(closed["recording_id"], int)
    assert closed["recording_host"] == node.name
    assert closed["recording_proxy_prefix"] == ""
    clip = node.client.get(f"/api/media/{closed['recording_id']}", expect=200).json()
    assert clip["media_type"] == "recording"
    assert clip["trigger"] == "motion"
    assert node.client.get(f"/api/cameras/{camera}").json()["recording"] is False


def test_event_list_filters(node: Node, camera: str) -> None:
    set_motion(node, camera, True)
    wait_for(
        lambda: [e for e in events(node) if e["end_ts"] is None], timeout=20, what="open event"
    )
    set_motion(node, camera, False)
    wait_for(lambda: all(e["end_ts"] is not None for e in events(node)), timeout=20, what="closed")
    everything = events(node)
    stamps = [event["start_ts"] for event in everything]
    assert stamps == sorted(stamps, reverse=True)
    assert node.client.get("/api/events", params={"camera_id": "nope"}).json() == []
    assert len(node.client.get("/api/events", params={"limit": 1}).json()) == 1


def test_motion_setting_and_open_events_survive_a_crash(make_node) -> None:
    node = make_node("motion-crash", config=MOTION)
    camera = node.camera_id()
    set_motion(node, camera, True)
    (opened,) = wait_for(lambda: events(node), timeout=20, what="a motion event")
    assert opened["end_ts"] is None

    node.stop(crash=True)  # no chance to close the event
    node.start()
    node.camera_id()

    # Startup closes the orphaned event, or it would stay "ongoing" forever...
    stale = wait_for(
        lambda: [e for e in events(node) if e["id"] == opened["id"] and e["end_ts"] is not None],
        timeout=10,
        what="orphaned event closed at startup",
    )
    assert stale[0]["end_ts"] >= stale[0]["start_ts"]
    # ...and re-arms detection on the cameras it was enabled for.
    assert node.client.get(f"/api/cameras/{camera}").json()["motion_enabled"] is True
    wait_for(
        lambda: [e for e in events(node) if e["id"] != opened["id"]],
        timeout=20,
        what="a new event after restart",
    )
    set_motion(node, camera, False)


def test_motion_thumbnails_become_labelled_training_samples(node: Node, camera: str) -> None:
    # "Import from events" seeds a dataset with frames the cameras already saw.
    if not [e for e in events(node) if e["has_thumb"]]:
        set_motion(node, camera, True)
        wait_for(lambda: [e for e in events(node) if e["has_thumb"]], timeout=20, what="thumbnail")
        set_motion(node, camera, False)
    dataset = node.client.post(
        "/api/datasets", json={"name": "From events", "task": "detection"}, expect=200
    ).json()["id"]
    imported = node.client.post(f"/api/datasets/{dataset}/import-events", expect=200).json()
    assert imported["sample_count"] >= 1
    samples = node.client.get(f"/api/datasets/{dataset}/samples", expect=200).json()
    sample = samples[0]["id"]
    assert mjpeg.jpeg_size(node.client.get(f"/datasets/sample/{sample}/image", expect=200).content)
    assert node.client.get(f"/datasets/sample/{sample}/thumbnail", expect=200).content

    relabelled = node.client.patch(
        f"/api/samples/{sample}", json={"label": "person"}, expect=200
    ).json()
    assert relabelled["label"] == "person"
    bad = node.client.patch(f"/api/samples/{sample}", json={"label": "../etc"}, expect=422)
    assert bad.status_code == 422

    box = {"label": "person", "cx": 0.5, "cy": 0.5, "w": 0.25, "h": 0.5}
    saved = node.client.put(
        f"/api/samples/{sample}/annotations", json={"boxes": [box]}, expect=200
    ).json()
    assert saved["boxes"] == [box]
    assert node.client.get(f"/api/samples/{sample}/annotations", expect=200).json()["boxes"] == [
        box
    ]
    outside = node.client.put(
        f"/api/samples/{sample}/annotations", json={"boxes": [{**box, "cx": 1.5}]}, expect=422
    )
    assert outside.status_code == 422

    assert node.client.delete(f"/api/samples/{sample}", expect=200).json()["ok"] is True
    assert node.client.delete(f"/api/datasets/{dataset}", expect=200).json()["ok"] is True
