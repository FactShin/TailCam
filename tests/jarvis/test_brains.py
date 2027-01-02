"""The brains that the hub runs itself: Claude with a key, and Claude with the owner's plan."""

from __future__ import annotations

import json
from collections.abc import AsyncIterator
from pathlib import Path
from typing import Any

import pytest

from tailcam.jarvis.brains import Transcript, claude_login, fit_to_speak
from tailcam.jarvis.live import Timing

from .conftest import CLAUDE_KEY, KEY, PLAN, TOKEN, FakeClaude, World, make_world, until

pytestmark = pytest.mark.anyio


async def test_the_transcript() -> None:
    said = Transcript()
    for word in (" Is", " it", " shut?"):
        said.add("Wearer", word)
    said.add("Jarvis", " Checking.")
    assert said.since() == "Wearer: Is it shut?\nJarvis: Checking."
    mark = said.mark()
    assert said.since(mark) == ""
    said.add("Jarvis", " Still checking.")
    said.add("Wearer", " Hurry")
    assert said.since(mark) == "Jarvis: Still checking.\nWearer: Hurry"
    assert said.since(most=5) == "Hurry"


async def test_answers_are_kept_short_enough_to_send() -> None:
    assert fit_to_speak("It is shut.") == "It is shut."
    long = fit_to_speak("This is one sentence. " * 200)
    assert 800 < len(long) < 2000 and long.endswith("sentence.")
    assert len(fit_to_speak("\u5f00" * 2000)) < 500


# Claude with a key


