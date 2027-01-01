"""Home Assistant: found at an address, approved once on its own page, kept up to date.

New in 1.11 (src/tailcam/integrations/ha_link.py and its neighbours). After the
approval a node adds each camera to Home Assistant as one of its own MJPEG
cameras, and registers one device that carries a motion and an online sensor
for every camera. It changes nothing in Home Assistant that it did not add.

The Home Assistant here is a stand-in (harness/homeassistant.py) that keeps
what it is told and, like the real one, fetches a camera's picture before it
accepts its address.

Looking for Home Assistant on the network by itself is switched off for every
node in this suite (``TAILCAM_HOMEASSISTANT=0``): a test gives its address.
"""

from __future__ import annotations

import base64
import json
import os
import stat
import subprocess
import sys
from collections.abc import Callable, Iterator
from typing import Any
from urllib.parse import parse_qsl, urlsplit

import httpx
import pytest
from harness.client import error_detail
from harness.homeassistant import HomeAssistant, fetch
from harness.node import Node, free_port, is_reference, wait_for

CAMERA_ID = "/dev/video0"
CAMERA_NAME = "Synthetic Camera"
STREAM = "/stream//dev/video0.mjpg"
STILL = "/stream//dev/video0/snapshot.jpg"
CALLBACK = "/api/integrations/homeassistant/callback"
STATUS = "/api/integrations/homeassistant"


def reference_is_1_11_0() -> bool:
    """Whether the build under test is 1.11.0, which was written against a
    stand-in and does two things a real Home Assistant (2026.2.3, the newest
    on PyPI when this was written) does not take:

    - it sends the form that adds a camera without the camera's name. The real
      one requires it and answers 400, so the approval goes through and no
      camera ever arrives;
    - it renames a camera's sensors by registering them again, which the real
      one does not show.

    Both were found by running 1.11.0 and 2.0 against a real Home Assistant.
    The stand-in now behaves as the real one does, and 2.0 is held to it.
    """
    if not is_reference():
        return False
    shown = subprocess.run(
        [sys.executable, "-c", "import tailcam; print(tailcam.__version__)"],
        capture_output=True,
        text=True,
    ).stdout.strip()
    return shown == "1.11.0"


@pytest.fixture
def home() -> Iterator[HomeAssistant]:
    home = HomeAssistant()
    # So that 1.11.0 can still be held to everything else it does, its form is
    # let through without a name. The test of the form itself does not.
    home.asks_for_name = not reference_is_1_11_0()
    yield home
    home.close()


# Why the build under test has no Home Assistant link, once that is known.
_TOO_OLD: list[str] = []


def a_node(make_node: Callable[..., Node], name: str = "ha", **kwargs: Any) -> Node:
    """A camera node, or a skip where the build under test is older than the feature."""
    if _TOO_OLD:
        pytest.skip(_TOO_OLD[0])
    config = kwargs.pop("config", {})
    config.setdefault("homeassistant", {}).setdefault("feed_port", free_port())
    node = make_node(name, synthetic_id=CAMERA_ID, config=config, **kwargs)
    version = node.system()["version"]
    if version.startswith("1.") and tuple(int(n) for n in version.split(".")[:2]) < (1, 11):
        _TOO_OLD.append(f"the reference is {version}; the Home Assistant link is new in 1.11")
        pytest.skip(_TOO_OLD[0])
    return node


def link(node: Node) -> dict[str, Any]:
    return node.client.get("/api/integrations", expect=200).json()["homeassistant"]["link"]


def connect(node: Node, home: HomeAssistant, *, wait: bool = True) -> None:
    """Press Connect in the dashboard, approve in Home Assistant, come back."""
    started = node.client.post(
        f"{STATUS}/connect", json={"url": home.url, "origin": node.url}, expect=200
    ).json()
    back = home.approve(started["authorize_url"])
    assert back.startswith(node.url + CALLBACK)
    returned = node.client.get(back.removeprefix(node.url), expect=303)
    assert returned.headers["location"] == "/settings?homeassistant=connected#integrations"
    if wait:
        wait_for(
            lambda: link(node)["state"] == "connected" and link(node)["sensors"],
            timeout=40,
            what="the node to be connected, with its sensors in Home Assistant",
        )


