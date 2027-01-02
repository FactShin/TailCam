"""A stand-in for OpenAI's Live API, for tests on a machine that can't reach it.

It speaks the real protocol: it answers a WebRTC offer with a real peer, counts
the sound and video that arrive, and serves the sideband WebSocket. Every event
it sends is built from the OpenAI SDK's own types, and it refuses any request or
event that those types (or the written limits in the API spec) don't allow. It is
not a model: what it says is scripted.

    cd hub
    python -m tests.jarvis.fake_openai --port 9000

    JARVIS_HOME=/tmp/jarvis-test JARVIS_OPENAI_BASE_URL=http://127.0.0.1:9000/v1 \\
      OPENAI_API_KEY=sk-test-000000 python -m tailcam.jarvis setup --non-interactive
    JARVIS_HOME=/tmp/jarvis-test JARVIS_OPENAI_BASE_URL=http://127.0.0.1:9000/v1 \\
      python -m tailcam.jarvis run --no-tailscale

On its own it plays a short scene in every session: it wakes when it hears sound,
"hears" a question, has the brain list the cameras and look at the first one, says
what came back, and rests again. GET /fake/sessions tells you what it received.
"""

from __future__ import annotations

import argparse
import asyncio
import base64
import fractions
import importlib
import json
import logging
import math
import pkgutil
import time
from collections import deque
from collections.abc import Awaitable
from contextlib import asynccontextmanager
from typing import Any, get_args

import av
import numpy as np
import openai.types.live
import uvicorn
from aiortc import (
    MediaStreamTrack,
    RTCConfiguration,
    RTCPeerConnection,
    RTCRtpReceiver,
    RTCSessionDescription,
)
from aiortc.mediastreams import MediaStreamError
from openai import BaseModel
from openai.types import live
from openai.types.live.connect_client_event import ConnectClientEvent
from openai.types.live.connect_server_event import (
    SessionInputAudioAppend,
    SessionPaused,
    SessionResumed,
)
from openai.types.live.live_create_params import LiveCreateParams
from openai.types.responses import (
    Response as BrainResponse,
)
from openai.types.responses import (
    ResponseCompletedEvent,
    ResponseCreatedEvent,
    ResponseFailedEvent,
    ResponseFunctionCallArgumentsDeltaEvent,
    ResponseFunctionCallArgumentsDoneEvent,
    ResponseOutputItemAddedEvent,
    ResponseOutputItemDoneEvent,
    ResponseTextDeltaEvent,
)
from pydantic import TypeAdapter, ValidationError
from starlette.applications import Starlette
from starlette.requests import Request
from starlette.responses import JSONResponse, Response
from starlette.routing import Route, WebSocketRoute
from starlette.websockets import WebSocket, WebSocketDisconnect
from typing_extensions import is_typeddict

log = logging.getLogger("fake_openai")

# -- Checking what the hub and the phone send --------------------------------

CLIENT_EVENTS: dict[str, type[BaseModel]] = {
    get_args(cls.model_fields["type"].annotation)[0]: cls for cls in get_args(get_args(ConnectClientEvent)[0])
}
# "Required, nullable" in the spec; the SDK's type only says optional.
NEEDS_DELEGATION_ID = {"session.commentary.append", "session.thinking.append", "session.instructions.append"}


def _strict_create_params() -> TypeAdapter[Any]:
    """The SDK's request type, set to refuse fields it doesn't know, as the API does."""
    for module in pkgutil.iter_modules(openai.types.live.__path__):
        loaded = importlib.import_module(f"openai.types.live.{module.name}")
        for value in vars(loaded).values():
            if is_typeddict(value):
                value.__pydantic_config__ = {"extra": "forbid"}
    return TypeAdapter(LiveCreateParams)


CREATE_PARAMS = _strict_create_params()


