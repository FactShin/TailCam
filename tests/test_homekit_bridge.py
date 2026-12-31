"""The HomeKit bridge as it really runs, on 127.0.0.1 and without announcing it."""

from __future__ import annotations

import asyncio
import json
import os
import socket
import sys
import threading
import time
from types import SimpleNamespace

import pytest
from typer.testing import CliRunner

from tailcam import cli, paths
from tailcam.camera.source import CameraDescriptor
from tailcam.config import AppConfig
from tailcam.integrations import base
from tailcam.integrations import homekit as hk


def until(check, timeout=10.0):
    deadline = time.monotonic() + timeout
    while not (result := check()) and time.monotonic() < deadline:
        time.sleep(0.02)
    return result


# -- on by default, and off stays off --------------------------------------
@pytest.mark.parametrize(("saved", "enabled"), [
    ({}, True),  # no [homekit] at all
    ({"homekit": {"enabled": False, "pin": ""}}, True),  # 1.10.0, never touched
    ({"homekit": {"enabled": False, "pin": "123-45-670"}}, False),  # turned off after use
    ({"homekit": {"enabled": True, "pin": "123-45-670"}}, True),
    ({"homekit": {"enabled": False}}, False),  # written by hand
])
def test_updating_turns_homekit_on_once(saved, enabled):
    assert AppConfig.from_dict({"config_version": 3, **saved}).homekit.enabled is enabled


def test_turned_off_stays_off(isolated_env):
    config = AppConfig.from_dict({"config_version": 3, "homekit": {"enabled": False, "pin": ""}})
    config.homekit.enabled = False
    config.save()
    assert AppConfig.load().homekit.enabled is False


# -- names and numbers -----------------------------------------------------
@pytest.mark.parametrize(("name", "expected"), [
    ("Front Door", "Front Door"),
    ("  Jane's cam (USB #2) ", "Jane's cam USB 2"),
    ("Türkamera_1", "Türkamera 1"),
    ("!!!", "Camera"),
])
def test_names_are_ones_apple_home_accepts(name, expected):
    assert hk.homekit_name(name) == expected


def test_camera_numbers_never_move(tmp_path):
    file = tmp_path / "homekit-cameras.json"
    cams = [(f"cam{i}", f"Camera {i}") for i in range(7)]
    exposed = hk.CameraNumbers(file).assign(cams, paired=False)
    # What HAP-python handed out before 1.11.0: 1 is the bridge and 7 is skipped.
    assert [c.aid for c in exposed] == [2, 3, 4, 5, 6, 8, 9]

    numbers = hk.CameraNumbers(file)
    left = numbers.assign([cams[4], cams[0]], paired=True)  # the others are unplugged
    assert [(c.id, c.aid) for c in left] == [("cam4", 6), ("cam0", 2)]
    assert {c.id for c in numbers.missing({"cam4", "cam0"})} == {f"cam{i}" for i in (1, 2, 3, 5, 6)}
    new = numbers.assign([cams[0], ("new", "New")], paired=True)
    assert [c.aid for c in new] == [2, 10]  # not the number of a camera that may return
    if os.name == "posix":
        assert file.stat().st_mode & 0o777 == 0o600


def test_a_camera_that_stays_away_is_dropped_after_a_week(tmp_path, monkeypatch):
    numbers = hk.CameraNumbers(tmp_path / "n.json")
    numbers.assign([("a", "A"), ("b", "B")], paired=True)
    later = time.time() + 8 * 86400
    monkeypatch.setattr(hk.time, "time", lambda: later)
    numbers.assign([("a", "A")], paired=True)
    assert numbers.missing({"a"}) == []
    assert numbers.assign([("b", "B")], paired=True)[0].aid == 3  # and still has its number


def test_nobody_remembers_the_numbers_of_an_unpaired_bridge(tmp_path):
    numbers = hk.CameraNumbers(tmp_path / "n.json")
    numbers.assign([("a", "A"), ("b", "B")], paired=False)
    assert [c.aid for c in numbers.assign([("b", "B"), ("c", "C")], paired=False)] == [3, 2]


@pytest.mark.parametrize("damaged", ["", "[]", '{"cameras": {"a": {"aid": "x"}}}'])
def test_a_damaged_number_file_starts_again(tmp_path, damaged):
    file = tmp_path / "n.json"
    file.write_text(damaged)
    assert hk.CameraNumbers(file).assign([("a", "A")], paired=True)[0].aid == 2


