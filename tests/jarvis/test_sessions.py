"""Sessions end to end: phone, hub and a stand-in OpenAI, over real WebRTC and WebSockets."""

from __future__ import annotations

import asyncio
from pathlib import Path

import pytest

from tailcam.jarvis.app import make_app
from tailcam.jarvis.live import Timing

from .conftest import FAST, KEY, TOKEN, Phone, World, make_world, until
from .fake_openai import serving

pytestmark = pytest.mark.anyio


async def test_a_whole_conversation(world: World) -> None:
    session_id, fake, phone = await world.start()
    config = world.openai.creates[0]["session"]
    assert config["model"] == "gpt-live-1.2"
    assert config["wake_policy"] == {"type": "speech"} and config["idle_timeout_s"] == 60
    assert config["delegation"]["responses"]["model"] == "gpt-6.3-astra"
    assert config["delegation"]["responses"]["include_input_audio"] is True
    assert {"type": "web_search"} in config["delegation"]["responses"]["tools"]
    assert KEY not in str(world.openai.creates) and TOKEN not in str(world.openai.creates)

    # Sound and picture go straight from the phone to OpenAI.
    await until(lambda: fake.audio_frames > 10 and fake.video_frames > 3, 15, "sound and H.264 video")
    await until(lambda: world.hub.sessions.get(session_id).state == "standby", what="asleep until spoken to")
    fake.resume()
    await until(lambda: world.hub.sessions.get(session_id).state == "active")

    delegation = fake.delegate()
    outputs = await fake.call_tools(delegation, [("list_cameras", {}), ("look_at_camera", {"camera": "front door"})])
    assert "Front Door" in outputs[0]["output"] and '"online": false' in outputs[0]["output"]
    words, picture = outputs[1]["output"]
    assert words["text"].startswith("Front Door, taken at ")
    assert picture["image_url"].startswith("data:image/jpeg;base64,")
    fake.conclude(delegation, "All quiet at the front door.")
    await until(lambda: len(world.hub.sessions.get(session_id)._meter._brain) == 2)

    body = await world.get(session_id)
    assert [(entry["kind"], entry["text"]) for entry in body["activity"]] == [
        ("thinking", "Thinking"),
        ("tool", "Checking the cameras"),
        ("tool", "Looking at front door"),
    ]
    # 15 s of voice with video, plus the two brain responses at list price.
    brain = (2000 * 10 + 1000 * 0.4 + 100 * 40 + 500 * 10 + 3000 * 0.4 + 40 * 40) / 1e6
    assert body["cost_usd"] == pytest.approx(15 * 0.07 / 60 + brain, abs=0.002)
    assert body["elapsed_seconds"] + body["remaining_seconds"] == 900

    fake.pause()
    await until(lambda: world.hub.sessions.get(session_id).state == "standby")
    ended = (await world.http.delete(f"/api/sessions/{session_id}")).json()
    assert ended["state"] == "ended" and ended["ended_reason"] == "closed"
    assert (await world.http.delete(f"/api/sessions/{session_id}")).json() == ended
    assert fake.closed_reason == "close_requested"
    await until(lambda: "session.closed" in phone.types())
    # The phone only hears what the contract lists, however much the sideband carries.
    assert not {"response.event", "session.input_audio.append", "session.usage.updated"} & set(phone.types())
    assert fake.violations == []


async def test_watch_mode_never_sleeps(world: World) -> None:
    session_id, fake, _ = await world.start(mode="watch")
    config = world.openai.creates[0]["session"]
    assert "wake_policy" not in config and "idle_timeout_s" not in config
    assert "without being asked" in config["instructions"]
    await until(lambda: world.hub.sessions.get(session_id).state == "active")
    assert (await world.get(session_id))["mode"] == "watch"


async def test_the_phone_may_only_mute(world: World) -> None:
    _, fake, phone = await world.start()
    phone.channel.send('{"type": "session.input_audio.mute"}')
    await until(lambda: "session.input_audio.muted" in phone.types())
    assert fake.violations == []
    phone.channel.send('{"type": "session.close"}')
    await until(lambda: "error" in phone.types())
    assert not fake.closed_reason


async def test_outputs_wait_for_the_response_and_come_once(world: World) -> None:
    """Tools can finish before the response does, and two calls still mean one response.create."""
    _, fake, _ = await world.start()
    for _ in range(2):
        await fake.call_tools(fake.delegate(), [("recall", {"query": ""}), ("list_cameras", {})], finish_after=0.4)
    kinds = [event["type"] for event in fake.hub_events]
    assert kinds == ["response.item.create", "response.item.create", "response.create"] * 2
    assert fake.violations == []


