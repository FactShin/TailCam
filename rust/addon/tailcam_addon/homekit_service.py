"""The Apple HomeKit bridge, over HAP (HomeKit Accessory Protocol).

Ported from ``src/tailcam/integrations/homekit.py`` of TailCam 1.11. Each
camera becomes a bridged HomeKit IP camera:

- **Snapshots** are fetched from the server's own snapshot address.
- **Live video** is transcoded by ``ffmpeg`` from the server's own MJPEG
  stream into HomeKit's H.264 over SRTP, one ffmpeg per viewer.
- **Motion** is a motion sensor on the same accessory, so the Home app can
  notify with a picture and automations can use it.

The server decides everything: which cameras and under which numbers, the
setup code, the name, the port, the address, the ffmpeg command. It also tells
this process whether each camera is online and moving. This process only runs
the accessory driver. It needs the HAP-python library:
``tailcam addon install homekit``.
"""

from __future__ import annotations

import asyncio
import errno
import hashlib
import ipaddress
import json
import logging
import os
import re
import subprocess
import threading
import urllib.request
from typing import Any

from tailcam_addon.rpc import RpcError, Server

log = logging.getLogger("tailcam.homekit")

NOT_INSTALLED = "The HomeKit part of TailCam is not installed. Run: tailcam addon install homekit"
# Before 5.2 HAP-python let anyone on the network pair without the setup code.
MINIMUM = (5, 2)
TOO_OLD = (
    "The HomeKit part of TailCam is out of date: it would let anyone on your network add "
    "your cameras without the setup code. Run: tailcam addon install homekit"
)
# How long the driver gets to bind its port and announce itself.
SETTLE_SECONDS = 20.0

# No console window flashing up for every viewer on Windows.
NO_WINDOW = getattr(subprocess, "CREATE_NO_WINDOW", 0)

RESOLUTIONS = [
    [1920, 1080, 30],
    [1280, 960, 30],
    [1280, 720, 30],
    [1024, 768, 30],
    [640, 480, 30],
    [640, 360, 30],
    [480, 360, 30],
    [480, 270, 30],
    [320, 240, 30],
    [320, 180, 30],
]


def homekit_name(name: str) -> str:
    """A name Apple Home accepts: letters, digits, spaces and simple marks, with
    a letter or digit at both ends."""
    clean = re.sub(r"\s+", " ", re.sub(r"[^\w '&,.-]|_", " ", name))[:64]
    return re.sub(r"^\W+|\W+$", "", clean) or "Camera"


def firmware_revision(version: str) -> str:
    """HomeKit wants plain ``1.2.3``; drop any development suffix."""
    match = re.match(r"\d+\.\d+\.\d+", version)
    return match.group(0) if match else "1.0.0"


def camera_options(stream_cmd: str, address: str) -> dict[str, Any]:
    """HAP-python ``Camera`` options for one TailCam camera."""
    from pyhap import camera as cam

    return {
        "video": {
            "codec": {
                "profiles": [
                    cam.VIDEO_CODEC_PARAM_PROFILE_ID_TYPES["BASELINE"],
                    cam.VIDEO_CODEC_PARAM_PROFILE_ID_TYPES["MAIN"],
                    cam.VIDEO_CODEC_PARAM_PROFILE_ID_TYPES["HIGH"],
                ],
                "levels": [
                    cam.VIDEO_CODEC_PARAM_LEVEL_TYPES["TYPE3_1"],
                    cam.VIDEO_CODEC_PARAM_LEVEL_TYPES["TYPE3_2"],
                    cam.VIDEO_CODEC_PARAM_LEVEL_TYPES["TYPE4_0"],
                ],
            },
            "resolutions": RESOLUTIONS,
        },
        "audio": {"codecs": [{"type": "OPUS", "samplerate": 24}]},
        "srtp": True,
        "address": address,
        "start_stream_cmd": stream_cmd,
    }


