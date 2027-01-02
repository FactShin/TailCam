"""One conversation with OpenAI's Live API, watched and served by the hub.

The phone and OpenAI exchange sound and video directly. The hub holds a second
line into the same session, the sideband, where it hears what is going on,
answers the brain's tool calls, keeps the bill and ends the session.
"""

from __future__ import annotations

import asyncio
import logging
import sqlite3
import time
from collections import deque
from collections.abc import Callable, Coroutine, Mapping
from dataclasses import dataclass, field
from datetime import datetime, timezone
from typing import TYPE_CHECKING, Any, Literal

from openai import AsyncOpenAI
from openai.types.live import ConnectClientEventParam, SessionClosedEvent, SessionUsage
from openai.types.responses.response_input_item_param import FunctionCallOutput
from openai.types.websocket_reconnection import ReconnectingEvent

from tailcam.jarvis.brains import Brain, BrainError, Transcript, fit_to_speak
from tailcam.jarvis.costs import Ledger, Meter
from tailcam.jarvis.tools import Output, ToolBox, ToolError

if TYPE_CHECKING:
    from openai.resources.live.sideband import AsyncSidebandConnection

log = logging.getLogger(__name__)

Mode = Literal["listen", "watch"]

# Signs that the model is awake, for when session.resumed was missed.
_AWAKE = {
    "session.input_transcript.delta",
    "session.output_transcript.delta",
    "session.output_audio.delta",
    "session.delegation.created",
}
_ENDED_BECAUSE = {"close_requested": "closed", "remote_hangup": "closed"}


@dataclass(frozen=True)
class Timing:
    """Seconds. Tests shorten these."""

    heartbeat: float = 60
    warn_before: float = 60
    tick: float = 1
    close_wait: float = 4
    hear_out: float = 0.3  # the last words can be written down just after the question was handed over
    think: float = 50  # OpenAI lets a quiet session fall asleep after 60


@dataclass
class Activity:
    id: int
    at: datetime
    kind: str
    text: str

    def body(self) -> dict[str, Any]:
        return {"id": self.id, "at": self.at.strftime("%Y-%m-%dT%H:%M:%SZ"), "kind": self.kind, "text": self.text}


@dataclass
class _Round:
    """One brain response and the tools it asked for."""

    calls: list[asyncio.Task[FunctionCallOutput]] = field(default_factory=list)


