"""What a node produces once a storage policy is applied.

Unified storage is opt-in (test_storage.py). From the moment a policy is
applied, a snapshot, a recording, a motion clip, a timelapse with its frames,
and every thumbnail are artifacts in the catalog, placed by the policy. The
gallery rows and the older media URLs stay, and resolve to those artifacts.

A fleet mixes implementations and a database passes between them, so the
artifact kinds, their metadata keys and what each URL resolves to are part of
the contract. Source: src/tailcam/media/storage.py, media/snapshot.py,
media/recorder.py, media/gallery.py, timelapse/service.py, motion/worker.py,
web/routes_stream.py, web/routes_remote.py.
"""

from __future__ import annotations

import hashlib
import shlex
import sys
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any

import pytest
from harness import mjpeg, openapi
from harness.node import Node, wait_for

CAMERA_ID = "/dev/video0"
MOTION = {"motion": {"cooldown_seconds": 1.0, "record_tail_seconds": 0.2}}
# A node id nobody has: content sent there has an owner that never answers.
ABSENT_NODE = "11111111-2222-4333-8444-555555555555"
QUICK = {"interval_seconds": 0.2, "output_fps": 5, "auto_smooth": False}
PYREF = Path(__file__).resolve().parent / "pyref.py"


# -- helpers -------------------------------------------------------------------
def register_location(node: Node, name: str = "artifacts", **settings: Any) -> dict:
    root = node.root / name
    root.mkdir(parents=True, exist_ok=True)
    body = {"path": str(root), **settings}
    return node.client.post("/api/v1/storage/locations", json=body, expect=200).json()


def apply_policy(node: Node, **change: Any) -> dict:
    """Apply the current policy with `change`. Applying one turns unified storage on."""
    current = node.client.get("/api/v1/storage/policy", expect=200).json()["policy"]
    body = {"policy": {**current, **change}, "expected_revision": current["revision"]}
    saved = node.client.patch("/api/v1/storage/policy", json=body, expect=200).json()
    assert saved["enabled"] is True
    return saved["policy"]


def unified(node: Node) -> dict:
    """One location on this node, and a policy that keeps everything there."""
    location = register_location(node)
    apply_policy(node)
    return location


def artifacts(node: Node, **filters: Any) -> list[dict]:
    """The artifacts this node owns that are not deleted, oldest first."""
    items: list[dict] = []
    params = {"limit": 100, **filters}
    while True:
        page = node.client.get("/api/v1/artifacts", params=params, expect=200).json()
        items += page["items"]
        if page["next_cursor"] is None:
            break
        params["cursor"] = page["next_cursor"]
    for item in items:
        errors = openapi.validate_storage("Artifact", item)
        assert not errors, "Artifact does not match contract/schemas/storage.json: " + "; ".join(
            errors
        )
    return sorted(items, key=lambda item: item["created_at"])


def artifact_behind(node: Node, url: str, kind: str) -> tuple[dict, bytes]:
    """The artifact of `kind` a media URL resolves to, found by the bytes it serves.

    The kind is part of the question: the frame that opens a motion event is
    also the first frame of its clip, so two artifacts can hold the same bytes.
    """
    content = node.client.get(url, expect=200).content
    digest = hashlib.sha256(content).hexdigest()
    matches = [item for item in artifacts(node, kind=kind) if item["sha256"] == digest]
    assert matches, f"{url} is not served from a {kind} artifact"
    return matches[-1], content


def stored_files(location: dict) -> list[str]:
    return sorted(p.name for p in Path(location["path"]).iterdir() if "-object-" in p.name)


def plain_media_files(node: Node) -> list[Path]:
    media = node.data_dir / "media"
    return [p for p in media.rglob("*") if p.is_file()] if media.exists() else []


def workspaces(node: Node) -> list[Path]:
    """The bounded workspaces of jobs that are running, or were kept."""
    root = node.data_dir / "storage-workspace"
    return [p for p in root.iterdir() if p.is_dir()] if root.exists() else []


def workspace_files(node: Node) -> list[Path]:
    return [p for job in workspaces(node) for p in job.rglob("*") if p.is_file()]


def snapshot(node: Node, camera: str) -> int:
    return node.client.post(f"/api/cameras/{camera}/snapshot", expect=200).json()["media_id"]


def record(node: Node, camera: str, seconds: float = 1.5) -> int:
    node.client.post(f"/api/cameras/{camera}/recording/start", expect=200)
    time.sleep(seconds)
    return node.client.post(f"/api/cameras/{camera}/recording/stop", expect=200).json()["media_id"]


def timelapse_when(node: Node, timelapse: int, field: str = "state") -> dict:
    return wait_for(
        lambda: (lambda info: info if info[field] in ("complete", "error") else None)(
            node.client.get(f"/api/timelapse/{timelapse}").json()
        ),
        timeout=120,
        what=f"timelapse {timelapse} {field}",
    )


def start_timelapse(node: Node, camera: str, **settings: Any) -> int:
    body = {**QUICK, **settings}
    started = node.client.post(f"/api/cameras/{camera}/timelapse/start", json=body, expect=200)
    return started.json()["id"]


def refusal(response: Any, status: int, code: str) -> dict:
    assert response.status_code == status, f"{response.status_code}: {response.text[:300]}"
    body = response.json()
    assert body["code"] == code and isinstance(body["detail"], str) and body["detail"], body
    return body


@pytest.fixture(scope="module")
def node(make_module_node: Callable[..., Node]) -> Node:
    return make_module_node("unified", config=MOTION, synthetic_id=CAMERA_ID)


@pytest.fixture(scope="module")
def location(node: Node) -> dict:
    return unified(node)


