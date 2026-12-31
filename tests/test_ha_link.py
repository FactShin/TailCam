"""The link to Home Assistant, against the small stand-in in helpers/fake_ha.py."""

import contextlib
import json
import logging
import os
import stat
import time
from urllib.parse import parse_qsl, urlsplit

import pytest
from helpers.fake_ha import FakeHA

from tailcam import paths
from tailcam.integrations import ha_client, ha_link
from tailcam.integrations.ha_client import LinkError

HERE = "http://localhost:8088"
API = "/api/integrations/homeassistant"


def until(check, seconds=8.0):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if got := check():
            return got
        time.sleep(0.03)
    raise AssertionError("did not happen")


@pytest.fixture
def ha():
    fake = FakeHA()
    yield fake
    fake.stop()


@pytest.fixture
def link(context, monkeypatch):
    context.manager.start_all()
    cam = context.manager.list()[0].descriptor.id
    until(lambda: context.manager.status(cam).value == "online")
    link = context.ha_link
    # Each test says itself when to sync; test_runs_by_itself covers the thread.
    monkeypatch.setattr(link, "_ensure_thread", lambda: None)
    monkeypatch.setattr(ha_link, "find_homes", lambda *a, **k: [])
    return link


@pytest.fixture
def cam(context, link):
    return context.manager.list()[0].descriptor.id


def approve(link, ha):
    page = link.begin_connect(ha.url, HERE, "localhost:8088")
    query = dict(parse_qsl(urlsplit(page).query))
    return link.finish_connect(state=query["state"], code=ha.approve(query), error="")


def connect(link, ha):
    assert approve(link, ha)
    link.sync_now()
    status = link.status()
    assert status["state"] == "connected", status
    return status


def saved():
    return json.loads((paths.config_dir() / "homeassistant.json").read_text())


# -- approval ---------------------------------------------------------------
def test_approval_page_address(link, ha):
    page = link.begin_connect(ha.url + "/", HERE, "localhost:8088")
    query = dict(parse_qsl(urlsplit(page).query))
    assert page.startswith(f"{ha.url}/auth/authorize?")
    assert query["client_id"] == f"{HERE}/"
    assert query["redirect_uri"] == f"{HERE}{API}/callback"
    assert (query["response_type"], query["code_challenge_method"]) == ("code", "S256")
    assert len(query["state"]) >= 32


@pytest.mark.parametrize("origin,host", [
    ("http://evil.example", "localhost:8088"),
    ("http://localhost:9999", "localhost:8088"),
    ("http://localhost:8088/path", "localhost:8088"),
    ("http://user@localhost:8088", "user@localhost:8088"),
    ("ftp://localhost:8088", "localhost:8088"),
    ("null", "localhost:8088"),
    ("http://100.100.1.2:8088", "100.100.1.2:8088"),  # Home Assistant refuses it itself
    ("http://8.8.8.8", "8.8.8.8"),
])
def test_only_the_dashboards_own_address(link, ha, origin, host):
    with pytest.raises(LinkError):
        link.begin_connect(ha.url, origin, host)


def test_approval_works_once_and_not_for_long(link, ha):
    page = link.begin_connect(ha.url, HERE, "localhost:8088")
    query = dict(parse_qsl(urlsplit(page).query))
    code = ha.approve(query)
    assert not link.finish_connect(state="guessed", code=code, error="")
    assert link.finish_connect(state=query["state"], code=code, error="")
    assert not link.finish_connect(state=query["state"], code=code, error="")

    query = dict(parse_qsl(urlsplit(link.begin_connect(ha.url, HERE, "localhost:8088")).query))
    link._pending[query["state"]].expires = time.monotonic() - 1
    assert not link.finish_connect(state=query["state"], code=ha.approve(query), error="")


def test_refusing_the_approval(link, ha):
    query = dict(parse_qsl(urlsplit(link.begin_connect(ha.url, HERE, "localhost:8088")).query))
    assert not link.finish_connect(state=query["state"], code="", error="access_denied")
    assert "not approved" in link.status()["problem"]
    assert link.status()["home"] is None


