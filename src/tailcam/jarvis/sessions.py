"""Starts sessions with OpenAI, one at a time, and remembers the last few."""

from __future__ import annotations

import asyncio
import logging
import time
from collections import OrderedDict
from collections.abc import Callable
from functools import partial
from typing import Any

import openai
from openai import AsyncOpenAI
from openai.types.live import DataChannelConfigParam, SessionUsage
from openai.types.live.media_session_config_param import MediaSessionConfigParam

from tailcam.jarvis import chatgpt_login, prompts
from tailcam.jarvis.brains import Brain, chatgpt, claude_key, claude_login
from tailcam.jarvis.config import Config, Store, command, openai_url
from tailcam.jarvis.costs import Ledger, Meter
from tailcam.jarvis.door import PATH as DOOR
from tailcam.jarvis.door import ToolDoor
from tailcam.jarvis.errors import ApiError
from tailcam.jarvis.live import LiveSession, Mode, Timing, close_for_sure
from tailcam.jarvis.redact import redact
from tailcam.jarvis.tools import ToolBox

log = logging.getLogger(__name__)

VOICE_MODEL = "gpt-live-1.2"
VOICE = "cedar"
# The most OpenAI allows. Its clock runs while the brain works, and an answer that comes after the
# session fell asleep may not be spoken, so a short rest is a bad bargain.
IDLE_SECONDS = 60
_SETUP = command("setup")
NO_KEY = f"No OpenAI key is saved yet. The voice needs one. Run '{_SETUP}' on this computer."

# Exactly what docs/jarvis-contract.md lets a phone send and hear. The hub's own line is not limited.
DATA_CHANNEL: DataChannelConfigParam = {
    "allowed_client_events": ["session.input_audio.mute", "session.input_audio.unmute"],
    "allowed_server_events": [
        {"type": kind}
        for kind in (
            "session.started",
            "session.closed",
            "session.paused",
            "session.resumed",
            "session.input_transcript.delta",
            "session.output_transcript.delta",
            "session.input_audio.muted",
            "session.input_audio.unmuted",
            "session.delegation.created",
            "error",
            "info",
        )
    ],
}


def session_config(
    mode: Mode, brain_model: str, tools: ToolBox, *, brain_here: bool = False
) -> MediaSessionConfigParam:
    """'brain_here' is for a brain that the hub runs, instead of one inside OpenAI's session."""
    config: MediaSessionConfigParam = {
        "model": VOICE_MODEL,
        "instructions": prompts.voice(mode, sees=not brain_here),
        "audio": {"output": {"voice": VOICE}},
        "store": False,
        "client": {"data_channel": DATA_CHANNEL},
        "delegation": {
            "type": "responses",
            "responses": {
                "model": brain_model,
                "instructions": prompts.brain(),
                "include_input_audio": True,
                "parallel_tool_calls": True,
                "reasoning": {"effort": "low"},
                "tools": [*tools.definitions, {"type": "web_search"}],
            },
        },
    }
    if brain_here:
        config["delegation"] = {"type": "client"}
    if mode == "listen":
        config["wake_policy"] = {"type": "speech"}
        config["idle_timeout_s"] = IDLE_SECONDS
    return config