@pytest.fixture(scope="module")
def recording(node: Node, camera: str, location: dict) -> dict:
    """One finished recording, shared by the read-only tests below."""
    return node.client.get(f"/api/media/{record(node, camera, 2.0)}", expect=200).json()


# -- one node, everything kept on it ---------------------------------------------
def test_a_snapshot_is_stored_as_a_picture_and_its_thumbnail(
    node: Node, camera: str, location: dict
) -> None:
    node_id = node.system()["node_id"]
    item = node.client.get(f"/api/media/{snapshot(node, camera)}", expect=200).json()
    assert (item["media_type"], item["trigger"], item["camera_id"]) == (
        "snapshot",
        "manual",
        CAMERA_ID,
    )
    assert item["has_thumbnail"] is True and item["host"] == node.name

    picture, content = artifact_behind(node, f"/media/{item['id']}/file", "snapshot")
    assert (picture["kind"], picture["mime_type"], picture["state"]) == (
        "snapshot",
        "image/jpeg",
        "committed",
    )
    assert picture["camera_id"] == CAMERA_ID
    assert picture["owner_node_id"] == picture["origin_node_id"] == node_id
    assert picture["location_id"] == location["location_id"]
    assert picture["metadata"] == {"trigger": "manual"}
    assert picture["parent_id"] is None
    assert picture["size_bytes"] == item["size_bytes"] == len(content)
    assert mjpeg.jpeg_size(content) == (1280, 720)

    thumbnail, small = artifact_behind(node, f"/media/{item['id']}/thumbnail", "thumbnail")
    assert (thumbnail["kind"], thumbnail["mime_type"]) == ("thumbnail", "image/jpeg")
    assert thumbnail["parent_id"] == picture["artifact_id"]
    assert thumbnail["metadata"] == {"trigger": "manual"}
    assert mjpeg.jpeg_size(small) == (320, 180)

    # The bytes live in the location under names the catalog chose, and
    # nowhere in the media folder 1.x wrote to.
    names = stored_files(location)
    assert f".tailcam-object-{picture['artifact_id']}.jpg" in names
    assert f".tailcam-object-{thumbnail['artifact_id']}.jpg" in names
    stored = Path(location["path"]) / f".tailcam-object-{picture['artifact_id']}.jpg"
    assert stored.read_bytes() == content
    assert plain_media_files(node) == []

    # The older URL and the artifact's own URL serve the same thing the same way.
    served = node.client.get(f"/media/{item['id']}/file", expect=200)
    direct = node.client.get(f"/api/v1/artifacts/{picture['artifact_id']}/content", expect=200)
    assert direct.content == content
    for response in (served, direct):
        assert response.headers["content-type"] == "image/jpeg"
        assert response.headers["x-content-type-options"] == "nosniff"
        assert response.headers["cache-control"] == "no-store"
        assert response.headers["content-disposition"] == "inline"
        assert response.headers["accept-ranges"] == "bytes"


@pytest.mark.ffmpeg
def test_a_recording_is_filed_from_its_workspace(node: Node, camera: str, location: dict) -> None:
    started = node.client.post(f"/api/cameras/{camera}/recording/start", expect=200).json()
    assert started == {"ok": True, "detail": "recording started on this device"}
    assert node.client.post(f"/api/cameras/{camera}/recording/start", expect=409)
    # The encoder writes into a bounded workspace beside the database, not
    # into the location and not into the media folder.
    (clip,) = wait_for(lambda: workspace_files(node), timeout=20, what="the clip to be opened")
    assert clip.suffix == ".mp4" and clip.name.startswith("dev_video0_")
    time.sleep(1.5)
    stopped = node.client.post(f"/api/cameras/{camera}/recording/stop", expect=200).json()
    assert node.client.post(f"/api/cameras/{camera}/recording/stop", expect=409)
    item = node.client.get(f"/api/media/{stopped['media_id']}", expect=200).json()
    assert (item["media_type"], item["trigger"]) == ("recording", "manual")
    assert item["has_thumbnail"] is True and item["source_host"] == ""

    video, content = artifact_behind(node, f"/media/{item['id']}/file", "recording")
    assert (video["kind"], video["mime_type"], video["state"]) == (
        "recording",
        "video/mp4",
        "committed",
    )
    assert video["metadata"] == {"trigger": "manual", "source_host": ""}
    assert video["camera_id"] == CAMERA_ID
    assert video["size_bytes"] == item["size_bytes"] == len(content)
    assert content[4:8] == b"ftyp" and b"avc1" in content
    thumbnail, small = artifact_behind(node, f"/media/{item['id']}/thumbnail", "thumbnail")
    assert thumbnail["kind"] == "thumbnail" and thumbnail["parent_id"] == video["artifact_id"]
    assert thumbnail["metadata"] == {}
    assert mjpeg.jpeg_size(small) == (320, 180)
    assert f".tailcam-object-{video['artifact_id']}.mp4" in stored_files(location)
    # Filing the clip gives the workspace back, files and all.
    assert workspace_files(node) == []
    assert plain_media_files(node) == []