def sync(node: Node, **body: Any) -> dict[str, Any]:
    return node.client.post(f"{STATUS}/sync", json=body, expect=200).json()["link"]


def test_it_is_found_at_an_address_approved_once_and_given_every_camera(
    make_node: Callable[..., Node], home: HomeAssistant
) -> None:
    node = a_node(make_node)
    camera = node.camera_id()
    assert camera == CAMERA_ID

    # Nothing yet, and it says it is not looking by itself here.
    before = link(node)
    assert before["state"] == "not_found" and before["auto_search"] is False
    assert before["found"] == [] and before["home"] is None and before["cameras"] == []
    assert before["sensors"] is False and before["last_sync"] is None and before["route"] == ""

    # An address typed by hand is listed once it answers as Home Assistant.
    found = node.client.post(f"{STATUS}/find", json={"url": home.url}, expect=200).json()["link"]
    assert found["state"] == "found" and found["problem"] == ""
    assert found["found"] == [
        {"id": home.url, "name": "Home Assistant", "url": home.url, "version": ""}
    ]
    # Without a scheme or a port it is still the same place, and listed once.
    short = f"127.0.0.1:{home.port}"
    again = node.client.post(f"{STATUS}/find", json={"url": short}, expect=200).json()["link"]
    assert [f["url"] for f in again["found"]] == [home.url]
    # Something else that answers is not listed, and the reason is said.
    other = node.client.post(f"{STATUS}/find", json={"url": node.url}, expect=200).json()["link"]
    assert other["problem"] == f"Something answers at {node.url}, but not Home Assistant."
    assert [f["url"] for f in other["found"]] == [home.url]

    # Connect hands back the address of Home Assistant's own approval page.
    started = node.client.post(
        f"{STATUS}/connect", json={"url": home.url, "origin": node.url}, expect=200
    ).json()
    assert set(started) == {"authorize_url"}
    page = urlsplit(started["authorize_url"])
    asked = dict(parse_qsl(page.query))
    assert f"{page.scheme}://{page.netloc}{page.path}" == f"{home.url}/auth/authorize"
    assert asked["client_id"] == f"{node.url}/"
    assert asked["redirect_uri"] == node.url + CALLBACK
    assert asked["response_type"] == "code" and asked["code_challenge_method"] == "S256"
    assert len(asked["state"]) >= 40 and len(asked["code_challenge"]) == 43
    assert home.tokens == {} and home.of("mjpeg") == []

    # The person approves; the browser comes back; the node does the rest.
    returned = node.client.get(home.approve(started["authorize_url"])[len(node.url) :], expect=303)
    assert returned.headers["location"] == "/settings?homeassistant=connected#integrations"
    connected = wait_for(
        lambda: (now := link(node))["state"] == "connected" and now["sensors"] and now,
        timeout=40,
        what="the node to be connected",
    )
    assert connected["home"] == {"name": "My Home", "url": home.url, "version": "2026.12.4"}
    assert connected["route"] == "this_computer" and connected["problem"] == ""
    assert connected["cameras"] == [
        {"camera_id": camera, "name": CAMERA_NAME, "state": "added", "problem": ""}
    ]
    assert connected["last_sync"].endswith("+00:00") and len(connected["last_sync"]) == 25

    # The camera is one of Home Assistant's own MJPEG cameras, under its name,
    # at this node's own address (Home Assistant is on this computer).
    assert home.cameras() == {
        CAMERA_NAME: {
            "mjpeg_url": node.url + STREAM,
            "still_image_url": node.url + STILL,
            "username": "",
            "password": "",
            "verify_ssl": True,
        }
    }
    (entry,) = home.of("mjpeg")
    assert home.entity_of(entry["entry_id"]) == "camera.synthetic_camera"

    # One device, named after this node, with no use for a phone's location.
    (device,) = home.registrations
    system = node.system()
    assert device["device_name"] == "TailCam ha" and device["device_id"] == system["node_id"]
    assert (device["app_id"], device["app_name"]) == ("tailcam", "TailCam")
    assert (device["manufacturer"], device["model"]) == ("TailCam", "TailCam")
    assert device["app_version"] == system["version"] and device["supports_encryption"] is False
    assert device["os_name"] and device["os_version"]
    (app,) = home.of("mobile_app")
    tracker = f"device_tracker.{app['entry_id']}"
    assert home.entities[tracker]["disabled_by"] == "user"
    assert home.persons[0]["device_trackers"] == ["device_tracker.phone"]

    # A motion and an online sensor for the camera. Nobody watches for motion
    # yet, so that one is unknown, not "clear".
    wait_for(
        lambda: home.sensors.get(f"{camera}:online", {}).get("state") is True,
        timeout=15,
        what="the online sensor to be on",
    )
    motion, online = home.sensor_registrations
    assert motion == {
        "name": f"{CAMERA_NAME} motion",
        "type": "binary_sensor",
        "unique_id": f"{camera}:motion",
        "device_class": "motion",
        "icon": None,
        "state": None,
        "attributes": {"camera_id": camera},
    }
    assert online == {
        **motion,
        "name": f"{CAMERA_NAME} online",
        "unique_id": f"{camera}:online",
        "device_class": "connectivity",
        "state": online["state"],
    }
    assert home.sensors[f"{camera}:motion"]["state"] is None

    # What was approved is a secret: kept in a file only this user can read,
    # and in no reply and no log.
    (refresh_token,) = home.tokens
    (webhook_id,) = home.webhooks
    kept = node.config_dir / "homeassistant.json"
    saved = json.loads(kept.read_text())
    assert saved["refresh_token"] == refresh_token and saved["app"]["webhook_id"] == webhook_id
    if os.name == "posix":
        assert stat.S_IMODE(kept.stat().st_mode) == 0o600
    shown = node.client.get("/api/integrations", expect=200).text
    shown += node.client.get("/api/system", expect=200).text
    logged = node.log_path.read_text(errors="replace")
    for secret in (refresh_token, f"access-{refresh_token}", webhook_id):
        assert secret not in shown and secret not in logged


