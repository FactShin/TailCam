"""Every route and error in docs/jarvis-contract.md."""

from __future__ import annotations

import json
import re
from pathlib import Path
from typing import Any

import httpx2
import pytest

from tailcam.jarvis import errors
from tailcam.jarvis.config import proof

from .conftest import KEY, TOKEN, Phone, World, make_world

pytestmark = pytest.mark.anyio

CONTRACT = (Path(__file__).parents[2] / "docs" / "jarvis-contract.md").read_text(encoding="utf-8")


async def refused(reply: httpx2.Response, status: int, code: str) -> str:
    assert reply.status_code == status, reply.text
    body = reply.json()
    assert body.keys() == {"error"} and body["error"].keys() == {"code", "message"}
    assert body["error"]["code"] == code
    message: str = body["error"]["message"]
    assert message[0].isupper() and message[-1] in ".?" and KEY not in message and TOKEN not in message
    return message


def test_the_error_table_matches_the_contract() -> None:
    rows = re.findall(r"^\| (\d{3}) \| (.+) \|$", CONTRACT, re.M)
    written = {code: int(status) for status, codes in rows for code in re.findall(r"`(\w+)`", codes)}
    assert written == errors.STATUS


async def test_health_needs_no_token(world: World) -> None:
    async with httpx2.AsyncClient(trust_env=False) as anyone:
        reply = await anyone.get(f"{world.url}/api/health")
        assert reply.json() == {"ok": True, "name": "jarvis-hub", "version": "0.1.0"}
        asked = await anyone.get(f"{world.url}/api/health", params={"prove": "abc"})
        assert asked.json()["proof"] == proof(TOKEN, "abc") != proof(TOKEN, "abd") and TOKEN not in asked.text


async def test_status(world: World) -> None:
    assert (await world.http.get("/api/status")).json() == {
        "version": "0.1.0",
        "ready": True,
        "problems": [],
        "voice_model": "gpt-live-1.2",
        "brain": "openai-key",
        "brain_model": "gpt-6.3-astra",
        "tailcam": {"connected": True, "cameras": 3, "message": "3 cameras"},
        "limits": {"max_session_seconds": 900, "daily_usd": 5.0},
        "spend": {"today_usd": 0.0, "estimate": True},
        "active_session": None,
        "phone_app": True,
    }


