"""Apple HomeKit bridge via HAP (HomeKit Accessory Protocol).

This is the native, working path for live camera video in Apple's Home app on
iPhone/iPad/Mac. (Matter, as of this release, does not carry camera streams to
Apple Home — so HomeKit cameras pair over HAP directly, no Matter bridge.)

Each TailCam camera is exposed as a bridged HomeKit IP-camera accessory:

- **Snapshots** come from TailCam's own ``/stream/<cam>/snapshot.jpg``.
- **Live video** is transcoded by ``ffmpeg`` from TailCam's own MJPEG endpoint
  into HomeKit's H.264/SRTP. Reusing the MJPEG stream avoids fighting the
  capture worker for the camera device.
- **Motion** is a motion sensor on the same accessory, so the Home app can
  notify with a picture and automations can use it.

On by default. A watch thread starts the bridge as soon as this computer has a
home network address and a camera, and restarts it when either changes. The
bridge is announced over mDNS, which is how the Home app and Home Assistant
find it without any setup.
"""

from __future__ import annotations

import asyncio
import errno
import hashlib
import ipaddress
import json
import os
import re
import secrets
import shutil
import socket
import tempfile
import threading
import time
from collections.abc import Callable
from dataclasses import dataclass
from functools import lru_cache
from pathlib import Path
from re import compile as _re_compile
from typing import TYPE_CHECKING, Any

from tailcam import __version__, paths
from tailcam.config import AppConfig, HomeKitConfig
from tailcam.integrations.base import (
    isolated_container,
    lan_ip,
    local_base_url,
    local_ip,
    mjpeg_url,
    selected_cameras,
    snapshot_url,
)
from tailcam.logging_setup import get_logger
from tailcam.proc import NO_WINDOW

if TYPE_CHECKING:
    from tailcam.web.context import AppContext

log = get_logger(__name__)

# HomeKit rejects these setup codes (too simple / reserved).
_PIN_BLOCKLIST = {
    "12345678", "87654321", "00000000", "11111111", "22222222", "33333333",
    "44444444", "55555555", "66666666", "77777777", "88888888", "99999999",
}

# ffmpeg template. {ffmpeg} and {source} are filled here; the remaining
# {placeholders} are filled by HAP-python per negotiated stream.
# The x264 preset matters enormously on a Raspberry Pi 5 (no hardware H.264
# encoder): "ultrafast" keeps a 720p HomeKit stream under one core; the default
# "medium" pegged the CPU and tanked every other camera. Threads are capped so
# two Home-app viewers can't starve capture.
# MJPEG carries no times and ffmpeg assumes 25 fps, so a 10 fps camera would play
# in slow motion; the filter stamps each picture with the time it arrived. The
# two probe options bring the first picture in under a second instead of five.
# (All of this holds for ffmpeg 4.2 to 9.0, which differ in what they trust.)
_STREAM_TEMPLATE = (
    "{ffmpeg} -fflags nobuffer -fpsprobesize 0 -analyzeduration 0 -f mpjpeg -i {source} "
    "-loglevel error -nostats -an -threads {threads} -vcodec libx264 "
    "-preset {preset} -tune zerolatency -pix_fmt yuv420p -f rawvideo "
    "-vf settb=1/1000,setpts=(RTCTIME-RTCSTART)/1000,fps={fps},scale={width}:{height} "
    "-b:v {v_max_bitrate}k -bufsize {v_max_bitrate}k -payload_type 99 -ssrc {v_ssrc} "
    "-f rtp -srtp_out_suite AES_CM_128_HMAC_SHA1_80 -srtp_out_params {v_srtp_key} "
    "srtp://{address}:{v_port}?rtcpport={v_port}&localrtcpport={v_port}&pkt_size=1378"
)


_PIN_RE = _re_compile(r"^\d{3}-\d{2}-\d{3}$")


def valid_pin(pin: str) -> bool:
    """A well-formed, non-trivial HomeKit setup code (``XXX-XX-XXX``)."""
    return bool(_PIN_RE.match(pin)) and pin.replace("-", "") not in _PIN_BLOCKLIST


def generate_pin() -> str:
    """A random valid HomeKit setup code, ``XXX-XX-XXX``."""
    while True:
        digits = "".join(secrets.choice("0123456789") for _ in range(8))
        pin = f"{digits[0:3]}-{digits[3:5]}-{digits[5:8]}"
        if valid_pin(pin):
            return pin


