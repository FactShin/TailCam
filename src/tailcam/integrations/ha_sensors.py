"""Motion and online sensors in Home Assistant, without any MQTT broker.

Home Assistant lets an app register a device and push sensor states to it. This
module only holds the states and sends what changed; the link (ha_link.py)
registers the device and knows its address.
"""

from __future__ import annotations

import threading
import time
from collections.abc import Callable
from typing import Any

from tailcam.logging_setup import get_logger

log = get_logger(__name__)

_POLL = 1.0  # how often camera states are looked at
_RETRY = 10.0  # after Home Assistant did not take an update


def sensor_id(camera_id: str, kind: str) -> str:
    return f"{camera_id}:{kind}"


class SensorSender:
    """``cameras`` says for each camera whether it is online, whether motion
    detection is on, and whether something moves right now. ``post`` delivers
    updates and says whether that worked."""

    def __init__(
        self,
        cameras: Callable[[], dict[str, tuple[bool, bool, bool]]],
        post: Callable[[list[dict[str, Any]]], bool],
        reset_seconds: Callable[[], float],
    ) -> None:
        self._cameras = cameras
        self._post = post
        self._reset_seconds = reset_seconds
        self._states: dict[str, dict[str, Any]] = {}  # sensor id -> what HA should show
        self._changed: set[str] = set()
        self._clear_at: dict[str, float] = {}  # camera id -> when its motion ends
        self._cond = threading.Condition()
        self._thread: threading.Thread | None = None
        self._stopping = False

    def start(self) -> None:
        if self._thread is None:
            self._stopping = False
            self._thread = threading.Thread(target=self._run, name="ha-sensors", daemon=True)
            self._thread.start()

    def stop(self) -> None:
        """Say the cameras are gone (best effort), then stop."""
        thread, self._thread = self._thread, None
        if thread is None:
            return
        with self._cond:
            self._stopping = True
            self._cond.notify()
        thread.join(timeout=12.0)
        with self._cond:
            for sensor in list(self._states):
                self._set(sensor, None if sensor.endswith(":motion") else False)
            batch = list(self._states.values())
        if batch:
            self._post(batch)

    def motion(self, camera_id: str, label: str | None, confidence: float | None) -> None:
        """What moved. Keeps the sensor on for the configured time from now."""
        with self._cond:
            self._clear_at[camera_id] = time.monotonic() + max(1.0, self._reset_seconds())
            attributes = {"camera_id": camera_id, "label": label, "confidence": confidence}
            self._set(sensor_id(camera_id, "motion"), True, attributes)
            self._cond.notify()

    def state(self, sensor: str) -> bool | None:
        with self._cond:
            return (self._states.get(sensor) or {}).get("state")

    def resend(self) -> None:
        """Send everything again; Home Assistant may have missed something."""
        with self._cond:
            self._changed.update(self._states)
            self._cond.notify()

    def refresh(self) -> None:
        """Bring the states up to date with the cameras."""
        cameras = self._cameras()
        with self._cond:
            now = time.monotonic()
            for camera_id, (online, watching, moving) in cameras.items():
                self._set(sensor_id(camera_id, "online"), online)
                sensor = sensor_id(camera_id, "motion")
                if self._clear_at.get(camera_id, 0.0) > now:
                    continue
                self._clear_at.pop(camera_id, None)
                if moving:
                    if self.state(sensor) is not True:
                        # What it is follows in a moment; the last label is not it.
                        self._set(sensor, True, {"camera_id": camera_id})
                else:
                    # Unknown, not "clear", while nobody watches for motion.
                    self._set(sensor, False if watching else None)
            for sensor in [s for s in self._states if s.rsplit(":", 1)[0] not in cameras]:
                del self._states[sensor]
                self._changed.discard(sensor)

    def _set(self, sensor: str, state: bool | None, attributes: dict | None = None) -> None:
        old = self._states.get(sensor)
        if old is None or old["state"] != state or attributes is not None:
            self._states[sensor] = {
                "type": "binary_sensor", "unique_id": sensor, "state": state, "icon": None,
                "attributes": attributes or (old or {}).get("attributes", {}),
            }
            self._changed.add(sensor)

    def _run(self) -> None:
        retry_at = 0.0
        while not self._stopping:
            try:
                self.refresh()
                now = time.monotonic()
                with self._cond:
                    batch = sorted(self._changed) if now >= retry_at else []
                    states = [self._states[s] for s in batch]
                    self._changed.difference_update(batch)
                if states and not self._post(states):
                    retry_at = time.monotonic() + _RETRY
                    with self._cond:
                        self._changed.update(s for s in batch if s in self._states)
            except Exception as exc:  # never let the sender die
                log.warning("Home Assistant sensors: %s", type(exc).__name__)
                retry_at = time.monotonic() + _RETRY
            with self._cond:
                now = time.monotonic()
                if not self._stopping and not (self._changed and now >= retry_at):
                    ends = min(self._clear_at.values(), default=now + _POLL)
                    self._cond.wait(max(0.05, min(_POLL, ends - now)))