def test_home_assistant_not_set_up_yet(link, ha):
    ha.onboarded = False
    with pytest.raises(LinkError, match="not set up yet"):
        link.begin_connect(ha.url, HERE, "localhost:8088")


def test_account_must_be_administrator(link, ha):
    ha.admin = False
    assert approve(link, ha)
    link.sync_now()
    status = link.status()
    assert status["state"] == "needs_approval"
    assert "administrator" in status["problem"]
    assert ha.tokens == {}  # the useless approval is given back


# -- adding -----------------------------------------------------------------
def test_connect_adds_cameras_and_sensors(context, link, ha, cam):
    status = connect(link, ha)
    name = context.manager.get(cam).name
    assert status["home"] == {"name": "My Home", "url": ha.url, "version": "2026.12.4"}
    assert status["cameras"][0] == {
        "camera_id": cam, "name": name, "state": "added", "problem": "",
    }
    assert status["route"] == "this_computer"
    assert status["sensors"] and status["last_sync"] and not status["problem"]
    assert ha.titles() == {c.name for c in context.manager.list()}
    assert ha_link.slugify(name) in " ".join(e for e in ha.entities if e.startswith("camera."))
    offered = ha.offered[0]
    assert offered["mjpeg_url"].startswith(f"http://127.0.0.1:{context.config.server.port}/stream/")
    assert offered["username"] == offered["password"] == ""
    until(lambda: ha.sensors[f"{cam}:online"]["state"] is True)
    assert ha.sensors[f"{cam}:online"]["device_class"] == "connectivity"
    assert ha.sensors[f"{cam}:motion"]["state"] is None  # nobody watches for motion
    # The phone part every app gets is off, and the person's own phone stays.
    assert ha.persons[0]["device_trackers"] == ["device_tracker.phone"]
    trackers = [e for e in ha.entities.values() if e["entity_id"].startswith("device_tracker.")]
    assert [t["disabled_by"] for t in trackers] == ["user"]

    before = dict(ha.entries)
    link.sync_now()
    assert ha.entries == before and ha.forms == {}  # doing it again changes nothing


def test_runs_by_itself(context, ha, monkeypatch):
    """The thread alone does everything after the approval, also after a restart."""
    monkeypatch.setattr(ha_link, "_TICK", 0.05)
    context.manager.start_all()
    link = context.ha_link
    assert approve(link, ha)
    until(lambda: link.status()["state"] == "connected" and ha.titles())
    cam = context.manager.list()[0].descriptor.id
    context.manager.rename(cam, "Porch")
    until(lambda: "Porch" in ha.titles())
    link.stop()
    again = ha_link.HomeAssistantLink(context)
    try:
        again.start()
        until(lambda: again.status()["state"] == "connected")
        assert len(ha.of("mjpeg")) == len(context.manager.list())
    finally:
        again.stop()


def test_no_search_and_no_thread_when_switched_off(context):
    context.ha_link.start()  # conftest sets TAILCAM_HOMEASSISTANT=0
    assert context.ha_link._thread is None
    assert context.ha_link.status()["state"] == "not_found"


def test_says_whether_it_looks_by_itself(context, monkeypatch):
    def looks() -> bool:
        return context.ha_link.status()["auto_search"]

    assert not looks()  # conftest sets TAILCAM_HOMEASSISTANT=0
    monkeypatch.delenv("TAILCAM_HOMEASSISTANT")
    assert looks()
    context.config.homeassistant.discover = False
    assert not looks()


def test_rename_keeps_the_entity(context, link, ha, cam):
    connect(link, ha)
    entities = set(ha.entities)
    context.manager.rename(cam, "Porch")
    link.sync_now()
    assert "Porch" in ha.titles()
    assert {e for e in ha.entities if e.startswith("camera.")} <= entities
    assert ha.sensors[f"{cam}:motion"]["name"] == "Porch motion"