# -- which network ---------------------------------------------------------
@pytest.fixture
def network(monkeypatch):
    import ifaddr

    def use(out, *found):
        adapters = [
            ifaddr.Adapter(name, name, [ifaddr.IP(ip, 24, name)], index=i)
            for i, (name, ip) in enumerate(found)
        ]
        monkeypatch.setattr(base, "local_ip", lambda: out)
        monkeypatch.setattr(ifaddr, "get_adapters", lambda: adapters)

    return use


def test_picks_the_home_network(network):
    network(
        "192.168.1.20", ("lo", "127.0.0.1"), ("docker0", "172.17.0.1"),
        ("tailscale0", "100.80.1.2"), ("wg0", "10.9.0.2"), ("eth0", "10.0.0.5"),
        ("wlan0", "192.168.1.20"),
        ("eth1", "169.254.3.4"), ("br-0123456789ab", "172.18.0.1"),
    )
    assert [a.ip for a in base.lan_addresses()] == ["192.168.1.20", "10.0.0.5"]
    assert base.lan_ip() == "192.168.1.20"


def test_a_vpn_as_the_way_out_does_not_count(network):
    network("10.8.0.2", ("tun0", "10.8.0.2"), ("en0", "192.168.1.20"), ("utun3", "100.80.1.2"))
    assert base.lan_ip() == "192.168.1.20"


def test_a_virtual_switch_counts_only_as_the_way_out(network):
    network(
        "192.168.1.20", ("vEthernet (External)", "192.168.1.20"),
        ("vEthernet (WSL)", "172.20.0.1"),
    )
    assert [a.ip for a in base.lan_addresses()] == ["192.168.1.20"]


def test_no_home_network(network):
    network("127.0.0.1", ("lo", "127.0.0.1"), ("tailscale0", "100.80.1.2"))
    assert base.lan_ip() == ""


@pytest.mark.skipif(not sys.platform.startswith("linux"), reason="reads /sys")
@pytest.mark.parametrize(("files", "release", "isolated"), [
    ({}, "6.8.0", False),  # not a container
    ({".dockerenv": ""}, "6.8.0", True),  # Docker's own network
    ({".dockerenv": "", "sys/class/net/docker0/x": ""}, "6.8.0", False),  # host networking
    ({".dockerenv": "", "sys/class/net/docker0/x": ""}, "6.6.1-linuxkit", True),  # Docker Desktop
    ({".dockerenv": "", "sys/class/net/eth0/uevent": "DEVTYPE=macvlan"}, "6.8.0", False),
])
def test_isolated_container(network, monkeypatch, tmp_path, files, release, isolated):
    network("172.17.0.2", ("eth0", "172.17.0.2"))
    eth0 = {"uevent": "INTERFACE=eth0", "iflink": "9", "ifindex": "8"}
    for name, text in ({f"sys/class/net/eth0/{k}": v for k, v in eth0.items()} | files).items():
        (tmp_path / name).parent.mkdir(parents=True, exist_ok=True)
        (tmp_path / name).write_text(text)
    monkeypatch.delenv("KUBERNETES_SERVICE_HOST", raising=False)
    monkeypatch.setattr(base, "Path", lambda p: tmp_path / p.lstrip("/"))
    monkeypatch.setattr(base.platform, "release", lambda: release)
    assert base.isolated_container() is isolated


# -- the running bridge ----------------------------------------------------
class Announcer:
    """Stands in for zeroconf, which would reach the real network."""

    seen: list = []

    async def async_register_service(self, info, **_):
        self.seen.append(info)

    async def async_update_service(self, info):
        self.seen.append(info)

    async def async_unregister_service(self, info):
        pass

    async def async_close(self):
        pass


@pytest.fixture
def home(monkeypatch):
    """The address of this computer, and what was announced."""
    make = hk._make_driver
    state = SimpleNamespace(ip="127.0.0.1", announced=[])
    monkeypatch.setattr(Announcer, "seen", state.announced)
    monkeypatch.setattr(
        hk, "_make_driver", lambda **kw: make(async_zeroconf_instance=Announcer(), **kw)
    )
    monkeypatch.setattr(hk, "lan_ip", lambda: state.ip)
    monkeypatch.setattr(hk, "isolated_container", lambda: False)
    monkeypatch.setattr(hk, "_computer_name", lambda ctx: "attic-pi")
    monkeypatch.setenv("TAILCAM_HOMEKIT", "1")
    return state


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