def check_create(body: Any) -> str:
    """'' if this is a request the API would take, else what is wrong with it."""
    try:
        CREATE_PARAMS.validate_python(body, strict=False)
    except ValidationError as exc:
        first = exc.errors()[0]
        return f"{'.'.join(str(part) for part in first['loc'])}: {first['msg']}"
    session = body["session"]
    if not str(session["model"]).startswith("gpt-live-"):
        return f"session.model: {session['model']} is not a Live model"
    idle = session.get("idle_timeout_s")
    if idle is not None and (not isinstance(idle, int) or not 5 <= idle <= 60):
        return "session.idle_timeout_s: must be a whole number from 5 to 60"
    if idle is not None and "wake_policy" not in session:
        return "session.idle_timeout_s: needs a wake_policy"
    if len(session.get("instructions") or "") > 16_384 * 4:
        return "session.instructions: too long"
    delegation = session.get("delegation") or {}
    names = [t["name"] for t in (delegation.get("responses") or {}).get("tools", []) if t["type"] == "function"]
    if len(names) != len(set(names)):
        return "session.delegation.responses.tools: two tools share a name"
    for tool in (delegation.get("responses") or {}).get("tools", []):
        if tool["type"] == "function" and tool.get("strict"):
            schema = tool["parameters"]
            if schema.get("additionalProperties") is not False or set(schema["required"]) != set(schema["properties"]):
                return f"tool {tool['name']}: strict needs every property required and no others allowed"
    return ""


def check_event(data: Any, delegations: set[str] | None = None) -> str:
    """'' if this is a sideband event the API would take, else what is wrong with it.
    'delegations' are the ones the hub may answer itself, or None if OpenAI does that."""
    if not isinstance(data, dict) or data.get("type") not in CLIENT_EVENTS:
        return f"unknown event type: {data.get('type') if isinstance(data, dict) else data!r}"
    try:
        event = CLIENT_EVENTS[data["type"]].model_validate(data)
    except ValidationError as exc:
        return f"{data['type']}: {exc.errors()[0]['loc']} {exc.errors()[0]['msg']}"
    if extra := _unknown_field(event):
        return f"{data['type']}: unknown parameter {extra}"
    if data["type"] in NEEDS_DELEGATION_ID:
        if "delegation_id" not in data:
            return f"{data['type']}: delegation_id is required and may be null"
        if data["delegation_id"] is not None and delegations is None:
            return f"{data['type']}: delegation_id must be null with Responses delegation"
        if data["delegation_id"] is not None and data["delegation_id"] not in (delegations or ()):
            return f"{data['type']}: there is no delegation {data['delegation_id']}"
        if len(data["content"]) > 500 * 4:
            return f"{data['type']}: content is over 500 tokens"
    return ""


def _unknown_field(value: Any) -> str:
    if isinstance(value, list):
        return next((found for item in value if (found := _unknown_field(item))), "")
    if not hasattr(value, "model_fields_set"):
        return ""
    if value.model_extra:
        return str(next(iter(value.model_extra)))
    return next((found for name in type(value).model_fields if (found := _unknown_field(getattr(value, name)))), "")


# -- Sound ------------------------------------------------------------------


class Speaker(MediaStreamTrack):
    """Jarvis's side of the call: a soft tone while 'speaking', else silence."""

    kind = "audio"

    def __init__(self) -> None:
        super().__init__()
        self.speaking = False
        self._start: float | None = None
        self._samples = 0

    async def recv(self) -> av.AudioFrame:
        if self._start is None:
            self._start = time.monotonic()
        wait = self._start + self._samples / 48000 - time.monotonic()
        if wait > 0:
            await asyncio.sleep(wait)
        ramp = (np.arange(960) + self._samples) / 48000
        wobble = 0.6 + 0.4 * np.sin(2 * math.pi * 3 * ramp)
        wave = np.sin(2 * math.pi * 220 * ramp) * wobble * (6000 if self.speaking else 0)
        frame = av.AudioFrame.from_ndarray(wave.astype(np.int16).reshape(1, -1), format="s16", layout="mono")
        frame.sample_rate = 48000
        frame.pts = self._samples
        frame.time_base = fractions.Fraction(1, 48000)
        self._samples += 960
        return frame


# -- One session ------------------------------------------------------------