class LiveSession:
    def __init__(
        self,
        *,
        session_id: str,
        mode: Mode,
        client: AsyncOpenAI,
        tools: ToolBox,
        ledger: Ledger,
        brain: Brain | None,
        brain_model: str,
        max_seconds: float,
        daily_usd: float,
        timing: Timing,
        clean: Callable[[str], str],
    ) -> None:
        self.id = session_id
        self.mode = mode
        self.max_seconds = max_seconds
        self.state = "connecting"
        self.ended_reason: str | None = None
        self._client = client
        self._tools = tools
        self._ledger = ledger
        self._daily_usd = daily_usd
        self._timing = timing
        self._clean = clean
        self._brain = brain  # None: it runs inside OpenAI's session
        self._said = Transcript()
        self._brain_away: asyncio.Task[None] | None = None
        self._meter = Meter(brain_model)
        self._started = time.monotonic()
        self._stopped: float | None = None
        self._last_poll = self._started
        self._activity: deque[Activity] = deque(maxlen=20)
        self._activity_count = 0
        self._paused_at = 0.0
        self._heard: dict[str, None] = {}  # the newest event ids, in order
        self._waiting_for: set[str | None] = set()  # questions the brain has not answered yet
        self._rounds: dict[str | None, _Round] = {}
        self._seen_calls: set[str] = set()
        self._warned = False
        self._wanted_reason: str | None = None
        self._line: AsyncSidebandConnection | None = None
        self._line_ready = asyncio.Event()
        self._closed_by_openai = asyncio.Event()
        self._over = asyncio.Event()
        self._tasks: set[asyncio.Task[Any]] = set()  # cancelled when the session ends
        self._closing: asyncio.Task[None] | None = None
        self._goodbye: asyncio.Task[None] | None = None
        self._save_cost()
        self._mark_open()

    def start(self) -> None:
        if self._brain is not None:
            self._brain.open(self)
        self._spawn(self._run_line())
        self._spawn(self._watch_clock())

    def _spawn(self, work: Coroutine[Any, Any, Any]) -> asyncio.Task[Any]:
        task = asyncio.create_task(work)
        self._tasks.add(task)
        task.add_done_callback(self._tasks.discard)
        return task

    # What the phone sees

    @property
    def ended(self) -> bool:
        return self.state == "ended"

    @property
    def elapsed(self) -> float:
        return (self._stopped or time.monotonic()) - self._started

    def touch(self) -> None:
        self._last_poll = time.monotonic()

    def body(self) -> dict[str, Any]:
        elapsed = int(self.elapsed)
        return {
            "session_id": self.id,
            "state": self.state,
            "mode": self.mode,
            "elapsed_seconds": elapsed,
            "remaining_seconds": 0 if self.ended else max(0, int(self.max_seconds) - elapsed),
            "cost_usd": round(self._meter.usd, 4),
            "activity": [entry.body() for entry in self._activity],
            "ended_reason": self.ended_reason,
        }

    def note(self, kind: str, text: str) -> None:
        self._activity_count += 1
        self._activity.append(Activity(self._activity_count, datetime.now(timezone.utc), kind, self._clean(text)))

    # The sideband

    async def _run_line(self) -> None:
        manager = self._client.live.sideband.connect(
            session_id=self.id, graceful_close=True, on_reconnecting=self._on_reconnecting
        )
        for attempt in range(4):
            try:
                self._line = await manager.enter()
                break
            except Exception as exc:
                log.warning("sideband attach %d failed: %r", attempt + 1, exc)
                await asyncio.sleep(0.4 * 2**attempt)
        self._line_ready.set()
        if self._line is None:
            self.note("error", "The hub could not join the session, so it was ended.")
            self._end_soon("connection_lost")
            return
        line = self._line
        try:
            async for event in line:
                try:
                    self._on_event(event)
                except Exception:
                    # One odd event must not take the whole session down.
                    log.exception("could not handle a %s event", getattr(event, "type", "strange"))
        except Exception as exc:
            log.warning("sideband lost: %r", exc)
        finally:
            self._line = None
            await line.close()
        if not self._closed_by_openai.is_set() and self._wanted_reason is None:
            self.note("error", "The hub lost its line to OpenAI, so the session was ended.")
            self._end_soon("connection_lost")

    def _on_reconnecting(self, event: ReconnectingEvent) -> None:
        log.warning("sideband dropped (code %s), attempt %d", event.close_code, event.attempt)

    def _repeated(self, event: Any) -> bool:
        """OpenAI plays the last three seconds again to a line that comes back, with the same ids."""
        event_id = getattr(event, "event_id", None)  # sound has none
        if not event_id:
            return False
        if event_id in self._heard:
            return True
        self._heard[event_id] = None
        if len(self._heard) > 5000:
            del self._heard[next(iter(self._heard))]
        return False

    def _on_event(self, event: Any) -> None:
        if self._repeated(event):
            return
        kind = event.type
        if kind == "session.closed":
            self._on_closed(event)
        elif self.ended:
            return
        elif kind == "session.paused":
            self._paused_at = time.monotonic()
            self._set_state("standby")
            if self._waiting_for:
                self._waiting_for.clear()
                self.note("error", "Jarvis fell asleep before the answer came. Say something to wake it.")
        elif kind == "session.resumed":
            self._set_state("active")
        elif kind in _AWAKE:
            # The tail of the last sentence can arrive just after the pause.
            if time.monotonic() - self._paused_at > 2:
                self._set_state("active")
            if kind == "session.delegation.created":
                self._waiting_for.add(event.delegation.id)
                self.note("thinking", "Thinking")
                if self._brain is not None:
                    self._spawn(self._think(self._brain, event.delegation.id))
            elif kind == "session.input_transcript.delta":
                self._said.add("Wearer", event.delta)
            elif kind == "session.output_transcript.delta":
                self._said.add("Jarvis", event.delta)
        elif kind in ("session.started", "session.input_audio.append"):
            if self.state == "connecting":
                # In listen mode the model stays asleep until it first hears speech.
                self._set_state("standby" if self.mode == "listen" else "active")
        elif kind == "session.usage.updated":
            self._on_voice_usage(event.usage)
        elif kind == "response.event":
            self._on_brain_event(event.delegation_id, event.event)
        elif kind == "error":
            log.warning("OpenAI reported %s: %s", event.error.code, event.error.message)
            self.note("error", f"OpenAI reported a problem: {event.error.message}")

    def _set_state(self, state: str) -> None:
        if self.state != state:
            self.state = state
            self._meter.set_mode("standby" if state == "standby" else "active")

    def _on_voice_usage(self, usage: SessionUsage) -> None:
        self._meter.voice_report(usage.seconds, usage.active_seconds, usage.paused_seconds)
        self._save_cost()

    def _save_cost(self) -> float:
        """Write down the cost so far; returns today's total."""
        usd = self._meter.usd
        try:
            self._ledger.record(self.id, usd)
            return self._ledger.today_usd()
        except sqlite3.Error:
            log.exception("could not save the cost")  # the limits still hold for this session
            return usd

    def _mark_open(self) -> None:
        """So that the next start can close this session if the hub is killed."""
        try:
            self._ledger.opened(self.id, self._meter.brain_usd)
        except sqlite3.Error:
            log.exception("could not write down that a session is open")

    def _confirmed_closed(self, usage: SessionUsage | None) -> None:
        if usage is not None:
            self._on_voice_usage(usage)
        try:
            self._ledger.closed(self.id)
        except sqlite3.Error:
            log.exception("could not write down that a session is closed")

    def _on_closed(self, event: SessionClosedEvent) -> None:
        self._confirmed_closed(event.usage)
        self._closed_by_openai.set()
        if self._wanted_reason is None:
            self._finish(_ENDED_BECAUSE.get(event.reason, event.reason))

    # The brain and its tools

    def _on_brain_event(self, delegation: str | None, event: Mapping[str, Any]) -> None:
        kind = event.get("type")
        if kind == "response.created":
            self._rounds[delegation] = _Round()
        elif kind == "response.output_item.added":
            if _mapping(event.get("item")).get("type") == "web_search_call":
                self.note("tool", "Searching the web")
        elif kind == "response.output_item.done":
            item = _mapping(event.get("item"))
            call_id = str(item.get("call_id") or "")
            if item.get("type") == "function_call" and call_id and call_id not in self._seen_calls:
                self._seen_calls.add(call_id)
                call = self._call(call_id, str(item.get("name")), str(item.get("arguments") or ""))
                self._rounds.setdefault(delegation, _Round()).calls.append(self._spawn(call))
        elif kind in ("response.completed", "response.incomplete", "response.failed"):
            # These snapshots leave out the output, which is why the calls are collected above.
            response = _mapping(event.get("response"))
            self._meter.brain_report(str(response.get("id") or ""), _mapping(response.get("usage")))
            self._save_cost()
            self._mark_open()
            finished = self._rounds.pop(delegation, None)
            if not (finished and finished.calls):
                self._waiting_for.discard(delegation)
            if kind == "response.failed":
                reason = _mapping(response.get("error")).get("message") or "no reason given"
                log.warning("brain response failed: %s", reason)
                self.note("error", f"The brain could not finish: {reason}")
            elif finished and finished.calls:
                self._spawn(self._answer(finished))
        elif kind == "error":
            log.warning("brain error %s: %s", event.get("code"), event.get("message"))
            self.note("error", f"The brain had a problem: {event.get('message')}")
            self._rounds.pop(delegation, None)
            self._waiting_for.discard(delegation)

    async def use_tool(self, name: str, arguments: str) -> tuple[Output, bool]:
        """What came back, and whether it worked."""
        self.note("tool", self._tools.doing(name, arguments))
        try:
            return await self._tools.run(name, arguments), True
        except ToolError as exc:
            self.note("error", str(exc))
            return f"Failed: {exc}", False

    async def _call(self, call_id: str, name: str, arguments: str) -> FunctionCallOutput:
        output, _ = await self.use_tool(name, arguments)
        return {"type": "function_call_output", "call_id": call_id, "output": output}

    async def _answer(self, finished: _Round) -> None:
        """Every output first, then one request to carry on."""
        outputs = await asyncio.gather(*finished.calls)
        try:
            for output in outputs:
                await self._send({"type": "response.item.create", "item": output})
            await self._send({"type": "response.create"})
        except Exception as exc:
            log.warning("could not send tool results: %r", exc)
            self.note("error", "The hub could not pass on what it found.")

    async def _think(self, brain: Brain, delegation: str) -> None:
        """Put the question to a brain on this side, and have the voice say what it answers."""
        try:
            await self._hear_out()
            answer = await asyncio.wait_for(brain.answer(self._said), self._timing.think)
        except (BrainError, asyncio.TimeoutError) as exc:
            reason = str(exc) or "The brain took too long, so I stopped it."
            self.note("error", reason)
            answer = f"That did not work. {reason}"
        except Exception:
            log.exception("the brain failed")
            self.note("error", "The brain had a problem in the hub. The details are in hub.log.")
            answer = "That did not work. The brain had a problem on the computer."
        self._waiting_for.discard(delegation)
        content = fit_to_speak(answer)
        try:
            await self._send({"type": "session.commentary.append", "content": content, "delegation_id": delegation})
        except Exception as exc:
            log.warning("could not pass on the answer: %r", exc)
            self.note("error", "The hub could not pass on the answer.")

    async def _hear_out(self) -> None:
        wait = self._timing.hear_out
        for _ in range(4):
            await asyncio.sleep(wait)
            if time.monotonic() - self._said.changed >= wait:
                return

    def spent(self, response_id: str, model: str, usage: Mapping[str, Any]) -> None:
        self._meter.brain_report(response_id, usage, model)
        self._save_cost()
        self._mark_open()

    async def _send(self, event: ConnectClientEventParam) -> None:
        """Send over the sideband. The SDK holds messages while it reconnects, but in the moment
        before it notices a drop the send just fails, and an unanswered brain stays silent."""
        for tries_left in (3, 2, 1, 0):
            if self._line is None or self._wanted_reason is not None:
                return
            try:
                return await self._line.send(event)
            except Exception:
                if not tries_left:
                    raise
                await asyncio.sleep(0.5)

    # Limits and the end

    @property
    def ending(self) -> bool:
        return self._wanted_reason is not None

    async def _watch_clock(self) -> None:
        while True:
            await asyncio.sleep(self._timing.tick)
            money_left = self._daily_usd - self._save_cost()
            time_left = self.max_seconds - self.elapsed
            if time.monotonic() - self._last_poll > self._timing.heartbeat:
                return self._end_soon("client_gone")
            if time_left <= 0:
                return self._end_soon("time_limit")
            if money_left <= 0:
                return self._end_soon("daily_limit")
            if self.state == "active" and not self._warned:
                if time_left <= self._timing.warn_before:
                    await self._warn("About a minute is left before this session's time limit.")
                elif money_left <= self._meter.rate * self._timing.warn_before:
                    await self._warn("Today's spending limit is nearly reached, so this session ends within a minute.")

    async def _warn(self, text: str) -> None:
        if self._line is None:
            return
        self._warned = True
        try:
            await self._line.session.commentary.append(
                content=f"{text} Tell the wearer now, in one short sentence.", delegation_id=None
            )
        except Exception as exc:
            log.warning("could not give the warning: %r", exc)

    def _end_soon(self, reason: str) -> None:
        if self._closing is None:
            self._closing = asyncio.create_task(self.end(reason))

    async def end(self, reason: str) -> None:
        """Close the session and wait until it is closed. Safe to call again."""
        if self.ended:
            return
        if self._wanted_reason is not None:
            await self._over.wait()
            return
        self._wanted_reason = reason
        if not await self._ask_to_close():
            # Until OpenAI confirms, the phone may still be connected and costing money.
            self._goodbye = asyncio.create_task(close_for_sure(self._client, self.id, self._confirmed_closed))
        self._finish(reason)
        if self._brain_away is not None:
            await self._brain_away

    async def _ask_to_close(self) -> bool:
        wait = self._timing.close_wait
        try:
            await asyncio.wait_for(self._line_ready.wait(), wait)
            if self._line is None:
                return False
            await asyncio.wait_for(self._line.session.close(), wait)
            await asyncio.wait_for(self._closed_by_openai.wait(), wait)
            return True
        except Exception as exc:
            log.warning("OpenAI did not confirm the end: %r", exc)
            return False

    def _finish(self, reason: str) -> None:
        if self.ended:
            return
        self._stopped = time.monotonic()
        self._meter.set_mode("stopped")
        self._save_cost()
        self.state = "ended"
        self.ended_reason = reason
        self._over.set()
        log.info("session ended: %s after %d s, about $%.3f", reason, self.elapsed, self._meter.usd)
        current = asyncio.current_task()
        for task in list(self._tasks):
            if task is not current:
                task.cancel()
        if self._brain is not None:
            self._brain_away = asyncio.create_task(self._brain.close())


async def close_for_sure(client: AsyncOpenAI, session_id: str, closed: Callable[[SessionUsage | None], None]) -> None:
    """Close a session over a line of its own, and call back once OpenAI confirms that it is gone."""
    for pause in (0, 3, 10, 30, 60):
        await asyncio.sleep(pause)
        try:
            return closed(await asyncio.wait_for(_close_on_new_line(client, session_id), 12))
        except Exception as exc:
            if getattr(getattr(exc, "response", None), "status_code", None) in (404, 410):
                return closed(None)
            log.warning("could not confirm the session closed: %r", exc)


async def _close_on_new_line(client: AsyncOpenAI, session_id: str) -> SessionUsage:
    async with client.live.sideband.connect(session_id=session_id, graceful_close=True) as line:
        await line.session.close()
        async for event in line:
            if event.type == "session.closed":
                return event.usage
    raise ConnectionError("the line ended first")


def _mapping(value: Any) -> Mapping[str, Any]:
    return value if isinstance(value, Mapping) else {}