@pytest.mark.ffmpeg
def test_stored_media_supports_range_requests(node: Node, recording: dict) -> None:
    # <video> seeking depends on this, whether the clip is a plain file or an artifact.
    url = f"/media/{recording['id']}/file"
    size = recording["size_bytes"]
    whole = node.client.get(url, expect=200).content

    first = node.client.get(url, headers={"Range": "bytes=0-99"}, expect=206)
    assert first.headers["content-range"] == f"bytes 0-99/{size}"
    assert first.headers["content-type"] == "video/mp4"
    assert first.content == whole[:100]
    tail = node.client.get(url, headers={"Range": "bytes=-64"}, expect=206)
    assert tail.headers["content-range"] == f"bytes {size - 64}-{size - 1}/{size}"
    assert tail.content == whole[-64:]
    open_ended = node.client.get(url, headers={"Range": f"bytes={size - 10}-"}, expect=206)
    assert open_ended.content == whole[-10:]
    beyond = node.client.get(url, headers={"Range": f"bytes={size + 10}-"}, expect=416)
    assert beyond.headers["content-range"] == f"bytes */{size}"

    # Several ranges come back as one multipart body, each part labelled.
    several = node.client.get(url, headers={"Range": "bytes=2-3,6-9"}, expect=206)
    assert several.headers["content-type"].startswith("multipart/byteranges; boundary=")
    boundary = several.headers["content-type"].split("boundary=", 1)[1].encode()
    parts = several.content.split(b"--" + boundary)
    assert f"Content-Range: bytes 2-3/{size}".encode() in parts[1]
    assert parts[1].endswith(b"\r\n\r\n" + whole[2:4] + b"\r\n")
    assert f"Content-Range: bytes 6-9/{size}".encode() in parts[2]
    assert parts[2].endswith(b"\r\n\r\n" + whole[6:10] + b"\r\n")
    assert parts[3] == b"--"
    other_unit = node.client.get(url, headers={"Range": "items=0-1"}, expect=400)
    assert other_unit.text == "Only support bytes range"

    thumbnail = node.client.get(
        f"/media/{recording['id']}/thumbnail", headers={"Range": "bytes=0-1"}, expect=206
    )
    assert thumbnail.content == b"\xff\xd8"


@pytest.mark.ffmpeg
def test_the_gallery_lists_stored_media_like_any_other(
    node: Node, camera: str, recording: dict
) -> None:
    newest = snapshot(node, camera)
    everything = node.client.get("/api/media", params={"scope": "local"}, expect=200).json()
    assert everything[0]["id"] == newest
    stamps = [item["created_ts"] for item in everything]
    assert stamps == sorted(stamps, reverse=True)
    clips = node.client.get("/api/media", params={"media_type": "recording"}, expect=200).json()
    assert recording["id"] in [item["id"] for item in clips]
    assert {item["media_type"] for item in clips} == {"recording"}
    assert all(item["size_bytes"] > 0 and item["host"] == node.name for item in everything)
    assert node.system()["media_bytes"] >= sum(item["size_bytes"] for item in everything)


@pytest.mark.ffmpeg
def test_a_motion_event_keeps_its_thumbnail_and_its_clip_as_artifacts(
    node: Node, camera: str, location: dict
) -> None:
    def events() -> list[dict]:
        return node.client.get("/api/events", params={"scope": "local"}, expect=200).json()

    def set_motion(enabled: bool) -> None:
        node.client.patch(f"/api/cameras/{camera}", json={"motion_enabled": enabled}, expect=200)

    set_motion(True)
    try:
        (opened,) = wait_for(events, timeout=30, what="a motion event")
        wait_for(lambda: events()[0]["has_thumb"], timeout=20, what="the event thumbnail")
        wait_for(
            lambda: node.client.get(f"/api/cameras/{camera}").json()["recording"],
            timeout=20,
            what="the motion recording",
        )
        time.sleep(1.0)
    finally:
        set_motion(False)
    (closed,) = wait_for(
        lambda: [event for event in events() if event["end_ts"] is not None],
        timeout=30,
        what="the event to close",
    )
    assert closed["id"] == opened["id"] and isinstance(closed["recording_id"], int)
    assert closed["recording_host"] == node.name

    evidence, small = artifact_behind(
        node, f"/events/{closed['id']}/thumbnail", "analysis_evidence"
    )
    assert (evidence["kind"], evidence["mime_type"]) == ("analysis_evidence", "image/jpeg")
    assert evidence["metadata"] == {"event_id": closed["id"]}
    assert evidence["camera_id"] == CAMERA_ID
    assert mjpeg.jpeg_size(small) == (320, 180)
    clip = node.client.get(f"/api/media/{closed['recording_id']}", expect=200).json()
    assert (clip["media_type"], clip["trigger"]) == ("recording", "motion")
    video, _ = artifact_behind(node, f"/media/{clip['id']}/file", "recording")
    assert video["kind"] == "recording"
    assert video["metadata"] == {"trigger": "motion", "source_host": ""}
    wait_for(lambda: workspace_files(node) == [], timeout=20, what="the workspace to be released")


