"""A hub and a fake OpenAI, both real servers on this machine, and a phone made of aiortc."""

from __future__ import annotations

import asyncio
import json
import os
import sys
import time
from collections.abc import AsyncIterator, Callable
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Any

import httpx2
import pytest
from aiortc import RTCConfiguration, RTCPeerConnection, RTCRtpSender, RTCSessionDescription
from aiortc.mediastreams import AudioStreamTrack, VideoStreamTrack
from starlette.applications import Starlette
from starlette.requests import Request
from starlette.responses import JSONResponse, Response, StreamingResponse
from starlette.routing import Route

from tailcam.jarvis.app import Hub, make_app
from tailcam.jarvis.config import Store
from tailcam.jarvis.live import Timing

from .fake_anthropic import FakeAnthropic
from .fake_chatgpt import FakeChatGPT
from .fake_openai import FakeOpenAI, FakeSession, close_peer, serving

KEY = "sk-test-abcdefghijklmnopqrstuvwxyz123456"
CLAUDE_KEY = "sk-ant-test-abcdefghijklmnopqrstuvwxyz"
TOKEN = "test-token-0123456789"
FAST = Timing(heartbeat=30, warn_before=0, tick=0.05, close_wait=2, hear_out=0.05)


@pytest.fixture
def anyio_backend() -> str:
    return "asyncio"


def _stuck() -> None:
    """A hang would otherwise be a silent job that runs until CI gives up. Run with -s to see this."""
    print("\nStuck. What each task is waiting for:", flush=True)
    for task in asyncio.all_tasks():
        print(task.get_name())
        waiting: Any = task.get_coro()
        while waiting is not None:  # print_stack would only show the outermost of these
            frame = getattr(waiting, "cr_frame", None) or getattr(waiting, "gi_frame", None)
            print(f"  {frame.f_code.co_filename}:{frame.f_lineno} {frame.f_code.co_name}" if frame else f"  {waiting}")
            waiting = getattr(waiting, "cr_await", None) or getattr(waiting, "gi_yieldfrom", None)
    sys.stdout.flush()
    os._exit(3)


async def until(condition: Callable[[], Any], timeout: float = 8, what: str = "") -> Any:
    end = time.monotonic() + timeout
    while not (value := condition()):
        assert time.monotonic() < end, f"timed out waiting: {what or condition}"
        await asyncio.sleep(0.02)
    return value


@pytest.fixture(autouse=True)
def no_real_logins(monkeypatch: pytest.MonkeyPatch) -> None:
    """No test may find the Claude Code of whoever runs it, or open their browser."""
    monkeypatch.setenv("JARVIS_CLAUDE", "/no/claude/in/tests")
    monkeypatch.setenv("JARVIS_OPENAI_AUTH_URL", "http://127.0.0.1:9")
    monkeypatch.setattr("webbrowser.open", lambda url: False)