def test_name_changed_in_home_assistant_stays(link, ha):
    connect(link, ha)
    entry = ha.of("mjpeg")[0]
    entry["title"] = "My own name"
    link.sync_now()
    assert "My own name" in ha.titles()


def test_deleted_in_home_assistant_stays_deleted(link, ha, cam):
    connect(link, ha)
    count = len(ha.of("mjpeg"))
    ha.delete(saved()["cameras"][cam]["entry_id"])
    for _ in range(2):
        link.sync_now()
        states = {c["camera_id"]: c["state"] for c in link.status()["cameras"]}
        assert states[cam] == "removed" and len(ha.of("mjpeg")) == count - 1
    link.sync_now(restore=True)
    assert len(ha.of("mjpeg")) == count


def test_add_again_while_the_camera_is_off(link, ha, cam, monkeypatch):
    connect(link, ha)
    ha.delete(saved()["cameras"][cam]["entry_id"])
    link.sync_now()
    with monkeypatch.context() as off:
        off.setattr(link, "_online", lambda camera_id: False)
        link.sync_now(restore=True)
        assert link.status()["cameras"][0]["state"] == "pending"
    link.sync_now()
    assert link.status()["cameras"][0]["state"] == "added" and ha.of("mjpeg")


def test_deleted_device_stays_deleted(link, ha):
    connect(link, ha)
    ha.delete(ha.of("mobile_app")[0]["entry_id"])
    link.sync_now()
    assert not link.status()["sensors"] and not ha.of("mobile_app")
    link.sync_now(restore=True)
    assert link.status()["sensors"] and len(ha.of("mobile_app")) == 1


def test_camera_deleted_in_tailcam_goes_there_too(context, link, ha, cam):
    connect(link, ha)
    entry_id = saved()["cameras"][cam]["entry_id"]
    context.manager.remove(cam)
    assert cam in context.config.cameras.hidden
    link.sync_now()
    assert entry_id not in ha.entries
    assert not [e for e in ha.entities if cam in e]


def test_camera_that_is_off_waits(context, link, ha, cam, monkeypatch):
    monkeypatch.setattr(link, "_online", lambda camera_id: False)
    connect(link, ha)
    assert link.status()["cameras"][0]["state"] == "pending"
    assert ha.of("mjpeg") == []
    monkeypatch.undo()


def test_entry_made_by_hand_is_left_alone(link, ha, cam, context):
    base = f"http://127.0.0.1:{context.config.server.port}"
    ha.options["by-hand"] = {"mjpeg_url": ha_link.mjpeg_url(base, cam)}
    status = connect(link, ha)
    assert status["cameras"][0]["state"] == "added"
    assert saved()["cameras"][cam]["entry_id"] == ""
    ha.entries["by-hand"] = {"entry_id": "by-hand", "domain": "mjpeg", "title": "Mine"}
    link.disconnect(remove=True)
    assert "by-hand" in ha.entries


def test_the_made_up_camera_stays_out(link, ha, monkeypatch):
    monkeypatch.setattr(ha_link, "use_synthetic", lambda: False)
    connect(link, ha)
    assert ha.of("mjpeg") == []