def build_stream_cmd(source_url: str, ffmpeg: str = "ffmpeg") -> str:
    from tailcam import hostinfo

    return (
        _STREAM_TEMPLATE.replace("{ffmpeg}", ffmpeg)
        .replace("{source}", source_url)
        .replace("{preset}", hostinfo.x264_preset())
        .replace("{threads}", str(hostinfo.encode_threads()))
    )


@lru_cache(maxsize=4)
def qr_svg(uri: str) -> str | None:
    """Render an X-HM setup URI as an inline SVG QR (for the Integrations UI).

    Cached: the UI polls integration status every 15s and the URI only changes
    when the pin changes."""
    try:
        import io

        import pyqrcode

        buf = io.BytesIO()
        pyqrcode.create(uri).svg(buf, scale=4, quiet_zone=2)
        return buf.getvalue().decode()
    except Exception as exc:
        log.debug("QR render failed: %s", exc)
        return None


def camera_options(source_url: str, address: str, ffmpeg: str = "ffmpeg") -> dict[str, Any]:
    """HAP-python ``Camera`` options for a TailCam MJPEG source (pure; testable)."""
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
            "resolutions": [
                [1920, 1080, 30], [1280, 960, 30], [1280, 720, 30], [1024, 768, 30],
                [640, 480, 30], [640, 360, 30], [480, 360, 30], [480, 270, 30],
                [320, 240, 30], [320, 180, 30],
            ],
        },
        "audio": {"codecs": [{"type": "OPUS", "samplerate": 24}]},
        "srtp": True,
        "address": address,
        "start_stream_cmd": build_stream_cmd(source_url, ffmpeg),
    }


@lru_cache(maxsize=1)
def _snapshot_client() -> Any:
    """One keep-alive HTTP client for all HomeKit snapshot fetches — controllers
    poll every camera's tile every few seconds while the Home app is open."""
    import httpx

    return httpx.Client(timeout=4.0, trust_env=False)


def homekit_name(name: str) -> str:
    """A name Apple Home accepts: letters, digits, spaces and simple marks, with
    a letter or digit at both ends."""
    clean = re.sub(r"\s+", " ", re.sub(r"[^\w '&,.-]|_", " ", name))[:64]
    return re.sub(r"^\W+|\W+$", "", clean) or "Camera"


def _make_camera(
    driver: Any,
    name: str,
    source_url: str,
    snap_url: str,
    ffmpeg: str,
    *,
    aid: int | None = None,
    camera_id: str = "",
    address: str = "",
    state: Callable[[], tuple[bool, bool]] | None = None,
) -> Any:
    """One camera accessory. ``state`` returns (online, moving) right now."""
    from pyhap import util
    from pyhap.camera import Camera

    class TailcamCamera(Camera):
        def __init__(self, *args: Any, **kwargs: Any) -> None:
            super().__init__(*args, **kwargs)
            self._online = True
            self.set_info_service(
                firmware_revision=_firmware_revision(),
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

        async def run(self) -> None:
            await super().run()
            if state is None:
                return
            stopped = False
            while not stopped:
                try:
                    self._online, moving = await self.driver.loop.run_in_executor(None, state)
                    self.motion.set_value(moving)
                except Exception as exc:  # e.g. the camera is being restarted
                    log.debug("HomeKit state of %s: %s", name, exc)
                stopped = await util.event_wait(self.driver.aio_stop_event, 1.0)

        def get_snapshot(self, image_size: Any) -> bytes:  # noqa: ARG002
            try:
                resp = _snapshot_client().get(snap_url)
                if resp.status_code == 200 and resp.content:
                    return resp.content
            except Exception as exc:  # fall back to HAP-python's placeholder
                log.debug("HomeKit snapshot fetch failed for %s: %s", name, exc)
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
                    ffmpeg, *args[1:],
                    stdin=asyncio.subprocess.DEVNULL,
                    stdout=asyncio.subprocess.DEVNULL,
                    stderr=asyncio.subprocess.PIPE,
                    creationflags=NO_WINDOW,
                )
            except Exception as exc:
                log.warning("HomeKit video for %s could not start: %s", name, exc)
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

    options = camera_options(source_url, address or local_ip(), "ffmpeg")
    return TailcamCamera(options, driver, homekit_name(name), aid=aid)


