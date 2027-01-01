"""The HomeKit service as it really runs, on 127.0.0.1 and without announcing it.

Ported from the parts of TailCam 1.11's ``tests/test_homekit_bridge.py`` that
are about the accessories. What decides the plan (which cameras, which
numbers, which port) is the server's, and is tested there.

Needs HAP-python. Without it the file is skipped, unless
``CONFORMANCE_REQUIRE_HOMEKIT=1`` says it must run, as CI does.
"""

from __future__ import annotations

import asyncio
import os
import socket
import threading
import time
from pathlib import Path
from typing import Any

import pytest

try:
    import pyhap.const
except ImportError:
    if os.environ.get("CONFORMANCE_REQUIRE_HOMEKIT", "").strip() == "1":
        raise
    pytest.skip("HAP-python is not installed", allow_module_level=True)

from tailcam_addon import homekit_service as hk
from tailcam_addon.rpc import RpcError

STREAM_CMD = (
    "ffmpeg -fflags nobuffer -f mpjpeg -i http://127.0.0.1:1/stream/cam0.mjpg?fps=15&w=1280 "
    "-vf fps={fps},scale={width}:{height} -b:v {v_max_bitrate}k -ssrc {v_ssrc} "
    "-srtp_out_params {v_srtp_key} srtp://{address}:{v_port}?rtcpport={v_port}"
)


def until(check: Any, timeout: float = 10.0) -> Any:
    deadline = time.monotonic() + timeout
    while not (result := check()) and time.monotonic() < deadline:
        time.sleep(0.02)
    return result


class Announcer:
    """Stands in for zeroconf, which would reach the real network."""

    seen: list[Any] = []

    async def async_register_service(self, info: Any, **_: Any) -> None:
        self.seen.append(info)

    async def async_update_service(self, info: Any) -> None:
        self.seen.append(info)

    async def async_unregister_service(self, info: Any) -> None:
        pass

    async def async_close(self) -> None:
        pass


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def camera(aid: int, camera_id: str, name: str) -> dict[str, Any]:
    return {
        "aid": aid,
        "id": camera_id,
        "name": name,
        "snapshot": "http://127.0.0.1:1/snapshot.jpg",
        "stream_cmd": STREAM_CMD,
    }


@pytest.fixture
def announced(monkeypatch: pytest.MonkeyPatch) -> list[Any]:
    make = hk._make_driver
    seen: list[Any] = []
    monkeypatch.setattr(Announcer, "seen", seen)
    monkeypatch.setattr(
        hk,
        "_make_driver",
        lambda version, **kw: make(version, async_zeroconf_instance=Announcer(), **kw),
    )
    monkeypatch.setenv("TAILCAM_VERSION", "2.0.0-alpha.1")
    return seen


@pytest.fixture
def plan(tmp_path: Path) -> dict[str, Any]:
    return {
        "port": free_port(),
        "pin": "031-45-154",
        "bridge_name": "TailCam attic-pi",
        "persist_file": str(tmp_path / "homekit.state"),
        "address": "127.0.0.1",
        "setup_id": "AB12",
        "ffmpeg": "ffmpeg",
        "cameras": [
            camera(2, "cam0", "Front Door"),
            camera(5, "/dev/video2", "Jane's cam (USB #2)"),
        ],
    }


@pytest.fixture
def bridge(announced: list[Any]) -> Any:
    bridge = hk.Bridge()
    yield bridge
    bridge.stop({})
    assert not [t for t in threading.enumerate() if t.name.startswith("homekit")]


def accessories(bridge: hk.Bridge) -> dict[int, Any]:
    return bridge._driver.accessory.accessories


@pytest.mark.parametrize(
    ("name", "expected"),
    [
        ("Front Door", "Front Door"),
        ("  Jane's cam (USB #2) ", "Jane's cam USB 2"),
        ("Türkamera_1", "Türkamera 1"),
        ("!!!", "Camera"),
    ],
)
def test_names_are_ones_apple_home_accepts(name: str, expected: str) -> None:
    assert hk.homekit_name(name) == expected


