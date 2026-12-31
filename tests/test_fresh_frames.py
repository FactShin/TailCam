"""One-shot reads of a camera nobody is watching.

With no consumer waiting, capture stops publishing and the buffer keeps its last
frame. A snapshot used to be handed that frame, however old, and stamped with the
current time. Every one-shot read must return a frame captured after it was asked
for, or fail.
"""

from __future__ import annotations

import threading
import time

import cv2
import numpy as np
import pytest

from tailcam.camera import worker as camera_worker
from tailcam.camera.frame import FrameBuffer
from tailcam.camera.source import CameraDescriptor, OpenCVCameraSource, SyntheticCameraSource
from tailcam.media.snapshot import SnapshotService

_FRAME = 0.02  # the test camera's frame interval
_BITS = 12


def _numbered(number: int) -> np.ndarray:
    """A picture that says which frame it is, in black and white blocks that
    survive JPEG compression."""
    bits = [255 if number >> bit & 1 else 0 for bit in range(_BITS)]
    return np.repeat(np.repeat(np.array([bits], np.uint8), 32, 0), 32, 1)[..., None].repeat(3, 2)


def _number(image: np.ndarray) -> int:
    row = image[16, 16::32, 0]
    return sum(1 << bit for bit in range(_BITS) if row[bit] > 127)


def _decode(jpeg: bytes) -> np.ndarray:
    return cv2.imdecode(np.frombuffer(jpeg, np.uint8), cv2.IMREAD_COLOR)


class _Camera:
    """What the synthetic device does in these tests, and when it did it."""

    def __init__(self) -> None:
        self.captured: list[float] = []  # when frame N was captured (monotonic)
        self.grabs_since_read = 0
        self.stalled = False

    def read(self) -> np.ndarray | None:
        time.sleep(_FRAME)
        if self.stalled:
            return None
        self.grabs_since_read = 0
        self.captured.append(time.monotonic())
        return _numbered(len(self.captured) - 1)

    def grab(self) -> bool:
        time.sleep(_FRAME)
        self.grabs_since_read += 1
        return not self.stalled

    def go_idle(self) -> None:
        """Wait until capture has stopped publishing and its last frame is old."""
        deadline = time.monotonic() + 10
        while not self.captured or self.grabs_since_read < 10:
            assert time.monotonic() < deadline, "the camera never went idle"
            time.sleep(_FRAME)


@pytest.fixture
def camera(monkeypatch):
    camera = _Camera()
    monkeypatch.setattr(camera_worker, "_IDLE_GRAB_AFTER", 0.1)
    monkeypatch.setattr(SyntheticCameraSource, "read", lambda _: camera.read())
    monkeypatch.setattr(SyntheticCameraSource, "grab", lambda _: camera.grab())
    return camera


@pytest.fixture
def camera_id(camera, client, context):
    """A camera that somebody watched for a moment, and nobody watches now."""
    camera_id = context.manager.list()[0].descriptor.id
    buffer = context.manager.get_buffer(camera_id)
    assert buffer.await_latest(-1, timeout=5.0) is not None
    camera.go_idle()
    return camera_id


def test_a_snapshot_of_an_idle_camera_is_captured_after_the_request(
    camera, camera_id, client, context
):
    asked, asked_at = time.monotonic(), time.time()
    created = client.post(f"/api/cameras/{camera_id}/snapshot")
    answered_at = time.time()
    assert created.status_code == 200
    media_id = created.json()["media_id"]

    # The picture itself, not its label, says which frame was saved.
    number = _number(_decode(client.get(f"/media/{media_id}/file").content))
    assert camera.captured[number] > asked
    # And it is dated by when that frame was captured.
    record = context.store.get_media(media_id)
    assert asked_at <= record.created_ts <= answered_at
    since_asked = camera.captured[number] - asked
    assert record.created_ts - asked_at == pytest.approx(since_asked, abs=0.05)

    # The saving stays: with nobody waiting, the camera goes idle again.
    camera.go_idle()


def _snapshot_jpg(client, context, camera_id, monkeypatch):
    response = client.get(f"/stream/{camera_id}/snapshot.jpg")
    assert response.status_code == 200
    return _decode(response.content)


def _detect(client, context, camera_id, monkeypatch):
    seen: list[np.ndarray] = []
    monkeypatch.setattr(type(context.inference), "detection_active", property(lambda _: True))
    monkeypatch.setattr(context.inference, "detect", lambda image: seen.append(image) or [])
    context.config.detection.enabled = True
    assert client.post(f"/api/cameras/{camera_id}/detect").status_code == 200
    return seen[0]


def _ai_test(client, context, camera_id, monkeypatch):
    seen: list[np.ndarray] = []
    monkeypatch.setattr(context.inference, "describe", lambda: {"mode": "test", "error": ""})
    monkeypatch.setattr(context.inference, "analyze", lambda image: seen.append(image))
    assert client.post("/api/ai/test", json={"camera_id": camera_id}).status_code == 200
    return seen[0]