# -- how it reaches the pictures --------------------------------------------
def test_other_computer_gets_the_feed(context, link, ha, cam, monkeypatch):
    import httpx

    def fetch(data):
        got = httpx.get(
            data["still_image_url"], auth=(data["username"], data["password"]), trust_env=False
        )
        return {} if got.content[:2] == b"\xff\xd8" else {"mjpeg_url": "cannot_connect"}

    ha.check = fetch
    monkeypatch.setattr(ha_link, "_own_address", lambda ip: False)
    monkeypatch.setattr(link, "_feed_ip", lambda: "127.0.0.1")
    context.config.homeassistant.feed_port = _free_port()
    status = connect(link, ha)
    assert status["route"] == "local_network" and link._feed.running
    offered = ha.offered[-1]
    assert offered["username"].startswith("tailcam_") and len(offered["password"]) >= 32

    # The router hands out another address: same entries, new address in them.
    entries = {e["entry_id"] for e in ha.of("mjpeg")}
    context.config.homeassistant.feed_port = _free_port()
    ha.shows_pictures = False
    link.sync_now()
    ha.shows_pictures = True
    assert {e["entry_id"] for e in ha.of("mjpeg")} == entries
    port = context.config.homeassistant.feed_port
    assert all(f":{port}/" in ha.options[e]["mjpeg_url"] for e in entries)

    link.disconnect()  # the cameras stay there, so the feed has to stay too
    assert link._feed.running
    connect(link, ha)
    link.disconnect(remove=True)
    assert link._feed is None


def test_installed_again(context, link, ha, monkeypatch):
    """TailCam lost its notes. Home Assistant still has the camera, with a password
    that no longer works."""
    monkeypatch.setattr(ha_link, "_own_address", lambda ip: False)
    monkeypatch.setattr(ha_link.HomeAssistantLink, "_feed_ip", lambda self: "127.0.0.1")
    monkeypatch.setattr(ha_link.HomeAssistantLink, "_ensure_thread", lambda self: None)
    context.config.homeassistant.feed_port = _free_port()
    connect(link, ha)
    ha.entries["other"] = {"entry_id": "other", "domain": "mjpeg", "title": "Not ours"}
    ha.options["other"] = {"mjpeg_url": "http://192.168.1.7/video"}
    entries, entities = set(ha.entries), {e for e in ha.entities if e.startswith("camera.")}
    old_password = saved()["feed_password"]
    link.stop()
    (paths.config_dir() / "homeassistant.json").unlink()

    context.ha_link = again = ha_link.HomeAssistantLink(context)
    status = connect(again, ha)
    assert {c["state"] for c in status["cameras"]} == {"added"}
    assert {e["entry_id"] for e in ha.of("mjpeg")} <= entries  # nothing doubled
    assert {e for e in ha.entities if e.startswith("camera.")} == entities
    now = saved()
    assert now["feed_password"] != old_password
    for record in now["cameras"].values():
        assert ha.options[record["entry_id"]]["password"] == now["feed_password"]
    assert ha.options["other"] == {"mjpeg_url": "http://192.168.1.7/video"}
    again.disconnect(remove=True)
    assert [e["entry_id"] for e in ha.of("mjpeg")] == ["other"]


def test_old_entry_that_cannot_be_updated(context, link, ha, cam, monkeypatch):
    monkeypatch.setattr(ha_link, "_own_address", lambda ip: False)
    monkeypatch.setattr(link, "_feed_ip", lambda: "127.0.0.1")
    port = context.config.homeassistant.feed_port = _free_port()
    ha.options["hidden"] = {"mjpeg_url": ha_link.mjpeg_url(f"http://127.0.0.1:{port}", cam)}
    status = connect(link, ha)
    assert status["cameras"][0]["state"] == "failed"
    assert "delete it there" in status["cameras"][0]["problem"] and ha.forms == {}


def test_entry_of_another_tailcam_is_left_alone(context, link, ha, cam, monkeypatch):
    """The router gave this computer the address another TailCam had."""
    monkeypatch.setattr(ha_link, "_own_address", lambda ip: False)
    monkeypatch.setattr(link, "_feed_ip", lambda: "127.0.0.1")
    port = context.config.homeassistant.feed_port = _free_port()
    ha.entries["theirs"] = {"entry_id": "theirs", "domain": "mjpeg", "title": "Nursery"}
    theirs = {
        "mjpeg_url": ha_link.mjpeg_url(f"http://127.0.0.1:{port}", cam),
        "username": "tailcam_nursery", "password": "theirs",
    }
    ha.options["theirs"] = dict(theirs)
    status = connect(link, ha)
    assert status["cameras"][0]["state"] == "failed"
    assert '"Nursery". If it is an old one' in status["cameras"][0]["problem"]
    link.disconnect(remove=True)
    assert ha.options["theirs"] == theirs and "theirs" in ha.entries