def _make_camera(
    driver: Any,
    name: str,
    stream_cmd: str,
    snapshot_url: str,
    ffmpeg: str,
    *,
    aid: int,
    camera_id: str,
    address: str,
    firmware: str,
) -> Any:
    """One camera accessory. ``stream_cmd`` starts with the word ``ffmpeg``;
    the program actually run is ``ffmpeg``, which may have spaces in its path."""
    from pyhap.camera import Camera

    class TailcamCamera(Camera):
        def __init__(self, *args: Any, **kwargs: Any) -> None:
            super().__init__(*args, **kwargs)
            self.camera_id = camera_id
            self._online = True
            self.set_info_service(
                firmware_revision=firmware,
                manufacturer="TailCam",
                model="TailCam camera",
                serial_number=hashlib.sha256((camera_id or name).encode()).hexdigest()[:12],
            )
            # Service numbers must never change for a paired home. The gap lets
            # HAP-python add to the camera's own services without moving these.
            self.iid_manager.counter = max(self.iid_manager.counter, 99)
            sensor = self.add_preload_service("MotionSensor")
            self.motion = sensor.configure_char("MotionDetected", value=False)

        @property
        def available(self) -> bool:
            return self._online

        def follow(self, online: bool, moving: bool) -> None:
            """What the server says about this camera right now."""
            self._online = online
            self.motion.set_value(online and moving)

        def get_snapshot(self, image_size: Any) -> bytes:
            # Controllers ask for every tile every few seconds while the Home
            # app is open; the server answers from its newest frame.
            try:
                with urllib.request.urlopen(snapshot_url, timeout=4.0) as reply:
                    data = reply.read()
                if reply.status == 200 and data:
                    return data
            except Exception as error:  # fall back to HAP-python's placeholder
                log.debug("HomeKit snapshot fetch failed for %s: %s", name, error)
            return super().get_snapshot(image_size)

        async def start_stream(self, session_info: Any, stream_config: Any) -> bool:
            # HAP-python splits the finished command at every space, which breaks
            # an ffmpeg under "C:\Users\Jane Doe", stalls ffmpeg once enough of
            # its messages went unread, and shows a camera as in use forever when
            # ffmpeg ended by itself.
            try:
                ipaddress.ip_address(stream_config["address"])
                args = [a.format(**stream_config) for a in self.start_stream_cmd.split()]
                process = await asyncio.create_subprocess_exec(
                    ffmpeg,
                    *args[1:],
                    stdin=asyncio.subprocess.DEVNULL,
                    stdout=asyncio.subprocess.DEVNULL,
                    stderr=asyncio.subprocess.PIPE,
                    creationflags=NO_WINDOW,
                )
            except Exception as error:
                log.warning("HomeKit video for %s could not start: %s", name, error)
                return False
            session_info["process"] = process
            session_info["ended"] = asyncio.ensure_future(self._stream_ended(session_info))
            log.info("HomeKit video for %s started", name)
            return True

        async def _stream_ended(self, session_info: Any) -> None:
            _, err = await session_info["process"].communicate()
            if "stopping" not in session_info:
                reason = err.decode("utf-8", "replace").strip()[-300:]
                log.warning("HomeKit video for %s ended by itself: %s", name, reason)
                if self.sessions.pop(session_info["id"], None):
                    self.set_streaming_available(session_info["stream_idx"])

        async def stop_stream(self, session_info: Any) -> None:
            session_info["stopping"] = True
            process, ended = session_info.get("process"), session_info.get("ended")
            if process is None or ended is None or ended.done():
                return
            process.terminate()
            if not (await asyncio.wait([ended], timeout=2.0))[0]:
                process.kill()
                await ended
            log.info("HomeKit video for %s stopped", name)

        async def reconfigure_stream(self, session_info: Any, stream_config: Any) -> bool:
            # The iPhone asks for another size or bitrate when its connection
            # changes. Keep the running video: HAP-python would start a second
            # ffmpeg and lose track of the first.
            return True

    return TailcamCamera(camera_options(stream_cmd, address), driver, homekit_name(name), aid=aid)


def _make_bridge(driver: Any, name: str, firmware: str) -> Any:
    from pyhap.accessory import Bridge as HapBridge

    class TailcamBridge(HapBridge):
        def setup_message(self) -> None:
            """HAP-python prints the setup code here, which would put it in the
            service log. ``tailcam homekit`` and Settings show it instead."""

    bridge = TailcamBridge(driver, homekit_name(name))
    bridge.set_info_service(
        firmware_revision=firmware,
        manufacturer="TailCam",
        model="TailCam",
        serial_number=driver.state.mac.replace(":", ""),
    )
    return bridge


def _make_driver(version: str, **options: Any) -> Any:
    from pyhap.accessory_driver import AccessoryDriver

    class TailcamDriver(AccessoryDriver):
        """HAP-python starts in the background and drops any failure there, such
        as a port that is taken. This one reports it."""

        def __init__(self, **kwargs: Any) -> None:
            super().__init__(**kwargs)
            self.settled = threading.Event()
            self.failure: Exception | None = None

        async def async_start(self) -> None:
            try:
                await super().async_start()
            except Exception as error:
                self.failure = error
                if self.http_server.server is not None:
                    self.http_server.async_stop()
                if self.advertiser is not None:
                    await self.advertiser.async_close()
                self.loop.stop()
            finally:
                self.settled.set()

        async def async_stop(self) -> None:
            try:
                await super().async_stop()
            except Exception as error:  # the loop must end, or its thread never does
                log.debug("HomeKit stop: %s", error)
                self.loop.stop()

        @property
        def accessories_hash(self) -> str:
            # HAP-python leaves the names out, so a home that is already paired
            # would never hear about a renamed camera.
            names = [a.display_name for a in (self.accessory, *self.accessory.accessories.values())]
            seed = json.dumps([super().accessories_hash, version, names])
            return hashlib.sha512(seed.encode()).hexdigest()

    return TailcamDriver(**options)


def explain(error: Exception, port: int) -> str:
    """Why the bridge did not start, as a sentence for the owner."""
    taken = (errno.EADDRINUSE, errno.EACCES, 10048, 10013)  # the last two are Windows
    if isinstance(error, OSError) and error.errno in taken:
        return (
            f"Another program on this computer uses port {port}. Close it, or set "
            "another port under [homekit] in TailCam's config.toml and restart TailCam."
        )
    return str(error) or type(error).__name__