@pytest.mark.ffmpeg
def test_a_timelapse_is_frames_a_video_and_a_thumbnail(
    node: Node, camera: str, location: dict
) -> None:
    timelapse = start_timelapse(node, camera, name="bench print", max_frames=3)
    done = timelapse_when(node, timelapse)
    assert (done["state"], done["frames_captured"]) == ("complete", 3)
    assert done["has_video"] is True and done["has_thumb"] is True

    # Each still is an artifact as soon as it is captured, in capture order.
    frames = [
        item
        for item in artifacts(node, kind="timelapse_frame")
        if item["metadata"].get("timelapse_id") == timelapse
    ]
    assert [item["metadata"] for item in frames] == [
        {"timelapse_id": timelapse, "frame_index": index} for index in range(3)
    ]
    assert {item["mime_type"] for item in frames} == {"image/jpeg"}
    for index, expected in enumerate(frames):
        frame, still = artifact_behind(
            node, f"/timelapse/{timelapse}/frame/{index}", "timelapse_frame"
        )
        assert frame["artifact_id"] == expected["artifact_id"]
        assert mjpeg.jpeg_size(still) == (1280, 720)
    part = node.client.get(
        f"/timelapse/{timelapse}/frame/0", headers={"Range": "bytes=0-1"}, expect=206
    )
    assert part.content == b"\xff\xd8"
    missing = node.client.get(f"/timelapse/{timelapse}/frame/3", expect=404)
    assert missing.json() == {"detail": "frame not found"}

    video, content = artifact_behind(node, f"/timelapse/{timelapse}/file", "timelapse_video")
    assert (video["kind"], video["mime_type"]) == ("timelapse_video", "video/mp4")
    assert video["metadata"] == {"timelapse_id": timelapse}
    assert video["size_bytes"] == done["size_bytes"] == len(content)
    assert content[4:8] == b"ftyp" and b"avc1" in content
    thumbnail, small = artifact_behind(node, f"/timelapse/{timelapse}/thumbnail", "thumbnail")
    assert thumbnail["kind"] == "thumbnail" and thumbnail["parent_id"] == video["artifact_id"]
    assert mjpeg.jpeg_size(small)[0] == 320
    assert node.client.get(f"/timelapse/{timelapse}/smooth", expect=404)
    # Once encoded, the job's workspace is gone; the stills live in the catalog.
    wait_for(lambda: workspace_files(node) == [], timeout=20, what="the workspace to be released")

    # Smoothing works from the cataloged stills.
    smoothing = node.client.post(
        f"/api/timelapse/{timelapse}/smooth",
        json={"target_fps": 10, "interpolate": False, "engine": "ffmpeg", "quality": "standard"},
        expect=200,
    ).json()
    assert smoothing["smooth_state"] in ("processing", "complete")
    smoothed = timelapse_when(node, timelapse, "smooth_state")
    assert smoothed["smooth_state"] == "complete" and smoothed["has_smooth"] is True
    smooth, flowing = artifact_behind(node, f"/timelapse/{timelapse}/smooth", "timelapse_smooth")
    assert (smooth["kind"], smooth["mime_type"]) == ("timelapse_smooth", "video/mp4")
    assert smooth["metadata"] == {"timelapse_id": timelapse}
    assert smoothed["smooth_size_bytes"] == len(flowing)
    wait_for(lambda: workspaces(node) == [], timeout=20, what="the workspace to be released")

    # And so does encoding again: the URL then serves the new video.
    node.client.post(f"/api/timelapse/{timelapse}/encode", expect=200)
    wait_for(lambda: workspaces(node) == [], timeout=60, what="the second encode")
    assert timelapse_when(node, timelapse)["state"] == "complete"
    again, _ = artifact_behind(node, f"/timelapse/{timelapse}/file", "timelapse_video")
    assert again["kind"] == "timelapse_video" and again["artifact_id"] != video["artifact_id"]

    # Deleting the timelapse deletes what the catalog holds of it.
    assert node.client.delete(f"/api/timelapse/{timelapse}", expect=200).json()["ok"] is True
    assert node.client.get(f"/api/timelapse/{timelapse}", expect=404)
    for name in ("file", "thumbnail", "smooth", "frame/0"):
        gone = node.client.get(f"/timelapse/{timelapse}/{name}", expect=410)
        assert gone.json() == {"detail": "Artifact was deleted"}
    assert not [
        item
        for item in artifacts(node, kind="timelapse_frame")
        if item["metadata"].get("timelapse_id") == timelapse
    ]
    assert node.client.delete(f"/api/timelapse/{timelapse}", expect=404)


def test_deleting_a_gallery_item_deletes_its_artifacts(
    node: Node, camera: str, location: dict
) -> None:
    media_id = snapshot(node, camera)
    picture, _ = artifact_behind(node, f"/media/{media_id}/file", "snapshot")
    thumbnail, _ = artifact_behind(node, f"/media/{media_id}/thumbnail", "thumbnail")
    stored = Path(location["path"]) / f".tailcam-object-{picture['artifact_id']}.jpg"
    assert stored.is_file()

    assert node.client.delete(f"/api/media/{media_id}", expect=200).json()["ok"] is True
    assert not stored.exists()
    assert node.client.get(f"/api/media/{media_id}", expect=404).json() == {
        "detail": "media not found"
    }
    # The row is gone; the URL still knows the artifact, and says what became of it.
    for name in ("file", "thumbnail"):
        gone = node.client.get(f"/media/{media_id}/{name}", expect=410)
        assert gone.json() == {"detail": "Artifact was deleted"}
    for artifact in (picture, thumbnail):
        kept = node.client.get(f"/api/v1/artifacts/{artifact['artifact_id']}", expect=200).json()
        assert kept["state"] == "deleted"
    assert node.client.delete(f"/api/media/{media_id}", expect=404).json() == {
        "detail": "media not found"
    }


# -- policies that change what happens --------------------------------------------
def test_media_from_before_the_policy_stays_where_it_was(make_node) -> None:
    node = make_node("unified-late", synthetic_id=CAMERA_ID)
    camera = node.camera_id()
    old = snapshot(node, camera)
    (old_file,) = [p for p in plain_media_files(node) if p.parent.name != "thumbnails"]
    old_bytes = node.client.get(f"/media/{old}/file", expect=200).content
    assert artifacts(node) == []

    location = unified(node)
    new = snapshot(node, camera)
    # The older item is still a plain file, listed and served as before.
    assert node.client.get(f"/media/{old}/file", expect=200).content == old_bytes
    assert old_file.read_bytes() == old_bytes
    listed = node.client.get("/api/media", params={"scope": "local"}, expect=200).json()
    assert [item["id"] for item in listed] == [new, old]
    # Only the new one is in the catalog.
    assert sorted(item["kind"] for item in artifacts(node)) == ["snapshot", "thumbnail"]
    assert len(stored_files(location)) == 2
    assert len(plain_media_files(node)) == 2
    # And each is deleted the way it is kept.
    assert node.client.delete(f"/api/media/{old}", expect=200).json()["ok"] is True
    assert not old_file.exists()
    assert node.client.get(f"/media/{old}/file", expect=404).json() == {"detail": "media not found"}
    assert node.client.delete(f"/api/media/{new}", expect=200).json()["ok"] is True
    assert stored_files(location) == []


