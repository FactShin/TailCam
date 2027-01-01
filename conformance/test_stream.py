"""Live video: the MJPEG stream and the single-frame snapshot.

Source: src/tailcam/web/routes_stream.py:32-101, streaming/mjpeg.py.
"""

from __future__ import annotations

import cmath
import io
import math
import threading
import time
from collections.abc import Callable

import pytest
from harness import mjpeg
from harness.client import error_detail
from harness.node import Node
from PIL import Image

CAMERA_ID = "/dev/video0"


@pytest.fixture(scope="module")
def node(make_module_node: Callable[..., Node]) -> Node:
    return make_module_node("stream", synthetic_id=CAMERA_ID)


def stream(camera: str, query: str = "") -> str:
    return f"/stream/{camera}.mjpg{query}"


def snapshot(camera: str, query: str = "") -> str:
    return f"/stream/{camera}/snapshot.jpg{query}"


def test_stream_framing_is_exact(node: Node, camera: str) -> None:
    # read_parts asserts the part layout byte for byte.
    headers, parts = mjpeg.read_parts(node.client, stream(camera), 3)
    assert headers["content-type"] == mjpeg.CONTENT_TYPE
    assert headers["x-content-type-options"] == "nosniff"
    assert [mjpeg.jpeg_size(part.jpeg) for part in parts] == [(1280, 720)] * 3
    # Each part is a new frame, not the same one repeated.
    assert len({part.jpeg for part in parts}) == 3


def test_stream_width_is_a_maximum(node: Node, camera: str) -> None:
    _, parts = mjpeg.read_parts(node.client, stream(camera, "?w=320"), 1)
    assert mjpeg.jpeg_size(parts[0].jpeg) == (320, 180)
    # A viewer may only go lower than the camera's own setting (1280).
    _, parts = mjpeg.read_parts(node.client, stream(camera, "?w=3840"), 1)
    assert mjpeg.jpeg_size(parts[0].jpeg) == (1280, 720)


def test_stream_fps_throttle_drops_frames(node: Node, camera: str) -> None:
    _, parts = mjpeg.read_parts(node.client, stream(camera, "?fps=2&w=320"), 4)
    gaps = [b.received_at - a.received_at for a, b in zip(parts, parts[1:], strict=False)]
    assert min(gaps) >= 0.35, gaps  # 2 fps is one frame per 0.5 s


def test_stream_quality_and_zoom(node: Node, camera: str) -> None:
    _, low = mjpeg.read_parts(node.client, stream(camera, "?q=10"), 1)
    _, high = mjpeg.read_parts(node.client, stream(camera, "?q=80"), 1)
    assert len(low[0].jpeg) < len(high[0].jpeg) * 0.6
    # Digital zoom crops and scales back up: the frame size does not change.
    _, zoomed = mjpeg.read_parts(node.client, stream(camera, "?zoom=4&pan_x=0.1&pan_y=0.9"), 1)
    assert mjpeg.jpeg_size(zoomed[0].jpeg) == (1280, 720)