def test_the_camera_form_is_filled_in_as_home_assistant_describes_it(
    make_node: Callable[..., Node], home: HomeAssistant, request: pytest.FixtureRequest
) -> None:
    """Adding a camera asks for its name; changing one does not take a name."""
    if reference_is_1_11_0():
        request.applymarker(
            pytest.mark.xfail(
                strict=True,
                reason="1.11.0 sends no name; a real Home Assistant refuses the form",
            )
        )
    home.asks_for_name = True
    node = a_node(make_node)
    connect(node, home)
    # The first form carried the name, and Home Assistant named the entry and
    # the entity after it by itself.
    assert home.offered == [
        {
            "name": CAMERA_NAME,
            "mjpeg_url": node.url + STREAM,
            "still_image_url": node.url + STILL,
            "username": "",
            "password": "",
            "verify_ssl": True,
        }
    ]
    (entry,) = home.of("mjpeg")
    assert entry["title"] == CAMERA_NAME
    assert home.entity_of(entry["entry_id"]) == "camera.synthetic_camera"
    assert not [c for c in home.commands if c.get("new_entity_id")]

    # Home Assistant can no longer reach the node where it did: the camera is
    # pointed at the feed through the form that changes it, which has no name.
    home.unreachable = (node.url,)
    assert sync(node)["route"] == "local_network"
    assert len(home.offered) == 3 and all("name" not in offer for offer in home.offered[1:])
    assert [entry["title"] for entry in home.of("mjpeg")] == [CAMERA_NAME]
    assert link(node)["cameras"][0]["state"] == "added"


