"""Three real nodes: a hub, a capture-only camera node, a storage-only node.

This is the topology the port ships into first (PLAN.md, Milestone A): the
camera node is the one that becomes Rust while the others stay Python. The
camera uses a device-style id so every cross-node URL carries slashes.

Source: src/tailcam/cluster/, web/routes_proxy.py, web/routes_remote.py,
web/routes_fleet_v1.py, media/capture_router.py.
"""

from __future__ import annotations

import time
from collections.abc import Callable
from dataclasses import dataclass

import pytest
from harness import mjpeg
from harness.client import error_detail, identity
from harness.node import Node, wait_for

CAMERA_ID = "/dev/video0"


@dataclass
class Fleet:
    hub: Node
    cam: Node
    store: Node


@pytest.fixture(scope="module")
def fleet(make_module_node: Callable[..., Node]) -> Fleet:
    hub = make_module_node("hub", preset="hub", start=False)
    cam = make_module_node("cam", roles=["capture"], synthetic_id=CAMERA_ID, start=False)
    store = make_module_node("store", roles=["storage"], start=False)
    # Peers are listed explicitly; discovery over Tailscale is not available here.
    hub.peers = [cam.url, store.url]
    cam.peers = [store.url, hub.url]
    store.peers = [cam.url, hub.url]
    # The camera node records on the storage node instead of its own disk.
    cam.config_patch = {"storage": {"node": store.url}}
    for node in (store, cam, hub):
        node.start()
    cam.camera_id()
    for node, others in ((hub, {"cam", "store"}), (cam, {"store"}), (store, {"cam"})):
        wait_for(
            lambda node=node, others=others: (
                others <= {h["host"] for h in node.client.get("/api/hosts").json() if h["online"]}
            ),
            timeout=45,
            what=f"{node.name} discovering {sorted(others)}",
        )
    return Fleet(hub=hub, cam=cam, store=store)


def test_hub_lists_every_node_with_its_identity(fleet: Fleet) -> None:
    hosts = {h["host"]: h for h in fleet.hub.client.get("/api/hosts", expect=200).json()}
    assert set(hosts) == {"hub", "cam", "store"}
    assert hosts["hub"]["kind"] == "local" and hosts["hub"]["node_key"] == "local"
    assert hosts["hub"]["proxy_prefix"] == ""
    for name, roles in (("cam", ["capture"]), ("store", ["storage"])):
        peer = hosts[name]
        assert peer["kind"] == "peer" and peer["online"] is True
        # The key is the first DNS label of the name the peer advertises.
        assert peer["node_key"] == name
        assert peer["proxy_prefix"] == f"/proxy/{name}"
        assert peer["node_roles"] == roles
        assert peer["node_id"] == getattr(fleet, name).system()["node_id"]
        assert peer["version"] == getattr(fleet, name).system()["version"]


def test_hub_aggregates_cameras_and_tags_their_owner(fleet: Fleet) -> None:
    assert fleet.hub.client.get("/api/cameras", params={"scope": "local"}).json() == []
    (camera,) = fleet.hub.client.get("/api/cameras", expect=200).json()
    assert camera["id"] == CAMERA_ID
    assert camera["host"] == "cam"
    assert camera["proxy_prefix"] == "/proxy/cam"
    wait_for(
        lambda: (
            {h["host"]: h for h in fleet.hub.client.get("/api/hosts").json()}["cam"]["camera_count"]
            == 1
        ),
        timeout=20,
        what="camera count on the hub",
    )


def test_hub_proxies_live_video(fleet: Fleet) -> None:
    client = fleet.hub.client
    frame = client.get(f"/proxy/cam/stream/{CAMERA_ID}/snapshot.jpg?w=320", expect=200)
    assert frame.headers["content-type"] == "image/jpeg"
    assert mjpeg.jpeg_size(frame.content) == (320, 180)
    headers, parts = mjpeg.read_parts(client, f"/proxy/cam/stream/{CAMERA_ID}.mjpg?fps=5&w=320", 3)
    assert headers["content-type"] == mjpeg.CONTENT_TYPE
    assert [mjpeg.jpeg_size(part.jpeg) for part in parts] == [(320, 180)] * 3


def test_hub_proxies_camera_control(fleet: Fleet) -> None:
    url = f"/proxy/cam/api/cameras/{CAMERA_ID}"
    renamed = fleet.hub.client.patch(url, json={"name": "Via hub"}, expect=200).json()
    assert renamed["name"] == "Via hub"
    assert fleet.cam.client.get(f"/api/cameras/{CAMERA_ID}").json()["name"] == "Via hub"
    # Errors pass through with the peer's status and body.
    missing = fleet.hub.client.get("/proxy/cam/api/cameras/dev/video99", expect=404)
    assert missing.json() == {"detail": "camera not found"}


