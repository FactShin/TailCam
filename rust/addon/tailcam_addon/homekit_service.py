"""The Apple HomeKit bridge, over HAP (HomeKit Accessory Protocol).

Ported from ``src/tailcam/integrations/homekit.py`` of TailCam 1.x. Each
camera becomes a bridged HomeKit IP camera:

- **Snapshots** are fetched from the server's own snapshot address.
- **Live video** is transcoded by ``ffmpeg`` from the server's own MJPEG
  stream into HomeKit's H.264 over SRTP. HAP-python starts ffmpeg per viewer
  from a command line the server prepared.

The server decides everything (which cameras, the setup code, the port, the
ffmpeg command); this process only runs the accessory driver. It needs the
HAP-python library: ``tailcam addon install homekit``.
"""

from __future__ import annotations

import logging
import threading
import urllib.request
from typing import Any

from tailcam_addon.rpc import RpcError, Server

log = logging.getLogger("tailcam.homekit")

NOT_INSTALLED = "HAP-python is not installed. Run: tailcam addon install homekit"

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


def _make_camera(driver: Any, name: str, snapshot_url: str, stream_cmd: str, address: str) -> Any:
    from pyhap.camera import Camera

    class TailcamCamera(Camera):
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

    return TailcamCamera(camera_options(stream_cmd, address), driver, name)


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
            from pyhap.accessory import Bridge as HapBridge
            from pyhap.accessory_driver import AccessoryDriver
        except ImportError as error:
            raise RpcError(NOT_INSTALLED) from error
        with self._lock:
            self._stop_locked()
            address = str(params["address"])
            try:
                driver = AccessoryDriver(
                    port=int(params["port"]),
                    persist_file=str(params["persist_file"]),
                    pincode=str(params["pin"]).encode(),
                    address=address,
                )

                class QuietBridge(HapBridge):
                    def setup_message(self) -> None:
                        # HAP-python would draw the pairing QR code on the
                        # terminal. The Integrations page shows it instead.
                        pass

                bridge = QuietBridge(driver, str(params["bridge_name"]))
                cameras = params.get("cameras") or []
                for camera in cameras:
                    bridge.add_accessory(
                        _make_camera(
                            driver,
                            str(camera["name"]),
                            str(camera["snapshot"]),
                            str(camera["stream_cmd"]),
                            address,
                        )
                    )
                driver.add_accessory(bridge)
            except Exception as error:
                # "Address already in use" and the like: the reason is what
                # the settings page shows.
                raise RpcError(str(error) or type(error).__name__) from error
            self._driver = driver
            self._bridge = bridge
            self._thread = threading.Thread(target=driver.start, name="homekit", daemon=True)
            self._thread.start()
            log.info(
                "HomeKit bridge '%s' started with %d camera(s)", params["bridge_name"], len(cameras)
            )
        return self.status({})

    def _stop_locked(self) -> None:
        driver, thread = self._driver, self._thread
        self._driver = self._bridge = self._thread = None
        if driver is not None:
            try:
                driver.stop()
            except Exception as error:
                log.debug("HomeKit driver stop: %s", error)
        if thread is not None:
            thread.join(timeout=5.0)

    def stop(self, _params: dict[str, Any]) -> None:
        with self._lock:
            self._stop_locked()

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
    server.method("homekit.status")(bridge.status)