class FakeSession:
    def __init__(self, session_id: str, config: dict[str, Any]) -> None:
        self.id = session_id
        self.config = config
        self.started = time.monotonic()
        self.audio_frames = 0
        self.loud_frames = 0
        self.video_frames = 0
        self.video_size = ""
        self.channel_open = False
        self.phone_events: list[dict[str, Any]] = []
        self.hub_events: list[dict[str, Any]] = []
        self.violations: list[str] = []  # anything the real API would have refused
        self.closed_reason = ""
        self.speaker = Speaker()
        self.pc = RTCPeerConnection(RTCConfiguration(iceServers=[]))
        self._channel: Any = None
        self._lines: list[WebSocket] = []
        self._lately: deque[tuple[float, str]] = deque()  # what a line that comes back hears again
        self._count = 0
        self._standby = 0.0
        self._paused_since: float | None = self.started if "wake_policy" in config else None
        self._waiting: dict[str, dict[str, Any] | None] = {}  # call id -> output item
        self._target = (config.get("delegation") or {}).get("type", "responses")
        self._delegations: set[str] = set()
        self._carry_on = asyncio.Event()
        self._tasks: list[asyncio.Task[Any]] = []

    # Setting up

    async def answer(self, offer: str) -> str:
        @self.pc.on("track")
        def on_track(track: MediaStreamTrack) -> None:
            self.run(self._hear(track) if track.kind == "audio" else self._see(track))

        @self.pc.on("datachannel")
        def on_datachannel(channel: Any) -> None:
            if channel.label != "oai-events":
                self.violations.append(f"data channel is called {channel.label}")
            self._channel = channel
            self.channel_open = True
            channel.on("message", self._from_phone)
            self.emit(live.SessionStartedEvent(event_id=self.next_id(), type="session.started", session=self.resource))
            self.emit(
                live.InfoEvent(
                    event_id=self.next_id(),
                    type="info",
                    code="data_channel_permissions",
                    message="The frontend data channel is configured with restricted event permissions.",
                )
            )

        @self.pc.on("connectionstatechange")
        async def on_state() -> None:
            log.info("%s peer is %s", self.id, self.pc.connectionState)
            if self.pc.connectionState == "failed":
                await self.close("connection_lost")

        await self.pc.setRemoteDescription(RTCSessionDescription(offer, "offer"))
        for transceiver in self.pc.getTransceivers():
            if transceiver.kind == "video":
                codecs = RTCRtpReceiver.getCapabilities("video").codecs
                transceiver.setCodecPreferences([codec for codec in codecs if codec.mimeType == "video/H264"])
        self.pc.addTrack(self.speaker)
        await self.pc.setLocalDescription(await self.pc.createAnswer())
        return str(self.pc.localDescription.sdp)

    def run(self, work: Awaitable[Any]) -> asyncio.Task[Any]:
        task = asyncio.ensure_future(work)
        self._tasks.append(task)
        return task

    def next_id(self) -> str:
        self._count += 1
        return f"evt_{self._count:05d}"

    @property
    def now_ms(self) -> int:
        return int((time.monotonic() - self.started) * 1000)

    @property
    def resource(self) -> live.SessionResource:
        return live.SessionResource.model_validate(
            {**self.config, "id": self.id, "expires_at": int(time.time()) + 3600, "status": "active"}
        )

    # Media in

    async def _hear(self, track: MediaStreamTrack) -> None:
        resampler = av.AudioResampler(format="s16", layout="mono", rate=24000)
        while True:
            try:
                frame = await track.recv()
            except MediaStreamError:
                return
            self.audio_frames += 1
            for piece in resampler.resample(frame):  # type: ignore[arg-type]
                samples = piece.to_ndarray()
                if np.abs(samples.astype(np.int32)).max(initial=0) > 1500:
                    self.loud_frames += 1
                self.emit(
                    SessionInputAudioAppend(
                        type="session.input_audio.append", audio=base64.b64encode(samples.tobytes()).decode()
                    )
                )

    async def _see(self, track: MediaStreamTrack) -> None:
        while True:
            try:
                frame = await track.recv()
            except MediaStreamError:
                return
            self.video_frames += 1
            self.video_size = f"{frame.width}x{frame.height}"  # type: ignore[union-attr]

    # Events out

    def emit(self, event: BaseModel) -> None:
        """To every sideband, and to the phone if the session's settings allow it."""
        data = event.to_dict(mode="json", exclude_unset=True)
        text = json.dumps(data)
        self._lately.append((time.monotonic(), text))
        while self._lately[0][0] < time.monotonic() - 3:
            self._lately.popleft()
        for line in self._lines:
            self.run(_send(line, text))
        allowed = ((self.config.get("client") or {}).get("data_channel") or {}).get("allowed_server_events", "all")
        if self._channel is not None and self._channel.readyState == "open":
            if allowed == "all" or any(rule["type"] == data["type"] for rule in allowed):
                self._channel.send(text)

    def emit_brain(self, delegation: str | None, event: BaseModel) -> None:
        self.emit(
            live.ResponseEvent(
                event_id=self.next_id(),
                type="response.event",
                delegation_id=delegation,
                event=event.to_dict(mode="json", exclude_unset=True),
            )
        )

    def error(self, message: str, client_event_id: str | None = None) -> None:
        self.violations.append(message)
        self.emit(self._error_event(message, client_event_id))

    def _error_event(self, message: str, client_event_id: str | None) -> live.ErrorEvent:
        detail: dict[str, Any] = {"type": "invalid_request_error", "code": "invalid_event", "message": message}
        if client_event_id:
            detail["client_event_id"] = client_event_id
        return live.ErrorEvent.model_validate({"event_id": self.next_id(), "type": "error", "error": detail})

    # Events in

    def _from_phone(self, text: Any) -> None:
        try:
            data = json.loads(text)
        except ValueError:
            data = None
        kind = data.get("type") if isinstance(data, dict) else None
        self.phone_events.append(data)
        allowed = ((self.config.get("client") or {}).get("data_channel") or {}).get("allowed_client_events", "all")
        if allowed != "all" and kind not in allowed:
            return self.error(f"The data channel may not send {kind}")
        if problem := check_event(data):
            return self.error(problem)
        if kind == "session.input_audio.mute":
            self.emit(live.InputAudioMutedEvent(event_id=self.next_id(), type="session.input_audio.muted"))
        elif kind == "session.input_audio.unmute":
            self.emit(live.InputAudioUnmutedEvent(event_id=self.next_id(), type="session.input_audio.unmuted"))

    async def serve_line(self, line: WebSocket) -> None:
        """Every line that attaches first hears the last three seconds again, with the same event ids."""
        await line.accept()
        for when, text in self._lately:
            if when > time.monotonic() - 3:
                self.run(_send(line, text))
        self._lines.append(line)
        try:
            while True:
                await self._from_hub(json.loads(await line.receive_text()))
        except (WebSocketDisconnect, RuntimeError):
            pass
        finally:
            if line in self._lines:
                self._lines.remove(line)

    async def _from_hub(self, data: Any) -> None:
        self.hub_events.append(data)
        if problem := check_event(data, self._delegations if self._target == "client" else None):
            return self.error(problem, data.get("event_id") if isinstance(data, dict) else None)
        kind = data["type"]
        if kind == "session.close":
            self.run(self.close("close_requested"))
        elif kind == "response.item.create" and data["item"].get("type") == "function_call_output":
            call_id = data["item"].get("call_id")
            if self._waiting.get(call_id, "unknown") is not None:
                return self.error(f"No tool call is waiting for {call_id}")
            self._waiting[call_id] = data["item"]
        elif kind == "response.create":
            missing = [call_id for call_id, item in self._waiting.items() if item is None]
            if missing or not self._waiting:
                return self.error(f"response.create too early; missing outputs: {missing}")
            if self._carry_on.is_set():
                return self.error("response.create sent twice")
            self._carry_on.set()
        elif kind == "session.commentary.append":
            now = self.now_ms
            self.emit(
                live.CommentaryAppendedEvent(
                    event_id=self.next_id(), type="session.commentary.appended", start_ms=now, end_ms=now
                )
            )

    # Things a test, or the scene below, can make happen

    def resume(self) -> None:
        if self._paused_since is not None:
            self._standby += time.monotonic() - self._paused_since
            self._paused_since = None
        self.emit(SessionResumed(event_id=self.next_id(), type="session.resumed"))

    def pause(self) -> None:
        self._paused_since = time.monotonic()
        self.emit(SessionPaused(event_id=self.next_id(), type="session.paused"))

    @property
    def usage(self) -> live.SessionUsage:
        now = time.monotonic()
        standby = int(self._standby + (now - self._paused_since if self._paused_since is not None else 0))
        total = max(15, int(now - self.started))
        return live.SessionUsage(seconds=total, active_seconds=total - standby, paused_seconds=standby)

    def report_usage(self, usage: live.SessionUsage | None = None) -> None:
        self.emit(
            live.SessionUsageUpdatedEvent(
                event_id=self.next_id(), type="session.usage.updated", usage=usage or self.usage
            )
        )

    async def hear_user(self, text: str) -> None:
        for word in text.split():
            now = self.now_ms
            self.emit(
                live.InputTranscriptDeltaEvent(
                    event_id=self.next_id(),
                    type="session.input_transcript.delta",
                    delta=f" {word}",
                    start_ms=now,
                    end_ms=now + 100,
                )
            )
            await asyncio.sleep(0.05)

    async def say(self, text: str) -> None:
        self.speaker.speaking = True
        for word in text.split():
            now = self.now_ms
            self.emit(
                live.OutputTranscriptDeltaEvent(
                    event_id=self.next_id(),
                    type="session.output_transcript.delta",
                    delta=f" {word}",
                    start_ms=now,
                    end_ms=now + 100,
                )
            )
            await asyncio.sleep(0.1)
        self.speaker.speaking = False

    def delegate(self) -> str:
        delegation = f"del_{self.next_id()}"
        self._delegations.add(delegation)
        self.emit(
            live.DelegationCreatedEvent.model_validate(
                {
                    "event_id": self.next_id(),
                    "type": "session.delegation.created",
                    "offset_ms": self.now_ms,
                    "delegation": {"id": delegation, "type": "delegation", "target": self._target},
                }
            )
        )
        return delegation

    async def ask(self, words: str, timeout: float = 15) -> str:
        """The wearer asks something that a brain in the hub has to settle. Returns what is to be said."""
        await self.hear_user(words)
        delegation = self.delegate()
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            for event in self.hub_events:
                if event["type"] == "session.commentary.append" and event["delegation_id"] == delegation:
                    return str(event["content"])
            await asyncio.sleep(0.02)
        raise AssertionError("the hub never answered")

    def _snapshot(self, response_id: str, status: str, **more: Any) -> BrainResponse:
        """Lifecycle snapshots carry no output, instructions or tools, as the API documents."""
        return BrainResponse.model_validate(
            {
                "id": response_id,
                "object": "response",
                "created_at": time.time(),
                "status": status,
                "model": self.config["delegation"]["responses"]["model"],
                "output": [],
                "tools": [],
                "tool_choice": "auto",
                "parallel_tool_calls": True,
                **more,
            }
        )

    async def call_tools(
        self,
        delegation: str | None,
        calls: list[tuple[str, dict[str, Any]]],
        *,
        usage: tuple[int, int, int] = (3000, 1000, 100),
        finish_after: float = 0.05,
        timeout: float = 15,
    ) -> list[dict[str, Any]]:
        """The brain asks for tools. Returns the outputs once the hub says to carry on."""
        self._waiting = {}
        self._carry_on.clear()
        response_id = f"resp_{self.next_id()}"
        self.emit_brain(
            delegation,
            ResponseCreatedEvent(
                type="response.created", sequence_number=0, response=self._snapshot(response_id, "in_progress")
            ),
        )
        for index, (name, args) in enumerate(calls):
            call_id = f"call_{self.next_id()}"
            self._waiting[call_id] = None
            item = {"type": "function_call", "id": f"fc_{call_id}", "call_id": call_id, "name": name, "arguments": ""}
            arguments = json.dumps(args)
            for event in (
                ResponseOutputItemAddedEvent.model_validate(
                    {
                        "type": "response.output_item.added",
                        "output_index": index,
                        "sequence_number": index * 4 + 1,
                        "item": {**item, "status": "in_progress"},
                    }
                ),
                ResponseFunctionCallArgumentsDeltaEvent(
                    type="response.function_call_arguments.delta",
                    item_id=item["id"],
                    output_index=index,
                    sequence_number=index * 4 + 2,
                    delta=arguments,
                ),
                ResponseFunctionCallArgumentsDoneEvent.model_validate(
                    {
                        "type": "response.function_call_arguments.done",
                        "item_id": item["id"],
                        "output_index": index,
                        "sequence_number": index * 4 + 3,
                        "arguments": arguments,
                    }
                ),
                ResponseOutputItemDoneEvent.model_validate(
                    {
                        "type": "response.output_item.done",
                        "output_index": index,
                        "sequence_number": index * 4 + 4,
                        "item": {**item, "arguments": arguments, "status": "completed"},
                    }
                ),
            ):
                self.emit_brain(delegation, event)
        await asyncio.sleep(finish_after)
        if self._carry_on.is_set() or any(self._waiting.values()):
            self.violations.append("the hub answered before the response was complete")
        self._complete(delegation, response_id, usage)
        await asyncio.wait_for(self._carry_on.wait(), timeout)
        return [item for item in self._waiting.values() if item is not None]

    def _complete(self, delegation: str | None, response_id: str, usage: tuple[int, int, int]) -> None:
        """Input that wasn't in the cache is written to it, at a higher price, from 1024 tokens up."""
        tokens_in, cached, tokens_out = usage
        written = tokens_in - cached if tokens_in >= 1024 else 0
        self.emit_brain(
            delegation,
            ResponseCompletedEvent(
                type="response.completed",
                sequence_number=99,
                response=self._snapshot(
                    response_id,
                    "completed",
                    usage={
                        "input_tokens": tokens_in,
                        "input_tokens_details": {"cached_tokens": cached, "cache_write_tokens": written},
                        "output_tokens": tokens_out,
                        "output_tokens_details": {"reasoning_tokens": 0},
                        "total_tokens": tokens_in + tokens_out,
                    },
                ),
            ),
        )

    def conclude(self, delegation: str | None, text: str, usage: tuple[int, int, int] = (3500, 3000, 40)) -> None:
        """The brain's last response: words, no tools."""
        response_id = f"resp_{self.next_id()}"
        self.emit_brain(
            delegation,
            ResponseCreatedEvent(
                type="response.created", sequence_number=0, response=self._snapshot(response_id, "in_progress")
            ),
        )
        self.emit_brain(
            delegation,
            ResponseTextDeltaEvent(
                type="response.output_text.delta",
                item_id="msg_1",
                output_index=0,
                content_index=0,
                sequence_number=1,
                delta=text,
                logprobs=[],
            ),
        )
        self._complete(delegation, response_id, usage)

    def fail_brain(self, delegation: str | None, message: str) -> None:
        self.emit_brain(
            delegation,
            ResponseFailedEvent(
                type="response.failed",
                sequence_number=1,
                response=self._snapshot("resp_failed", "failed", error={"code": "server_error", "message": message}),
            ),
        )

    async def drop_lines(self, code: int = 1011) -> None:
        lines, self._lines = self._lines, []
        for line in lines:
            await line.close(code)

    async def close(self, reason: str) -> None:
        if self.closed_reason:
            return
        self.closed_reason = reason
        self.speaker.speaking = False
        self.emit(
            live.SessionClosedEvent.model_validate(
                {
                    "event_id": self.next_id(),
                    "type": "session.closed",
                    "reason": reason,
                    "session": self.resource.to_dict(exclude_unset=True),
                    "usage": self.usage.to_dict(exclude_unset=True),
                }
            )
        )
        await asyncio.sleep(0.3)
        await self.drop_lines(1000)
        await close_peer(self.pc)
        current = asyncio.current_task()
        for task in self._tasks:
            if task is not current:
                task.cancel()

    def report(self) -> dict[str, Any]:
        return {
            "id": self.id,
            "audio_frames": self.audio_frames,
            "loud_audio_frames": self.loud_frames,
            "video_frames": self.video_frames,
            "video_size": self.video_size,
            "peer": self.pc.connectionState,
            "data_channel_open": self.channel_open,
            "sidebands": len(self._lines),
            "from_phone": self.phone_events,
            "from_hub": [_without_pictures(event) for event in self.hub_events],
            "violations": self.violations,
            "closed_reason": self.closed_reason,
            "mode": "listen" if "wake_policy" in self.config else "watch",
        }

    # The scene played when this file runs on its own

    async def scene(self) -> None:
        while not (self.channel_open and self.audio_frames > 25):
            await asyncio.sleep(0.1)
        self.run(self._usage_every(5))
        sleeps = "wake_policy" in self.config
        while True:
            heard = self.loud_frames
            while sleeps and self.loud_frames < heard + 10:
                await asyncio.sleep(0.1)
            if sleeps:
                self.resume()
            await self.hear_user("What is on my cameras right now?")
            delegation = self.delegate()
            await asyncio.sleep(1)
            try:
                (listed,) = await self.call_tools(delegation, [("list_cameras", {})])
                names = _camera_names(listed["output"])
                if names:
                    (looked,) = await self.call_tools(delegation, [("look_at_camera", {"camera": names[0]})])
                    got_picture = isinstance(looked["output"], list)
                    words = f"{names[0]} is {'showing a fresh picture' if got_picture else 'not giving me a picture'}."
                else:
                    words = f"I could not check. {listed['output']}"
            except asyncio.TimeoutError:
                words = "The hub did not answer."
            self.conclude(delegation, words)
            seen = f"Your own camera has sent {self.video_frames} frames at {self.video_size or 'no size'}."
            await self.say(f"{words} {seen}")
            await asyncio.sleep(6)
            if sleeps:
                self.pause()
            await asyncio.sleep(6)

    async def _usage_every(self, seconds: float) -> None:
        while True:
            self.report_usage()
            await asyncio.sleep(seconds)