@pytest.fixture
def bridge(home, context):
    context.config.homekit.port = free_port()
    yield context.homekit
    context.homekit.stop()
    assert not [t for t in threading.enumerate() if t.name.startswith("homekit")]


def add_camera(ctx, cid, name):
    cam = type(ctx.manager.list()[0])(CameraDescriptor(cid, name, "synthetic"), name)
    ctx.manager._cameras[cid] = cam


def accessories(bridge):
    return bridge._driver.accessory.accessories


def pretend_paired(bridge):
    bridge.stop()
    file = paths.config_dir() / "homekit.state"
    data = json.loads(file.read_text())
    data["paired_clients"] = {"5d9f1e8a-7a53-4c2d-9b0f-0f6a6f3b7c11": "00" * 32}
    data["client_properties"] = {"5d9f1e8a-7a53-4c2d-9b0f-0f6a6f3b7c11": {"permissions": 1}}
    file.write_text(json.dumps(data))


def test_first_start_needs_no_settings(bridge, home, context, capfd):
    bridge.start()
    assert until(lambda: bridge.running and home.announced)
    status = bridge.status()
    assert status["bridge_name"] == "TailCam attic-pi"  # two TailCams can be told apart
    assert hk.valid_pin(status["pin"]) and status["setup_uri"] and not status["error"]
    saved = AppConfig.load().homekit
    assert saved.enabled and saved.pin == status["pin"] and saved.port == status["port"]
    info = home.announced[0]
    assert info.parsed_addresses() == ["127.0.0.1"] and info.port == status["port"]
    assert info.name.startswith("TailCam attic-pi")

    driver = bridge._driver
    bridge.sync()
    assert bridge._driver is driver  # nothing changed, so nothing restarts
    out = capfd.readouterr()
    assert status["pin"] not in out.out + out.err


def test_first_start_saves_only_its_own_settings(bridge, context, tmp_path):
    file = AppConfig()  # changed since TailCam started, for the next start
    file.server.port, file.storage.media_dir = 9000, str(tmp_path / "later")
    file.save()
    context.config.server.port = 9111  # tailcam run --port 9111, for this run
    bridge.sync()
    saved = AppConfig.load()
    assert saved.server.port == 9000
    assert saved.homekit.pin == bridge.status()["pin"] != ""
    assert saved.homekit.bridge_name == "TailCam attic-pi"


def test_first_start_leaves_the_running_media_folder_alone(bridge, tmp_path):
    before = paths.media_dir()
    file = AppConfig()
    file.storage.media_dir = str(tmp_path / "later")
    file.save()
    bridge.sync()
    assert bridge.running and paths.media_dir() == before


@pytest.mark.parametrize("damaged", ["", '{"mac":'])
def test_a_damaged_pairing_file_starts_again(bridge, damaged):
    bridge.sync()
    pretend_paired(bridge)
    file = paths.config_dir() / "homekit.state"
    file.write_text(damaged)
    bridge.sync()
    status = bridge.status()
    assert status["running"] and not status["paired"] and not status["error"]
    assert until(lambda: file.exists() and json.loads(file.read_text())["mac"])


def test_a_hub_says_where_to_use_homekit(bridge, context, monkeypatch):
    monkeypatch.setattr(context, "has_role", lambda role: role != "capture")
    bridge.start()
    assert not bridge.running and "no cameras of its own" in bridge.status()["error"]


def test_first_start_avoids_a_port_in_use(bridge, context):
    wanted = context.config.homekit.port
    with socket.create_server(("127.0.0.1", wanted)):
        bridge.sync()
        assert bridge.running and wanted < bridge.status()["port"] < wanted + 20


def test_first_start_avoids_a_port_the_system_keeps(bridge, context):
    wanted = context.config.homekit.port
    with socket.socket() as reserved:  # bound but silent, like the ranges Windows sets aside
        reserved.bind(("127.0.0.1", wanted))
        bridge.sync()
        assert bridge.running and bridge.status()["port"] > wanted


