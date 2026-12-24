"""Frame container and the latest-only frame buffer.

``FrameBuffer`` is the decoupling seam between the capture thread (one producer)
and any number of consumers (MJPEG streams, recorder, motion worker). It only
ever retains the *latest* frame: a slow consumer drops intermediate frames and
can never back-pressure or stall the producer.
"""

from __future__ import annotations

import threading
import time
from collections.abc import Callable
from dataclasses import dataclass

import numpy as np

# How long a one-shot read waits for its frame. Waking an idle camera takes up
# to two frame intervals, and a camera may be set to run at 1 fps.
ONE_SHOT_TIMEOUT = 3.0


@dataclass
class Frame:
    """A single captured frame in BGR (OpenCV) order."""

    image: np.ndarray
    seq: int
    timestamp: float  # when it was captured, in seconds since the Unix epoch
    captured_at: float  # the same moment on time.monotonic(), which never steps

    @property
    def width(self) -> int:
        return int(self.image.shape[1])

    @property
    def height(self) -> int:
        return int(self.image.shape[0])


class FrameBuffer:
    """Holds only the most recent frame; notifies waiters on each publish."""

    def __init__(self) -> None:
        self._cond = threading.Condition()
        self._frame: Frame | None = None
        self._closed = False
        # When a consumer last waited on this buffer (monotonic; 0 = never).
        # Lets a pulled remote feed notice nobody is reading and shut down.
        self.last_wait_at = 0.0

    def publish(self, image: np.ndarray, captured_at: float | None = None) -> Frame:
        """Publish a frame. ``captured_at`` is when the device delivered it, on
        ``time.monotonic()``; left out, that is now."""
        now = time.monotonic()
        if captured_at is None:
            captured_at = now
        with self._cond:
            seq = (self._frame.seq + 1) if self._frame else 0
            frame = Frame(
                image=image,
                seq=seq,
                timestamp=time.time() - (now - captured_at),
                captured_at=captured_at,
            )
            self._frame = frame
            self._cond.notify_all()
            return frame

    def latest(self) -> Frame | None:
        with self._cond:
            return self._frame

    def idle_for(self) -> float:
        """Seconds since a consumer last waited on this buffer (inf if never)."""
        if self.last_wait_at <= 0:
            return float("inf")
        return time.monotonic() - self.last_wait_at

    def await_latest(self, last_seq: int, timeout: float = 1.0) -> Frame | None:
        """Block until a frame newer than ``last_seq`` arrives (or timeout/close).

        Returns the newest frame, or ``None`` on timeout or after close. With no
        ``last_seq`` to go by, the newest frame can be old: capture stops
        publishing while nobody waits here. To read a single frame, use
        ``await_fresh``.
        """
        return self._await(lambda frame: frame.seq != last_seq, timeout)

    def await_fresh(self, timeout: float = ONE_SHOT_TIMEOUT) -> Frame | None:
        """Block until a frame captured after this call arrives.

        For one-shot reads (a snapshot, one detection). Waiting here also wakes
        an idle capture loop. Returns ``None`` on timeout or after close, never
        an older frame.
        """
        asked = time.monotonic()
        return self._await(lambda frame: frame.captured_at > asked, timeout)

    def _await(self, wanted: Callable[[Frame], bool], timeout: float) -> Frame | None:
        self.last_wait_at = time.monotonic()
        deadline = self.last_wait_at + timeout
        with self._cond:
            while not self._closed:
                if self._frame is not None and wanted(self._frame):
                    return self._frame
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return None
                self._cond.wait(remaining)
            return None

    def close(self) -> None:
        with self._cond:
            self._closed = True
            self._cond.notify_all()

    @property
    def closed(self) -> bool:
        return self._closed


class FrameConsumer:
    """A camera-following read side of a FrameBuffer.

    A camera Restart/rescan replaces the worker's buffer with a fresh one and
    closes the old, so a consumer holding the old buffer would (a) busy-spin —
    ``await_latest`` returns None instantly once closed — and (b) silently
    never see the new camera. FrameConsumer re-acquires the live buffer from a
    callable (typically ``lambda: manager.get_buffer(camera_id)``) when its
    current one closes, so motion/recording/timelapse follow the camera across
    restarts. When re-acquire yields nothing (camera removed), it reports
    ``ended`` so the loop can exit instead of spinning.
    """

    def __init__(
        self, buffer: FrameBuffer, reacquire: Callable[[], FrameBuffer | None] | None = None
    ) -> None:
        self.buffer = buffer
        self._reacquire = reacquire
        self._last_seq = -1
        self.ended = False

    def next_frame(self, timeout: float = 1.0) -> Frame | None:
        """The next frame newer than the last one returned, or None on timeout.

        On timeout, if the buffer has closed, try to follow the camera to its
        new buffer; if that fails (removed), set ``ended``. Callers should
        ``break`` when ``ended`` and ``continue`` on a plain None.
        """
        frame = self.buffer.await_latest(self._last_seq, timeout)
        if frame is not None:
            self._last_seq = frame.seq
            return frame
        if self.buffer.closed:
            new = self._reacquire() if self._reacquire is not None else None
            if new is not None and not new.closed:
                self.buffer = new
                self._last_seq = -1  # fresh buffer restarts sequence at 0
            else:
                self.ended = True
        return None