def test_feed_port_taken_for_a_while(context, link, ha, monkeypatch, caplog):
    import socket

    monkeypatch.setattr(ha_link, "_own_address", lambda ip: False)
    monkeypatch.setattr(link, "_feed_ip", lambda: "127.0.0.1")
    port = context.config.homeassistant.feed_port = _free_port()
    connect(link, ha)
    link._feed.stop()
    with socket.create_server(("127.0.0.1", port)):
        for _ in range(3):
            link._tick()
        assert f"Port {port}" in link.status()["problem"]
    assert sum("in use" in r.getMessage() for r in caplog.records) == 1
    link._tick()
    assert link._feed.running and not link.status()["problem"]


def test_next_way_when_the_first_does_not_work(context, link, ha, monkeypatch):
    """Home Assistant in a container on this computer: 127.0.0.1 is itself there."""
    ha.check = lambda data: {} if data["username"] else {"mjpeg_url": "cannot_connect"}
    monkeypatch.setattr(link, "_feed_ip", lambda: "127.0.0.1")
    context.config.homeassistant.feed_port = _free_port()
    status = connect(link, ha)
    assert status["route"] == "local_network" and status["cameras"][0]["state"] == "added"
    assert [bool(o["username"]) for o in ha.offered[:2]] == [False, True]


def _free_port():
    import socket

    with socket.create_server(("127.0.0.1", 0)) as sock:
        return sock.getsockname()[1]


def test_routes_in_order(context, link, ha, monkeypatch):
    approve(link, ha)
    monkeypatch.setattr(link, "_feed_ip", lambda: "192.168.1.5")
    assert [r.name for r in link._routes()] == ["this_computer", "local_network"]
    monkeypatch.setattr(ha_link, "_own_address", lambda ip: False)
    monkeypatch.setattr(ha_link, "public_base_url", lambda ctx: "https://cam.tail1.ts.net")
    context.served = True
    assert [(r.name, r.base) for r in link._routes()] == [
        ("tailscale", "https://cam.tail1.ts.net"),
        ("local_network", f"http://192.168.1.5:{context.config.homeassistant.feed_port}"),
    ]
    context.served = False


def test_no_way_to_the_pictures(link, ha, monkeypatch):
    monkeypatch.setattr(link, "_feed_ip", lambda: "")
    ha.check = lambda data: {"mjpeg_url": "cannot_connect"}
    status = connect(link, ha)
    assert status["cameras"][0]["state"] == "failed"
    assert "network-setup" in status["cameras"][0]["problem"]
    assert len(ha.offered) == 1  # not once per camera and round
    assert ha.forms == {}


def test_file_is_only_written_when_something_changed(link, ha):
    connect(link, ha)
    file = paths.config_dir() / "homeassistant.json"
    before = file.stat().st_mtime_ns, file.stat().st_ino
    link.sync_now()
    ha.state = "STARTING"
    link.sync_now()
    assert (file.stat().st_mtime_ns, file.stat().st_ino) == before


# -- trouble ----------------------------------------------------------------
def test_home_assistant_off_and_on(link, ha, monkeypatch):
    connect(link, ha)
    entries = dict(ha.entries)
    ha.state = "STARTING"
    link.sync_now()
    status = link.status()
    assert status["state"] == "unreachable" and "starting" in status["problem"]
    assert status["home"]["url"] == ha.url
    ha.state = "RUNNING"
    link.sync_now()
    assert link.status()["state"] == "connected" and ha.entries == entries


def test_approval_taken_back(link, ha):
    connect(link, ha)
    entries = set(ha.entries)
    ha.tokens.clear()
    link._drop_api()  # as after half an hour, when the short-lived token ran out
    link.sync_now()
    status = link.status()
    assert status["state"] == "needs_approval" and status["home"] and status["problem"]
    connect(link, ha)
    assert set(ha.entries) == entries  # recognised, nothing doubled