def test_a_destination_without_room_refuses_a_snapshot(make_node) -> None:
    node = make_node("unified-full", synthetic_id=CAMERA_ID)
    camera = node.camera_id()
    unified(node)
    # A second location with next to no room becomes the destination.
    register_location(node, "small", quota_bytes=1000, make_default=True)
    refused = node.client.post(f"/api/cameras/{camera}/snapshot", validate=False)
    assert refusal(refused, 507, "quota_exceeded") == {
        "detail": "Selected destination cannot admit these bytes.",
        "code": "quota_exceeded",
    }
    # Nothing is written anywhere else in its place.
    assert node.client.get("/api/media", params={"scope": "local"}, expect=200).json() == []
    assert artifacts(node) == []
    assert plain_media_files(node) == []


@pytest.mark.ffmpeg
def test_a_clip_that_does_not_fit_is_kept_in_its_workspace(make_node) -> None:
    node = make_node("unified-tight", synthetic_id=CAMERA_ID)
    camera = node.camera_id()
    unified(node)
    register_location(node, "small", quota_bytes=1000, make_default=True)
    # How big a recording will be is not known when it starts.
    node.client.post(f"/api/cameras/{camera}/recording/start", expect=200)
    time.sleep(1.5)
    refused = node.client.post(f"/api/cameras/{camera}/recording/stop", validate=False)
    refusal(refused, 507, "quota_exceeded")
    assert node.client.get(f"/api/cameras/{camera}", expect=200).json()["recording"] is False
    assert node.client.get("/api/media", params={"scope": "local"}, expect=200).json() == []
    # The footage is not thrown away with the refusal.
    (clip,) = workspace_files(node)
    assert clip.suffix == ".mp4" and clip.read_bytes()[4:8] == b"ftyp"


def test_an_absent_owner_refuses_or_spools(make_node) -> None:
    node = make_node("unified-away", synthetic_id=CAMERA_ID)
    camera = node.camera_id()
    node_id = node.system()["node_id"]
    unified(node)
    elsewhere = {"node_id": ABSENT_NODE, "location_id": None}
    apply_policy(node, default_destination=elsewhere)

    # "Destination required" means what it says, for every producer.
    for path, body in (
        (f"/api/cameras/{camera}/snapshot", None),
        (f"/api/cameras/{camera}/recording/start", None),
        (f"/api/cameras/{camera}/timelapse/start", {"interval_seconds": 0.5}),
    ):
        refused = node.client.post(path, json=body, validate=False)
        assert refusal(refused, 503, "owner_unavailable") == {
            "detail": "The selected owner is unavailable.",
            "code": "owner_unavailable",
        }
    assert node.client.get(f"/api/cameras/{camera}", expect=200).json()["recording"] is False
    assert node.client.get("/api/media", params={"scope": "local"}, expect=200).json() == []
    assert node.client.get("/api/timelapse", params={"scope": "local"}, expect=200).json() == []

    # With a local spool, new work is kept here until its owner comes back.
    apply_policy(node, outage_policy="local_spool", spool_max_bytes=64 * 1024 * 1024)
    media_id = snapshot(node, camera)
    picture, content = artifact_behind(node, f"/media/{media_id}/file", "snapshot")
    assert picture["kind"] == "snapshot"
    assert picture["owner_node_id"] == node_id
    assert picture["requested_destination"]["node_id"] == ABSENT_NODE
    assert picture["state"] in ("pending_transfer", "failed")  # waiting, or tried and waiting
    assert mjpeg.jpeg_size(content) == (1280, 720)
    outbound = [
        item
        for item in node.client.get("/api/v1/transfers", expect=200).json()["items"]
        if item["direction"] == "outbound"
    ]
    assert picture["artifact_id"] in [item["artifact_id"] for item in outbound]
    assert all(item["requested_destination"]["node_id"] == ABSENT_NODE for item in outbound)

    # The spool is bounded.
    apply_policy(node, spool_max_bytes=10)
    refused = node.client.post(f"/api/cameras/{camera}/snapshot", validate=False)
    refusal(refused, 507, "spool_full")


def test_a_missing_drive_is_reported_not_worked_around(make_node) -> None:
    node = make_node("unified-unplugged", synthetic_id=CAMERA_ID)
    camera = node.camera_id()
    location = unified(node)
    media_id = snapshot(node, camera)
    content = node.client.get(f"/media/{media_id}/file", expect=200).content

    root = Path(location["path"])
    away = root.with_name("artifacts.unplugged")
    root.rename(away)
    try:
        for path, body in (
            (f"/api/cameras/{camera}/snapshot", None),
            (f"/api/cameras/{camera}/recording/start", None),
            (f"/api/cameras/{camera}/timelapse/start", {"interval_seconds": 0.5}),
        ):
            refused = node.client.post(path, json=body, validate=False)
            refusal(refused, 503, "mount_unavailable")
        refusal(node.client.get(f"/media/{media_id}/file", validate=False), 503, "mount_missing")
        # The row is what will find the file again: it is not deleted.
        assert node.client.delete(f"/api/media/{media_id}", expect=404)
        assert node.client.get(f"/api/media/{media_id}", expect=200).json()["id"] == media_id
        assert plain_media_files(node) == []
    finally:
        away.rename(root)
    assert node.client.get(f"/media/{media_id}/file", expect=200).content == content
    assert snapshot(node, camera) > media_id


