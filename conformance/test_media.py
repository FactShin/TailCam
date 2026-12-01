"""Snapshots, recordings and the gallery on a single all-in-one node.

Source: src/tailcam/media/, web/routes_api.py:289-540, web/routes_stream.py.
"""

from __future__ import annotations

import time
from collections.abc import Callable

import pytest
from harness import mjpeg
from harness.node import Node, wait_for

CAMERA_ID = "/dev/video0"


@pytest.fixture(scope="module")
def node(make_module_node: Callable[..., Node]) -> Node:
    return make_module_node("media", synthetic_id=CAMERA_ID)


@pytest.fixture(scope="module")
def recording(node: Node, camera: str) -> dict:
    """One finished recording, shared by the read-only tests below."""
    node.client.post(f"/api/cameras/{camera}/recording/start", expect=200)
    time.sleep(2.0)
    stopped = node.client.post(f"/api/cameras/{camera}/recording/stop", expect=200).json()
    assert stopped["ok"] is True
    return node.client.get(f"/api/media/{stopped['media_id']}", expect=200).json()


def test_snapshot_creates_a_gallery_item(node: Node, camera: str) -> None:
    created = node.client.post(f"/api/cameras/{camera}/snapshot", expect=200).json()
    assert created["ok"] is True
    item = node.client.get(f"/api/media/{created['media_id']}", expect=200).json()
    assert item["camera_id"] == CAMERA_ID
    assert item["media_type"] == "snapshot"
    assert item["trigger"] == "manual"
    assert item["size_bytes"] > 0
    assert item["has_thumbnail"] is True
    assert item["host"] == node.name
    assert item["proxy_prefix"] == ""
    assert item["source_host"] == ""
    assert abs(item["created_ts"] - time.time()) < 60  # epoch seconds, as a float

    image = node.client.get(f"/media/{item['id']}/file", expect=200)
    assert image.headers["content-type"] == "image/jpeg"
    assert mjpeg.jpeg_size(image.content) == (1280, 720)
    assert len(image.content) == item["size_bytes"]
    thumbnail = node.client.get(f"/media/{item['id']}/thumbnail", expect=200)
    assert mjpeg.jpeg_size(thumbnail.content) == (320, 180)


@pytest.mark.ffmpeg
def test_recording_lifecycle(node: Node, camera: str) -> None:
    start = f"/api/cameras/{camera}/recording/start"
    stop = f"/api/cameras/{camera}/recording/stop"
    started = node.client.post(start, expect=200).json()
    assert started["ok"] is True
    assert node.client.get(f"/api/cameras/{camera}").json()["recording"] is True

    again = node.client.post(start, expect=409)
    assert again.json() == {"detail": "already recording or camera unavailable"}

    time.sleep(1.5)
    stopped = node.client.post(stop, expect=200).json()
    assert stopped["ok"] is True and isinstance(stopped["media_id"], int)
    assert node.client.get(f"/api/cameras/{camera}").json()["recording"] is False
    assert node.client.post(stop, expect=409).json() == {"detail": "not recording"}

    item = node.client.get(f"/api/media/{stopped['media_id']}", expect=200).json()
    assert item["media_type"] == "recording"
    assert item["trigger"] == "manual"
    assert item["has_thumbnail"] is True


@pytest.mark.ffmpeg
def test_recording_is_a_browser_playable_mp4(node: Node, recording: dict) -> None:
    response = node.client.get(f"/media/{recording['id']}/file", expect=200)
    assert response.headers["content-type"] == "video/mp4"
    assert response.headers["accept-ranges"] == "bytes"
    assert len(response.content) == recording["size_bytes"]
    assert response.content[4:8] == b"ftyp"
    # Browsers only play H.264 in an mp4; MPEG-4 part 2 reads as "did not save".
    assert b"avc1" in response.content
    thumbnail = node.client.get(f"/media/{recording['id']}/thumbnail", expect=200)
    assert mjpeg.jpeg_size(thumbnail.content) == (320, 180)