def test_another_home_starts_fresh(link, ha):
    connect(link, ha)
    link.disconnect()
    other = FakeHA()
    try:
        connect(link, other)
        assert other.titles() == ha.titles() and link.status()["sensors"]
    finally:
        link._sender.stop()
        other.stop()


def test_sensor_part_missing(link, ha):
    ha.mobile_app = False
    status = connect(link, ha)
    assert not status["sensors"] and not status["problem"]  # may still be loading
    for _ in range(13):
        link.sync_now()
    assert "mobile_app" in link.status()["problem"]
    ha.mobile_app = True
    link.sync_now()
    assert link.status()["sensors"] and not link.status()["problem"]


def test_mqtt_already_brings_the_sensors(context, link, ha):
    class Mqtt:
        connected = True

        def stop(self): ...

    ha.entries["mqtt"] = {"entry_id": "mqtt", "domain": "mqtt", "title": "MQTT",
                          "state": "loaded", "disabled_by": None}
    context.ha_mqtt = Mqtt()
    connect(link, ha)
    assert not ha.of("mobile_app") and ha.of("mjpeg")


def test_new_address_of_home_assistant(link, ha, monkeypatch):
    """It is offered, but the approval never goes there by itself: anything on the
    network can announce itself with the same id."""
    connect(link, ha)
    home = ha_link.FoundHome("home-id", "My Home", "http://192.168.1.99:8123")
    outside = ha_link.FoundHome("home-id", "My Home", "http://evil.example:8123")
    monkeypatch.setattr(ha_link, "find_homes", lambda *a, **k: [home, outside])
    ha.state = "STARTING"
    for _ in range(6):
        link.sync_now()
    status = link.status()
    assert status["state"] == "unreachable" and home.url in status["problem"]
    assert [f["url"] for f in status["found"]] == [home.url]
    assert status["home"]["url"] == saved()["home"]["url"] == link._signed_in().url == ha.url
    ha.state = "RUNNING"
    link.sync_now()
    assert link.status()["state"] == "connected" and not link.status()["problem"]

    link._state["home"]["url"] = "https://home.example"  # no plain address in its place
    link._follow()
    assert not link._moved


def test_another_home_never_learns_the_webhook(link, ha):
    """Approved by mistake: it only said that it is the same home."""
    connect(link, ha)
    webhook = saved()["app"]["webhook_id"]
    impostor = FakeHA()
    try:
        impostor._ids = ha._ids  # so that its own ids differ
        assert approve(link, impostor)
        assert not link._post_states([{"unique_id": "x", "state": True}])
        link.sync_now()
        assert link.status()["state"] == "connected"
        link._post_states([{"unique_id": "x", "state": True}])
        assert impostor.webhooks_called and webhook not in impostor.webhooks_called
    finally:
        impostor.stop()


def test_the_socket_is_not_sent_elsewhere(monkeypatch):
    """Newer versions of websockets follow a redirect to another address."""
    import socket
    import threading

    arrived = []

    def answer(server, reply):
        with contextlib.suppress(OSError):
            sock = server.accept()[0]
            arrived.append(server)
            sock.recv(4096)
            sock.sendall(reply)
            sock.close()

    with socket.create_server(("127.0.0.1", 0)) as home, \
            socket.create_server(("127.0.0.1", 0)) as other:
        there = f"ws://127.0.0.1:{other.getsockname()[1]}/api/websocket"
        moved = f"HTTP/1.1 302 Found\r\nLocation: {there}\r\nContent-Length: 0\r\n\r\n"
        threading.Thread(target=answer, args=(home, moved.encode()), daemon=True).start()
        threading.Thread(target=answer, args=(other, b""), daemon=True).start()
        url = f"http://127.0.0.1:{home.getsockname()[1]}"
        api = ha_client.HomeAssistant(url, f"{HERE}/", "refresh")
        monkeypatch.setattr(api, "_token", lambda: "access")
        with pytest.raises(LinkError):
            api.command("auth/current_user")
        time.sleep(0.2)
        assert arrived == [home]