def _firmware_revision() -> str:
    """HomeKit wants plain ``1.2.3``; drop any development suffix."""
    match = re.match(r"\d+\.\d+\.\d+", __version__)
    return match.group(0) if match else "1.0.0"


def _make_bridge(driver: Any, name: str) -> Any:
    from pyhap.accessory import Bridge

    class TailcamBridge(Bridge):
        def setup_message(self) -> None:
            """HAP-python prints the setup code here, which would put it in the
            service log. ``tailcam homekit`` and Settings show it instead."""

    bridge = TailcamBridge(driver, homekit_name(name))
    bridge.set_info_service(
        firmware_revision=_firmware_revision(), manufacturer="TailCam",
        model="TailCam", serial_number=driver.state.mac.replace(":", ""),
    )
    return bridge


def _make_driver(**options: Any) -> Any:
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
            except Exception as exc:
                self.failure = exc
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
            except Exception as exc:  # the loop must end, or its thread never does
                log.debug("HomeKit stop: %s", exc)
                self.loop.stop()

        @property
        def accessories_hash(self) -> str:
            # HAP-python leaves the names out, so a home that is already paired
            # would never hear about a renamed camera.
            names = [a.display_name for a in (self.accessory, *self.accessory.accessories.values())]
            seed = json.dumps([super().accessories_hash, __version__, names])
            return hashlib.sha512(seed.encode()).hexdigest()

    return TailcamDriver(**options)


@dataclass(frozen=True)
class _Exposed:
    """A camera as the bridge shows it. Two equal lists need no restart."""

    aid: int
    id: str
    name: str
    present: bool


class CameraNumbers:
    """Which HomeKit accessory number belongs to which camera, kept on disk.

    A paired home remembers rooms, names and automations by these numbers, so a
    number is never handed to another camera, even after its own is unplugged.
    """

    # A paired home forgets a camera's room and automations the moment the bridge
    # stops listing it. Keep listing one that did not come up after a restart.
    KEEP_MISSING_SECONDS = 7 * 86400

    def __init__(self, path: Path) -> None:
        self._path = path
        self.setup_id = ""
        self._cameras: dict[str, dict[str, Any]] = {}
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
            self.setup_id = str(data.get("setup_id", ""))
            self._cameras = {
                str(cid): {"aid": int(c["aid"]), "name": str(c["name"]), "seen": float(c["seen"])}
                for cid, c in data["cameras"].items()
            }
        except FileNotFoundError:
            pass
        except (OSError, ValueError, KeyError, TypeError, AttributeError) as exc:
            log.warning("HomeKit camera list %s could not be read: %s", path, exc)
        if not re.fullmatch(r"[0-9A-Z]{4}", self.setup_id):
            alphabet = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ"
            self.setup_id = "".join(secrets.choice(alphabet) for _ in range(4))

    def assign(self, cameras: list[tuple[str, str]], paired: bool) -> list[_Exposed]:
        """Numbers for the ``(id, name)`` cameras that are here now, in order."""
        before = len(self._cameras)
        if not paired:  # no home remembers the numbers of cameras that left
            here = {cid for cid, _ in cameras}
            self._cameras = {cid: c for cid, c in self._cameras.items() if cid in here}
        changed = len(self._cameras) != before
        for cid, name in cameras:
            entry = self._cameras.get(cid)
            if entry is None:
                # Same numbers, in the same order, that HAP-python handed out
                # before 1.11.0, so a home paired back then still matches.
                used = {c["aid"] for c in self._cameras.values()} | {1, 7}
                aid = next(n for n in range(2, len(used) + 3) if n not in used)
                entry = self._cameras[cid] = {"aid": aid, "name": "", "seen": 0.0}
            if entry["name"] != name or abs(time.time() - entry["seen"]) > 3600:
                entry.update(name=name, seen=time.time())
                changed = True
        if changed:
            self._save()
        return [_Exposed(self._cameras[cid]["aid"], cid, name, True) for cid, name in cameras]

    def missing(self, present: set[str]) -> list[_Exposed]:
        """Cameras seen in the last week that are not here now."""
        oldest = time.time() - self.KEEP_MISSING_SECONDS
        return [
            _Exposed(c["aid"], cid, c["name"], False)
            for cid, c in self._cameras.items()
            if cid not in present and c["seen"] > oldest
        ]

    def _save(self) -> None:
        payload = json.dumps({"setup_id": self.setup_id, "cameras": self._cameras}, indent=1)
        self._path.parent.mkdir(parents=True, exist_ok=True)
        fd, tmp = tempfile.mkstemp(dir=self._path.parent, prefix=".homekit.")  # mode 0600
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as fh:
                fh.write(payload)
            os.replace(tmp, self._path)
        except BaseException:
            Path(tmp).unlink(missing_ok=True)
            raise