def test_recording_needs_scratch_space_and_a_snapshot_does_not(make_node) -> None:
    node = make_node("unified-cramped", synthetic_id=CAMERA_ID)
    camera = node.camera_id()
    unified(node)
    apply_policy(node, workspace_max_bytes=0)
    for path, body in (
        (f"/api/cameras/{camera}/recording/start", None),
        (f"/api/cameras/{camera}/timelapse/start", {"interval_seconds": 0.5}),
    ):
        refused = node.client.post(path, json=body, validate=False)
        assert refusal(refused, 409, "workspace_forbidden") == {
            "detail": "This execution needs local scratch; policy forbids it.",
            "code": "workspace_forbidden",
        }
    assert node.client.get(f"/api/cameras/{camera}", expect=200).json()["recording"] is False
    # A snapshot is stored straight from memory.
    assert snapshot(node, camera) >= 1


def test_retention_expires_stored_media_when_the_node_starts(make_node) -> None:
    node = make_node("unified-retention", synthetic_id=CAMERA_ID)
    camera = node.camera_id()
    unified(node)
    kept = snapshot(node, camera)
    retention = {"enabled": True, "max_age_seconds": 1, "min_replicas": 1, "protect": False}
    apply_policy(node, retention=retention)
    expiring = snapshot(node, camera)
    picture, _ = artifact_behind(node, f"/media/{expiring}/file", "snapshot")
    assert picture["retention"] == retention
    time.sleep(1.5)

    def expired(name: str) -> bool:
        return node.client.raw("GET", f"/media/{expiring}/{name}").status_code == 410

    # A pass runs when the node starts. It never removes an artifact something
    # still depends on, so the thumbnail goes first and its picture a pass later.
    node.restart()
    wait_for(lambda: expired("thumbnail"), timeout=30, what="the thumbnail to expire")
    gone = node.client.get(f"/media/{expiring}/thumbnail", expect=410)
    assert gone.json() == {"detail": "Artifact was deleted"}
    assert node.client.get(f"/media/{expiring}/file", expect=200)
    node.restart()
    wait_for(lambda: expired("file"), timeout=30, what="the picture to expire")
    # What was stored before retention was switched on is not touched...
    assert node.client.get(f"/media/{kept}/file", expect=200)
    assert node.client.get(f"/media/{kept}/thumbnail", expect=200)
    # ...and the gallery row of the expired item stays, as its record.
    assert node.client.get(f"/api/media/{expiring}", expect=200).json()["id"] == expiring


@pytest.mark.ffmpeg
def test_an_interrupted_timelapse_is_encoded_from_its_cataloged_frames(make_node) -> None:
    node = make_node("unified-interrupted", synthetic_id=CAMERA_ID)
    camera = node.camera_id()
    unified(node)
    timelapse = start_timelapse(node, camera)
    wait_for(
        lambda: node.client.get(f"/api/timelapse/{timelapse}").json()["frames_captured"] >= 3,
        timeout=30,
        what="timelapse frames",
    )
    node.restart()
    node.camera_id()

    interrupted = node.client.get(f"/api/timelapse/{timelapse}", expect=200).json()
    assert interrupted["state"] == "interrupted" and interrupted["has_video"] is False
    captured = len(
        [
            item
            for item in artifacts(node, kind="timelapse_frame")
            if item["metadata"].get("timelapse_id") == timelapse
        ]
    )
    assert captured >= 3
    assert mjpeg.jpeg_size(node.client.get(f"/timelapse/{timelapse}/frame/0", expect=200).content)
    # The workspace it was captured in belongs to a process that is gone;
    # the stills are fetched back from the catalog.
    node.client.post(f"/api/timelapse/{timelapse}/encode", expect=200)
    done = timelapse_when(node, timelapse)
    assert (done["state"], done["frames_captured"]) == ("complete", captured)
    video, content = artifact_behind(node, f"/timelapse/{timelapse}/file", "timelapse_video")
    assert video["kind"] == "timelapse_video" and content[4:8] == b"ftyp"
    assert node.client.delete(f"/api/timelapse/{timelapse}", expect=200).json()["ok"] is True


# -- more than one node -------------------------------------------------------------
def discover(node: Node, *others: str) -> None:
    wait_for(
        lambda: (
            set(others) <= {h["host"] for h in node.client.get("/api/hosts").json() if h["online"]}
        ),
        timeout=45,
        what=f"{node.name} discovering {sorted(others)}",
    )


