import threading
import time
from pathlib import Path

import cv2
import numpy as np

from tailcam.camera.frame import FrameBuffer


def test_list_cameras_returns_synthetic(client):
    resp = client.get("/api/cameras")
    assert resp.status_code == 200
    cams = resp.json()
    assert len(cams) >= 1
    assert cams[0]["backend"] == "synthetic"


def test_system_info(client):
    resp = client.get("/api/system")
    assert resp.status_code == 200
    body = resp.json()
    assert "version" in body
    assert body["local_url"].startswith("http://localhost")


def test_update_ai_config(client, context):
    assert client.get("/api/ai").json()["enabled"] is False

    # Enable + set model/URL via the UI endpoint (127.0.0.1:1 = instant refusal).
    resp = client.post(
        "/api/ai",
        json={"enabled": True, "model": "llava", "base_url": "http://127.0.0.1:1/"},
    )
    assert resp.status_code == 200, resp.text
    body = resp.json()
    assert body["enabled"] is True
    assert body["model"] == "llava"
    assert body["base_url"] == "http://127.0.0.1:1"  # trailing slash stripped

    # Persisted to the live config the analyzer reads — takes effect immediately.
    assert context.config.ai.enabled is True
    assert context.config.ai.model == "llava"
    assert context.analyzer.enabled is True

    # Toggle off; blank fields are ignored (model unchanged).
    off = client.post("/api/ai", json={"enabled": False, "model": ""}).json()
    assert off["enabled"] is False and off["model"] == "llava"
    assert context.config.ai.enabled is False


def test_rename_camera(client):
    cam_id = client.get("/api/cameras").json()[0]["id"]
    resp = client.patch(f"/api/cameras/{cam_id}", json={"name": "Front Door"})
    assert resp.status_code == 200
    assert resp.json()["name"] == "Front Door"


def test_update_settings(client):
    cam_id = client.get("/api/cameras").json()[0]["id"]
    resp = client.patch(
        f"/api/cameras/{cam_id}",
        json={"properties": {"width": 640, "height": 480}, "transform": {"rotation": 90}},
    )
    assert resp.status_code == 200
    body = resp.json()
    assert body["transform"]["rotation"] == 90


def test_snapshot_creates_media(client):
    cam_id = client.get("/api/cameras").json()[0]["id"]
    resp = client.post(f"/api/cameras/{cam_id}/snapshot")
    assert resp.status_code == 200
    media_id = resp.json()["media_id"]
    assert media_id is not None

    listing = client.get("/api/media").json()
    assert any(m["id"] == media_id and m["media_type"] == "snapshot" for m in listing)

    # The file is downloadable.
    fileresp = client.get(f"/media/{media_id}/file")
    assert fileresp.status_code == 200
    assert fileresp.headers["content-type"].startswith("image/")


def test_recording_lifecycle(client):
    cam_id = client.get("/api/cameras").json()[0]["id"]
    start = client.post(f"/api/cameras/{cam_id}/recording/start")
    assert start.status_code == 200
    time.sleep(1.0)  # capture a few frames
    stop = client.post(f"/api/cameras/{cam_id}/recording/stop")
    assert stop.status_code == 200
    assert stop.json()["media_id"] is not None


def test_snapshots_are_of_now(client, context, monkeypatch):
    """Nothing is decoded while nobody watches, so the last frame can be an hour old."""
    cam = client.get("/api/cameras").json()[0]["id"]
    picture = f"/stream/{cam}/snapshot.jpg"
    buffer = FrameBuffer()
    monkeypatch.setattr(context.manager, "get_buffer", lambda camera_id: buffer)
    for take in (lambda: client.get(picture).content,
                 lambda: Path(context.snapshots.capture(cam).path).read_bytes()):
        buffer.publish(np.zeros((48, 64, 3), np.uint8)).timestamp -= 3600
        white = np.full((48, 64, 3), 255, np.uint8)
        threading.Timer(0.3, buffer.publish, [white]).start()
        assert cv2.imdecode(np.frombuffer(take(), np.uint8), 0).mean() > 200

    buffer.latest().timestamp -= 3600  # and now it is unplugged
    gone = client.get(picture)
    assert gone.status_code == 503 and gone.content == b""


def test_snapshot_jpg_endpoint(client):
    cam_id = client.get("/api/cameras").json()[0]["id"]
    resp = client.get(f"/stream/{cam_id}/snapshot.jpg")
    assert resp.status_code == 200
    assert resp.headers["content-type"] == "image/jpeg"
    assert len(resp.content) > 100