@pytest.mark.ffmpeg
def test_media_files_support_range_requests(node: Node, recording: dict) -> None:
    # <video> seeking depends on this; the moov atom is at the end of the file.
    url = f"/media/{recording['id']}/file"
    size = recording["size_bytes"]
    whole = node.client.get(url, expect=200).content

    first = node.client.get(url, headers={"Range": "bytes=0-99"}, expect=206)
    assert first.headers["content-range"] == f"bytes 0-99/{size}"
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
    # Only bytes can be asked for.
    other_unit = node.client.get(url, headers={"Range": "items=0-1"}, expect=400)
    assert other_unit.text == "Only support bytes range"
    # A range is only honoured for the copy the client already has part of.
    current = node.client.get(url, expect=200).headers["etag"]
    same = node.client.get(url, headers={"Range": "bytes=0-9", "If-Range": current}, expect=206)
    assert same.content == whole[:10]
    stale = node.client.get(url, headers={"Range": "bytes=0-9", "If-Range": '"stale"'}, expect=200)
    assert stale.content == whole


@pytest.mark.ffmpeg
def test_gallery_lists_newest_first_and_filters(node: Node, camera: str, recording: dict) -> None:
    node.client.post(f"/api/cameras/{camera}/snapshot", expect=200)
    everything = node.client.get("/api/media", params={"scope": "local"}, expect=200).json()
    stamps = [item["created_ts"] for item in everything]
    assert stamps == sorted(stamps, reverse=True)

    recordings = node.client.get("/api/media", params={"media_type": "recording"}).json()
    assert recordings and {item["media_type"] for item in recordings} == {"recording"}
    snapshots = node.client.get("/api/media", params={"media_type": "snapshot"}).json()
    assert snapshots and {item["media_type"] for item in snapshots} == {"snapshot"}

    assert node.client.get("/api/media", params={"camera_id": "nope"}).json() == []
    assert len(node.client.get("/api/media", params={"limit": 1}).json()) == 1
    paged = node.client.get("/api/media", params={"limit": 1, "offset": 1, "scope": "local"}).json()
    assert paged == everything[1:2]
    assert node.system()["media_bytes"] > 0


def test_delete_removes_the_record_and_the_file(node: Node, camera: str) -> None:
    media_id = node.client.post(f"/api/cameras/{camera}/snapshot", expect=200).json()["media_id"]
    deleted = node.client.delete(f"/api/media/{media_id}", expect=200).json()
    assert deleted["ok"] is True
    assert node.client.get(f"/api/media/{media_id}", expect=404).json() == {
        "detail": "media not found"
    }
    assert node.client.get(f"/media/{media_id}/file", expect=404).json() == {
        "detail": "media not found"
    }
    assert node.client.delete(f"/api/media/{media_id}", expect=404).json() == {
        "detail": "media not found"
    }


@pytest.mark.parametrize(
    ("path", "detail"),
    [
        ("/media/999999/file", "media not found"),
        ("/media/999999/thumbnail", "thumbnail not found"),
        ("/events/999999/thumbnail", "event thumbnail not found"),
        ("/timelapse/999999/file", "timelapse video not found"),
        ("/timelapse/999999/thumbnail", "timelapse thumbnail not found"),
        ("/timelapse/999999/smooth", "smoothed timelapse not found"),
        ("/timelapse/999999/frame/0", "frame not found"),
        ("/datasets/sample/999999/thumbnail", "sample not found"),
        ("/datasets/sample/999999/image", "sample not found"),
    ],
)
def test_missing_files_are_json_404(node: Node, path: str, detail: str) -> None:
    assert node.client.get(path, expect=404).json() == {"detail": detail}


def test_recording_stop_waits_for_the_file(node: Node, camera: str) -> None:
    # The stop response already carries the id of a finished, listed clip.
    node.client.post(f"/api/cameras/{camera}/recording/start", expect=200)
    time.sleep(1.2)
    media_id = node.client.post(f"/api/cameras/{camera}/recording/stop", expect=200).json()[
        "media_id"
    ]
    listed = wait_for(
        lambda: [m for m in node.client.get("/api/media").json() if m["id"] == media_id],
        timeout=5,
        what="recording listed",
    )
    assert listed[0]["size_bytes"] > 0