def test_proxy_refuses_what_it_cannot_authorize(fleet: Fleet) -> None:
    client = fleet.hub.client
    # The generic proxy does not carry the caller's role, so role-checked APIs
    # and anything that could chain another hop are refused before forwarding.
    assert client.get("/proxy/cam/api/v1/node/audit", expect=403).json() == {
        "detail": "management API cannot use generic proxy"
    }
    assert client.get("/proxy/cam/api%2Fv1%2Fnode/audit", expect=403)
    for path in ("/proxy/cam/mcp", "/proxy/cam/proxy/store/api/system"):
        assert client.post(path, expect=403).json() == {
            "detail": "endpoint cannot use generic proxy"
        }
    for path in ("/proxy/cam/x/%2e%2e/api/v1/node/audit", "/proxy/cam/x/%252e%252e/api/system"):
        assert client.get(path, expect=400).json() == {"detail": "invalid proxy path"}
    assert client.get("/proxy/ghost/api/system", expect=404).json() == {"detail": "unknown host"}


def test_identity_headers_are_not_forwarded_to_peers(fleet: Fleet) -> None:
    # A peer must only ever see the calling node's own identity. If the proxy
    # forwarded these, a viewer could not be told apart from the node.
    viewer = identity("viewer@example.com", roles=["viewer"])
    caps = fleet.hub.client.get(
        "/api/v1/fleet/nodes/cam/capabilities", headers=viewer, expect=200
    ).json()
    assert caps["principal"]["actor"] != "viewer@example.com"
    assert caps["node_roles"] == ["capture"]


def test_fleet_relays_reach_peer_management_apis(fleet: Fleet) -> None:
    client = fleet.hub.client
    health = client.get("/api/v1/fleet/nodes/cam/health", expect=200).json()
    assert health["host"] == "cam" and health["camera_online"] == 1
    assert client.get("/api/v1/fleet/nodes/ghost/health", expect=404).json() == {
        "detail": "unknown node"
    }
    denied = client.get(
        "/api/v1/fleet/nodes/cam/audit",
        headers=identity("v@example.com", roles=["viewer"]),
        expect=403,
    )
    assert error_detail(denied) == "admin role required"


def test_fleet_reload_is_relayed_and_audited(fleet: Fleet) -> None:
    result = fleet.hub.client.post("/api/v1/fleet/nodes/cam/actions/reload", expect=200).json()
    assert result["action"] == "node.reload" and result["result"] == "success"
    assert result["target"] == "cam"
    fleet.cam.camera_id()  # capture comes back
    actions = [entry["action"] for entry in fleet.hub.client.get("/api/v1/node/audit").json()]
    assert "fleet.node.reload" in actions
    denied = fleet.hub.client.post(
        "/api/v1/fleet/nodes/cam/actions/reload",
        headers=identity("v@example.com", roles=["viewer", "operator"]),
        expect=403,
    )
    assert error_detail(denied) == "admin role required"


def test_capture_node_holds_nothing_and_says_so(fleet: Fleet) -> None:
    client = fleet.cam.client
    for path in ("/api/media", "/api/events", "/api/timelapse"):
        assert client.get(path, params={"scope": "local"}, expect=200).json() == [], path
    storage = client.get("/api/storage", params={"scope": "local"}, expect=200).json()
    assert storage["storage_enabled"] is False
    assert storage["node"] == fleet.store.url and storage["node_online"] is True
    # Unified-storage peers ask a source node for these two things.
    assert (
        client.get("/api/v1/node/config", expect=200).json()["node_id"]
        == fleet.cam.system()["node_id"]
    )
    assert client.get("/api/v1/storage/locations", expect=200).json() == {"items": []}