@pytest.fixture
async def claude(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> AsyncIterator[World]:
    async with make_world(tmp_path, monkeypatch, brain="claude-key") as made:
        yield made


async def test_claude_answers_with_a_picture_from_home(claude: World) -> None:
    session_id, fake, _ = await claude.start()
    config = claude.openai.creates[0]["session"]
    assert config["delegation"] == {"type": "client"}
    assert "can't see through the glasses" in config["instructions"]

    usage = {
        "input_tokens": 100,
        "cache_read_input_tokens": 3000,
        "cache_creation_input_tokens": 400,
        "output_tokens": 50,
    }
    claude.anthropic.call(("list_cameras", {}), ("look_at_camera", {"camera": "front door"}), usage=usage)
    claude.anthropic.say("The front door is shut.", usage=usage)
    await fake.say("Good evening.")
    assert await fake.ask("Is the front door shut?") == "The front door is shut."

    first, second = claude.anthropic.requests
    assert first["model"] == "claude-opus-5-6" and first["output_config"] == {"effort": "low"}
    assert first["fallbacks"] == "default" and "server-side-fallback" in claude.anthropic.betas[0]
    asked = first["messages"][0]["content"]
    assert "Jarvis: Good evening.\nWearer: Is the front door shut?" in asked
    assert "You can't see through the glasses" in first["system"] and "{{" not in first["system"]
    assert first["tools"][-1]["type"] == "web_search_20260318" and first["tools"][0]["strict"] is True
    cameras, picture = second["messages"][-1]["content"]
    assert "Front Door" in cameras["content"] and "is_error" not in cameras
    assert picture["content"][0]["text"].startswith("Front Door, taken at ")
    assert picture["content"][1]["source"]["media_type"] == "image/jpeg"

    body = await claude.get(session_id)
    assert [entry["text"] for entry in body["activity"]] == [
        "Thinking",
        "Checking the cameras",
        "Looking at front door",
    ]
    brain = 2 * (100 * 4 + 3000 * 0.2 + 400 * 5 + 50 * 20) / 1e6
    assert body["cost_usd"] == pytest.approx(15 * 0.07 / 60 + brain, abs=0.002)
    for secret in (KEY, CLAUDE_KEY, TOKEN):
        assert secret not in json.dumps([claude.anthropic.requests, claude.openai.creates, fake.hub_events])
    assert claude.anthropic.violations == [] and fake.violations == []


async def test_claude_searches_and_goes_on_where_it_paused(claude: World) -> None:
    session_id, fake, _ = await claude.start()
    search = {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": {"query": "opening hours"}}
    found: dict[str, Any] = {"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": []}
    claude.anthropic.say("Let me look.", blocks=[search], stop="pause_turn")
    claude.anthropic.say("It opens at nine.", blocks=[{"type": "text", "text": "Looking.", "citations": None}, found])
    assert await fake.ask("When does it open?") == "It opens at nine."
    assert claude.anthropic.requests[1]["messages"][-1]["role"] == "assistant"
    texts = [entry["text"] for entry in (await claude.get(session_id))["activity"]]
    assert texts == ["Thinking", "Searching the web"]
    assert claude.anthropic.violations == []


async def test_a_tool_that_fails_is_told_to_claude(claude: World) -> None:
    _, fake, _ = await claude.start()
    claude.anthropic.call(("look_at_camera", {"camera": "attic"}))
    claude.anthropic.say("The attic camera is offline.")
    assert await fake.ask("What about the attic?") == "The attic camera is offline."
    (result,) = claude.anthropic.requests[1]["messages"][-1]["content"]
    assert result["is_error"] is True and "unplugged" in result["content"]


async def test_claude_without_the_extras(claude: World) -> None:
    """An organization can switch web search off, and then the whole request is refused."""
    _, fake, _ = await claude.start()
    claude.anthropic.say("", status=400, message="web_search is not enabled for this organization")
    claude.anthropic.say("", status=400, message="fallbacks: not available for this organization")
    claude.anthropic.say("Four.")
    assert await fake.ask("What is two and two?") == "Four."
    last = claude.anthropic.requests[-1]
    assert "fallbacks" not in last and "web_search" not in [tool["name"] for tool in last["tools"]]


@pytest.mark.parametrize(
    ("step", "said"),
    [
        (
            {"status": 400, "message": f"Your credit balance is too low {CLAUDE_KEY}"},
            "credit balance is too low [hidden]",
        ),
        ({"text": "I", "stop": "refusal"}, "Claude declined"),
        ({"text": "I", "stop": "max_tokens"}, "before it had an answer"),
        ({"text": ""}, "without an answer"),
    ],
)
async def test_what_goes_wrong_with_claude_is_said(claude: World, step: dict[str, Any], said: str) -> None:
    session_id, fake, _ = await claude.start()
    claude.anthropic.say(step.pop("text", ""), **step)
    answer = await fake.ask("Hello?")
    assert answer.startswith("That did not work.") and said in answer
    body = await claude.get(session_id)
    assert body["state"] != "ended" and body["activity"][-1]["kind"] == "error"
    claude.anthropic.say("Better now.")
    assert await fake.ask("And now?") == "Better now."


async def test_claude_goes_round_in_circles(claude: World) -> None:
    _, fake, _ = await claude.start()
    for _ in range(20):
        claude.anthropic.call(("recall", {"query": ""}))
    assert "too many steps" in await fake.ask("Hello?")


async def test_a_brain_that_takes_too_long(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    timing = Timing(warn_before=0, tick=0.05, hear_out=0.05, think=0.5)
    async with make_world(tmp_path, monkeypatch, timing, brain="claude-key") as world:
        _, fake, _ = await world.start()
        world.tailcam.hang = True
        world.anthropic.call(("list_cameras", {}))
        assert "took too long" in await fake.ask("Hello?")


async def test_status_with_a_claude_key(claude: World) -> None:
    status = (await claude.http.get("/api/status")).json()
    assert status["ready"] is True and status["problems"] == []
    assert status["brain"] == "claude-key" and status["brain_model"] == "claude-opus-5-6"
    for change, said in (("sk-ant-wrong-key-000000", "does not accept"), ("", "No Anthropic key")):
        claude.store.save_secrets(anthropic_key=change)
        status = (await claude.http.get("/api/status")).json()
        assert status["ready"] is True and said in status["problems"][0] and "Jarvis can talk" in status["problems"][0]
    _, fake, _ = await claude.start()
    assert "No Anthropic key" in await fake.ask("Hello?")


# Claude with the owner's plan, through the Claude Code program


@pytest.fixture
async def plan(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, program: FakeClaude) -> AsyncIterator[World]:
    async with make_world(tmp_path / "home", monkeypatch, brain="claude") as made:
        yield made


async def test_a_conversation_on_the_plan(plan: World, program: FakeClaude) -> None:
    program.plays(
        [{"call": ["look_at_camera", {"camera": "front door"}]}, {"say": "It is shut."}],
        [{"search": "news"}, {"call": ["look_at_camera", {"camera": "attic"}]}, {"say": "The attic is offline."}],
    )
    session_id, fake, _ = await plan.start()
    # It is awake before the first question, and has only what it needs.
    await until(lambda: program.seen("args"), what="Claude Code to start")
    assert "look_at_camera" in program.seen("tools")[0] and len(program.seen("tools")[0]) == 8
    assert "You can't see through the glasses" in program.seen("instructions")[0]
    assert not [name for name in program.seen("env")[0] if name.startswith(("ANTHROPIC", "CLAUDE"))]
    password = plan.hub.sessions.door._hosts.copy().popitem()[0]
    assert password not in str(program.seen("args")) and TOKEN not in str(program.seen("args"))

    assert await fake.ask("Is the front door shut?") == "It is shut."
    assert await fake.ask("And the attic?") == "The attic is offline."
    first, second = program.seen("asked")
    assert "Wearer: Is the front door shut?" in first
    assert "Said since then" in second and "And the attic?" in second and "front door" not in second
    picture, failure = program.seen("result")
    assert picture["isError"] is False and picture["content"][1]["mimeType"] == "image/jpeg"
    assert failure["isError"] is True and "unplugged" in failure["content"][0]["text"]
    assert len(program.seen("args")) == 1  # one program for the whole session

    body = await plan.get(session_id)
    texts = [entry["text"] for entry in body["activity"]]
    assert texts[:2] == ["Thinking", "Looking at front door"] and "Searching the web" in texts
    assert body["cost_usd"] == pytest.approx(15 * 0.07 / 60, abs=0.002)  # the plan is paid for already
    assert fake.violations == []

    folder = Path(program.seen("folder")[0])
    assert folder.is_dir()
    await plan.http.delete(f"/api/sessions/{session_id}")
    assert program.seen("left") == [True] and not folder.exists() and not plan.hub.sessions.door._hosts


async def test_claude_code_crashes_and_comes_back(plan: World, program: FakeClaude) -> None:
    program.plays([{"crash": f"Error: out of cheese {TOKEN}"}])
    _, fake, _ = await plan.start()
    answer = await fake.ask("Hello?")
    assert "out of cheese [hidden]" in answer
    program.plays([{"say": "Here again."}])
    assert await fake.ask("Are you there?") == "Here again."
    assert "Hello?" in program.seen("asked")[1]  # the new one is told everything


async def test_a_late_answer_is_not_given_to_the_next_question(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, program: FakeClaude
) -> None:
    timing = Timing(warn_before=0, tick=0.05, hear_out=0.05, think=2)
    program.plays([{"sleep": 4}, {"say": "Too late."}])
    async with make_world(tmp_path / "home", monkeypatch, timing, brain="claude") as world:
        _, fake, _ = await world.start()
        await until(lambda: program.seen("args"))
        program.plays([{"say": "In time."}])
        assert "took too long" in await fake.ask("Hello?")
        assert await fake.ask("And now?") == "In time."


@pytest.mark.parametrize(
    ("answers", "more", "said"),
    [
        ([[{"fail": "Not logged in \u00b7 Please run /login"}]], {}, "isn't signed in"),
        ([[{"fail": "You've hit your limit \u00b7 resets 3pm"}]], {}, "resets 3pm"),
        ([], {"unknown": ["--restricted"]}, "claude update"),
    ],
)
async def test_what_goes_wrong_with_the_plan_is_said(
    plan: World, program: FakeClaude, answers: list[Any], more: dict[str, Any], said: str
) -> None:
    program.plays(*answers, **more)
    _, fake, _ = await plan.start()
    assert said in await fake.ask("Hello?")


async def test_claude_code_is_missing(plan: World, monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    monkeypatch.delenv("JARVIS_CLAUDE")
    monkeypatch.setattr(claude_login.shutil, "which", lambda name: None)
    monkeypatch.setattr(claude_login.Path, "home", lambda: tmp_path)
    status = (await plan.http.get("/api/status")).json()
    assert status["ready"] is True and "isn't installed" in status["problems"][0]
    _, fake, _ = await plan.start()
    assert "isn't installed" in await fake.ask("Hello?")


async def test_status_on_the_plan(plan: World, program: FakeClaude) -> None:
    status = (await plan.http.get("/api/status")).json()
    assert status["brain"] == "claude" and status["problems"] == [] and status["ready"] is True
    for auth, said in (({"loggedIn": False}, "isn't signed in"), ({**PLAN, "authMethod": "api_key"}, "with a key")):
        program.plays(auth=auth)
        plan.hub.sessions.key_check.forget()
        assert said in (await plan.http.get("/api/status")).json()["problems"][0]


async def test_the_tools_door(plan: World, program: FakeClaude) -> None:
    def ask(password: str, **headers: str) -> Any:
        head = {"Authorization": f"Bearer {password}", **headers}
        return plan.http.post("/api/tools", json={"jsonrpc": "2.0", "id": 1, "method": "tools/list"}, headers=head)

    assert (await ask("wrong")).status_code == 401
    session_id, _, _ = await plan.start()
    (password,) = plan.hub.sessions.door._hosts
    assert (await ask(TOKEN)).status_code == 401
    assert (await ask(password, Host="laptop.tail1.ts.net")).status_code == 403
    assert (await ask(password, Origin="https://evil.example")).status_code == 403
    assert len((await ask(password)).json()["result"]["tools"]) == 8
    assert (await plan.http.get("/api/status", headers={"Authorization": f"Bearer {password}"})).status_code == 401
    await plan.http.delete(f"/api/sessions/{session_id}")
    assert (await ask(password)).status_code == 401
