"""Signing in with ChatGPT, and the brain on a ChatGPT plan."""

from __future__ import annotations

import asyncio
import json
import os
import sys
import time
from collections.abc import AsyncIterator
from pathlib import Path
from typing import Any

import httpx2
import pytest

from tailcam.jarvis import chatgpt_login, cli
from tailcam.jarvis.brains import BrainError
from tailcam.jarvis.redact import redact

from .conftest import KEY, World, make_world
from .fake_chatgpt import new_key

pytestmark = pytest.mark.anyio


@pytest.fixture
async def plan(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> AsyncIterator[World]:
    async with make_world(tmp_path / "home", monkeypatch) as made:
        monkeypatch.setenv("JARVIS_HOME", str(made.store.home))
        monkeypatch.setattr("webbrowser.open", made.chatgpt.browser)
        monkeypatch.setattr(chatgpt_login, "has_browser", lambda: True)
        yield made
        assert made.chatgpt.violations == []


async def jarvis(*command: str) -> int:
    return await asyncio.to_thread(cli.main, list(command))


def typing(monkeypatch: pytest.MonkeyPatch, *given: str) -> None:
    left = list(given)
    monkeypatch.setattr("builtins.input", lambda prompt: left.pop(0))


async def test_login_and_a_conversation(plan: World, capsys: pytest.CaptureFixture[str]) -> None:
    assert await jarvis("login", "chatgpt") == 0
    said = capsys.readouterr().out
    assert "You're using your ChatGPT plan" in said and "Signed in as owner@example.com" in said
    assert plan.store.config.brain == "chatgpt"
    saved = plan.store.chatgpt
    assert saved["client_id"].startswith("oaiapp_") and chatgpt_login.PLAN in saved["scopes"]
    for secret in ("access_token", "refresh_token", "id_token"):
        assert saved[secret] and saved[secret] not in said
    if os.name == "posix":
        assert plan.store.chatgpt_path.stat().st_mode & 0o777 == 0o600

    session_id, fake, _ = await plan.start()
    config = plan.openai.creates[0]["session"]
    assert config["delegation"] == {"type": "client"} and "can't see through the glasses" in config["instructions"]
    plan.chatgpt.call(("list_cameras", {}), ("look_at_camera", {"camera": "attic"}))
    plan.chatgpt.call(("look_at_camera", {"camera": "front door"}))
    search = {
        "type": "web_search_call",
        "id": "ws_1",
        "status": "completed",
        "action": {"type": "search", "query": "x"},
    }
    plan.chatgpt.say("The front door is shut.", search)
    assert await fake.ask("Is the front door shut?") == "The front door is shut."

    first, second, third = plan.chatgpt.requests
    assert first["model"] == "gpt-6.3-astra" and first["reasoning"] == {"effort": "low"}
    assert "Wearer: Is the front door shut?" in first["input"][0]["content"]
    assert "You can't see through the glasses" in first["instructions"]
    assert first["tools"][0]["name"] == "jarvis" and len(first["tools"][0]["tools"]) == 8
    assert second["input"][1]["encrypted_content"] == "sealed" and second["input"][2]["namespace"] == "jarvis"
    assert "Front Door" in second["input"][4]["output"] and "unplugged" in second["input"][5]["output"]
    assert third["input"][-1]["output"][1]["image_url"].startswith("data:image/jpeg;base64,")

    body = await plan.get(session_id)
    assert [entry["text"] for entry in body["activity"]][-1] == "Searching the web"
    assert body["cost_usd"] == pytest.approx(15 * 0.07 / 60, abs=0.002)  # the plan is paid for already
    sent = json.dumps([plan.openai.creates, fake.hub_events, body])
    assert saved["access_token"] not in sent and KEY not in json.dumps(plan.chatgpt.requests)


async def test_signing_in_again(
    plan: World, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    await jarvis("login", "chatgpt")
    first = plan.store.chatgpt
    typing(monkeypatch, "")
    assert await jarvis("login", "chatgpt") == 0  # nothing to do
    assert "still signed in" in capsys.readouterr().out and len(plan.chatgpt.authorizations) == 1

    plan.chatgpt.access.clear()
    plan.chatgpt.refresh.clear()
    typing(monkeypatch, "")
    assert await jarvis("login", "chatgpt") == 0
    again = plan.chatgpt.authorizations[1]
    assert again["client_id"] == first["client_id"] and again["ext_agent_host_id"] == first["ext_agent_host_id"]
    assert again["login_hint"] == "owner@example.com"
    said = capsys.readouterr().out
    assert "You're using your ChatGPT plan" not in said  # said once is enough
    assert len(plan.chatgpt.authorizations) == 2 and plan.store.chatgpt["access_token"] != first["access_token"]


async def test_another_account(
    plan: World, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    await jarvis("login", "chatgpt")
    first = plan.store.chatgpt
    plan.chatgpt.subject, plan.chatgpt.email = "user-2", "other@example.com"
    # Going on as the first one, but the browser is signed in to the other.
    with pytest.raises(chatgpt_login.LoginError, match="another ChatGPT account"):
        await chatgpt_login.sign_in(plan.store, lambda url: None)
    assert plan.store.chatgpt == first
    typing(monkeypatch, "other")
    assert await jarvis("login", "chatgpt") == 0
    second = plan.store.chatgpt
    assert second["email"] == "other@example.com" and second["client_id"] != first["client_id"]
    assert second["ext_agent_host_id"] == first["ext_agent_host_id"]
    assert plan.chatgpt.revoked == [first["refresh_token"]]


async def test_nothing_secret_is_in_the_address(plan: World) -> None:
    """Every user of a Linux computer can read how the browser was started."""
    await jarvis("login", "chatgpt")
    saved = plan.store.chatgpt
    await chatgpt_login.sign_in(plan.store, lambda url: None)
    sent = json.dumps(plan.chatgpt.authorizations[-1])
    assert not any(saved[name] in sent for name in ("id_token", "access_token", "refresh_token"))


async def test_login_on_a_computer_without_a_screen(
    plan: World, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    """Over SSH. The owner's browser is on another computer, so it can't come back here by itself."""
    monkeypatch.setattr(chatgpt_login, "has_browser", lambda: False)
    monkeypatch.setattr("webbrowser.open", lambda url: pytest.fail("nobody would see it"))
    said, pasted = "", []

    def owner(prompt: str) -> str:
        nonlocal said
        said += capsys.readouterr().out
        if not pasted:
            pasted.append("http://127.0.0.1:1455/auth/callback?code=stolen&state=wrong")
        elif len(pasted) == 1:
            url = next(line for line in said.splitlines() if line.startswith("http://127.0.0.1"))
            with httpx2.Client(trust_env=False) as http:
                pasted.append(http.get(url).headers["location"])
        return f" {pasted[-1]} "

    monkeypatch.setattr("builtins.input", owner)
    assert await jarvis("login", "chatgpt") == 0
    said += capsys.readouterr().out
    assert "That isn't the address of that page" in said and "Signed in as owner@example.com" in said
    assert len(pasted) == 2 and plan.store.config.brain == "chatgpt"

    typing(monkeypatch, "other", "")  # and another time the owner gives up
    assert await jarvis("login", "chatgpt") == 1
    assert "Nothing was pasted" in capsys.readouterr().out and plan.store.chatgpt["access_token"]


def test_whether_the_owner_sees_a_browser(monkeypatch: pytest.MonkeyPatch) -> None:
    for name in ("SSH_CONNECTION", "SSH_TTY", "DISPLAY", "WAYLAND_DISPLAY", "BROWSER"):
        monkeypatch.delenv(name, raising=False)
    assert chatgpt_login.has_browser() is (sys.platform in ("win32", "darwin"))
    monkeypatch.setenv("DISPLAY", ":0")
    assert chatgpt_login.has_browser()
    monkeypatch.setenv("SSH_CONNECTION", "192.0.2.1 5 192.0.2.2 22")
    assert not chatgpt_login.has_browser()


async def test_the_login_is_declined(
    plan: World, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    plan.chatgpt.decline = True
    assert await jarvis("login", "chatgpt") == 1
    assert "declined in the browser" in capsys.readouterr().out
    assert plan.store.config.brain == "openai-key" and plan.store.chatgpt == {}

    # Signed in, but without the permission to use the plan.
    plan.chatgpt.decline = False
    plan.chatgpt.scopes = "openid profile email offline_access"
    assert await jarvis("login", "chatgpt") == 1
    assert "hasn't allowed Jarvis" in capsys.readouterr().out and plan.store.config.brain == "openai-key"
    assert "prompt" not in plan.chatgpt.authorizations[-1]
    plan.chatgpt.scopes = chatgpt_login.SCOPES
    typing(monkeypatch, "")
    assert await jarvis("login", "chatgpt") == 0
    assert plan.chatgpt.authorizations[-1]["prompt"] == "consent" and plan.store.config.brain == "chatgpt"


@pytest.mark.parametrize(
    "claims",
    [{"aud": "someone-else"}, {"iss": "https://evil.example"}, {"nonce": "old"}, {"exp": 1}, {"sub": " "}],
    ids=lambda claims: next(iter(claims)),
)
async def test_an_identity_that_does_not_fit(plan: World, claims: dict[str, Any]) -> None:
    plan.chatgpt.claims = claims
    with pytest.raises(chatgpt_login.LoginError):
        await chatgpt_login.sign_in(plan.store, lambda url: None)
    assert plan.store.chatgpt == {}


async def test_an_identity_signed_by_someone_else(plan: World) -> None:
    plan.chatgpt.signs_with = new_key()
    with pytest.raises(chatgpt_login.LoginError, match="couldn't be verified"):
        await chatgpt_login.sign_in(plan.store, lambda url: None)
    assert plan.store.chatgpt == {}


async def test_nobody_finishes_the_login(plan: World, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr("webbrowser.open", lambda url: False)
    with pytest.raises(chatgpt_login.LoginError, match="Nobody finished"):
        await chatgpt_login.sign_in(plan.store, lambda url: None, wait=0.1)


async def test_the_login_renews_itself(plan: World) -> None:
    await jarvis("login", "chatgpt")
    first = plan.store.chatgpt
    assert await chatgpt_login.access_token(plan.store) == first["access_token"]
    assert len(plan.chatgpt.token_requests) == 1

    # An hour later, from several places at once. The renewal can only be used once.
    plan.store.save_chatgpt({**first, "expires_at": time.time() + 100})
    tokens = await asyncio.gather(*(chatgpt_login.access_token(plan.store) for _ in range(5)))
    assert len(set(tokens)) == 1 and tokens[0] != first["access_token"]
    assert len(plan.chatgpt.token_requests) == 2 and "scope" not in plan.chatgpt.token_requests[1]
    assert plan.store.chatgpt["refresh_token"] != first["refresh_token"]
    assert plan.store.chatgpt["id_token"] == first["id_token"]

    # OpenAI stops taking it before its time.
    plan.chatgpt.access.clear()
    assert "gpt-6.3-astra" in await chatgpt_login.models(plan.store)
    assert len(plan.chatgpt.token_requests) == 3


async def test_the_login_is_taken_back(plan: World) -> None:
    await jarvis("login", "chatgpt")
    first = plan.store.chatgpt
    _, fake, _ = await plan.start()
    plan.chatgpt.access.clear()
    plan.chatgpt.refresh.clear()
    assert "isn't signed in to ChatGPT" in await fake.ask("Hello?")
    left = plan.store.chatgpt
    assert "access_token" not in left and "refresh_token" not in left and left["client_id"] == first["client_id"]
    status = (await plan.http.get("/api/status")).json()
    assert status["ready"] is True and "Run 'jarvis login chatgpt'" in status["problems"][0]


async def test_openai_is_away_when_the_login_needs_renewing(plan: World, monkeypatch: pytest.MonkeyPatch) -> None:
    await jarvis("login", "chatgpt")
    plan.store.save_chatgpt({**plan.store.chatgpt, "expires_at": 0})
    monkeypatch.setenv("JARVIS_OPENAI_AUTH_URL", "http://127.0.0.1:9")
    with pytest.raises(BrainError, match="can't reach OpenAI"):
        await chatgpt_login.access_token(plan.store)
    assert plan.store.chatgpt["refresh_token"]  # it can still be used later


async def test_what_goes_wrong_with_the_plan_is_said(plan: World) -> None:
    await jarvis("login", "chatgpt")
    _, fake, _ = await plan.start()
    plan.chatgpt.fail("subscription_sharing_usage_limit_exceeded")
    assert "limit for Jarvis is used up" in await fake.ask("Hello?")
    plan.chatgpt.refuse(429, "subscription_sharing_usage_limit_exceeded")
    assert "limit for Jarvis is used up" in await fake.ask("Hello?")
    plan.chatgpt.refuse(403, detail="Not in this region.")
    assert "Not in this region." in await fake.ask("Hello?")
    plan.chatgpt.refuse(503, "subscription_sharing_usage_unavailable")
    assert "Try again in a minute" in await fake.ask("Hello?")
    plan.chatgpt.script.append("cut")
    assert "stopped before it had an answer" in await fake.ask("Hello?")
    plan.chatgpt.say("Back again.")
    assert await fake.ask("Hello?") == "Back again."


async def test_a_model_or_workspace_without_the_extras(plan: World) -> None:
    await jarvis("login", "chatgpt")
    _, fake, _ = await plan.start()
    plan.chatgpt.refuse(400, "subscription_sharing_unsupported_capability", param="reasoning.effort")
    plan.chatgpt.refuse(400, "subscription_sharing_unsupported_capability", param="tools[1]")
    plan.chatgpt.say("Four.")
    assert await fake.ask("What is two and two?") == "Four."
    assert "reasoning" not in plan.chatgpt.requests[-1] and len(plan.chatgpt.requests[-1]["tools"]) == 1


@pytest.mark.parametrize(
    ("offered", "chosen", "used"),
    [
        (["gpt-6.2-sol", "gpt-6.3-astra"], "auto", "gpt-6.3-astra"),
        (["gpt-6.2-sol", "gpt-6.1-sol"], "auto", "gpt-6.2-sol"),
        (["gpt-6.2-sol", "gpt-6.1-sol"], "gpt-6.1-sol", "gpt-6.1-sol"),
    ],
)
async def test_which_model_of_the_plan(plan: World, offered: list[str], chosen: str, used: str) -> None:
    await jarvis("login", "chatgpt")
    plan.chatgpt.models = offered
    plan.store.save_config(chatgpt_model=chosen)
    _, fake, _ = await plan.start()
    plan.chatgpt.say("Hello.")
    assert await fake.ask("Hello?") == "Hello."
    assert plan.chatgpt.requests[0]["model"] == used


async def test_status_and_doctor(
    plan: World, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    monkeypatch.setattr(cli, "_tailnet_link", lambda store, set_up: cli.Link(problem="No tailnet.", fix="Join one."))
    await jarvis("login", "chatgpt")
    status = (await plan.http.get("/api/status")).json()
    assert status["brain"] == "chatgpt" and status["brain_model"] == "chatgpt" and status["problems"] == []
    await jarvis("doctor")
    assert "PASS  ChatGPT login works" in capsys.readouterr().out
    await jarvis("logout", "chatgpt")
    plan.store.save_config(brain="chatgpt")
    status = (await plan.http.get("/api/status")).json()
    assert "isn't signed in to ChatGPT" in status["problems"][0]


async def test_logout(plan: World, capsys: pytest.CaptureFixture[str]) -> None:
    await jarvis("login", "chatgpt")
    first = plan.store.chatgpt
    assert await jarvis("logout", "chatgpt") == 0
    assert "signed out of ChatGPT" in capsys.readouterr().out and plan.store.config.brain == "openai-key"
    assert plan.chatgpt.revoked == [first["refresh_token"]]
    assert "eyJ" not in plan.store.chatgpt_path.read_text() and "rt_" not in plan.store.chatgpt_path.read_text()
    assert plan.store.chatgpt["ext_agent_host_id"] == first["ext_agent_host_id"]

    await chatgpt_login.sign_in(plan.store, lambda url: None)
    assert plan.store.chatgpt["client_id"] == first["client_id"]  # not a second Jarvis in ChatGPT's settings
    plan.chatgpt.revoke_status = 503
    assert await jarvis("logout", "chatgpt") == 0
    said = capsys.readouterr().out
    assert "didn't confirm" in said and "chatgpt.com/settings" in said and "refresh_token" not in plan.store.chatgpt


async def test_tokens_stay_out_of_messages(plan: World) -> None:
    await jarvis("login", "chatgpt")
    saved = plan.store.chatgpt
    text = redact(f"refused {saved['access_token']} and {saved['id_token']}", plan.store.secrets)
    assert text == "refused [hidden] and [hidden]"