@pytest.mark.ffmpeg
def test_recording_is_delegated_to_the_storage_node(fleet: Fleet) -> None:
    cam, store, hub = fleet.cam.client, fleet.store.client, fleet.hub.client
    started = cam.post(f"/api/cameras/{CAMERA_ID}/recording/start", expect=200).json()
    assert started["ok"] is True
    assert cam.get(f"/api/cameras/{CAMERA_ID}").json()["recording"] is True
    # The storage node pulls the camera's MJPEG stream and encodes it itself.
    status = store.get(f"/api/remote/cam/cameras/{CAMERA_ID}/recording", expect=200).json()
    assert status == {"recording": True}
    assert cam.post(f"/api/cameras/{CAMERA_ID}/recording/start", expect=409)

    time.sleep(3.0)
    stopped = cam.post(f"/api/cameras/{CAMERA_ID}/recording/stop", expect=200).json()
    assert stopped["ok"] is True

    (clip,) = store.get("/api/media", params={"scope": "local"}, expect=200).json()
    assert clip["id"] == stopped["media_id"]
    assert clip["camera_id"] == CAMERA_ID
    assert clip["media_type"] == "recording"
    assert clip["host"] == "store" and clip["source_host"] == "cam"
    assert clip["size_bytes"] > 0
    video = store.get(f"/media/{clip['id']}/file", expect=200)
    assert video.headers["content-type"] == "video/mp4" and video.content[4:8] == b"ftyp"

    # Nothing was written on the camera node...
    assert cam.get("/api/media", params={"scope": "local"}).json() == []
    media_dir = fleet.cam.data_dir / "media"
    assert not media_dir.exists() or not [p for p in media_dir.rglob("*") if p.is_file()]
    # ...and the hub's gallery reaches the clip on the node that owns it.
    (listed,) = [m for m in hub.get("/api/media", expect=200).json() if m["id"] == clip["id"]]
    assert listed["host"] == "store" and listed["proxy_prefix"] == "/proxy/store"
    proxied = hub.get(
        f"/proxy/store/media/{clip['id']}/file", headers={"Range": "bytes=0-15"}, expect=206
    )
    assert proxied.content == video.content[:16]
    # Deleting from any dashboard reaches the node that holds the file.
    assert hub.delete(f"/proxy/store/api/media/{clip['id']}", expect=200).json()["ok"] is True
    assert store.get("/api/media", params={"scope": "local"}).json() == []


@pytest.mark.ffmpeg
def test_timelapse_is_delegated_and_owned_by_the_storage_node(fleet: Fleet) -> None:
    cam, store, hub = fleet.cam.client, fleet.store.client, fleet.hub.client
    preflight = cam.get(f"/api/cameras/{CAMERA_ID}/timelapse/preflight", expect=200).json()
    assert preflight["camera_host"] == "cam" and preflight["capture_host"] == "store"
    assert preflight["route_status"] == "reachable"

    started = cam.post(
        f"/api/cameras/{CAMERA_ID}/timelapse/start",
        json={"name": "delegated", "interval_seconds": 0.3},
        expect=200,
    ).json()
    assert started["state"] == "capturing"
    # The response is rebased for the dashboard that asked: the owner is `store`.
    assert started["host"] == "store" and started["proxy_prefix"] == "/proxy/store"
    assert started["source_host"] == "cam"
    timelapse = started["id"]

    wait_for(
        lambda: store.get(f"/api/timelapse/{timelapse}").json()["frames_captured"] >= 3,
        timeout=30,
        what="timelapse frames on the storage node",
    )
    (listed,) = [t for t in hub.get("/api/timelapse", expect=200).json() if t["id"] == timelapse]
    assert listed["host"] == "store" and listed["proxy_prefix"] == "/proxy/store"

    assert hub.post(f"/proxy/store/api/timelapse/{timelapse}/stop", expect=200).json()["state"] in (
        "encoding",
        "complete",
    )
    done = wait_for(
        lambda: (lambda t: t if t["state"] == "complete" else None)(
            store.get(f"/api/timelapse/{timelapse}").json()
        ),
        timeout=60,
        what="timelapse encode",
    )
    assert done["has_video"] is True and done["frames_captured"] >= 3
    assert (
        store.get(f"/timelapse/{timelapse}/file", expect=200).headers["content-type"] == "video/mp4"
    )
    assert cam.get("/api/timelapse", params={"scope": "local"}).json() == []


def test_a_destination_without_the_storage_role_is_never_worked_around(make_node) -> None:
    # A refusal from the chosen destination must surface as a refusal. Falling
    # back to local disk would put footage somewhere the user did not choose.
    hub = make_node("norole", preset="hub", start=False)
    cam = make_node("lonecam", roles=["capture"], start=False)
    cam.peers = [hub.url]
    hub.peers = [cam.url]
    cam.config_patch = {"storage": {"node": hub.url}}
    hub.start()
    cam.start()
    camera = cam.camera_id()
    wait_for(
        lambda: any(h["host"] == "norole" for h in cam.client.get("/api/hosts").json()),
        timeout=45,
        what="camera node discovering the hub",
    )
    refused = cam.client.post(f"/api/cameras/{camera}/recording/start", validate=False)
    assert refused.status_code == 503, refused.text
    assert refused.json()["code"] == "role_disabled" and refused.json()["role"] == "storage"
    assert cam.client.get(f"/api/cameras/{camera}").json()["recording"] is False


def test_an_unreachable_peer_is_reported_offline_not_as_an_error(make_node) -> None:
    hub = make_node("lonely", preset="hub", start=False)
    hub.peers = ["http://127.0.0.1:9"]  # nothing listens here
    hub.start()
    hosts = hub.client.get("/api/hosts", expect=200).json()
    assert [h["host"] for h in hosts] == ["lonely"]
    assert hub.client.get("/api/cameras", expect=200).json() == []