def test_new_token_after_the_computer_slept(link, ha, monkeypatch):
    connect(link, ha)
    api, now = link._signed_in(), time.time()
    api._access_token = "from-last-night"  # time.monotonic() stood still since then
    monkeypatch.setattr(ha_client.time, "time", lambda: now + 8 * 3600)
    assert api._token() == f"access-{saved()['refresh_token']}"


# -- disconnecting ----------------------------------------------------------
def test_disconnect_keeps_the_cameras(link, ha):
    connect(link, ha)
    link.disconnect()
    assert ha.tokens == {} and ha.of("mjpeg")
    status = link.status()
    assert status["home"] is None and status["cameras"] == []


def test_disconnect_and_remove(link, ha):
    connect(link, ha)
    link.disconnect(remove=True)
    assert list(ha.entries) == ["sun"] and ha.tokens == {}
    assert not (paths.config_dir() / "homeassistant.json").exists()


def test_remove_needs_home_assistant(link, ha):
    connect(link, ha)
    ha.stop()
    with pytest.raises(LinkError, match="not answering"):
        link.disconnect(remove=True)
    assert saved()["cameras"]  # nothing forgotten
    link.disconnect()
    assert "Security" in link.status()["problem"]


# -- secrets and the web API ------------------------------------------------
def test_secrets_stay_secret(client, link, ha, caplog):
    caplog.set_level(logging.DEBUG)
    connect(link, ha)
    link._feed_password()
    link._save()
    file = paths.config_dir() / "homeassistant.json"
    if os.name == "posix":
        assert stat.S_IMODE(file.stat().st_mode) == 0o600
    state = saved()
    # Not the stand-in's own server log: it runs in this process too.
    log = "\n".join(r.getMessage() for r in caplog.records if not r.name.startswith("uvicorn"))
    assert "api/config" in log
    shown = client.get("/api/integrations").text + log
    for secret in (state["refresh_token"], state["app"]["webhook_id"], state["feed_password"]):
        assert secret and secret not in shown


def test_web_api(client, link, ha, cam):
    assert client.get("/api/integrations").json()["homeassistant"]["link"]["state"] == "not_found"
    found = client.post(f"{API}/find", json={"url": ha.url}).json()["link"]
    assert found["state"] == "found" and found["found"][0]["url"] == ha.url

    refused = client.post(f"{API}/connect", json={"url": ha.url, "origin": "http://evil.example"})
    assert refused.status_code == 400 and "dashboard" in refused.json()["detail"]
    page = client.post(f"{API}/connect", json={"url": ha.url, "origin": HERE}).json()
    query = dict(parse_qsl(urlsplit(page["authorize_url"]).query))
    back = f"{API}/callback?state={query['state']}&code={ha.approve(query)}"
    answer = client.get(back, follow_redirects=False)
    assert answer.status_code == 303
    assert answer.headers["location"] == "/settings?homeassistant=connected#integrations"
    again = client.get(back, follow_redirects=False)
    assert "homeassistant=failed" in again.headers["location"]

    link = client.post(f"{API}/sync", json={}).json()["link"]
    assert link["state"] == "connected" and link["cameras"][0]["state"] == "added"
    ha.stop()
    stuck = client.post(f"{API}/disconnect", json={"remove": True})
    assert stuck.status_code == 409 and "not answering" in stuck.json()["detail"]
    gone = client.post(f"{API}/disconnect", json={}).json()["link"]
    assert gone["home"] is None


def test_a_bad_file_is_no_reason_to_fail(context):
    (paths.config_dir() / "homeassistant.json").write_text("{broken")
    assert ha_link.HomeAssistantLink(context).status()["state"] == "not_found"
