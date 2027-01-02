"""Recordings Jarvis starts, and the promise that each one stops.

TailCam records until told to stop. The stop time is written down before the
recording starts, so it holds when the Jarvis session ends and even when the hub
is restarted.
"""

from __future__ import annotations

import asyncio
import logging
import sqlite3
import time
from collections.abc import Callable

from tailcam.jarvis.tailcam import Camera, TailCam, TailCamError, TailCamRefused

log = logging.getLogger(__name__)

MAX_MINUTES = 30


class Recorder:
    def __init__(
        self,
        db: sqlite3.Connection,
        tailcam: Callable[[], TailCam],
        *,
        retry_seconds: float = 20,
        look_seconds: float = 15,
    ) -> None:
        self._db = db
        self._tailcam = tailcam
        self._retry_seconds = retry_seconds
        self._look_seconds = look_seconds
        self._timers: dict[tuple[str, str], asyncio.Task[None]] = {}
        db.execute(
            "CREATE TABLE IF NOT EXISTS recordings"
            " (host TEXT, camera_id TEXT, name TEXT, prefix TEXT, stop_at REAL, PRIMARY KEY (host, camera_id))"
        )
        db.commit()

    async def start(self, camera: Camera, minutes: float) -> None:
        if camera.recording:
            raise TailCamError(f"{camera.name} is already recording.")
        stop_at = time.time() + minutes * 60
        self._db.execute(
            "INSERT OR REPLACE INTO recordings VALUES (?, ?, ?, ?, ?)",
            (camera.host, camera.id, camera.name, camera.prefix, stop_at),
        )
        self._db.commit()
        self._arm(camera, stop_at)
        try:
            await self._tailcam().start_recording(camera)
        except TailCamRefused:
            self._clear(camera)
            raise
        # After a timeout TailCam may well be recording, so then the stop stays booked.

    async def stop(self, camera: Camera) -> bool:
        stopped = await self._tailcam().stop_recording(camera)
        self._clear(camera)
        return stopped

    def resume(self) -> None:
        """Pick up stop times left by an earlier run. Late ones stop at once."""
        for camera, stop_at in self._booked():
            self._arm(camera, stop_at)

    async def stop_all(self) -> None:
        """The hub is closing, so nothing would be left to stop these later."""
        for timer in self._timers.values():
            timer.cancel()
        for camera, _ in self._booked():
            try:
                await self.stop(camera)
            except Exception as exc:  # whatever it is, the others still have to stop
                log.warning("could not stop recording %s, will try at next start: %s", camera.name, exc)

    def _booked(self) -> list[tuple[Camera, float]]:
        rows = self._db.execute("SELECT host, camera_id, name, prefix, stop_at FROM recordings").fetchall()
        return [(Camera(cid, name, host, prefix, "online", True, ""), at) for host, cid, name, prefix, at in rows]

    def _arm(self, camera: Camera, stop_at: float) -> None:
        key = (camera.host, camera.id)
        if old := self._timers.pop(key, None):
            old.cancel()
        self._timers[key] = asyncio.create_task(self._stop_later(camera, stop_at))

    def _clear(self, camera: Camera) -> None:
        key = (camera.host, camera.id)
        timer = self._timers.pop(key, None)
        if timer is not None and timer is not asyncio.current_task():
            timer.cancel()
        self._db.execute("DELETE FROM recordings WHERE host = ? AND camera_id = ?", key)
        self._db.commit()

    async def _is_recording(self, camera: Camera) -> bool | None:
        """None if TailCam can't say."""
        try:
            cameras = await self._tailcam().cameras()
        except Exception:  # whatever it is, the recording still has to stop when its time comes
            return None
        return next((now.recording for now in cameras if (now.host, now.id) == (camera.host, camera.id)), None)

    async def _stop_later(self, camera: Camera, stop_at: float) -> None:
        # Short sleeps, because a laptop that slept must still notice the time has passed.
        seen = False
        while (left := stop_at - time.time()) > 0:
            await asyncio.sleep(min(left, self._look_seconds))
            recording = await self._is_recording(camera)
            if seen and recording is False:
                # The owner stopped it. What they record there next is theirs to stop.
                self._clear(camera)
                return
            seen = seen or bool(recording)
        while True:
            try:
                await self.stop(camera)
                log.info("recording on %s stopped on time", camera.name)
                return
            except Exception as exc:  # whatever it is, the recording still has to stop
                log.warning("could not stop recording %s, trying again: %s", camera.name, exc)
                await asyncio.sleep(self._retry_seconds)