@pytest.mark.parametrize(
    ("version", "firmware"),
    [("2.0.0-alpha.1", "2.0.0"), ("1.11.0", "1.11.0"), ("", "1.0.0"), ("dev", "1.0.0")],
)
def test_the_firmware_is_a_plain_version(version: str, firmware: str) -> None:
    assert hk.firmware_revision(version) == firmware


def test_it_runs_to_the_plan(bridge: hk.Bridge, plan: dict[str, Any], announced: list[Any]) -> None:
    status = bridge.start(plan)
    assert status["running"] and not status["paired"]
    assert status["setup_uri"].startswith("X-HM://")
    assert status["setup_qr"].lstrip().startswith("<?xml")
    info = announced[0]
    assert info.parsed_addresses() == ["127.0.0.1"] and info.port == plan["port"]
    assert info.name.startswith("TailCam attic-pi")
    # The numbers and the names are the server's; the names are made acceptable.
    assert {aid: a.display_name for aid, a in accessories(bridge).items()} == {
        2: "Front Door",
        5: "Jane's cam USB 2",
    }
    driver = bridge._driver
    assert driver.state.setup_id == "AB12"
    assert driver.accessory.display_name == "TailCam attic-pi"

    # The same bridge has the same QR code after a restart.
    again = bridge.start(plan)
    assert again["setup_uri"] == status["setup_uri"]
    assert bridge._driver is not driver


def test_the_setup_code_stays_out_of_the_log(
    bridge: hk.Bridge, plan: dict[str, Any], capfd: pytest.CaptureFixture[str]
) -> None:
    bridge.start(plan)
    out = capfd.readouterr()
    assert plan["pin"] not in out.out + out.err


def test_motion_and_absence_reach_the_accessory(bridge: hk.Bridge, plan: dict[str, Any]) -> None:
    bridge.start(plan)
    front = accessories(bridge)[2]
    other = accessories(bridge)[5]
    assert front.available and front.motion.value is False
    bridge.follow({"cameras": {"cam0": [True, True], "/dev/video2": [True, False]}})
    assert until(lambda: front.motion.value is True)
    assert other.motion.value is False
    bridge.follow({"cameras": {"cam0": [True, False]}})
    assert until(lambda: front.motion.value is False)
    # Unplugged: still listed, so the home keeps its room, but not responding.
    bridge.follow({"cameras": {"cam0": [False, True]}})
    assert until(lambda: not front.available)
    assert front.motion.value is False and other.available
    # A camera the bridge does not have is nobody's business.
    bridge.follow({"cameras": {"gone": [True, True]}})


def test_motion_sensor_number_is_the_same_with_every_hap_python(
    bridge: hk.Bridge, plan: dict[str, Any]
) -> None:
    bridge.start(plan)
    front = accessories(bridge)[2]
    assert front.iid_manager.get_iid(front.motion) == 101


def test_a_port_in_use_is_explained(bridge: hk.Bridge, plan: dict[str, Any]) -> None:
    with socket.create_server(("127.0.0.1", plan["port"])):
        with pytest.raises(RpcError) as refused:
            bridge.start(plan)
        assert refused.value.message == (
            f"Another program on this computer uses port {plan['port']}. Close it, or set "
            "another port under [homekit] in TailCam's config.toml and restart TailCam."
        )
        assert not bridge.status({})["running"]
        assert not [t for t in threading.enumerate() if t.name.startswith("homekit")]
    assert bridge.start(plan)["running"]


def test_a_paired_home_hears_about_a_new_name(bridge: hk.Bridge, plan: dict[str, Any]) -> None:
    bridge.start(plan)
    before = bridge._driver.state.config_version
    bridge.start(plan)
    assert bridge._driver.state.config_version == before  # nothing changed
    plan["cameras"][0]["name"] = "Porch"
    bridge.start(plan)
    assert bridge._driver.state.config_version > before