def test_delete_media(client):
    cam_id = client.get("/api/cameras").json()[0]["id"]
    media_id = client.post(f"/api/cameras/{cam_id}/snapshot").json()["media_id"]
    resp = client.delete(f"/api/media/{media_id}")
    assert resp.status_code == 200
    assert client.get(f"/media/{media_id}/file").status_code == 404


def test_pages_render(client):
    for path in ("/", "/gallery", "/events"):
        assert client.get(path).status_code == 200


def test_cameras_come_online_without_stream_request(client):
    """Regression: workers must start eagerly. The dashboard only streams
    cameras that report online, so if workers waited for a stream request the
    UI would deadlock with every camera stuck 'offline'."""
    deadline = time.time() + 5.0
    status = "offline"
    while time.time() < deadline:
        status = client.get("/api/cameras").json()[0]["status"]
        if status == "online":
            break
        time.sleep(0.1)
    assert status == "online"


def test_restart_camera(client):
    cam_id = client.get("/api/cameras").json()[0]["id"]
    assert client.post(f"/api/cameras/{cam_id}/restart").status_code == 200


def test_delete_camera_hides_it(client, context):
    cam_id = client.get("/api/cameras").json()[0]["id"]
    assert client.delete(f"/api/cameras/{cam_id}").status_code == 200
    # Gone from the list and recorded as hidden.
    assert all(c["id"] != cam_id for c in client.get("/api/cameras").json())
    assert cam_id in context.config.cameras.hidden
    # Refresh must not bring it back…
    client.post("/api/cameras/refresh")
    assert all(c["id"] != cam_id for c in client.get("/api/cameras").json())
    # …but restore-hidden does.
    restored = client.post("/api/cameras/restore-hidden").json()
    assert any(c["id"] == cam_id for c in restored)
    assert context.config.cameras.hidden == []


def test_system_reload(client):
    assert client.post("/api/system/reload").status_code == 200


def test_security_headers_present(client):
    h = client.get("/api/system").headers
    assert h["x-content-type-options"] == "nosniff"
    assert "content-security-policy" in h
    assert h["x-frame-options"] == "SAMEORIGIN"


def test_cross_origin_mutation_blocked(client):
    cam_id = client.get("/api/cameras").json()[0]["id"]
    snap = f"/api/cameras/{cam_id}/snapshot"
    lh = {"host": "localhost:8088"}
    # A foreign Origin (drive-by / CSRF) is rejected on mutations…
    bad = client.post(snap, headers={**lh, "origin": "https://evil.example"})
    assert bad.status_code == 403
    # …while localhost / same-origin is allowed.
    ok = client.post(snap, headers={**lh, "origin": "http://localhost:8088"})
    assert ok.status_code in (200, 503)  # 503 only if no frame yet


def test_dns_rebinding_host_blocked(client):
    cam_id = client.get("/api/cameras").json()[0]["id"]
    snap = f"/api/cameras/{cam_id}/snapshot"
    # DNS rebinding: attacker hostname rebound to loopback → sent as Host, no
    # Origin. The Host allowlist must reject it even without an Origin header.
    rebind = client.post(snap, headers={"host": "evil.example:8088"})
    assert rebind.status_code == 403
    # An IP-literal Host (LAN / tailnet / loopback access) is allowed — a bare
    # IP can't be a rebinding victim.
    ip_ok = client.post(snap, headers={"host": "192.168.1.5:8088"})
    assert ip_ok.status_code in (200, 503)
    # Tailnet MagicDNS host is allowed.
    ts_ok = client.post(snap, headers={"host": "mac-mini.tail0.ts.net:8443"})
    assert ts_ok.status_code in (200, 503)


def test_foreign_ip_origin_blocked(client):
    # A drive-by page served from a bare public IP: the Host is our own
    # loopback, but the Origin is a *different* IP. An IP Origin is trusted
    # only when it equals the request Host, so this cross-origin POST is
    # blocked (plain CSRF, not rebinding).
    cam_id = client.get("/api/cameras").json()[0]["id"]
    snap = f"/api/cameras/{cam_id}/snapshot"
    bad = client.post(snap, headers={"host": "127.0.0.1:8088", "origin": "http://203.0.113.9"})
    assert bad.status_code == 403
    # …but the dashboard's own same-IP origin is allowed (LAN access).
    ok = client.post(snap, headers={"host": "192.168.1.5:8088", "origin": "http://192.168.1.5:8088"})
    assert ok.status_code in (200, 503)


