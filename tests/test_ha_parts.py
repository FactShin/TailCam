"""The parts under the Home Assistant link: finding it, the camera feed, the
sensor sender, and the command line."""

import json
import socket
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from types import SimpleNamespace

import httpx
import pytest
from typer.testing import CliRunner

from tailcam import cli
from tailcam.integrations import ha_discovery as disco
from tailcam.integrations import ha_feed
from tailcam.integrations.ha_client import LinkError, new_client
from tailcam.integrations.ha_sensors import SensorSender


# -- finding ----------------------------------------------------------------
@pytest.mark.parametrize("text,first", [
    ("192.168.1.20", "http://192.168.1.20:8123"),
    ("homeassistant.local:8123", "http://homeassistant.local:8123"),
    (" https://home.example/lovelace/0 ", "https://home.example:8123"),
    ("https://home.example:443/", "https://home.example:443"),
    ("[fd00::5]:8123", "http://[fd00::5]:8123"),
])
def test_typed_address(text, first):
    assert disco.typed_urls(text)[0] == first


@pytest.mark.parametrize("text", [
    "", "http://", "ftp://ha.local", "file:///etc/passwd", "http://me:pw@ha.local", "ha .local",
    "ha.local:port", "http://a%0d%0ab",
])
def test_typed_nonsense(text):
    with pytest.raises(LinkError, match="not an address"):
        disco.typed_urls(text)


@pytest.fixture
def web():
    """A web server answering every path with ``serve.name`` as the app's name."""

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            if server.goes_to:
                self.send_response(302)
                self.send_header("Location", server.goes_to + self.path)
                self.end_headers()
                return
            body = json.dumps({"name": server.name}).encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args): ...

    servers = []

    def serve(name="Home Assistant", goes_to=""):
        nonlocal server
        server = HTTPServer(("127.0.0.1", 0), Handler)
        server.name, server.goes_to = name, goes_to
        threading.Thread(target=server.serve_forever, daemon=True).start()
        servers.append(server)
        return f"http://127.0.0.1:{server.server_port}"

    server = None
    yield serve
    for s in servers:
        s.shutdown()
        s.server_close()


def test_only_home_assistant_is_listed(web):
    url = web()
    with new_client(2.0) as client:
        assert disco.identify(url, client) == url
    assert disco.find_typed(url + "/dashboard").url == url
    other = web("Router")
    with pytest.raises(LinkError, match="but not Home Assistant"):
        disco.find_typed(other)
    with pytest.raises(LinkError, match="Nothing answers"):
        disco.find_typed("http://127.0.0.1:1")


def test_search(web, monkeypatch):
    url = web()
    port = int(url.rsplit(":", 1)[1])
    heard = [
        disco._Heard("Beach House", "id-1", "2026.12.4", ["http://127.0.0.1:1", url]),
        disco._Heard("Gone", "id-2", "2026.1.0", ["http://127.0.0.1:1"]),
    ]
    monkeypatch.setattr(disco, "listen", lambda seconds: heard)
    assert disco.find_homes() == [disco.FoundHome("id-1", "Beach House", url, "2026.12.4")]

    # Nothing announced: the usual addresses, and the other computers on the tailnet.
    monkeypatch.setattr(disco, "listen", lambda seconds: [])
    monkeypatch.setattr(disco, "PORT", port)
    monkeypatch.setattr(disco, "lan_ip", lambda: "")
    assert [f.url for f in disco.find_homes(lambda: ["127.0.0.1"])] == [url]


def test_search_without_a_working_zeroconf(web, monkeypatch, caplog):
    url = web()
    monkeypatch.setitem(sys.modules, "zeroconf", None)  # importing it fails
    monkeypatch.setattr(disco, "PORT", int(url.rsplit(":", 1)[1]))
    monkeypatch.setattr(disco, "lan_ip", lambda: "")
    disco._cannot_listen.cache_clear()
    for _ in range(2):
        assert [f.url for f in disco.find_homes()] == [url]
    assert sum("zeroconf" in r.getMessage() for r in caplog.records) == 1


def test_searching_harder(monkeypatch):
    quiet = "http://10.1.2.77:8123"
    monkeypatch.setattr(disco, "listen", lambda seconds: [])
    monkeypatch.setattr(disco, "_local_network", lambda: ["10.1.2.76", "10.1.2.77"])
    monkeypatch.setattr(disco, "_listening", lambda ip: quiet if ip.endswith("77") else None)
    monkeypatch.setattr(disco, "identify", lambda url, client: url if url == quiet else None)
    assert disco.find_homes() == []  # never without being asked
    assert [f.url for f in disco.find_homes(deep=True)] == [quiet]