class FakeTailCam:
    """The few TailCam routes the hub uses, with a second computer behind the proxy."""

    def __init__(self) -> None:
        self.requests: list[str] = []
        self.recording: set[str] = set()
        self.frames = [b"\xff\xd8old\xff\xd9", b"\xff\xd8new\xff\xd9"]
        self.hang = False
        self.events: list[dict[str, Any]] = []
        self.cameras = [
            self._camera("/dev/video0", "Front Door", "office", ""),
            self._camera("0", "Garage", "shed", "/proxy/shed"),
            self._camera("1", "Attic", "office", "", status="offline", last_error="unplugged"),
        ]
        self.app = Starlette(routes=[Route("/{path:path}", self._any, methods=["GET", "POST"])])

    def _camera(self, camera_id: str, name: str, host: str, prefix: str, **more: Any) -> dict[str, Any]:
        base = {"id": camera_id, "name": name, "host": host, "proxy_prefix": prefix, "status": "online"}
        return {**base, "last_error": None, **more}

    async def _any(self, request: Request) -> Response:
        path = request.url.path
        self.requests.append(f"{request.method} {path}")
        while self.hang:
            await asyncio.sleep(0.05)
        if path == "/api/cameras":
            return JSONResponse([{**c, "recording": c["name"] in self.recording} for c in self.cameras])
        if path == "/api/events":
            wanted = request.query_params.get("camera_id")
            return JSONResponse([e for e in self.events if wanted in (None, e["camera_id"])])
        for camera in self.cameras:
            prefix, camera_id = camera["proxy_prefix"], camera["id"]
            if path == f"{prefix}/stream/{camera_id}.mjpg":
                return StreamingResponse(self._mjpeg(), media_type="multipart/x-mixed-replace; boundary=frame")
            if path == f"{prefix}/api/cameras/{camera_id}/recording/start":
                if camera["name"] in self.recording:
                    return JSONResponse({"detail": "already recording or camera unavailable"}, status_code=409)
                self.recording.add(camera["name"])
                return JSONResponse({"ok": True})
            if path == f"{prefix}/api/cameras/{camera_id}/recording/stop":
                if camera["name"] not in self.recording:
                    return JSONResponse({"detail": "not recording"}, status_code=409)
                self.recording.remove(camera["name"])
                return JSONResponse({"media_id": 1})
        return JSONResponse({"detail": "Not Found"}, status_code=404)

    async def _mjpeg(self) -> AsyncIterator[bytes]:
        for frame in self.frames:
            head = f"--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {len(frame)}\r\n\r\n".encode()
            # Split in odd places, as a network would.
            whole = head + frame + b"\r\n"
            yield whole[:30]
            await asyncio.sleep(0.01)
            yield whole[30:]
        await asyncio.sleep(30)


PLAN = {"loggedIn": True, "authMethod": "claude.ai", "email": "owner@example.com", "subscriptionType": "max"}


class FakeClaude:
    def __init__(self, folder: Path) -> None:
        self.folder = folder
        script = Path(__file__).with_name("fake_claude.py")
        if sys.platform == "win32":
            self.program = folder / "claude.cmd"
            self.program.write_text(f'@"{sys.executable}" "{script}" %*\n')
        else:
            self.program = folder / "claude"
            self.program.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{script}" "$@"\n')
            self.program.chmod(0o755)
        self.plays()

    def plays(self, *answers: list[dict[str, Any]], **more: Any) -> None:
        script = {"auth": PLAN, "after_login": PLAN, "answers": answers, **more}
        (self.folder / "script.json").write_text(json.dumps(script), encoding="utf-8")

    def seen(self, what: str) -> list[Any]:
        path = self.folder / "seen.json"
        try:
            return [entry[what] for entry in json.loads(path.read_text(encoding="utf-8")) if what in entry]
        except (FileNotFoundError, ValueError):  # not yet, or half written
            return []