def test_two_viewers_are_served_at_once(node: Node, camera: str) -> None:
    results: list[int] = []

    def watch() -> None:
        _, parts = mjpeg.read_parts(node.client, stream(camera, "?w=320"), 3)
        results.append(len(parts))

    threads = [threading.Thread(target=watch) for _ in range(4)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(timeout=30)
    assert results == [3, 3, 3, 3]


@pytest.mark.parametrize(
    ("query", "field"),
    [
        ("?fps=0", "fps"),
        ("?fps=61", "fps"),
        ("?zoom=0.5", "zoom"),
        ("?zoom=9", "zoom"),
        ("?pan_x=1.5", "pan_x"),
        ("?pan_y=-0.1", "pan_y"),
        ("?w=-1", "w"),
        ("?w=3841", "w"),
        ("?q=0", "q"),
        ("?q=101", "q"),
        ("?fps=abc", "fps"),
    ],
)
def test_stream_parameters_are_validated(node: Node, camera: str, query: str, field: str) -> None:
    response = node.client.get(stream(camera, query), expect=422)
    assert [problem["loc"] for problem in error_detail(response)] == [["query", field]]


def test_unknown_camera_is_404(node: Node) -> None:
    for path in (stream("dev/video99"), snapshot("dev/video99")):
        response = node.client.get(path, expect=404)
        assert response.json() == {"detail": "camera not found"}


def test_snapshot_is_one_jpeg(node: Node, camera: str) -> None:
    response = node.client.get(snapshot(camera), expect=200)
    assert response.headers["content-type"] == "image/jpeg"
    assert mjpeg.jpeg_size(response.content) == (1280, 720)


def test_snapshot_honours_the_view_parameters(node: Node, camera: str) -> None:
    # WebKit viewers poll this endpoint instead of holding an MJPEG stream.
    small = node.client.get(snapshot(camera, "?w=320"), expect=200)
    assert mjpeg.jpeg_size(small.content) == (320, 180)
    zoomed = node.client.get(snapshot(camera, "?zoom=2&pan_x=0.2&pan_y=0.8"), expect=200)
    assert mjpeg.jpeg_size(zoomed.content) == (1280, 720)
    low = node.client.get(snapshot(camera, "?q=10"), expect=200)
    high = node.client.get(snapshot(camera, "?q=80"), expect=200)
    assert len(low.content) < len(high.content) * 0.6


@pytest.mark.parametrize(("query", "field"), [("?w=5000", "w"), ("?q=0", "q"), ("?zoom=9", "zoom")])
def test_snapshot_parameters_are_validated(node: Node, camera: str, query: str, field: str) -> None:
    response = node.client.get(snapshot(camera, query), expect=422)
    assert [problem["loc"] for problem in error_detail(response)] == [["query", field]]


def test_camera_settings_cap_what_a_viewer_can_ask_for(node: Node, camera: str) -> None:
    url = f"/api/cameras/{camera}"
    node.client.patch(url, json={"stream": {"max_width": 640, "fps": 3}}, expect=200)
    try:
        # No parameters: the camera's settings apply.
        _, parts = mjpeg.read_parts(node.client, stream(camera), 3)
        assert mjpeg.jpeg_size(parts[0].jpeg) == (640, 360)
        # Asking for more than the camera allows is clamped, not refused.
        _, parts = mjpeg.read_parts(node.client, stream(camera, "?w=1280&fps=30"), 4)
        assert mjpeg.jpeg_size(parts[0].jpeg) == (640, 360)
        gaps = [b.received_at - a.received_at for a, b in zip(parts, parts[1:], strict=False)]
        assert min(gaps) >= 0.22, gaps  # 3 fps is one frame per 0.33 s
        assert mjpeg.jpeg_size(node.client.get(snapshot(camera, "?w=1280")).content) == (640, 360)
    finally:
        node.client.patch(url, json={"stream": {"max_width": None, "fps": None}}, expect=200)


# -- one picture of a camera nobody is watching ----------------------------------------------
# The test camera's picture says which frame it is: a blue ramp that moves four
# pixels a frame across a picture 1280 wide, so it is back where it began after
# 320 frames. The camera keeps counting frames while nobody watches.
PATTERN_FRAMES = 320
# Capture stops handing frames on once nobody has asked for one for 3 seconds.
# Long enough for that to happen, and for the last frame handed on to be
# several seconds old by the time the next picture is asked for.
LEFT_ALONE = 7.0
# The test camera's frame rate, and the most that a picture taken "now" may be
# behind one taken a moment later, beyond the time between them.
FRAME_RATE = 30.0
SLACK_SECONDS = 0.75


def frame_number(jpeg: bytes) -> float:
    """Which frame of the test pattern a picture shows, from 0 up to 320."""
    image = Image.open(io.BytesIO(jpeg)).convert("RGB")
    width, height = image.size
    # Two rows far apart: the pattern's white square reaches at most one.
    for y in (2, height - 3):
        row = [image.getpixel((x, y)) for x in range(width)]
        if any(red > 128 for red, _, _ in row):
            continue  # the square is on this row (the pattern has no red)
        # Blue at x is (x + shift) mod width, scaled to 0..255. The shift is
        # averaged over the row on a circle, which the wrap-around does not upset.
        around = sum(
            cmath.exp(2j * math.pi * (blue / 255 - x / width)) for x, (_, _, blue) in enumerate(row)
        )
        return (cmath.phase(around) / (2 * math.pi)) % 1 * PATTERN_FRAMES
    raise AssertionError("the test pattern is hidden on both rows")


def saved_snapshot(node: Node, camera: str) -> bytes:
    """A snapshot saved to the gallery, as its file, and taken out again."""
    media_id = node.client.post(f"/api/cameras/{camera}/snapshot", expect=200).json()["media_id"]
    try:
        return node.client.get(f"/media/{media_id}/file", expect=200).content
    finally:
        node.client.delete(f"/api/media/{media_id}", expect=200)


@pytest.mark.parametrize("reader", ["snapshot.jpg", "a saved snapshot"])
def test_a_picture_of_an_idle_camera_is_taken_after_it_is_asked_for(
    node: Node, camera: str, reader: str
) -> None:
    """With nobody watching, capture stops handing frames on and the last one
    stays where a reader can find it. One picture must not be that one.

    1.10.0 answered with it, however old, and dated a saved snapshot "now".
    """

    def one_picture() -> bytes:
        if reader == "snapshot.jpg":
            return node.client.get(snapshot(camera), expect=200).content
        return saved_snapshot(node, camera)

    one_picture()  # Someone looks, then nobody does.
    time.sleep(LEFT_ALONE)
    asked = time.monotonic()
    first = frame_number(one_picture())
    # By now capture is running again whatever the first picture was, so this
    # one is certainly current.
    time.sleep(0.5)
    second = frame_number(node.client.get(snapshot(camera), expect=200).content)
    between = time.monotonic() - asked

    behind = (second - first) % PATTERN_FRAMES
    allowed = (between + SLACK_SECONDS) * FRAME_RATE
    assert behind <= allowed, (
        f"the picture was {behind:.0f} frames ({behind / FRAME_RATE:.1f} s) behind one taken "
        f"{between:.2f} s later: it was captured before it was asked for"
    )