class SessionManager:
    def __init__(self, store: Store, tools: ToolBox, ledger: Ledger, timing: Timing) -> None:
        self._store = store
        self._tools = tools
        self._ledger = ledger
        self._timing = timing
        self._starting = asyncio.Lock()
        self._recent: OrderedDict[str, LiveSession] = OrderedDict()
        self._client: tuple[str, AsyncOpenAI] | None = None
        self._leftovers: asyncio.Task[Any] | None = None
        self.key_check = KeyCheck(store)
        self.door = ToolDoor(tools)

    @property
    def active(self) -> LiveSession | None:
        return next((session for session in self._recent.values() if not session.ended), None)

    def get(self, session_id: str) -> LiveSession | None:
        return self._recent.get(session_id)

    async def start(self, *, sdp: str, mode: Mode, video: bool, replace: bool, address: str) -> tuple[LiveSession, str]:
        """Returns the session and OpenAI's WebRTC answer. 'address' is where this computer reaches the hub."""
        async with self._starting:
            key = self._store.secrets.openai_key
            if not key:
                raise ApiError("openai_key_missing", f"The hub has no OpenAI key yet. Run '{_SETUP}' on its computer.")
            if running := self.active:
                if not replace and not running.ending:
                    raise ApiError("session_active", "Jarvis is already in a session.")
                await running.end("closed")
            config = self._store.config
            if self._ledger.today_usd() >= config.daily_usd:
                raise ApiError(
                    "daily_limit_reached",
                    f"Today's spending limit of ${config.daily_usd:.2f} is used up. It starts again at midnight.",
                )
            client = await self._client_for(key)
            brain = self._brain(config, address)
            wanted = session_config(mode, config.brain_model, self._tools, brain_here=brain is not None)
            created = await self._create(client, wanted, sdp)
            session = LiveSession(
                session_id=created.session.id,
                mode=mode,
                client=client,
                tools=self._tools,
                ledger=self._ledger,
                brain=brain,
                brain_model=brain_model(config) if paid_by_use(config) else "",
                max_seconds=config.max_session_minutes * 60,
                daily_usd=config.daily_usd,
                timing=self._timing,
                clean=self._clean,
            )
            session.start()
            self._recent[session.id] = session
            while len(self._recent) > 10:
                self._recent.popitem(last=False)
            log.info("session started: mode %s, video %s", mode, video)
            return session, created.transport.sdp

    def _brain(self, config: Config, address: str) -> Brain | None:
        if config.brain == "chatgpt":
            return chatgpt.ChatGPTBrain(
                store=self._store, instructions=prompts.brain(sees=False), tools=self._tools, clean=self._clean
            )
        if config.brain == "claude-key":
            return claude_key.ClaudeKeyBrain(
                key=self._store.secrets.anthropic_key,
                model=config.claude_model,
                instructions=prompts.brain(sees=False),
                tools=self._tools,
                clean=self._clean,
            )
        if config.brain == "claude":
            return claude_login.ClaudeLoginBrain(
                instructions=prompts.brain(sees=False), door=self.door, tools_url=address + DOOR, clean=self._clean
            )
        return None

    def close_leftovers(self) -> None:
        """A hub that was killed left its session running, and costing money, at OpenAI."""
        left = self._ledger.left_open()
        if left and (key := self._store.secrets.openai_key):
            self._leftovers = asyncio.create_task(self._close_leftovers(left, key))

    async def _close_leftovers(self, left: dict[str, float], key: str) -> None:
        async with make_client(key) as client:
            for session_id, brain_usd in left.items():
                await close_for_sure(client, session_id, partial(self._leftover_closed, session_id, brain_usd))

    def _leftover_closed(self, session_id: str, brain_usd: float, usage: SessionUsage | None) -> None:
        log.info("closed a session left open by the last run: %s", "in time" if usage else "it was already gone")
        if usage is not None:
            meter = Meter("")
            meter.set_mode("stopped")
            meter.voice_report(usage.seconds, usage.active_seconds, usage.paused_seconds)
            self._ledger.record(session_id, meter.usd + brain_usd)
        self._ledger.closed(session_id)

    async def _client_for(self, key: str) -> AsyncOpenAI:
        if self._client is None or self._client[0] != key:
            if self._client is not None:
                await self._client[1].close()
            self._client = (key, make_client(key))
        return self._client[1]

    async def _create(self, client: AsyncOpenAI, config: MediaSessionConfigParam, sdp: str) -> Any:
        while True:
            try:
                return await client.live.create(session=config, transport={"type": "webrtc", "sdp": sdp})
            except openai.BadRequestError as exc:
                if not _drop_extra(config, exc):
                    raise self._rejected(exc) from exc
                log.warning("OpenAI refused an optional setting, trying without it: %s", self._clean(str(exc)))
            except openai.APIStatusError as exc:
                raise self._rejected(exc) from exc
            except openai.APIConnectionError as exc:
                raise ApiError(
                    "openai_unreachable", "The hub can't reach OpenAI. Check your computer's internet connection."
                ) from exc

    def _rejected(self, exc: openai.APIStatusError) -> ApiError:
        body = exc.body if isinstance(exc.body, dict) else {}
        said = self._clean(str(body.get("message") or exc.message))[:400]
        log.warning("OpenAI refused the session: %s %s", exc.status_code, said)
        if exc.status_code == 401:
            self.key_check.forget()
            return ApiError("openai_rejected", f"OpenAI did not accept the saved key. Run '{_SETUP}' with a new one.")
        if exc.status_code >= 500:
            return ApiError("openai_unreachable", "OpenAI is having trouble right now. Try again in a minute.")
        return ApiError("openai_rejected", f"OpenAI said: {said}")

    def _clean(self, text: str) -> str:
        return redact(text, self._store.secrets)

    async def close(self) -> None:
        if self._leftovers is not None:
            self._leftovers.cancel()
        if session := self.active:
            await session.end("closed")
        if self._client is not None:
            await self._client[1].close()