def test_a_port_taken_later_is_explained_and_retried(bridge, context):
    bridge.sync()
    bridge.stop()
    port = context.config.homekit.port
    with socket.create_server(("127.0.0.1", port)):
        bridge.sync()
        assert not bridge.running and f"port {port}" in bridge.status()["error"]
    bridge.sync()
    assert bridge.running and not bridge.status()["error"]


def test_a_paired_bridge_keeps_its_name(bridge, context):
    bridge.sync()
    pretend_paired(bridge)
    context.config.homekit.bridge_name, context.config.homekit.pin = "TailCam", ""
    bridge.sync()
    assert bridge.status()["paired"] and bridge.status()["bridge_name"] == "TailCam"


def test_follows_the_network(bridge, home):
    home.ip = ""
    bridge.sync()
    assert not bridge.running and "not on a home network yet" in bridge.status()["error"]
    home.ip = "127.0.0.1"
    bridge.sync()
    assert bridge.running and not bridge.status()["error"]
    first = bridge._driver
    if sys.platform.startswith("linux"):  # elsewhere only 127.0.0.1 exists
        home.ip = "127.0.0.2"
        bridge.sync()
        assert bridge.running and bridge._driver is not first
        assert home.announced[-1].parsed_addresses() == ["127.0.0.2"]


def test_follows_the_cameras(bridge, context):
    bridge.sync()
    assert list(accessories(bridge)) == [2]
    pretend_paired(bridge)
    add_camera(context, "garage", "Garage")
    bridge.sync()
    assert {a: c.display_name for a, c in accessories(bridge).items()}[3] == "Garage"
    version = bridge._driver.state.config_version

    del context.manager._cameras["garage"]
    bridge.sync()  # keep its room and automations: listed, but not responding
    garage = accessories(bridge)[3]
    assert until(lambda: not garage.available)
    context.config.cameras.hidden = ["garage"]  # deleted by the owner
    bridge.sync()
    assert list(accessories(bridge)) == [2]
    assert bridge._driver.state.config_version > version


def test_motion_reaches_the_accessory(bridge, context, monkeypatch):
    moving = {"now": False}
    monkeypatch.setattr(context, "motion_active", lambda cid: moving["now"])
    monkeypatch.setattr(context.manager, "status", lambda cid: SimpleNamespace(value="online"))
    bridge.sync()
    camera = accessories(bridge)[2]
    assert camera.available and camera.motion.value is False
    for now in (True, False):
        moving["now"] = now
        assert until(lambda now=now: camera.motion.value is now)


def test_motion_sensor_number_is_the_same_with_every_hap_python(bridge):
    bridge.sync()
    camera = accessories(bridge)[2]
    assert camera.iid_manager.get_iid(camera.motion) == 101


def test_kept_off_by_the_environment(bridge, monkeypatch):
    monkeypatch.setenv("TAILCAM_HOMEKIT", "0")
    bridge.start()
    assert not bridge.running and "TAILCAM_HOMEKIT=0" in bridge.status()["error"]


def test_not_in_a_container_the_home_network_cannot_see(bridge, monkeypatch):
    monkeypatch.setattr(hk, "isolated_container", lambda: True)
    bridge.sync()
    assert not bridge.running and "host networking" in bridge.status()["error"]


def test_the_stand_in_picture_is_not_a_camera(bridge, monkeypatch):
    monkeypatch.setattr("tailcam.camera.source.use_synthetic", lambda: False)
    bridge.sync()
    assert not bridge.running and "No camera yet" in bridge.status()["error"]


def test_stop_while_starting_leaves_nothing_behind(bridge):
    for wait in (0, 0.01, 0.1, 0.3):
        bridge.start()
        time.sleep(wait)
        bridge.stop()
        assert not bridge.running


def test_switching_and_resetting_over_the_api(bridge, client):
    on = client.post("/api/integrations/homekit", json={"enabled": True}).json()
    assert on["running"] and on["setup_qr"].lstrip().startswith("<?xml")
    pretend_paired(bridge)
    assert client.get("/api/integrations").json()["homekit"]["paired"]
    assert client.post("/api/integrations/homekit/reset").json()["paired"] is False
    off = client.post("/api/integrations/homekit", json={"enabled": False}).json()
    assert not off["running"] and not off["error"]
    assert AppConfig.load().homekit.enabled is False


# -- live video ------------------------------------------------------------
STREAM = {
    "address": "127.0.0.1", "v_port": 9, "v_srtp_key": "key", "v_ssrc": 1, "v_max_bitrate": 299,
    "fps": 30, "width": 640, "height": 360,
}