def test_search_stays_on_the_local_network(monkeypatch):
    lan = SimpleNamespace(ip="10.1.2.3", prefix=8, interface="eth0")
    monkeypatch.setattr(disco, "lan_addresses", lambda: [lan])
    tried = disco._local_network()
    assert len(tried) == 253 and "10.1.2.3" not in tried
    assert all(ip.startswith("10.1.2.") for ip in tried)


def test_announcement_addresses():
    def info(ips, **props):
        return SimpleNamespace(
            properties={k.encode(): v.encode() for k, v in props.items()},
            parsed_addresses=lambda: ips, port=8123, name="x._home-assistant._tcp.local.",
        )

    heard = disco._read_announcement(info(
        ["172.30.32.1", "fe80::1", "192.168.1.20"], location_name="My Home", uuid="u",
        version="2026.12.4", internal_url="", external_url="https://home.example",
    ))
    assert (heard.name, heard.uuid, heard.version) == ("My Home", "u", "2026.12.4")
    # The home network before a container's inner network, both before the internet.
    plain = [u for u in heard.urls if u.startswith("http://")]
    assert plain.index("http://192.168.1.20:8123") < plain.index("http://172.30.32.1:8123")
    assert heard.urls[-1] == "https://home.example"
    assert not any("fe80" in u for u in heard.urls)


# -- the feed ---------------------------------------------------------------
@pytest.fixture
def feed(context):
    context.manager.start_all()
    with socket.create_server(("127.0.0.1", 0)) as sock:
        port = sock.getsockname()[1]
    feed = ha_feed.CameraFeed(context, "127.0.0.1", port, "right-password")
    yield feed
    feed.stop()
    assert not feed.running


def test_feed_serves_pictures_and_nothing_else(context, feed):
    cam = context.manager.list()[0].descriptor.id
    login = ("tailcam", "right-password")
    base = f"http://127.0.0.1:{feed.port}"
    picture = f"{base}/stream/{cam}/snapshot.jpg"
    with httpx.Client(trust_env=False, timeout=10) as web:
        refused = web.get(picture)
        assert refused.status_code == 401 and "Basic" in refused.headers["www-authenticate"]
        for bad in (("tailcam", "wrong"), ("admin", "right-password"), ("tailcam", "")):
            assert web.get(picture, auth=bad).status_code == 401
        assert web.get(picture, auth=login).content[:2] == b"\xff\xd8"
        assert web.head(picture, auth=login).status_code == 200
        assert web.head(f"{base}/stream/nope.mjpg", auth=login).status_code == 404
        with web.stream("GET", f"{base}/stream/{cam}.mjpg", auth=login) as video:
            seen = b""
            for chunk in video.iter_bytes():
                seen += chunk
                if seen.count(b"\xff\xd8") > 1:
                    break
        for method in ("POST", "PUT", "DELETE", "PATCH", "OPTIONS"):
            assert web.request(method, picture, auth=login).status_code == 405
        for path in ("/", "/api/system", "/api/cameras", "/docs", "/openapi.json", "/settings"):
            assert web.get(base + path, auth=login).status_code == 404


def test_feed_only_for_neighbours(context):
    from fastapi.testclient import TestClient

    app = ha_feed.create_feed_app(context, "pw")
    for ip, status in (("8.8.8.8", 403), ("192.168.1.20", 404), ("100.101.1.1", 404)):
        web = TestClient(app, client=(ip, 5000))
        assert web.get("/nothing", auth=("tailcam", "pw")).status_code == status


def test_feed_refuses_bad_places(context):
    with pytest.raises(LinkError, match="no local network address"):
        ha_feed.CameraFeed(context, "8.8.8.8", 8089, "pw")
    with socket.create_server(("127.0.0.1", 0)) as taken:
        with pytest.raises(LinkError, match="feed_port"):
            ha_feed.CameraFeed(context, "127.0.0.1", taken.getsockname()[1], "pw")


# -- the sensors ------------------------------------------------------------
class Sensors:
    def __init__(self):
        self.cameras = {"cam": (True, True, False)}
        self.ok, self.got = True, {}
        self.sender = SensorSender(lambda: self.cameras, self.post, lambda: 1.0)

    def post(self, states):
        if self.ok:
            self.got.update({s["unique_id"]: s for s in states})
        return self.ok

    def wait(self, sensor, state, seconds=5.0):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            if sensor in self.got and self.got[sensor]["state"] is state:
                return self.got[sensor]
            time.sleep(0.02)
        raise AssertionError(f"{sensor} never became {state}: {self.got.get(sensor)}")