def _training_sample(client, context, camera_id, monkeypatch):
    dataset = context.training.create_dataset("test")
    context.training._capture_sample(dataset.id, camera_id)
    (sample,) = context.store.list_samples(dataset.id)
    return cv2.imread(sample.path)


def _active_learning(client, context, camera_id, monkeypatch):
    seen: list[np.ndarray] = []
    monkeypatch.setattr(
        context.active_learning, "_handle_frame", lambda image, **_: seen.append(image)
    )
    context.active_learning._process_cameras()
    return seen[0]


@pytest.mark.parametrize(
    "read", [_snapshot_jpg, _detect, _ai_test, _training_sample, _active_learning]
)
def test_every_one_shot_reader_gets_a_frame_captured_after_it_asked(
    read, camera, camera_id, client, context, monkeypatch
):
    asked = time.monotonic()
    image = read(client, context, camera_id, monkeypatch)
    assert camera.captured[_number(image)] > asked


def test_a_camera_that_stopped_delivering_fails_instead_of_showing_its_last_frame(
    camera, camera_id, client, context
):
    camera.stalled = True
    snapshot = client.post(f"/api/cameras/{camera_id}/snapshot")
    assert (snapshot.status_code, snapshot.json()["detail"]) == (503, "could not capture snapshot")
    assert context.store.list_media() == []
    frame = client.get(f"/stream/{camera_id}/snapshot.jpg")
    assert (frame.status_code, frame.json()["detail"]) == (503, "no frame available")


def test_a_watched_camera_answers_within_a_frame_or_so(camera, camera_id, context):
    buffer = context.manager.get_buffer(camera_id)
    stop = threading.Event()

    def watch() -> None:
        last = -1
        while not stop.is_set():
            frame = buffer.await_latest(last, timeout=1.0)
            last = frame.seq if frame else last

    viewer = threading.Thread(target=watch, daemon=True)
    viewer.start()
    try:
        time.sleep(5 * _FRAME)
        waits = []
        for _ in range(20):
            asked = time.monotonic()
            frame = buffer.await_fresh()
            waits.append(time.monotonic() - asked)
            assert frame.captured_at > asked
    finally:
        stop.set()
        viewer.join(timeout=5.0)
    # The next frame is at most one interval away. The median, so that a busy
    # machine stalling one read does not fail this.
    assert sorted(waits)[len(waits) // 2] < 3 * _FRAME


def test_await_fresh_never_returns_an_older_frame():
    buffer = FrameBuffer()
    old = buffer.publish(_numbered(0))
    assert buffer.await_latest(-1, timeout=0.05) is old
    assert buffer.await_fresh(timeout=0.05) is None

    # Published after the request, but captured before it: still too old.
    captured_before = time.monotonic()
    late = threading.Timer(0.05, buffer.publish, args=(_numbered(1), captured_before))
    late.start()
    assert buffer.await_fresh(timeout=0.3) is None
    late.join()

    fresh = threading.Timer(0.05, buffer.publish, args=(_numbered(2),))
    fresh.start()
    frame = buffer.await_fresh(timeout=5.0)
    assert frame is not None and _number(frame.image) == 2
    fresh.join()

    buffer.close()
    assert buffer.await_fresh(timeout=5.0) is None


def test_a_frame_is_dated_by_its_capture_not_its_publishing():
    frame = FrameBuffer().publish(_numbered(0), captured_at=time.monotonic() - 2.0)
    assert time.time() - frame.timestamp == pytest.approx(2.0, abs=0.5)


def test_a_device_frame_is_timed_before_it_is_decoded():
    class _SlowToDecode:
        def grab(self):
            self.delivered = time.monotonic()
            return True

        def retrieve(self):
            time.sleep(0.05)
            return True, _numbered(0)

    source = OpenCVCameraSource(CameraDescriptor("0", "Test", "v4l2"), props=None)
    source._cap = cap = _SlowToDecode()
    assert source.read() is not None
    assert cap.delivered <= source.captured_at < cap.delivered + 0.05


def test_two_snapshots_of_one_frame_do_not_share_a_file(store):
    frame = FrameBuffer().publish(_numbered(7))

    class _Buffer:
        def await_fresh(self):
            return frame

    class _Manager:
        def get_buffer(self, _):
            return _Buffer()

    snapshots = SnapshotService(_Manager(), store)
    first, second = snapshots.capture("cam"), snapshots.capture("cam")
    assert first.created_ts == second.created_ts == frame.timestamp
    assert len({first.path, second.path, first.thumbnail, second.thumbnail}) == 4
    for record in (first, second):
        assert _number(cv2.imread(record.path)) == 7