async def _send(line: WebSocket, text: str) -> None:
    try:
        await line.send_text(text)
    except (RuntimeError, WebSocketDisconnect):
        pass  # that line has just closed


def _camera_names(output: Any) -> list[str]:
    try:
        return [row["name"] for row in json.loads(output[output.index("[") :])]
    except (ValueError, KeyError, TypeError, AttributeError):
        return []


def _without_pictures(event: Any) -> Any:
    text = json.dumps(event)
    return event if len(text) < 5000 else f"{text[:300]}... ({len(text)} characters)"


# -- The server -------------------------------------------------------------


class FakeOpenAI:
    def __init__(self, *, key: str | None = None, scene: bool = False) -> None:
        self.key = key
        self.scene = scene
        self.sessions: dict[str, FakeSession] = {}
        self.refuse_next: list[tuple[int, dict[str, Any]]] = []  # answers for the next create calls
        self.refuse_lines = 0  # how many sideband upgrades to turn away
        self.no_access: dict[str, int] = {}  # models this key's project can't use, and the status that says so
        self.creates: list[dict[str, Any]] = []

        @asynccontextmanager
        async def lifespan(app: Starlette) -> Any:
            yield
            for session in self.sessions.values():
                await session.close("connection_lost")

        self.app = Starlette(
            routes=[
                Route("/v1/models/{model}", self._model),
                Route("/v1/live/sessions", self._create, methods=["POST"]),
                WebSocketRoute("/v1/live/sessions/{session_id}/attach", self._attach),
                Route("/fake/sessions", self._report),
            ],
            lifespan=lifespan,
        )

    @property
    def last(self) -> FakeSession:
        return next(reversed(self.sessions.values()))

    def _bad_key(self, headers: Any) -> Response | None:
        given = headers.get("authorization", "").removeprefix("Bearer ")
        if given and (self.key is None or given == self.key):
            return None
        shown = f"{given[:7]}{'*' * 20}{given[-4:]}"
        return _error(401, f"Incorrect API key provided: {shown}.", "invalid_api_key")

    async def _model(self, request: Request) -> Response:
        if refused := self._bad_key(request.headers):
            return refused
        name = request.path_params["model"]
        if name in self.no_access:
            return _error(
                self.no_access[name], f"Project `proj_1` does not have access to `{name}`.", "model_not_found"
            )
        return JSONResponse({"id": name, "object": "model", "created": 1780000000, "owned_by": "openai"})

    async def _create(self, request: Request) -> Response:
        if refused := self._bad_key(request.headers):
            return refused
        body = await request.json()
        self.creates.append(body)
        if self.refuse_next:
            code, error = self.refuse_next.pop(0)
            return JSONResponse({"error": error}, status_code=code)
        if problem := check_create(body):
            log.warning("refused: %s", problem)
            return _error(400, problem, "invalid_value")
        offer = body["transport"]["sdp"]
        if "m=audio" not in offer:
            return _error(400, "The offer must include audio.", "invalid_offer")
        if "m=video" not in offer or "H264/90000" not in offer:
            return _error(400, "The offer must include video with H.264.", "invalid_offer")
        session = FakeSession(f"live_fake_{len(self.sessions) + 1:03d}", body["session"])
        try:
            answer = await session.answer(offer)
        except Exception as exc:
            log.exception("bad offer")
            return _error(400, f"The offer could not be used: {exc}", "invalid_offer")
        self.sessions[session.id] = session
        if self.scene:
            session.run(session.scene())
        return JSONResponse(
            {"session": {"id": session.id}, "transport": {"type": "webrtc", "sdp": answer}}, status_code=201
        )

    async def _attach(self, line: WebSocket) -> None:
        session = self.sessions.get(line.path_params["session_id"])
        if self.refuse_lines:
            self.refuse_lines -= 1
            await line.send_denial_response(_error(503, "Busy.", "busy"))
        elif self._bad_key(line.headers):
            await line.send_denial_response(_error(401, "Bad key.", "invalid_api_key"))
        elif session is None or session.closed_reason:
            await line.send_denial_response(_error(404, "No such session.", "not_found"))
        else:
            await session.serve_line(line)

    async def _report(self, request: Request) -> Response:
        return JSONResponse([session.report() for session in self.sessions.values()])