async def test_status_explains_what_is_wrong(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    async with make_world(tmp_path, monkeypatch, tailcam_url="http://127.0.0.1:9", brain_model="gpt-9") as world:
        world.store.save_secrets(openai_key="")
        body = (await world.http.get("/api/status")).json()
        assert body["ready"] is False and body["tailcam"]["connected"] is False
        assert [problem.split(".")[0] for problem in body["problems"]] == [
            "No OpenAI key is saved yet",
            "TailCam isn't answering at http://127",
            "The price of gpt-9 isn't known here, so the cost shown is for the voice only",
        ]
        reply = await world.http.post("/api/sessions", json={"sdp": await Phone().offer()})
        await refused(reply, 503, "openai_key_missing")
        # A key saved while the hub runs counts at once. TailCam being away doesn't stop a session.
        world.store.save_secrets(openai_key=KEY)
        assert (await world.http.get("/api/status")).json()["ready"] is True


@pytest.mark.parametrize("status", [403, 404])
async def test_a_key_without_the_brain_model(world: World, status: int) -> None:
    world.openai.no_access = {"gpt-6.3-astra": status}
    body = (await world.http.get("/api/status")).json()
    assert body["ready"] is True  # it can still talk
    assert len(body["problems"]) == 1 and "can't use gpt-6.3-astra yet" in body["problems"][0]
    world.openai.no_access = {"gpt-live-1.2": 404}
    world.hub.sessions.key_check.forget()
    body = (await world.http.get("/api/status")).json()
    assert body["ready"] is False and "can't use gpt-live-1.2 yet" in body["problems"][0]


async def test_tokens(world: World) -> None:
    for header in ({}, {"Authorization": "Bearer wrong"}, {"Authorization": TOKEN}, {"Authorization": "Bearer"}):
        async with httpx2.AsyncClient(base_url=world.url, trust_env=False, headers=header) as stranger:
            for method, path in (("GET", "status"), ("POST", "sessions"), ("GET", "sessions/x"), ("GET", "nothing")):
                await refused(await stranger.request(method, f"/api/{path}"), 401, "unauthorized")
    world.store.save_secrets(token="a-new-token-0123456789")
    await refused(await world.http.get("/api/status"), 401, "unauthorized")
    # With no token saved, an empty one must not open the door.
    world.store.save_secrets(token="")
    await refused(await world.http.get("/api/status", headers={"Authorization": "Bearer"}), 401, "unauthorized")


async def test_other_websites_are_refused(world: World) -> None:
    host = world.url.removeprefix("http://")
    for origin in ("https://evil.example", "null", f"http://evil.example:{host.split(':')[1]}", "http://127.0.0.1:1"):
        await refused(await world.http.get("/api/health", headers={"Origin": origin}), 403, "forbidden_origin")
    # A name that a website points at this computer.
    rebound = {"Host": "evil.example", "Origin": "http://evil.example"}
    await refused(await world.http.get("/api/status", headers=rebound), 403, "forbidden_origin")
    assert (await world.http.get("/api/status", headers={"Origin": world.url})).status_code == 200
    tailnet = {"Host": "laptop.tail1.ts.net:8444", "Origin": "https://laptop.tail1.ts.net:8444"}
    reply = await world.http.get("/api/status", headers=tailnet)
    assert reply.status_code == 200
    assert not [name for name in reply.headers if name.startswith("access-control")]


async def test_bad_requests(world: World) -> None:
    async def post(body: Any) -> httpx2.Response:
        return await world.http.post("/api/sessions", content=body if isinstance(body, str) else json.dumps(body))

    good = await Phone().offer()
    await refused(await post("{"), 400, "bad_request")
    await refused(await post([]), 400, "bad_request")
    await refused(await post({"sdp": good, "mode": "sleep"}), 400, "bad_request")
    await refused(await post({"sdp": good, "client": "web"}), 400, "bad_request")
    assert "too large" in await refused(await post({"sdp": "x" * 300_000}), 400, "bad_request")
    await refused(await post({}), 400, "bad_offer")
    await refused(await post({"sdp": "hello"}), 400, "bad_offer")
    assert "sound" in await refused(await post({"sdp": good.replace("m=audio", "m=x")}), 400, "bad_offer")
    assert "video" in await refused(await post({"sdp": good.replace("m=video", "m=x")}), 400, "bad_offer")
    assert "data channel" in await refused(await post({"sdp": good.replace("m=application", "m=x")}), 400, "bad_offer")
    assert "Chrome" in await refused(await post({"sdp": good.replace("H264", "H265")}), 400, "bad_offer")
    assert world.openai.creates == []
    await refused(await world.http.get("/api/sessions/live_unknown"), 404, "not_found")
    await refused(await world.http.delete("/api/sessions/live_unknown"), 404, "not_found")
    await refused(await world.http.get("/api/nothing"), 404, "not_found")
    await refused(await world.http.put("/api/sessions"), 404, "not_found")


async def test_openai_says_no(world: World) -> None:
    async def start() -> httpx2.Response:
        return await world.http.post("/api/sessions", json={"sdp": await Phone().offer()})

    quota = {"message": "You exceeded your current quota.", "type": "insufficient_quota", "code": "insufficient_quota"}
    world.openai.refuse_next = [(429, quota)]
    assert "exceeded your current quota" in await refused(await start(), 502, "openai_rejected")
    leaky = {"message": f"Key {KEY} is not allowed.", "type": "invalid_request_error", "code": "x"}
    world.openai.refuse_next = [(403, leaky)]
    assert "[hidden]" in await refused(await start(), 502, "openai_rejected")
    world.openai.refuse_next = [(500, {"message": "oops"})]
    await refused(await start(), 503, "openai_unreachable")

    world.store.save_secrets(openai_key="sk-wrong-abcdefghijklmnopqrstuvwxyz99")
    assert "Run 'jarvis setup' with a new one" in await refused(await start(), 502, "openai_rejected")
    status = (await world.http.get("/api/status")).json()
    assert status["ready"] is False and "does not accept" in status["problems"][0]


async def test_openai_cannot_be_reached(world: World, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("JARVIS_OPENAI_BASE_URL", "http://127.0.0.1:9/v1")
    reply = await world.http.post("/api/sessions", json={"sdp": await Phone().offer()})
    await refused(reply, 503, "openai_unreachable")
    status = (await world.http.get("/api/status")).json()
    assert status["ready"] is False and "can't reach OpenAI" in status["problems"][0]


async def test_a_setting_this_brain_lacks_is_left_out(world: World) -> None:
    no_audio = {
        "message": "This model does not support audio input.",
        "param": "delegation.responses.include_input_audio",
    }
    world.openai.refuse_next = [(400, {**no_audio, "type": "invalid_request_error", "code": "unsupported"})]
    session_id, _, _ = await world.start()
    first, second = (create["session"]["delegation"]["responses"] for create in world.openai.creates)
    assert "include_input_audio" in first and "include_input_audio" not in second
    assert (await world.get(session_id))["state"] != "ended"


async def test_nothing_secret_is_written_down(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    import logging

    from tailcam.jarvis.redact import set_up_logging

    before = logging.getLogger().handlers[:]
    async with make_world(tmp_path, monkeypatch) as world:
        set_up_logging(world.store.log_path, lambda: world.store.secrets)
        try:
            await test_openai_says_no(world)
            world.store.save_secrets(openai_key=KEY)
            _, fake, _ = await world.start()
            await fake.call_tools(None, [("recall", {"query": KEY})])
            try:
                raise ValueError(f"Authorization: Bearer {TOKEN} and sk-proj-other-key-123456")
            except ValueError:
                logging.exception("with %s", KEY)
        finally:
            for handler in logging.getLogger().handlers:
                handler.flush()
            logging.basicConfig(handlers=before, force=True)
        written = world.store.log_path.read_text(encoding="utf-8")
        assert "[hidden]" in written and "session started" in written
        assert not [secret for secret in (KEY, TOKEN, "sk-wrong", "sk-proj-other") if secret in written]


async def test_the_web_app_and_its_headers(world: World) -> None:
    async with httpx2.AsyncClient(base_url=world.url, trust_env=False) as anyone:
        page = await anyone.get("/")
        assert page.status_code == 200 and page.headers["content-type"].startswith("text/html")
        policy = page.headers["content-security-policy"]
        assert "script-src 'self'" in policy and "unsafe" not in policy and "frame-ancestors 'none'" in policy
        for feature in ("camera", "microphone", "autoplay", "screen-wake-lock"):
            assert f"{feature}=(self)" in page.headers["permissions-policy"]
        assert page.headers["x-content-type-options"] == "nosniff"
        await refused(await anyone.get("/nothing.js"), 404, "not_found")
        for sneaky in ("/../config.py", "/..%2f..%2fpyproject.toml", "/%2e%2e/app.py"):
            assert (await anyone.get(sneaky)).status_code == 404
        for script in re.findall(r'src="([^"]+\.js)"', page.text):
            assert (await anyone.get(script)).headers["content-type"].startswith("text/javascript")