def qr_svg(uri: str) -> str | None:
    """The setup address as an inline SVG QR code, for the Integrations page."""
    try:
        import io

        import pyqrcode

        buffer = io.BytesIO()
        pyqrcode.create(uri).svg(buffer, scale=4, quiet_zone=2)
        return buffer.getvalue().decode()
    except Exception as error:
        log.debug("QR render failed: %s", error)
        return None


class Bridge:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._driver: Any = None
        self._bridge: Any = None
        self._thread: threading.Thread | None = None
        self._qr: tuple[str, str | None] | None = None

    def _running(self) -> bool:
        return self._driver is not None and self._thread is not None and self._thread.is_alive()

    def start(self, params: dict[str, Any]) -> dict[str, Any]:
        try:
            import pyhap.const as hap
        except ImportError as error:
            raise RpcError(NOT_INSTALLED) from error
        if (hap.MAJOR_VERSION, hap.MINOR_VERSION) < MINIMUM:
            raise RpcError(TOO_OLD)
        version = os.environ.get("TAILCAM_VERSION", "")
        firmware = firmware_revision(version)
        address, port = str(params["address"]), int(params["port"])
        cameras = params.get("cameras") or []
        with self._lock:
            self._stop_locked()
            try:
                driver = _make_driver(
                    version,
                    port=port,
                    persist_file=str(params["persist_file"]),
                    pincode=str(params["pin"]).encode(),
                    address=address,
                    # Announce on the home network only, not to Docker or a VPN.
                    interface_choice=[address],
                )
                # HAP-python makes up a new one at every start, and with it a new
                # QR code for a bridge that is the same.
                driver.state.setup_id = str(params["setup_id"])
                bridge = _make_bridge(driver, str(params["bridge_name"]), firmware)
                for camera in cameras:
                    bridge.add_accessory(
                        _make_camera(
                            driver,
                            str(camera["name"]),
                            str(camera["stream_cmd"]),
                            str(camera["snapshot"]),
                            str(params["ffmpeg"]),
                            aid=int(camera["aid"]),
                            camera_id=str(camera["id"]),
                            address=address,
                            firmware=firmware,
                        )
                    )
                driver.add_accessory(bridge)
                self._driver, self._bridge = driver, bridge
                self._thread = threading.Thread(target=driver.start, name="homekit", daemon=True)
                self._thread.start()
                if not driver.settled.wait(SETTLE_SECONDS):
                    raise TimeoutError(
                        "HomeKit did not start in time. TailCam tries again by itself."
                    )
                if driver.failure is not None:
                    raise driver.failure
            except Exception as error:
                self._stop_locked()
                raise RpcError(explain(error, port)) from error
            log.info(
                "HomeKit bridge '%s' started on %s:%d with %d camera(s)",
                params["bridge_name"],
                address,
                port,
                len(cameras),
            )
        return self.status({})

    def _stop_locked(self) -> None:
        driver, thread = self._driver, self._thread
        self._driver = self._bridge = self._thread = None
        if driver is None or thread is None:
            return
        if thread.is_alive() and driver.failure is None:
            try:
                driver.stop()
            except RuntimeError as error:  # its loop ended in the meantime
                log.debug("HomeKit driver stop: %s", error)
        thread.join(timeout=10.0)

    def stop(self, _params: dict[str, Any]) -> None:
        with self._lock:
            self._stop_locked()

    def follow(self, params: dict[str, Any]) -> None:
        """``{"cameras": {id: [online, moving]}}``, from the server."""
        driver, bridge = self._driver, self._bridge
        if driver is None or bridge is None:
            return
        states = params.get("cameras") or {}
        for accessory in list(bridge.accessories.values()):
            state = states.get(getattr(accessory, "camera_id", None))
            if state is None:
                continue
            try:
                driver.loop.call_soon_threadsafe(accessory.follow, bool(state[0]), bool(state[1]))
            except RuntimeError:  # the bridge is being stopped
                return

    def status(self, _params: dict[str, Any]) -> dict[str, Any]:
        uri = None
        paired = False
        try:
            if self._bridge is not None:
                uri = self._bridge.xhm_uri()
            paired = bool(self._driver and self._driver.state.paired)
        except Exception as error:
            log.debug("HomeKit status: %s", error)
        qr = None
        if uri:
            # Rendered once per address: the page asks every fifteen seconds.
            if self._qr is None or self._qr[0] != uri:
                self._qr = (uri, qr_svg(uri))
            qr = self._qr[1]
        return {"running": self._running(), "paired": paired, "setup_uri": uri, "setup_qr": qr}


def register(server: Server) -> None:
    bridge = Bridge()
    server.method("homekit.start")(bridge.start)
    server.method("homekit.stop")(bridge.stop)
    server.method("homekit.follow")(bridge.follow)
    server.method("homekit.status")(bridge.status)