@pytest.mark.skipif(os.name != "posix", reason="uses a shell script as ffmpeg")
@pytest.mark.parametrize("ends_by_itself", [False, True])
def test_live_video(bridge, tmp_path, ends_by_itself):
    ffmpeg = tmp_path / "my tools" / "ffmpeg"  # a space, as in C:\Users\Jane Doe
    ffmpeg.parent.mkdir()
    # Far more messages than a pipe holds, which stopped ffmpeg when nobody read them.
    ffmpeg.write_text(
        '#!/bin/sh\necho "$@" > "$0.args"\nhead -c 300000 /dev/zero | tr "\\0" x >&2\n'
        'touch "$0.ready"\n' + ("exit 1\n" if ends_by_itself else "exec sleep 60\n")
    )
    ffmpeg.chmod(0o755)
    bridge._ctx.config.homekit.ffmpeg = str(ffmpeg)
    bridge.sync()
    camera, loop = accessories(bridge)[2], bridge._driver.loop

    def on_loop(coroutine):
        return asyncio.run_coroutine_threadsafe(coroutine, loop).result(10)

    session = {"id": "s1", "stream_idx": 0}
    camera.sessions["s1"] = session
    assert on_loop(camera.start_stream(session, STREAM))
    assert until((tmp_path / "my tools" / "ffmpeg.ready").exists)
    args = (tmp_path / "my tools" / "ffmpeg.args").read_text()
    assert "-f mpjpeg -i http://127.0.0.1:" in args and "scale=640:360" in args
    if ends_by_itself:
        assert until(lambda: "s1" not in camera.sessions)  # not "in use" forever
    else:
        assert on_loop(camera.reconfigure_stream(session, STREAM))
        assert session["process"].returncode is None
    on_loop(camera.stop_stream(session))
    assert session["process"].returncode is not None


# -- plugged in later (Linux) ----------------------------------------------
@pytest.mark.skipif(not sys.platform.startswith("linux"), reason="only Linux looks by itself")
def test_a_camera_plugged_in_later_is_found(context, monkeypatch):
    nodes, scans = [], []
    monkeypatch.setattr("tailcam.web.context.use_synthetic", lambda: False)
    monkeypatch.setattr("glob.glob", lambda pattern: list(nodes))
    monkeypatch.setattr(context.manager, "discover", lambda: scans.append(1))
    monkeypatch.setattr(context.manager, "start_all", lambda: None)
    monkeypatch.setattr(context.manager, "status", lambda cid: SimpleNamespace(value="online"))
    monkeypatch.setattr(context, "_REDISCOVER_EVERY", 0.0)
    context._rediscover_if_offline()
    assert not scans
    nodes.append("/dev/video0")
    context._rediscover_if_offline()
    context._rediscover_if_offline()
    assert len(scans) == 1


# -- tailcam homekit -------------------------------------------------------
STATUS = {
    "enabled": True, "running": True, "paired": False, "pin": "123-45-670", "ffmpeg_present": True,
    "bridge_name": "TailCam attic-pi", "setup_uri": "X-HM://0024RCIP3WBMT", "error": "",
}


@pytest.mark.parametrize(("change", "said"), [
    ({}, "setup code 123-45-670"),
    ({"paired": True}, "is added to a home"),
    ({"enabled": False, "running": False}, "tailcam homekit on"),
    ({"running": False, "error": "No camera yet."}, "No camera yet."),
    ({"ffmpeg_present": False}, "needs ffmpeg"),
])
def test_cli_status(monkeypatch, change, said):
    monkeypatch.setattr(cli, "_homekit_status", lambda: {**STATUS, **change})
    out = CliRunner().invoke(cli.app, ["homekit"])
    assert out.exit_code == 0 and said in out.output


def test_cli_without_a_running_tailcam(isolated_env):
    config = AppConfig()
    config.server.port = 1
    config.save()
    out = CliRunner().invoke(cli.app, ["homekit"])
    assert out.exit_code == 1 and "tailcam start" in out.output
    for word, enabled in (("off", False), ("on", True)):
        out = CliRunner().invoke(cli.app, ["homekit", word])
        assert out.exit_code == 0 and word in out.output
        assert AppConfig.load().homekit.enabled is enabled