def _computer_name(ctx: AppContext) -> str:
    return ctx.config.node.name or socket.gethostname().split(".")[0]


def _port_taken(address: str, port: int) -> bool:
    try:
        socket.create_connection((address, port), timeout=0.5).close()
        return True
    except OSError:
        pass
    # Windows sets whole ranges aside for Hyper-V, where nobody answers either.
    with socket.socket() as sock:
        if os.name == "posix":
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            sock.bind((address, port))
        except OSError:
            return True
    return False


def switched_off_here() -> bool:
    """``TAILCAM_HOMEKIT=0``: never start a bridge, whatever the settings say."""
    return os.environ.get("TAILCAM_HOMEKIT", "").strip().lower() in ("0", "false", "no", "off")


class HomeKitBridge:
    # How often to look for a new address, a new camera, or a cause that is gone.
    WATCH_SECONDS = 10.0

    def __init__(self, ctx: AppContext) -> None:
        self._ctx = ctx
        self._driver: Any = None
        self._bridge: Any = None
        self._thread: threading.Thread | None = None
        self._last_error: str | None = None
        self._lock = threading.RLock()
        self._running_plan: tuple[Any, ...] | None = None
        self._watch: threading.Thread | None = None
        self._watch_stop = threading.Event()

    @staticmethod
    def available() -> bool:
        try:
            import pyhap  # noqa: F401

            return True
        except Exception:
            return False

    @property
    def _cfg(self):
        return self._ctx.config.homekit

    def _ffmpeg(self) -> str | None:
        """The ffmpeg to run: the configured name if it resolves, else the
        bundled imageio-ffmpeg binary recordings/timelapses already use (a
        launchd agent or systemd unit rarely has Homebrew/apt on PATH)."""
        configured = (self._cfg.ffmpeg or "ffmpeg").strip()
        if shutil.which(configured):
            return shutil.which(configured)
        if configured != "ffmpeg" and Path(configured).is_file():
            return configured
        from tailcam.timelapse.ffmpeg import ffmpeg_path

        return ffmpeg_path()

    def ffmpeg_present(self) -> bool:
        # Status is polled by Settings. The startup resolver can import imageio
        # and chmod its bundled binary, so only inspect executable presence here.
        configured = (self._cfg.ffmpeg or "ffmpeg").strip()
        try:
            if shutil.which(configured):
                return True
        except (OSError, ValueError):
            pass
        from tailcam.timelapse.ffmpeg import passive_ffmpeg_present

        return passive_ffmpeg_present()

    @property
    def running(self) -> bool:
        return self._driver is not None and self._thread is not None and self._thread.is_alive()

    @staticmethod
    def _state_file() -> Path:
        return paths.config_dir() / "homekit.state"

    @staticmethod
    def _numbers_file() -> Path:
        return paths.config_dir() / "homekit-cameras.json"

    @property
    def paired(self) -> bool:
        driver = self._driver
        if driver is not None:
            return bool(driver.state.paired)
        try:
            state = json.loads(self._state_file().read_text(encoding="utf-8"))
            return bool(state["paired_clients"])
        except (OSError, ValueError, KeyError, TypeError):
            return False

    def _first_start(self, address: str) -> None:
        """HomeKit never ran here: pick a setup code, a name that says which
        computer this is, and a port that no other program (Homebridge likes the
        same one) is using."""
        # Saved into the file as it is now. This run's own settings can be older than
        # it, or come from options that were meant for this run only.
        saved = AppConfig.load()
        paths.set_media_override(self._ctx.config.storage.media_dir)  # load() moved it
        cfg = self._cfg
        cfg.pin = generate_pin()
        if cfg.bridge_name == HomeKitConfig.bridge_name and not self.paired:
            cfg.bridge_name = homekit_name(f"TailCam {_computer_name(self._ctx)}")
        ports = range(cfg.port, min(cfg.port + 20, 65536))
        cfg.port = next((p for p in ports if not _port_taken(address, p)), cfg.port)
        saved.homekit.pin = cfg.pin
        saved.homekit.bridge_name = cfg.bridge_name
        saved.homekit.port = cfg.port
        saved.save()

    def _set_damaged_state_aside(self) -> None:
        """A power cut can leave the pairing file empty or cut off. The pairing in it
        is lost either way, so start without one instead of never again."""
        path = self._state_file()
        try:
            json.loads(path.read_text(encoding="utf-8"))
        except FileNotFoundError:
            pass
        except ValueError:
            path.replace(path.with_name("homekit.state.damaged"))
            log.warning(
                "The HomeKit pairing was damaged and is lost. Remove TailCam in the Home app, "
                "then add it again."
            )

    def setup_uri(self) -> str | None:
        try:
            if self._bridge is not None:
                return self._bridge.xhm_uri()
        except Exception as exc:
            log.debug("xhm_uri failed: %s", exc)
        return None

    # -- lifecycle ---------------------------------------------------------
    def start(self) -> None:
        """Keep the bridge running from now on. Returns at once; the network may
        not be up yet when the service starts."""
        if not self._ctx.has_role("capture") or not self._cfg.enabled:
            return
        if self._watch is not None and self._watch.is_alive():
            return
        if switched_off_here():
            self.sync()  # only notes the reason for Settings
            return
        self._watch_stop = stop = threading.Event()
        self._watch = threading.Thread(
            target=self._watch_loop, args=(stop,), name="homekit-watch", daemon=True
        )
        self._watch.start()

    def _watch_loop(self, stop: threading.Event) -> None:
        while not stop.is_set():
            self.sync(stop)
            stop.wait(self.WATCH_SECONDS)

    def sync(self, stop: threading.Event | None = None) -> None:
        """Bring the bridge in line with the settings, network and cameras."""
        with self._lock:
            if stop is not None and stop.is_set():
                return  # stopped while waiting for the lock
            try:
                problem = self._why_not()
                if not problem and not valid_pin(self._cfg.pin):
                    self._first_start(lan_ip())
                plan = None if problem else self._plan()
                if self.running and plan == self._running_plan:
                    return
                self._stop_locked()
                if not problem:
                    self._start_locked()
                    self._running_plan = plan
            except Exception as exc:
                problem = self._explain(exc)
                self._stop_locked()
            if problem and problem != self._last_error:
                log.warning("HomeKit is not running. %s", problem)
            self._last_error = problem or None

    def _why_not(self) -> str:
        """Why the bridge can't run right now, as a sentence for the owner."""
        if switched_off_here():
            return "HomeKit is kept off on this computer by TAILCAM_HOMEKIT=0."
        if not self.available():
            return "The HomeKit part of TailCam is missing. Run the TailCam installer again."
        if isolated_container():
            return (
                "TailCam runs in a container that your home network can't see. "
                "Start it with host networking (Linux only), or install TailCam without Docker."
            )
        if not lan_ip():
            return "This computer is not on a home network yet. HomeKit starts when it is."
        if not self._cameras():
            return "No camera yet. Plug one in and HomeKit starts by itself."
        return ""

    def _explain(self, exc: Exception) -> str:
        if isinstance(exc, OSError) and exc.errno in (
            errno.EADDRINUSE, errno.EACCES, 10048, 10013,  # the last two are Windows
        ):
            return (
                f"Another program on this computer uses port {self._cfg.port}. Close it, or set "
                "another port under [homekit] in TailCam's config.toml and restart TailCam."
            )
        return str(exc) or type(exc).__name__

    def _cameras(self) -> list[_Exposed]:
        cams = selected_cameras(self._ctx, self._cfg.cameras)
        paired = self.paired
        numbers = CameraNumbers(self._numbers_file())
        exposed = numbers.assign([(c.id, c.name) for c in cams], paired)
        if paired:
            gone = set(self._ctx.config.cameras.hidden)
            exposed += [
                c for c in numbers.missing({c.id for c in cams})
                if c.id not in gone and (not self._cfg.cameras or c.id in self._cfg.cameras)
            ]
        return exposed

    def _plan(self) -> tuple[Any, ...]:
        """Everything the bridge is built from; a change means a restart."""
        cfg = self._cfg
        return lan_ip(), cfg.port, cfg.pin, cfg.bridge_name, cfg.ffmpeg, tuple(self._cameras())

    def _start_locked(self) -> None:
        address = lan_ip()
        persist = self._state_file()
        persist.parent.mkdir(parents=True, exist_ok=True)
        self._set_damaged_state_aside()
        driver = _make_driver(
            port=self._cfg.port,
            persist_file=str(persist),
            pincode=self._cfg.pin.encode(),
            address=address,
            # Announce on the home network only, not to Docker or a VPN.
            interface_choice=[address],
        )
        driver.state.setup_id = CameraNumbers(self._numbers_file()).setup_id
        bridge = _make_bridge(driver, self._cfg.bridge_name)
        base = local_base_url(self._ctx)
        from tailcam import hostinfo

        # HomeKit clients render at most 30 fps but 10-15 is plenty for a
        # security tile; pulling fewer, smaller JPEGs keeps the MJPEG source
        # and the transcode cheap. The camera's own stream settings still cap it.
        source_fps = 10 if hostinfo.is_low_power() else 15
        source_w = 960 if hostinfo.is_low_power() else 1280
        ffmpeg = self._ffmpeg() or self._cfg.ffmpeg
        cams = self._cameras()
        for cam in cams:
            source = mjpeg_url(base, cam.id) + f"?fps={source_fps}&w={source_w}"
            bridge.add_accessory(
                _make_camera(
                    driver, cam.name, source, snapshot_url(base, cam.id), ffmpeg,
                    aid=cam.aid, camera_id=cam.id, address=address,
                    state=self._state_reader(cam.id),
                )
            )
        driver.add_accessory(bridge)
        self._driver = driver
        self._bridge = bridge
        self._thread = threading.Thread(target=driver.start, name="homekit", daemon=True)
        self._thread.start()
        if not driver.settled.wait(20.0):
            raise TimeoutError("HomeKit did not start in time. TailCam tries again by itself.")
        if driver.failure is not None:
            raise driver.failure
        log.info(
            "HomeKit bridge '%s' started on %s:%d with %d camera(s)",
            self._cfg.bridge_name, address, self._cfg.port, len(cams),
        )

    def _state_reader(self, camera_id: str) -> Callable[[], tuple[bool, bool]]:
        def read() -> tuple[bool, bool]:
            online = self._ctx.manager.status(camera_id).value != "offline"
            return online, online and self._ctx.motion_active(camera_id)

        return read

    def _stop_locked(self) -> None:
        driver, thread = self._driver, self._thread
        self._driver = self._bridge = self._thread = self._running_plan = None
        if driver is None or thread is None:
            return
        if thread.is_alive() and driver.failure is None:
            try:
                driver.stop()
            except RuntimeError as exc:  # its loop ended in the meantime
                log.debug("HomeKit driver stop: %s", exc)
        thread.join(timeout=10.0)

    def stop(self) -> None:
        self._watch_stop.set()
        with self._lock:
            self._stop_locked()
            self._last_error = None
        watch, self._watch = self._watch, None
        if watch is not None:
            watch.join(timeout=5.0)

    def restart(self) -> None:
        self.stop()
        if self._ctx.has_role("capture") and self._cfg.enabled:
            self.sync()
            self.start()

    def reset_pairing(self) -> None:
        """Forget all paired controllers (re-pair from scratch)."""
        self.stop()
        for path in (self._state_file(), self._numbers_file()):
            try:
                path.unlink(missing_ok=True)
            except OSError as exc:
                log.debug("HomeKit state unlink: %s", exc)
        self.restart()

    # -- status ------------------------------------------------------------
    def status(self) -> dict[str, Any]:
        uri = self.setup_uri()
        error = self._last_error or ""
        if not self._ctx.has_role("capture"):
            error = (
                "This TailCam has no cameras of its own. Use HomeKit on the computer the cameras "
                "are plugged into."
            )
        return {
            "enabled": self._cfg.enabled,
            "available": self.available(),
            "ffmpeg_present": self.ffmpeg_present(),
            "running": self.running,
            "paired": self.paired,
            "pin": self._cfg.pin if valid_pin(self._cfg.pin) else "",
            "setup_uri": uri,
            "setup_qr": qr_svg(uri) if uri else None,
            "bridge_name": self._cfg.bridge_name,
            "port": self._cfg.port,
            "error": error,
            "selected": list(self._cfg.cameras),
            "cameras": [
                {"id": c.id, "name": c.name} for c in selected_cameras(self._ctx, [])
            ],
        }