async def test_a_failing_tool_is_told_not_thrown(world: World) -> None:
    session_id, fake, _ = await world.start()
    outputs = await fake.call_tools(
        fake.delegate(),
        [("look_at_camera", {"camera": "Attic"}), ("look_at_camera", {"camera": "kitchen"}), ("no_such_tool", {})],
    )
    assert outputs[0]["output"] == "Failed: Attic is offline. unplugged"
    assert "no camera called 'kitchen'" in outputs[1]["output"] and "Garage" in outputs[1]["output"]
    assert "no tool called no_such_tool" in outputs[2]["output"]
    body = await world.get(session_id)
    assert body["state"] != "ended"
    assert [entry["kind"] for entry in body["activity"]].count("error") == 3
    assert fake.violations == []


async def test_errors_from_openai_do_not_end_it(world: World) -> None:
    session_id, fake, _ = await world.start()
    fake.emit(fake._error_event(f"Something about {KEY}", None))
    fake.fail_brain(fake.delegate(), "server had a hiccup")
    await until(lambda: len(world.hub.sessions.get(session_id)._activity) == 3)
    body = await world.get(session_id)
    assert body["state"] != "ended"
    texts = " ".join(entry["text"] for entry in body["activity"])
    assert "server had a hiccup" in texts and "[hidden]" in texts and KEY not in texts


async def test_only_twenty_activity_entries(world: World) -> None:
    session_id, fake, _ = await world.start()
    for _ in range(25):
        fake.delegate()
    await until(lambda: world.hub.sessions.get(session_id)._activity_count == 25)
    ids = [entry["id"] for entry in (await world.get(session_id))["activity"]]
    assert ids == list(range(6, 26))


async def test_one_at_a_time(world: World) -> None:
    first, fake, _ = await world.start()
    offer = await Phone().offer()
    reply = await world.http.post("/api/sessions", json={"sdp": offer})
    assert reply.status_code == 409 and reply.json()["error"]["code"] == "session_active"
    second, _, _ = await world.start(replace=True)
    assert second != first and fake.closed_reason == "close_requested"
    assert (await world.get(first))["ended_reason"] == "closed"
    assert (await world.http.get("/api/status")).json()["active_session"] == second


async def test_a_session_that_is_ending_is_not_in_the_way(world: World) -> None:
    """End, then straight away Start again, while OpenAI is still saying goodbye."""
    first, fake, _ = await world.start()
    goodbye = fake.close

    async def slowly(reason: str) -> None:
        await asyncio.sleep(0.6)
        await goodbye(reason)

    fake.close = slowly  # type: ignore[method-assign]
    ending = asyncio.create_task(world.http.delete(f"/api/sessions/{first}"))
    await until(lambda: world.hub.sessions.get(first).ending)
    second, _, _ = await world.start()
    assert second != first and (await ending).json()["ended_reason"] == "closed"


@pytest.mark.parametrize(
    ("said", "reason"), [("expired", "expired"), ("content", "content"), ("connection_lost", "connection_lost")]
)
async def test_openai_ends_it(world: World, said: str, reason: str) -> None:
    session_id, fake, _ = await world.start()
    await fake.close(said)
    assert (await world.ended(session_id))["ended_reason"] == reason


async def test_the_sideband_comes_back(world: World) -> None:
    session_id, fake, _ = await world.start()
    await fake.drop_lines(1011)
    await until(lambda: fake._lines, what="the hub to come back")
    assert "list" not in str(fake.hub_events)
    outputs = await fake.call_tools(fake.delegate(), [("list_cameras", {})])
    assert "Front Door" in outputs[0]["output"]
    assert (await world.get(session_id))["state"] != "ended"


async def test_a_drop_while_a_tool_is_working(world: World) -> None:
    session_id, fake, _ = await world.start()
    world.tailcam.hang = True
    answer = asyncio.create_task(fake.call_tools(fake.delegate(), [("list_cameras", {})]))
    session = world.hub.sessions.get(session_id)
    await until(lambda: "GET /api/cameras" in world.tailcam.requests and not session._rounds)
    await fake.drop_lines(1011)
    world.tailcam.hang = False
    assert "Front Door" in (await answer)[0]["output"]
    assert [event["type"] for event in fake.hub_events] == ["response.item.create", "response.create"]
    assert fake.violations == []


async def test_a_drop_while_the_brain_is_still_asking(world: World) -> None:
    """The line that comes back hears the start of the response and the call a second time."""
    session_id, fake, _ = await world.start()
    asking = fake.call_tools(fake.delegate(), [("list_cameras", {})], finish_after=1.5, timeout=5)
    answer = asyncio.create_task(asking)
    session = world.hub.sessions.get(session_id)
    await until(lambda: "GET /api/cameras" in world.tailcam.requests)
    await fake.drop_lines(1011)
    await until(lambda: fake._lines, what="the hub to come back")
    assert "Front Door" in (await answer)[0]["output"]
    assert [event["type"] for event in fake.hub_events] == ["response.item.create", "response.create"]
    assert [entry.text for entry in session._activity] == ["Thinking", "Checking the cameras"]
    assert fake.violations == []