@pytest.mark.ffmpeg
def test_a_storage_node_captures_for_a_peer_under_the_peers_node_id(make_node) -> None:
    cam = make_node("cam", roles=["capture"], synthetic_id=CAMERA_ID, start=False)
    store = make_node("store", roles=["storage"], start=False)
    cam.peers, store.peers = [store.url], [cam.url]
    # The camera node delegates the 1.x way; the storage node has a policy.
    cam.config_patch = {"storage": {"node": store.url}}
    store.start()
    cam.start()
    cam.camera_id()
    discover(cam, "store")
    discover(store, "cam")
    unified(store)
    cam_id, store_id = cam.system()["node_id"], store.system()["node_id"]

    unknown = store.client.post(
        f"/api/remote/nobody/cameras/{CAMERA_ID}/recording/start", json={"fps": 10}, expect=404
    )
    assert "not visible" in unknown.json()["detail"]

    cam.client.post(f"/api/cameras/{CAMERA_ID}/recording/start", expect=200)
    status = store.client.get(f"/api/remote/cam/cameras/{CAMERA_ID}/recording", expect=200).json()
    assert status == {"recording": True}
    time.sleep(2.0)
    stopped = cam.client.post(f"/api/cameras/{CAMERA_ID}/recording/stop", expect=200).json()
    (clip,) = store.client.get("/api/media", params={"scope": "local"}, expect=200).json()
    assert clip["id"] == stopped["media_id"]
    assert (clip["camera_id"], clip["source_host"], clip["host"]) == (CAMERA_ID, "cam", "store")

    # What it captured belongs to the camera's node, by that node's own id,
    # which the storage node asked the camera node for.
    video, content = artifact_behind(store, f"/media/{clip['id']}/file", "recording")
    assert video["kind"] == "recording" and content[4:8] == b"ftyp"
    assert video["origin_node_id"] == cam_id and video["owner_node_id"] == store_id
    assert video["camera_id"] == CAMERA_ID
    assert video["metadata"] == {"trigger": "manual", "source_host": "cam"}
    thumbnail, _ = artifact_behind(store, f"/media/{clip['id']}/thumbnail", "thumbnail")
    assert thumbnail["origin_node_id"] == cam_id
    assert thumbnail["parent_id"] == video["artifact_id"]
    assert plain_media_files(store) == [] and plain_media_files(cam) == []

    # A timelapse the same way.
    started = cam.client.post(
        f"/api/cameras/{CAMERA_ID}/timelapse/start",
        json={**QUICK, "interval_seconds": 0.3, "max_frames": 3},
        expect=200,
    ).json()
    assert started["host"] == "store" and started["source_host"] == "cam"
    done = timelapse_when(store, started["id"])
    assert (done["state"], done["frames_captured"]) == ("complete", 3)
    lapse, _ = artifact_behind(store, f"/timelapse/{started['id']}/file", "timelapse_video")
    assert lapse["kind"] == "timelapse_video" and lapse["origin_node_id"] == cam_id
    frames = artifacts(store, kind="timelapse_frame")
    assert len(frames) == 3 and {item["origin_node_id"] for item in frames} == {cam_id}
    assert store.client.delete(f"/api/media/{clip['id']}", expect=200).json()["ok"] is True


def test_a_capture_only_node_sends_its_snapshots_to_their_owner(make_node) -> None:
    lens = make_node("lens", roles=["capture"], synthetic_id=CAMERA_ID, start=False)
    store = make_node("store", roles=["storage"], start=False)
    lens.peers, store.peers = [store.url], [lens.url]
    store.start()
    lens.start()
    lens.camera_id()
    discover(lens, "store")
    location = register_location(store)
    lens_id, store_id = lens.system()["node_id"], store.system()["node_id"]
    wait_for(
        lambda: [
            item
            for item in lens.client.get("/api/v1/storage/destinations").json()["items"]
            if item["node_id"] == store_id and item["online"] and item["supported"]
        ],
        timeout=45,
        what="the capture node to see the storage node as a destination",
    )
    apply_policy(lens, default_destination={"node_id": store_id, "location_id": None})

    # No storage role is needed here: the policy places the snapshot elsewhere.
    media_id = snapshot(lens, CAMERA_ID)
    item = lens.client.get(f"/api/media/{media_id}", expect=200).json()
    assert item["media_type"] == "snapshot" and item["host"] == "lens"
    (picture,) = artifacts(store, kind="snapshot")
    assert picture["origin_node_id"] == lens_id and picture["owner_node_id"] == store_id
    assert picture["size_bytes"] == item["size_bytes"]
    assert f".tailcam-object-{picture['artifact_id']}.jpg" in stored_files(location)
    assert artifacts(lens) == [] and plain_media_files(lens) == []
    # The capture node's own URL relays the bytes from the node that holds them.
    relayed = lens.client.get(f"/media/{media_id}/file", expect=200)
    assert hashlib.sha256(relayed.content).hexdigest() == picture["sha256"]
    assert relayed.headers["content-type"] == "image/jpeg"
    part = lens.client.get(f"/media/{media_id}/file", headers={"Range": "bytes=0-1"}, expect=206)
    assert part.content == b"\xff\xd8"
    assert mjpeg.jpeg_size(lens.client.get(f"/media/{media_id}/thumbnail", expect=200).content)

    # Work that needs local scratch still needs the storage role.
    for path in (
        f"/api/cameras/{CAMERA_ID}/recording/start",
        f"/api/cameras/{CAMERA_ID}/timelapse/start",
    ):
        refused = lens.client.post(path, validate=False)
        assert refused.status_code == 503
        assert refused.json()["code"] == "role_disabled" and refused.json()["role"] == "storage"