def test_disabling_motion_closes_open_event(client, context):
    """Regression: toggling motion off mid-event left it 'ongoing' forever."""
    cam_id = client.get("/api/cameras").json()[0]["id"]
    client.patch(f"/api/cameras/{cam_id}", json={"motion_enabled": True})
    # The synthetic camera has a moving square, so an event opens quickly.
    deadline = time.time() + 8.0
    while time.time() < deadline:
        events = client.get("/api/events").json()
        if events:
            break
        time.sleep(0.2)
    assert events, "synthetic motion should have opened an event"
    client.patch(f"/api/cameras/{cam_id}", json={"motion_enabled": False})
    events = client.get("/api/events").json()
    assert all(e["end_ts"] is not None for e in events), "no event may stay 'ongoing'"


def test_startup_closes_stale_events(store):
    from tailcam.persistence.models import MotionEventRecord

    store.add_motion_event(
        MotionEventRecord(id=None, camera_id="x", start_ts=123.0, end_ts=None,
                          peak_score=0.5, recording_id=None)
    )
    assert store.close_stale_motion_events() == 1
    (event,) = store.list_motion_events()
    assert event.end_ts == 123.0  # closed at start_ts (true end unknown)


def test_motion_toggle_persists_and_restores(client, context):
    cam_id = client.get("/api/cameras?scope=local").json()[0]["id"]
    assert client.patch(f"/api/cameras/{cam_id}", json={"motion_enabled": True}).status_code == 200
    import json as _json

    saved = _json.loads(context.store.get_camera(cam_id).settings_json)
    assert saved["motion_enabled"] is True
    assert context.manager.motion_enabled_ids() == [cam_id]

    # Simulate a restart: a fresh context over the same store re-arms motion.
    from tailcam.config import AppConfig
    from tailcam.web.context import AppContext

    context.disable_motion(cam_id, persist=False)
    assert not context.motion_enabled(cam_id)
    cfg = AppConfig()
    cfg.tailscale.auto_serve = False
    fresh = AppContext(cfg, store=context.store)
    try:
        fresh.startup()
        assert fresh.motion_enabled(cam_id)
    finally:
        fresh.shutdown()

    assert client.patch(f"/api/cameras/{cam_id}", json={"motion_enabled": False}).status_code == 200
    assert _json.loads(context.store.get_camera(cam_id).settings_json)["motion_enabled"] is False


def test_stream_settings_are_device_wide(client, context):
    cam_id = client.get("/api/cameras?scope=local").json()[0]["id"]
    # Inherits the global defaults until overridden.
    cam = client.get(f"/api/cameras/{cam_id}").json()
    assert cam["stream"] == {"fps": 15, "quality": 80, "max_width": 1280}
    assert cam["stream_overrides"] == {"fps": None, "quality": None, "max_width": None}

    # Global defaults change every camera without an override.
    resp = client.post("/api/streaming", json={"fps": 10, "max_width": 960})
    assert resp.status_code == 200 and resp.json() == {"fps": 10, "quality": 80, "max_width": 960}
    assert context.config.stream.default_fps == 10
    assert client.get(f"/api/cameras/{cam_id}").json()["stream"]["fps"] == 10

    # A per-camera override wins, persists, and can be cleared with null.
    resp = client.patch(f"/api/cameras/{cam_id}", json={"stream": {"fps": 5, "quality": 60}})
    assert resp.json()["stream"] == {"fps": 5, "quality": 60, "max_width": 960}
    import json as _json

    saved = _json.loads(context.store.get_camera(cam_id).settings_json)["stream"]
    assert saved["fps"] == 5 and saved["quality"] == 60 and saved["max_width"] is None
    resp = client.patch(f"/api/cameras/{cam_id}", json={"stream": {"fps": None}})
    assert resp.json()["stream"]["fps"] == 10 and resp.json()["stream"]["quality"] == 60

    # The stream endpoint honors the camera settings and only lets a client go lower.
    from tailcam.web import routes_stream

    seen = {}

    async def fake_stream(buffer, transform, fps, quality):
        seen["fps"], seen["q"], seen["w"] = fps, quality, transform.max_width
        yield b""

    context.mjpeg.stream = fake_stream  # type: ignore[assignment]
    client.get(f"/stream/{cam_id}.mjpg")
    assert seen == {"fps": 10, "q": 60, "w": 960}
    client.get(f"/stream/{cam_id}.mjpg?fps=30&q=90&w=1920")
    assert seen == {"fps": 10, "q": 60, "w": 960}
    client.get(f"/stream/{cam_id}.mjpg?fps=4&q=40&w=480")
    assert seen == {"fps": 4, "q": 40, "w": 480}
    assert routes_stream is not None