@pytest.fixture
def program(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> FakeClaude:
    folder = tmp_path / "claude code"
    folder.mkdir()
    fake = FakeClaude(folder)
    monkeypatch.setenv("FAKE_CLAUDE", str(folder))
    monkeypatch.setenv("JARVIS_CLAUDE", str(fake.program))
    for name in ("ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_USE_BEDROCK", "CLAUDECODE"):
        monkeypatch.setenv(name, "in-the-way")
    return fake


class Phone:
    """Does what docs/jarvis-contract.md asks of a client."""

    def __init__(self) -> None:
        self.pc = RTCPeerConnection(RTCConfiguration(iceServers=[]))
        self.events: list[dict[str, Any]] = []
        self.channel = self.pc.createDataChannel("oai-events")
        self.channel.on("message", lambda text: self.events.append(json.loads(text)))

    async def offer(self) -> str:
        self.pc.addTrack(AudioStreamTrack())
        self.pc.addTrack(VideoStreamTrack())
        video = next(t for t in self.pc.getTransceivers() if t.kind == "video")
        codecs = RTCRtpSender.getCapabilities("video").codecs
        video.setCodecPreferences(sorted(codecs, key=lambda codec: codec.mimeType != "video/H264"))
        await self.pc.setLocalDescription(await self.pc.createOffer())
        return self.pc.localDescription.sdp

    async def accept(self, answer: str) -> None:
        await self.pc.setRemoteDescription(RTCSessionDescription(answer, "answer"))

    def types(self) -> list[str]:
        return [event["type"] for event in self.events]


class World:
    """One hub with everything around it."""

    def __init__(
        self,
        store: Store,
        openai: FakeOpenAI,
        anthropic: FakeAnthropic,
        chatgpt: FakeChatGPT,
        tailcam: FakeTailCam,
        url: str,
        app: Starlette,
    ) -> None:
        self.store = store
        self.openai = openai
        self.anthropic = anthropic
        self.chatgpt = chatgpt
        self.tailcam = tailcam
        self.url = url
        self.app = app
        self.http = httpx2.AsyncClient(
            base_url=url, headers={"Authorization": f"Bearer {TOKEN}"}, trust_env=False, timeout=20
        )
        self.phones: list[Phone] = []

    @property
    def hub(self) -> Hub:
        return self.app.state.hub

    async def start(self, **body: Any) -> tuple[str, FakeSession, Phone]:
        phone = Phone()
        self.phones.append(phone)
        client = {"platform": "web", "version": "0.1.0", "video": "phone"}
        reply = await self.http.post("/api/sessions", json={"sdp": await phone.offer(), "client": client, **body})
        assert reply.status_code == 201, reply.text
        await phone.accept(reply.json()["sdp"])
        fake = self.openai.last
        await until(lambda: "session.started" in phone.types(), what="session.started on the phone")
        await until(lambda: fake._lines, what="the hub's sideband")
        return reply.json()["session_id"], fake, phone

    async def get(self, session_id: str) -> dict[str, Any]:
        reply = await self.http.get(f"/api/sessions/{session_id}")
        assert reply.status_code == 200, reply.text
        return reply.json()

    async def ended(self, session_id: str, timeout: float = 8) -> dict[str, Any]:
        """Look at the session without polling it, which would count as a heartbeat."""
        session = self.hub.sessions.get(session_id)
        assert session is not None
        await until(lambda: session.ended, timeout, "the session to end")
        return session.body()


@asynccontextmanager
async def make_world(home: Path, monkeypatch: pytest.MonkeyPatch, timing: Timing = FAST, **config: Any) -> Any:
    openai, anthropic, tailcam = FakeOpenAI(key=KEY), FakeAnthropic(key=CLAUDE_KEY), FakeTailCam()
    chatgpt = FakeChatGPT()
    openai.app.router.routes.extend(chatgpt.api_routes)
    watchdog = asyncio.get_running_loop().call_later(60, _stuck)
    async with (
        serving(openai.app) as openai_url,
        serving(anthropic.app) as anthropic_url,
        serving(chatgpt.app) as chatgpt.url,
        serving(tailcam.app, timeout_graceful_shutdown=1) as tailcam_url,
    ):
        monkeypatch.setenv("JARVIS_OPENAI_BASE_URL", f"{openai_url}/v1")
        monkeypatch.setenv("JARVIS_ANTHROPIC_BASE_URL", anthropic_url)
        monkeypatch.setenv("JARVIS_OPENAI_AUTH_URL", chatgpt.url)
        store = Store(home)
        store.save_secrets(openai_key=KEY, anthropic_key=CLAUDE_KEY, token=TOKEN)
        store.save_config(**{"tailcam_url": tailcam_url, **config})
        app = make_app(store, timing)
        async with serving(app) as url:
            world = World(store, openai, anthropic, chatgpt, tailcam, url, app)
            try:
                yield world
            finally:
                await world.http.aclose()
                for phone in world.phones:
                    await close_peer(phone.pc)
    watchdog.cancel()


@pytest.fixture
async def world(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> AsyncIterator[World]:
    async with make_world(tmp_path, monkeypatch) as made:
        yield made