def brain_model(config: Config) -> str:
    """The model that thinks. With a login, the plan decides which."""
    return {"claude-key": config.claude_model, "claude": "claude", "chatgpt": "chatgpt"}.get(
        config.brain, config.brain_model
    )


def paid_by_use(config: Config) -> bool:
    """False for a login, whose plan is paid for already."""
    return config.brain.endswith("-key")


def make_client(key: str, timeout: float = 20) -> AsyncOpenAI:
    # No automatic retries: a repeated create could start, and bill, two sessions.
    return AsyncOpenAI(api_key=key, base_url=openai_url(), timeout=timeout, max_retries=0)


def _drop_extra(config: MediaSessionConfigParam, exc: openai.BadRequestError) -> bool:
    """Take out one nice-to-have that OpenAI says it can't use with this brain model."""
    said = f"{exc.param or ''} {exc.message}"
    delegation: Any = config.get("delegation")
    brain = delegation.get("responses") or {}
    for name in ("include_input_audio", "reasoning", "parallel_tool_calls"):
        if name in said and name in brain:
            del brain[name]
            return True
    return False


class KeyCheck:
    """Asks now and then whether the saved keys and logins work, for the status page."""

    def __init__(self, store: Store, clock: Callable[[], float] = time.monotonic) -> None:
        self._store = store
        self._clock = clock
        self._asked: Any = None
        self._found = ("", "")
        self._good_until = -1.0
        self._lock = asyncio.Lock()

    def forget(self) -> None:
        self._good_until = -1.0

    async def problems(self) -> tuple[str, str]:
        async with self._lock:
            login = self._store.chatgpt
            signed_in = login.get("client_id"), bool(login.get("access_token"))
            asked = (self._store.secrets, self._store.config, signed_in)
            if asked != self._asked or self._clock() >= self._good_until:
                self._found = await check_access(self._store)
                self._asked = asked
                self._good_until = self._clock() + (15 if any(self._found) else 600)
            return self._found


async def check_access(store: Store) -> tuple[str, str]:
    """Free, read-only calls. What stops a session, then what only limits it: '' or one plain sentence."""
    key, config = store.secrets.openai_key, store.config
    if config.brain == "openai-key":
        return await check_key(key, config.brain_model)
    (voice, _), brain = await asyncio.gather(check_key(key, ""), check_brain(store, config.brain))
    return voice, f"{brain} Until then Jarvis can talk and see, but not look things up." if brain else ""


async def check_brain(store: Store, name: str) -> str:
    """Whether that brain can be used: '' or one plain sentence."""
    if name == "openai-key":
        return " ".join(await check_key(store.secrets.openai_key, store.config.brain_model)).strip()
    if name == "chatgpt":
        return await chatgpt_login.check_login(store)
    if name == "claude-key":
        return await claude_key.check_key(store.secrets.anthropic_key, store.config.claude_model)
    return await claude_login.check_login()


async def check_key(key: str, brain_model: str) -> tuple[str, str]:
    """The same for the OpenAI key alone. Without a brain model, only what the voice needs."""
    if not key:
        return NO_KEY, ""
    async with make_client(key, timeout=5) as client:
        problem = await _voice_problem(client)
        return problem, await _brain_problem(client, brain_model) if brain_model and not problem else ""


async def _voice_problem(client: AsyncOpenAI) -> str:
    try:
        await client.models.retrieve(VOICE_MODEL)
    except openai.AuthenticationError:
        return f"OpenAI does not accept the saved key. Run '{_SETUP}' with a new one."
    except openai.NotFoundError:
        return f"This OpenAI account can't use {VOICE_MODEL} yet. Check the project the key belongs to."
    except openai.APIStatusError as exc:
        # A key limited to some endpoints may refuse this call and still start sessions.
        log.info("key check inconclusive: %s", exc.status_code)
    except openai.APIConnectionError:
        return "This computer can't reach OpenAI. Check its internet connection."
    return ""


async def _brain_problem(client: AsyncOpenAI, model: str) -> str:
    try:
        await client.models.retrieve(model)
    except openai.APIStatusError as exc:
        # A key limited to some endpoints is refused too, but then the reason isn't the model.
        if exc.status_code == 404 or (exc.status_code == 403 and model in exc.message):
            return (
                f"This OpenAI account can't use {model} yet, so Jarvis can talk and see, but can't look things up, "
                "use your cameras or take notes. Check the project the key belongs to."
            )
        log.info("brain model check inconclusive: %s", exc.status_code)
    except openai.APIConnectionError as exc:
        log.info("brain model check inconclusive: %r", exc)
    return ""