def test_the_sensors_of_a_renamed_camera_show_its_new_name(
    make_node: Callable[..., Node], home: HomeAssistant, request: pytest.FixtureRequest
) -> None:
    """Unless their owner named them in Home Assistant: then they are left alone."""
    if reference_is_1_11_0():
        request.applymarker(
            pytest.mark.xfail(
                strict=True,
                reason="1.11.0 only registers the sensors again; a real Home Assistant "
                "goes on showing their first name",
            )
        )
    node = a_node(make_node)
    camera = node.camera_id()
    connect(node, home)
    device = home.registrations[0]["device_name"]
    motion, online = f"{camera}:motion", f"{camera}:online"
    assert home.shown(motion) == f"{device} {CAMERA_NAME} motion"
    assert home.shown(online) == f"{device} {CAMERA_NAME} online"

    node.client.patch(f"/api/cameras/{camera}", json={"name": "Porch"}, expect=200)
    wait_for(
        lambda: home.shown(online) == f"{device} Porch online",
        timeout=30,
        what="the sensors to show the camera's new name",
    )
    assert home.shown(motion) == f"{device} Porch motion"

    # Its owner names one of them in Home Assistant. The next rename in
    # TailCam changes the other and leaves that one alone.
    (entity,) = [e for e in home.entities.values() if e["unique_id"].endswith("_" + motion)]
    entity["name"] = "Someone at the door"
    node.client.patch(f"/api/cameras/{camera}", json={"name": "Yard"}, expect=200)
    wait_for(
        lambda: home.shown(online) == f"{device} Yard online",
        timeout=30,
        what="the sensor nobody renamed to follow",
    )
    assert home.shown(motion) == "Someone at the door"


def test_cameras_are_kept_up_to_date_and_what_their_owner_changed_is_left_alone(
    make_node: Callable[..., Node], home: HomeAssistant
) -> None:
    node = a_node(make_node)
    camera = node.camera_id()
    connect(node, home)
    (entry,) = home.of("mjpeg")

    # A camera renamed in TailCam is renamed in Home Assistant, sensors too,
    # by itself. The short entity id it was given the first time stays.
    node.client.patch(f"/api/cameras/{camera}", json={"name": "Porch"}, expect=200)
    wait_for(
        lambda: (
            entry["title"] == "Porch"
            and home.sensors[f"{camera}:motion"]["name"] == "Porch motion"
            and home.sensors[f"{camera}:online"]["name"] == "Porch online"
        ),
        timeout=30,
        what="the new name to reach Home Assistant",
    )
    assert home.entity_of(entry["entry_id"]) == "camera.synthetic_camera"

    # A name changed in Home Assistant is its owner's, and is kept.
    entry["title"] = "My own name"
    assert sync(node)["cameras"][0]["state"] == "added"
    assert entry["title"] == "My own name"

    # A camera deleted in Home Assistant stays deleted there...
    home.delete(entry["entry_id"])
    removed = sync(node)
    assert removed["cameras"] == [
        {"camera_id": camera, "name": "Porch", "state": "removed", "problem": ""}
    ]
    assert home.of("mjpeg") == []
    # ...until someone asks for it back.
    restored = sync(node, restore=True)
    assert restored["cameras"][0]["state"] == "added"
    assert list(home.cameras()) == ["Porch"]

    # A camera removed from TailCam is removed from Home Assistant, with its sensors.
    sensors = {e for e in home.entities if e.startswith("binary_sensor.")}
    assert sensors == {f"binary_sensor.{camera}:motion", f"binary_sensor.{camera}:online"}
    node.client.delete(f"/api/cameras/{camera}", expect=200)
    wait_for(
        lambda: (
            home.of("mjpeg") == []
            and not any(e.startswith("binary_sensor.") for e in home.entities)
        ),
        timeout=30,
        what="the camera and its sensors to leave Home Assistant",
    )
    assert link(node)["cameras"] == []
    # What the node never added is untouched throughout.
    assert home.entries["sun"]["title"] == "Sun"