@pytest.fixture
def sensors():
    s = Sensors()
    s.sender.start()
    yield s
    s.sender.stop()


def test_motion_comes_and_goes(sensors):
    sensors.wait("cam:online", True)
    sensors.wait("cam:motion", False)
    sensors.sender.motion("cam", "person", 0.9)
    on = sensors.wait("cam:motion", True)
    assert on["attributes"] == {"camera_id": "cam", "label": "person", "confidence": 0.9}
    sensors.wait("cam:motion", False)


def test_motion_lasts_as_long_as_it_moves(sensors):
    sensors.wait("cam:motion", False)
    sensors.cameras = {"cam": (True, True, True)}
    sensors.wait("cam:motion", True)
    sensors.sender.motion("cam", "dog", 0.5)
    time.sleep(1.5)  # longer than the reset time, but it still moves
    assert sensors.got["cam:motion"]["state"] is True
    sensors.cameras = {"cam": (True, True, False)}
    sensors.wait("cam:motion", False)


def test_unknown_while_nobody_watches(sensors):
    sensors.cameras = {"cam": (False, False, False)}
    sensors.wait("cam:motion", None)
    sensors.wait("cam:online", False)


def test_missed_updates_are_sent_later(sensors, monkeypatch):
    from tailcam.integrations import ha_sensors

    monkeypatch.setattr(ha_sensors, "_RETRY", 0.1)
    sensors.wait("cam:online", True)
    sensors.ok = False
    sensors.cameras = {"cam": (False, True, False)}
    time.sleep(1.3)
    assert sensors.got["cam:online"]["state"] is True
    sensors.ok = True
    sensors.wait("cam:online", False)


def test_stopping_says_offline():
    sensors = Sensors()
    sensors.sender.start()
    sensors.wait("cam:online", True)
    sensors.sender.stop()
    assert sensors.got["cam:online"]["state"] is False
    assert sensors.got["cam:motion"]["state"] is None


# -- the command line -------------------------------------------------------
LINK = {
    "state": "not_found", "found": [], "home": None, "problem": "", "route": "",
    "feed_port": 8089, "sensors": False, "last_sync": None, "cameras": [],
}
HOME = {"name": "My Home", "url": "http://ha:8123", "version": "2026.12.4"}


@pytest.fixture
def run(monkeypatch):
    calls = []

    def start(*args, **link):
        def call(action="", timeout=60.0, **body):
            calls.append((action, body))
            return {**LINK, **link}

        monkeypatch.setattr(cli, "_ha_call", call)
        calls.clear()
        result = CliRunner().invoke(cli.app, ["homeassistant", *args])
        return result, calls

    return start


def test_cli_status(run):
    out, _ = run()
    assert out.exit_code == 0 and "not found on your network" in out.output
    out, _ = run(found=[{"id": "1", **HOME}], state="found")
    assert "found My Home (http://ha:8123)" in out.output
    assert "tailcam homeassistant connect" in out.output
    out, _ = run(state="connected", home=HOME, route="local_network", sensors=True, cameras=[
        {"camera_id": "a", "name": "Porch", "state": "added", "problem": ""},
        {"camera_id": "b", "name": "Yard", "state": "failed", "problem": "No picture."},
    ])
    assert "connected to My Home" in out.output and "1 of 2" in out.output
    assert "Yard: failed  No picture." in out.output and "with a password" in out.output
    out, _ = run(state="needs_approval", home=HOME, problem="No longer approved.")
    assert "needs your approval" in out.output and "No longer approved." in out.output


def test_cli_commands(run):
    _, calls = run("find", "--deep")
    assert calls == [("find", {"deep": True})]
    out, calls = run("connect", "ha:8123", state="found", found=[{"id": "1", **HOME}])
    assert calls[0] == ("find", {"url": "ha:8123"})
    assert "/settings#integrations" in out.output and out.exit_code == 0
    out, _ = run("connect", "ha:1", problem="Nothing answers at http://ha:1.")
    assert out.exit_code == 1 and "Nothing answers" in out.output
    _, calls = run("disconnect")
    assert calls == [("disconnect", {"remove": False})]
    _, calls = run("disconnect", "--remove")
    assert calls == [("disconnect", {"remove": True})]


def test_cli_says_when_tailcam_is_not_running(isolated_env):
    from tailcam.config import AppConfig

    config = AppConfig()
    config.server.port = 1
    config.save()
    out = CliRunner().invoke(cli.app, ["homeassistant"])
    assert out.exit_code == 1 and "tailcam start" in out.output