# -- both implementations, one node ---------------------------------------------------
@pytest.mark.v2
@pytest.mark.both
@pytest.mark.ffmpeg
def test_a_node_with_a_policy_changes_hands_and_back(
    make_node: Callable[..., Node], monkeypatch: pytest.MonkeyPatch
) -> None:
    """The reference fills a catalog; the build under test takes over the same
    folders, serves all of it byte for byte, finishes what was interrupted and
    adds its own; then the reference comes back to a catalog it can still use."""
    node = make_node("handover", start=False, synthetic_id=CAMERA_ID)
    reference = " ".join(shlex.quote(part) for part in (sys.executable, str(PYREF)))

    def listing() -> list[tuple[Any, ...]]:
        items = node.client.get("/api/media", params={"scope": "local"}, expect=200).json()
        return sorted(
            (item["id"], item["media_type"], item["size_bytes"], item["has_thumbnail"])
            for item in items
        )

    def fetch(urls: list[str]) -> dict[str, bytes]:
        return {url: node.client.get(url, expect=200).content for url in urls}

    def media_urls(*ids: int) -> list[str]:
        return [f"/media/{i}/{name}" for i in ids for name in ("file", "thumbnail")]

    def lapse_urls(timelapse: int, *names: str) -> list[str]:
        return [f"/timelapse/{timelapse}/{name}" for name in names]

    def catalog() -> dict[str, tuple[str, str]]:
        return {item["artifact_id"]: (item["kind"], item["sha256"]) for item in artifacts(node)}

    def left_capturing() -> int:
        """A timelapse that is still capturing when the process stops."""
        timelapse = start_timelapse(node, camera, interval_seconds=0.4)
        wait_for(
            lambda: node.client.get(f"/api/timelapse/{timelapse}").json()["frames_captured"] >= 2,
            timeout=30,
            what="timelapse frames",
        )
        return timelapse

    def delete_unencoded(timelapse: int) -> None:
        """Its workspace was reserved by the other implementation, which
        recorded where: deleting the timelapse must find it and give it back."""
        held = len(workspaces(node))
        assert node.client.delete(f"/api/timelapse/{timelapse}", expect=200).json()["ok"] is True
        assert len(workspaces(node)) == held - 1

    # -- the reference makes a home, before and after a policy ----------------------
    monkeypatch.setenv("TAILCAM_BIN_HANDOVER", reference)
    node.start()
    camera = node.camera_id()
    assert node.system()["version"].startswith("1.")
    plain = snapshot(node, camera)
    unified(node)
    first_snapshot, doomed = snapshot(node, camera), snapshot(node, camera)
    first_clip = record(node, camera)
    finished = start_timelapse(node, camera, max_frames=3)
    assert timelapse_when(node, finished)["state"] == "complete"
    interrupted, abandoned = left_capturing(), left_capturing()
    urls = (
        media_urls(plain, first_snapshot, doomed, first_clip)
        + lapse_urls(finished, "file", "thumbnail", "frame/0", "frame/2")
        + lapse_urls(interrupted, "frame/0", "frame/1")
    )
    old_bytes = fetch(urls)
    old_listing = listing()
    old_catalog = catalog()
    node.stop()

    # -- the build under test moves in ------------------------------------------------
    monkeypatch.delenv("TAILCAM_BIN_HANDOVER")
    node.start()
    assert not node.system()["version"].startswith("1.")
    assert node.camera_id() == camera
    assert node.client.get("/api/v1/storage/policy", expect=200).json()["enabled"] is True
    assert listing() == old_listing
    assert fetch(urls) == old_bytes
    # Every artifact the reference cataloged is still there, unchanged. (The
    # interrupted capture may have cataloged a frame after the list was read.)
    assert old_catalog.items() <= catalog().items()
    clip_size = len(old_bytes[f"/media/{first_clip}/file"])
    part = node.client.get(f"/media/{first_clip}/file", headers={"Range": "bytes=4-11"}, expect=206)
    assert part.headers["content-range"] == f"bytes 4-11/{clip_size}"
    assert part.content == old_bytes[f"/media/{first_clip}/file"][4:12]
    delete_unencoded(abandoned)
    # It finishes the timelapse the reference was capturing, from the frames
    # the reference cataloged...
    assert node.client.get(f"/api/timelapse/{interrupted}").json()["state"] == "interrupted"
    node.client.post(f"/api/timelapse/{interrupted}/encode", expect=200)
    assert timelapse_when(node, interrupted)["state"] == "complete"
    # ...deletes through the reference's catalog...
    assert node.client.delete(f"/api/media/{doomed}", expect=200).json()["ok"] is True
    assert node.client.get(f"/media/{doomed}/file", expect=410)
    # ...and adds its own, numbered after what was there.
    new_snapshot = snapshot(node, camera)
    new_clip = record(node, camera)
    assert min(new_snapshot, new_clip) > max(item[0] for item in old_listing)
    new_lapse = start_timelapse(node, camera, max_frames=3)
    assert timelapse_when(node, new_lapse)["state"] == "complete"
    left_running, abandoned = left_capturing(), left_capturing()
    kept_urls = (
        [url for url in urls if f"/media/{doomed}/" not in url]
        + media_urls(new_snapshot, new_clip)
        + lapse_urls(interrupted, "file", "thumbnail")
        + lapse_urls(new_lapse, "file", "thumbnail", "frame/0", "frame/2")
        + lapse_urls(left_running, "frame/0", "frame/1")
    )
    new_bytes = fetch(kept_urls)
    new_listing = listing()
    new_catalog = catalog()
    node.stop()

    # -- and the reference comes back ---------------------------------------------------
    monkeypatch.setenv("TAILCAM_BIN_HANDOVER", reference)
    node.start()
    assert node.system()["version"].startswith("1.")
    assert node.camera_id() == camera
    assert listing() == new_listing
    assert fetch(kept_urls) == new_bytes
    assert new_catalog.items() <= catalog().items()
    assert node.client.get(f"/media/{doomed}/file", expect=410)
    delete_unencoded(abandoned)
    # It encodes what the new build left capturing, deletes what the new
    # build stored, and carries on.
    node.client.post(f"/api/timelapse/{left_running}/encode", expect=200)
    assert timelapse_when(node, left_running)["state"] == "complete"
    assert node.client.get(f"/timelapse/{left_running}/file", expect=200).content[4:8] == b"ftyp"
    assert node.client.delete(f"/api/media/{new_clip}", expect=200).json()["ok"] is True
    assert node.client.delete(f"/api/timelapse/{new_lapse}", expect=200).json()["ok"] is True
    assert node.client.delete(f"/api/timelapse/{interrupted}", expect=200).json()["ok"] is True
    assert snapshot(node, camera) > new_clip