def test_motion_reaches_its_sensor_and_ends_by_itself(
    make_node: Callable[..., Node], home: HomeAssistant
) -> None:
    node = a_node(
        make_node,
        config={
            "homeassistant": {"motion_reset_seconds": 2},
            "motion": {"cooldown_seconds": 1.0, "auto_record": False},
        },
    )
    camera = node.camera_id()
    connect(node, home)
    sensor = f"{camera}:motion"
    assert home.sensors[sensor]["state"] is None

    node.client.patch(f"/api/cameras/{camera}", json={"motion_enabled": True}, expect=200)
    wait_for(
        lambda: home.sensors[sensor]["state"] is True, timeout=30, what="motion to be reported"
    )
    assert home.sensors[sensor]["attributes"]["camera_id"] == camera
    assert home.sensors[f"{camera}:online"]["state"] is True

    # Nobody watches any more: the sensor goes back to unknown, not to "clear".
    node.client.patch(f"/api/cameras/{camera}", json={"motion_enabled": False}, expect=200)
    wait_for(lambda: home.sensors[sensor]["state"] is None, timeout=30, what="motion to end")

    # When the node stops, it says its cameras are gone.
    node.stop()
    assert home.sensors[f"{camera}:online"]["state"] is False
    assert home.sensors[sensor]["state"] is None


def test_a_home_assistant_on_another_computer_gets_the_pictures_from_the_feed(
    make_node: Callable[..., Node], home: HomeAssistant
) -> None:
    node = a_node(make_node)
    node.camera_id()
    port = node.read_config()["homeassistant"]["feed_port"]
    # The dashboard only listens on this computer. A Home Assistant elsewhere
    # cannot reach it, which is what this one is told it cannot.
    home.unreachable = (node.url,)

    connect(node, home, wait=False)
    settled = wait_for(
        lambda: (
            (now := link(node))["cameras"]
            and now["cameras"][0]["state"] in ("added", "failed")
            and now
        ),
        timeout=40,
        what="the camera to be added over the feed, or not",
    )
    if settled["cameras"][0]["state"] == "failed":
        # Nothing to share the cameras on: the node says what to do about it.
        assert "Home Assistant cannot reach" in settled["cameras"][0]["problem"]
        pytest.skip("this computer has no address on a local network")
    (has,) = home.cameras().values()
    feed = has["mjpeg_url"].removesuffix(STREAM)
    assert urlsplit(feed).port == port and urlsplit(feed).hostname != "127.0.0.1"
    wait_for(
        lambda: link(node)["state"] == "connected", timeout=30, what="the node to be connected"
    )
    now = link(node)
    assert now["route"] == "local_network" and now["feed_port"] == port
    assert now["cameras"][0]["state"] == "added"
    (has,) = home.cameras().values()
    assert has["mjpeg_url"] == feed + STREAM and has["still_image_url"] == feed + STILL
    assert has["username"] == "tailcam_ha" and len(has["password"]) >= 40
    # It offered the address on this computer first, and the feed only after.
    assert [offer["mjpeg_url"] for offer in home.offered] == [node.url + STREAM, feed + STREAM]

    # The feed: the two pictures, to whoever has the password, read-only.
    login = (has["username"], has["password"])
    picture = httpx.get(feed + STILL, auth=login, timeout=10, trust_env=False)
    assert picture.status_code == 200 and picture.content.startswith(b"\xff\xd8")
    assert picture.headers["content-type"] == "image/jpeg"
    assert (fetch(feed + STREAM, *login) or b"").startswith(b"--")
    head = httpx.head(feed + STILL, auth=login, timeout=10, trust_env=False)
    assert head.status_code == 200 and head.headers["content-type"] == "image/jpeg"
    nobody = httpx.get(feed + STILL, timeout=10, trust_env=False)
    assert nobody.status_code == 401
    assert nobody.headers["www-authenticate"] == 'Basic realm="TailCam"'
    wrong = httpx.get(feed + STILL, auth=(login[0], "guess"), timeout=10, trust_env=False)
    assert wrong.status_code == 401
    # Only the password counts: the name says which computer an entry is for.
    other_name = httpx.get(feed + STILL, auth=("x", login[1]), timeout=10, trust_env=False)
    assert other_name.status_code == 200
    basic = "Basic " + base64.b64encode(b"not a login").decode()
    assert (
        httpx.get(feed + STILL, headers={"Authorization": basic}, trust_env=False).status_code
        == 401
    )
    written = httpx.post(feed + STILL, auth=login, timeout=10, trust_env=False)
    assert written.status_code == 405 and written.headers["allow"] == "GET, HEAD"
    # Nothing else of the node is there: not the dashboard, not the API.
    for path in ("/", "/api/system", "/api/cameras", STATUS, "/stream/nope/snapshot.jpg"):
        assert httpx.get(feed + path, auth=login, timeout=10, trust_env=False).status_code == 404
    # The password is in no reply.
    assert has["password"] not in node.client.get("/api/integrations", expect=200).text

    # It listens only while a camera in Home Assistant needs it.
    node.client.post(f"{STATUS}/disconnect", json={"remove": True}, expect=200)
    assert home.of("mjpeg") == []

    def closed() -> bool:
        try:
            httpx.get(feed + STILL, timeout=2, trust_env=False)
        except httpx.HTTPError:
            return True
        return False

    wait_for(closed, timeout=15, what="the feed to stop listening")