def test_stopping_leaves_nothing_behind(bridge: hk.Bridge, plan: dict[str, Any]) -> None:
    for _ in range(3):
        assert bridge.start(plan)["running"]
        bridge.stop({})
        assert not bridge.status({})["running"]
        assert bridge.status({})["setup_uri"] is None
        assert not [t for t in threading.enumerate() if t.name.startswith("homekit")]
    bridge.follow({"cameras": {"cam0": [True, True]}})  # nothing to tell


def test_an_old_library_is_refused(
    bridge: hk.Bridge, plan: dict[str, Any], monkeypatch: pytest.MonkeyPatch
) -> None:
    # Before 5.2 anyone on the network could pair without the setup code.
    monkeypatch.setattr(pyhap.const, "MAJOR_VERSION", 4)
    monkeypatch.setattr(pyhap.const, "MINOR_VERSION", 9)
    with pytest.raises(RpcError) as refused:
        bridge.start(plan)
    assert refused.value.message == hk.TOO_OLD
    assert not bridge.status({})["running"]


STREAM = {
    "address": "127.0.0.1",
    "v_port": 9,
    "v_srtp_key": "key",
    "v_ssrc": 1,
    "v_max_bitrate": 299,
    "fps": 30,
    "width": 640,
    "height": 360,
}


@pytest.mark.skipif(os.name != "posix", reason="uses a shell script as ffmpeg")
@pytest.mark.parametrize("ends_by_itself", [False, True])
def test_live_video(
    bridge: hk.Bridge, plan: dict[str, Any], tmp_path: Path, ends_by_itself: bool
) -> None:
    ffmpeg = tmp_path / "my tools" / "ffmpeg"  # a space, as in C:\Users\Jane Doe
    ffmpeg.parent.mkdir()
    # Far more messages than a pipe holds, which stopped ffmpeg when nobody read them.
    ffmpeg.write_text(
        '#!/bin/sh\necho "$@" > "$0.args"\nhead -c 300000 /dev/zero | tr "\\0" x >&2\n'
        'touch "$0.ready"\n' + ("exit 1\n" if ends_by_itself else "exec sleep 60\n")
    )
    ffmpeg.chmod(0o755)
    plan["ffmpeg"] = str(ffmpeg)
    bridge.start(plan)
    front, loop = accessories(bridge)[2], bridge._driver.loop

    def on_loop(coroutine: Any) -> Any:
        return asyncio.run_coroutine_threadsafe(coroutine, loop).result(10)

    session: dict[str, Any] = {"id": "s1", "stream_idx": 0}
    front.sessions["s1"] = session
    assert on_loop(front.start_stream(session, STREAM))
    assert until((tmp_path / "my tools" / "ffmpeg.ready").exists)
    args = (tmp_path / "my tools" / "ffmpeg.args").read_text()
    assert "-f mpjpeg -i http://127.0.0.1:1/stream/cam0.mjpg" in args and "scale=640:360" in args
    assert "srtp://127.0.0.1:9?rtcpport=9" in args
    if ends_by_itself:
        assert until(lambda: "s1" not in front.sessions)  # not "in use" forever
    else:
        assert on_loop(front.reconfigure_stream(session, STREAM))
        assert session["process"].returncode is None
    on_loop(front.stop_stream(session))
    assert session["process"].returncode is not None


def test_video_to_something_that_is_not_an_address_does_not_start(
    bridge: hk.Bridge, plan: dict[str, Any]
) -> None:
    bridge.start(plan)
    front, loop = accessories(bridge)[2], bridge._driver.loop
    session: dict[str, Any] = {"id": "s1", "stream_idx": 0}
    started = asyncio.run_coroutine_threadsafe(
        front.start_stream(session, {**STREAM, "address": "-y /tmp/x"}), loop
    ).result(10)
    assert started is False and "process" not in session