async def test_falling_asleep_before_the_answer(world: World) -> None:
    session_id, fake, _ = await world.start()
    session = world.hub.sessions.get(session_id)
    fake.resume()
    fake.conclude(fake.delegate(), "Done.")
    fake.pause()
    await until(lambda: session.state == "standby" and session._meter._brain)
    assert [entry.text for entry in session._activity] == ["Thinking"]
    delegation = fake.delegate()
    await fake.call_tools(delegation, [("list_cameras", {})])
    fake.pause()
    await until(lambda: "fell asleep before the answer" in session._activity[-1].text)


async def test_the_sideband_is_lost_for_good(world: World) -> None:
    session_id, fake, _ = await world.start()
    await fake.drop_lines(1008)  # a close code that isn't worth retrying
    body = await world.ended(session_id)
    assert body["ended_reason"] == "connection_lost"
    # The hub joins once more just to close it, so nothing keeps costing money.
    await until(lambda: fake.closed_reason == "close_requested")


async def test_a_slow_first_attach(world: World) -> None:
    world.openai.refuse_lines = 2
    session_id, _, _ = await world.start()
    assert (await world.get(session_id))["state"] != "ended"


# Limits


async def test_phone_vanishes(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    timing = Timing(heartbeat=0.8, warn_before=0, tick=0.05, close_wait=2)
    async with make_world(tmp_path, monkeypatch, timing) as world:
        session_id, fake, _ = await world.start()
        for _ in range(6):
            await asyncio.sleep(0.2)
            assert (await world.get(session_id))["state"] != "ended"
        body = await world.ended(session_id)
        assert body["ended_reason"] == "client_gone" and fake.closed_reason == "close_requested"


async def test_time_limit_with_a_warning(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    timing = Timing(heartbeat=30, warn_before=1.5, tick=0.05, close_wait=2)
    async with make_world(tmp_path, monkeypatch, timing, max_session_minutes=3 / 60) as world:
        session_id, fake, _ = await world.start()
        fake.resume()
        await asyncio.sleep(0.5)
        assert fake.hub_events == []
        body = await world.ended(session_id)
        assert body["ended_reason"] == "time_limit" and body["remaining_seconds"] == 0
        warning, close = fake.hub_events
        assert warning["type"] == "session.commentary.append" and warning["delegation_id"] is None
        assert "minute" in warning["content"] and close["type"] == "session.close"
        assert fake.violations == []


async def test_daily_limit_mid_session_and_after(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    async with make_world(tmp_path, monkeypatch, daily_usd=0.10) as world:
        session_id, fake, _ = await world.start()
        assert (await world.http.get("/api/status")).json()["ready"] is True
        fake.conclude(None, "A costly answer.", usage=(5000, 0, 2000))
        body = await world.ended(session_id)
        assert body["ended_reason"] == "daily_limit"
        status = (await world.http.get("/api/status")).json()
        assert status["ready"] is False and "spending limit" in status["problems"][0]
        assert status["spend"]["today_usd"] == pytest.approx(0.13 + 15 * 0.07 / 60, abs=0.002)
        reply = await world.http.post("/api/sessions", json={"sdp": await Phone().offer()})
        assert reply.status_code == 402 and reply.json()["error"]["code"] == "daily_limit_reached"


async def test_stopping_the_hub_ends_the_session(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    async with make_world(tmp_path, monkeypatch) as world:
        _, fake, _ = await world.start()
    assert fake.closed_reason == "close_requested"


async def test_a_killed_hub_closes_its_session_when_it_is_back(world: World) -> None:
    session_id, fake, _ = await world.start()
    ledger = world.hub.ledger
    fake.conclude(fake.delegate(), "A costly answer.", usage=(5000, 0, 2000))
    await until(lambda: ledger.left_open() == {session_id: pytest.approx(0.13)})
    ledger.opened("live_long_gone", 1.0)
    # A second hub with the same files stands in for the next start: the first never said goodbye.
    async with serving(make_app(world.store, FAST)):
        await until(lambda: fake.closed_reason == "close_requested")
        await until(lambda: ledger.left_open() == {}, what="both to be crossed off")
    assert ledger.today_usd() == pytest.approx(0.13 + 15 * 0.07 / 60, abs=0.005)
    assert fake.violations == []


async def test_nothing_is_left_open_after_a_normal_end(world: World) -> None:
    session_id, _, _ = await world.start()
    assert list(world.hub.ledger.left_open()) == [session_id]
    await world.http.delete(f"/api/sessions/{session_id}")
    assert world.hub.ledger.left_open() == {}