def test_disconnecting_ends_the_approval_and_removes_only_on_request(
    make_node: Callable[..., Node], home: HomeAssistant
) -> None:
    node = a_node(make_node)
    connect(node, home)
    kept = node.config_dir / "homeassistant.json"
    (entry,) = home.of("mjpeg")

    # Disconnect: the approval is taken back; what was added stays.
    after = node.client.post(f"{STATUS}/disconnect", json={}, expect=200).json()["link"]
    assert home.tokens == {}
    assert after["state"] == "not_found" and after["home"] is None and after["cameras"] == []
    assert after["sensors"] is False and after["route"] == ""
    assert [e["entry_id"] for e in home.of("mjpeg")] == [entry["entry_id"]]
    assert json.loads(kept.read_text())["refresh_token"] == ""

    # Connected again, it knows its own cameras: nothing is added twice.
    connect(node, home)
    assert [e["entry_id"] for e in home.of("mjpeg")] == [entry["entry_id"]]
    assert len(home.of("mobile_app")) == 1

    # Disconnect and remove: everything it added is gone, and only that.
    gone = node.client.post(f"{STATUS}/disconnect", json={"remove": True}, expect=200).json()
    assert gone["link"]["state"] == "not_found"
    assert home.tokens == {} and set(home.entries) == {"sun"}
    assert not kept.exists()


def test_an_account_that_is_no_administrator_is_turned_away(
    make_node: Callable[..., Node], home: HomeAssistant
) -> None:
    node = a_node(make_node)
    home.admin = False
    connect(node, home, wait=False)
    refused = wait_for(
        lambda: (now := link(node))["state"] == "needs_approval" and now,
        timeout=30,
        what="the node to ask for another approval",
    )
    assert refused["problem"] == (
        "That Home Assistant account is not an administrator. Press Connect and sign in with an "
        "administrator account."
    )
    # It keeps nothing of that approval, and added nothing.
    assert home.tokens == {} and home.of("mjpeg") == [] and home.of("mobile_app") == []
    assert refused["home"]["url"] == home.url and refused["sensors"] is False