def _error(status: int, message: str, code: str) -> Response:
    body = {"error": {"message": message, "type": "invalid_request_error", "code": code, "param": None}}
    return JSONResponse(body, status_code=status)


async def close_peer(pc: RTCPeerConnection) -> None:
    """On Windows with Python 3.10 a peer sometimes waits for ever for its own socket to close."""
    try:
        await asyncio.wait_for(pc.close(), 3)
    except asyncio.TimeoutError:
        log.warning("a peer did not close in time")


@asynccontextmanager
async def serving(app: Any, port: int = 0, **options: Any) -> Any:
    """Run an app on this event loop and give its address."""
    server = uvicorn.Server(uvicorn.Config(app, host="127.0.0.1", port=port, log_level="warning", **options))
    server.install_signal_handlers = lambda: None  # type: ignore[attr-defined]
    task = asyncio.create_task(server.serve())
    while not server.started:
        if task.done():
            task.result()
        await asyncio.sleep(0.01)
    try:
        yield f"http://127.0.0.1:{server.servers[0].sockets[0].getsockname()[1]}"
    finally:
        server.should_exit = True
        await task


def main() -> None:
    parser = argparse.ArgumentParser(description="A stand-in for OpenAI's Live API.")
    parser.add_argument("--port", type=int, default=9000)
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--quiet", action="store_true", help="don't play the scene, only connect")
    args = parser.parse_args()
    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(name)s: %(message)s")
    logging.getLogger("aioice").setLevel(logging.WARNING)
    print(f"Fake OpenAI on http://{args.host}:{args.port}/v1  (what it received: /fake/sessions)", flush=True)
    uvicorn.run(FakeOpenAI(scene=not args.quiet).app, host=args.host, port=args.port, log_level="warning")


if __name__ == "__main__":
    main()