def test_an_approval_starts_only_from_the_dashboard_and_ends_only_where_it_started(
    make_node: Callable[..., Node], home: HomeAssistant
) -> None:
    node = a_node(make_node)
    start = f"{STATUS}/connect"

    # The browser is sent back to the address the dashboard was opened at, so
    # that has to be the address this request came to.
    for origin in (
        "http://evil.example",
        f"http://localhost:{node.port}",
        f"{node.url}/somewhere",
        f"http://user@127.0.0.1:{node.port}",
        "ftp://127.0.0.1",
        "",
    ):
        refused = node.client.post(start, json={"url": home.url, "origin": origin}, expect=400)
        assert error_detail(refused) == (
            "Open the TailCam dashboard in a browser and press Connect there."
        ), origin
    # Not Home Assistant, or one nobody has set up yet.
    not_one = node.client.post(start, json={"url": node.url, "origin": node.url}, expect=400)
    assert error_detail(not_one) == f"Something answers at {node.url}, but not Home Assistant."
    nothing = f"http://127.0.0.1:{free_port()}"
    absent = node.client.post(start, json={"url": nothing, "origin": node.url}, expect=400)
    assert error_detail(absent) == (
        f"Nothing answers at {nothing}. Check the address and that it is running."
    )
    home.onboarded = False
    unready = node.client.post(start, json={"url": home.url, "origin": node.url}, expect=400)
    assert error_detail(unready) == (
        f"Home Assistant is not set up yet. Open {home.url} and create your account there, "
        "then press Connect again."
    )
    home.onboarded = True
    for body in ({}, {"url": home.url}, {"origin": node.url}, {"url": "x" * 301, "origin": "a"}):
        node.client.post(start, json=body, expect=422)

    # A return nobody asked for, or one Home Assistant said no to, ends nowhere.
    failed = "/settings?homeassistant=failed#integrations"
    stray = node.client.get(f"{CALLBACK}?state=made-up&code=abc", expect=303)
    assert stray.headers["location"] == failed
    assert link(node)["problem"] == "That approval is too old. Press Connect again."
    started = node.client.post(start, json={"url": home.url, "origin": node.url}, expect=200)
    state = dict(parse_qsl(urlsplit(started.json()["authorize_url"]).query))["state"]
    denied = node.client.get(f"{CALLBACK}?state={state}&error=access_denied", expect=303)
    assert denied.headers["location"] == failed
    assert link(node)["problem"] == "Home Assistant was not approved. Press Connect to try again."
    # That approval is used up: its code, arriving late, gets nothing.
    late = node.client.get(f"{CALLBACK}?state={state}&code=code1", expect=303)
    assert late.headers["location"] == failed
    assert home.tokens == {} and link(node)["state"] != "connected"

    # A code that was not made for this approval is refused by Home Assistant
    # itself (the proof that goes with it is different every time).
    first = node.client.post(start, json={"url": home.url, "origin": node.url}, expect=200).json()
    second = node.client.post(start, json={"url": home.url, "origin": node.url}, expect=200).json()
    code = dict(parse_qsl(urlsplit(home.approve(first["authorize_url"])).query))["code"]
    other = dict(parse_qsl(urlsplit(second["authorize_url"]).query))["state"]
    swapped = node.client.get(f"{CALLBACK}?state={other}&code={code}", expect=303)
    assert swapped.headers["location"] == failed and home.tokens == {}
    assert link(node)["problem"] == (
        "Home Assistant did not accept the approval. Press Connect again."
    )


def test_a_node_without_cameras_says_where_to_connect_instead(
    make_node: Callable[..., Node], home: HomeAssistant
) -> None:
    node = a_node(make_node, "shelf", roles=["storage"])
    status = link(node)
    assert status["state"] == "not_found"
    assert status["problem"] == (
        "This TailCam has no cameras of its own. Connect Home Assistant on the computer the "
        "cameras are plugged into."
    )
    refused = node.client.post(
        f"{STATUS}/connect", json={"url": home.url, "origin": node.url}, expect=503
    )
    assert refused.json()["code"] == "role_disabled" and refused.json()["role"] == "capture"
    assert home.tokens == {}
