"""The hub's web server: the API in docs/jarvis-contract.md, and the web app's files."""

from __future__ import annotations

import asyncio
import hmac
import json
import logging
import mimetypes
import os
import time
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

from starlette.applications import Starlette
from starlette.datastructures import Headers, MutableHeaders
from starlette.exceptions import HTTPException
from starlette.middleware import Middleware
from starlette.requests import Request
from starlette.responses import HTMLResponse, JSONResponse, Response
from starlette.routing import Mount, Route
from starlette.staticfiles import StaticFiles
from starlette.types import ASGIApp, Message, Receive, Scope, Send

from tailcam.jarvis import __version__
from tailcam.jarvis.config import Store, proof, tailcam_url
from tailcam.jarvis.costs import BRAIN, Ledger
from tailcam.jarvis.door import PATH as DOOR
from tailcam.jarvis.errors import ApiError
from tailcam.jarvis.live import LiveSession, Timing
from tailcam.jarvis.memory import Memory, open_db
from tailcam.jarvis.recorder import Recorder
from tailcam.jarvis.sessions import VOICE_MODEL, SessionManager, brain_model, paid_by_use
from tailcam.jarvis.tailcam import TailCam, TailCamError
from tailcam.jarvis.tools import ToolBox

log = logging.getLogger(__name__)

WEB = Path(__file__).parent / "web"
MAX_BODY = 256 * 1024  # an offer is a few kilobytes

_CSP = "; ".join(
    (
        "default-src 'none'",
        "script-src 'self'",
        "style-src 'self'",
        "font-src 'self'",
        "img-src 'self' data: blob:",
        "media-src 'self' blob: mediastream:",
        "connect-src 'self'",
        "worker-src 'self'",
        "manifest-src 'self'",
        "base-uri 'none'",
        "form-action 'none'",
        "frame-ancestors 'none'",
    )
)
_HEADERS = {
    "Content-Security-Policy": _CSP,
    "Permissions-Policy": (
        "camera=(self), microphone=(self), autoplay=(self), screen-wake-lock=(self), "
        "geolocation=(), payment=(), usb=(), display-capture=()"
    ),
    "X-Content-Type-Options": "nosniff",
    "X-Frame-Options": "DENY",
    "Referrer-Policy": "no-referrer",
    "Cross-Origin-Opener-Policy": "same-origin",
    "Cross-Origin-Resource-Policy": "same-origin",
}

# Windows takes these from the registry, where another program may have changed
# them. A script served as text/plain would leave the page blank.
for _type, _ending in (
    ("text/html", ".html"),
    ("text/css", ".css"),
    ("text/javascript", ".js"),
    ("text/javascript", ".mjs"),
    ("application/json", ".json"),
    ("application/manifest+json", ".webmanifest"),
    ("image/svg+xml", ".svg"),
    ("image/png", ".png"),
    ("font/woff2", ".woff2"),
):
    mimetypes.add_type(_type, _ending)


class Hub:
    """Everything the routes need."""

    def __init__(self, store: Store, timing: Timing) -> None:
        self.store = store
        self._db = open_db(store.db_path)
        self._tailcam: TailCam | None = None
        self._tailcam_seen: tuple[float, dict[str, Any]] | None = None
        self._tailcam_lock = asyncio.Lock()
        self.ledger = Ledger(self._db)
        self.recorder = Recorder(self._db, self.tailcam)
        self.tools = ToolBox(self.tailcam, self.recorder, Memory(self._db))
        self.sessions = SessionManager(store, self.tools, self.ledger, timing)

    def tailcam(self) -> TailCam:
        url = tailcam_url(self.store.config)
        if self._tailcam is None or self._tailcam.url != url.rstrip("/"):
            self._tailcam = TailCam(url)
        return self._tailcam

    async def tailcam_status(self) -> dict[str, Any]:
        """Asked at most every five seconds, however many phones poll."""
        async with self._tailcam_lock:
            if self._tailcam_seen is None or time.monotonic() - self._tailcam_seen[0] > 5:
                try:
                    count = len(await self.tailcam().cameras())
                    message = f"{count} camera{'' if count == 1 else 's'}"
                    seen = {"connected": True, "cameras": count, "message": message}
                except TailCamError as exc:
                    seen = {"connected": False, "cameras": 0, "message": str(exc)}
                self._tailcam_seen = (time.monotonic(), seen)
            return self._tailcam_seen[1]

    async def close(self) -> None:
        # When its window is closed the hub has under five seconds, so a slow goodbye from OpenAI
        # must not hold up the cameras for long.
        goodbye = asyncio.create_task(self.sessions.close())
        await asyncio.wait({goodbye}, timeout=1)
        await self.recorder.stop_all()
        await goodbye
        if self._tailcam is not None:
            await self._tailcam.close()
        self._db.close()


def _hub(request: Request) -> Hub:
    hub: Hub = request.app.state.hub
    return hub


async def health(request: Request) -> Response:
    answer = {"ok": True, "name": "jarvis-hub", "version": __version__}
    token = _hub(request).store.secrets.token
    if token and (asked := request.query_params.get("prove")):
        answer["proof"] = proof(token, asked)
    return JSONResponse(answer)


async def status(request: Request) -> Response:
    hub = _hub(request)
    config = hub.store.config
    (key_problem, brain_problem), tailcam = await asyncio.gather(
        hub.sessions.key_check.problems(), hub.tailcam_status()
    )
    spent = hub.ledger.today_usd()
    blocking = [key_problem] if key_problem else []
    if spent >= config.daily_usd:
        blocking.append(f"Today's spending limit of ${config.daily_usd:.2f} is used up. It starts again at midnight.")
    others = [problem for problem in (hub.store.problem, brain_problem) if problem]
    if not tailcam["connected"]:
        others.append(f"{tailcam['message']} Jarvis works without it, but can't see your home cameras.")
    if paid_by_use(config) and brain_model(config) not in BRAIN:
        others.append(f"The price of {brain_model(config)} isn't known here, so the cost shown is for the voice only.")
    active = hub.sessions.active
    return JSONResponse(
        {
            "version": __version__,
            "ready": not blocking,
            "problems": blocking + others,
            "voice_model": VOICE_MODEL,
            "brain": config.brain,
            "brain_model": brain_model(config),
            "tailcam": tailcam,
            "limits": {"max_session_seconds": int(config.max_session_minutes * 60), "daily_usd": config.daily_usd},
            "spend": {"today_usd": round(spent, 4), "estimate": True},
            "active_session": active.id if active else None,
            "phone_app": os.environ.get("JARVIS_PHONE_APP") != "none",
        }
    )


async def create_session(request: Request) -> Response:
    try:
        body = json.loads(await request.body())
    except ValueError:
        body = None
    if not isinstance(body, dict):
        raise ApiError("bad_request", "The request should be one JSON object.")
    mode = body.get("mode", "listen")
    if mode not in ("listen", "watch"):
        raise ApiError("bad_request", "The mode should be 'listen' or 'watch'.")
    client = body.get("client") or {}
    if not isinstance(client, dict):
        raise ApiError("bad_request", "The client field should be a JSON object.")
    sdp = body.get("sdp")
    if not isinstance(sdp, str):
        raise ApiError("bad_offer", "The WebRTC offer is missing.")
    _check_offer(sdp)
    session, answer = await _hub(request).sessions.start(
        sdp=sdp,
        mode=mode,
        video=client.get("video") != "none",
        replace=body.get("replace") is True,
        address=_address(request),
    )
    return JSONResponse(
        {"session_id": session.id, "sdp": answer, "mode": session.mode, "max_seconds": int(session.max_seconds)},
        status_code=201,
    )


def _address(request: Request) -> str:
    """Where this very hub listens, for a brain that runs as a program next to it."""
    host, port = request.scope["server"]
    return f"http://{host}:{port}"


def _check_offer(sdp: str) -> None:
    """Catch what would otherwise come back from OpenAI as a riddle."""
    if not sdp.startswith("v=0") or "a=ice-ufrag" not in sdp:
        raise ApiError("bad_offer", "That isn't a WebRTC offer.")
    if "m=audio" not in sdp:
        raise ApiError("bad_offer", "The WebRTC offer has no sound in it.")
    if "m=application" not in sdp:
        raise ApiError("bad_offer", "The WebRTC offer has no data channel in it.")
    if "m=video" not in sdp:
        raise ApiError("bad_offer", "The WebRTC offer has no video section in it.")
    if " H264/" not in sdp.upper():
        raise ApiError("bad_offer", "This browser can't send H.264 video. Use Chrome, Edge or Safari.")


def _session(request: Request) -> LiveSession:
    session = _hub(request).sessions.get(request.path_params["session_id"])
    if session is None:
        raise ApiError("not_found", "That session is not known. It may be from before the hub restarted.")
    return session


async def tools(request: Request) -> Response:
    return await _hub(request).sessions.door(request)


async def get_session(request: Request) -> Response:
    session = _session(request)
    session.touch()
    return JSONResponse(session.body())


async def delete_session(request: Request) -> Response:
    session = _session(request)
    await session.end("closed")
    return JSONResponse(session.body())


class Guard:
    """Runs before every route: origin, token, size; and adds the safety headers."""

    def __init__(self, app: ASGIApp, store: Store) -> None:
        self._app = app
        self._store = store

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        if scope["type"] != "http":
            return await self._app(scope, receive, send)
        is_api = scope["path"] == "/api" or scope["path"].startswith("/api/")

        async def send_with_headers(message: Message) -> None:
            if message["type"] == "http.response.start":
                headers = MutableHeaders(scope=message)
                for name, value in _HEADERS.items():
                    headers[name] = value
                # The web app is checked for changes each time, so an update shows at once.
                headers["Cache-Control"] = "no-store" if is_api else "no-cache"
            await send(message)

        try:
            if is_api:
                headers = Headers(scope=scope)
                self._check(scope["path"], headers)
                receive = await _read_body(headers, receive)
        except ApiError as exc:
            return await _error(exc)(scope, receive, send_with_headers)
        await self._app(scope, receive, send_with_headers)

    def _check(self, path: str, headers: Headers) -> None:
        host = headers.get("host", "").lower()
        if not _is_ours(host):
            # A web page can point its own name at this computer; this is where that ends.
            raise ApiError("forbidden_origin", "The hub only answers on this computer or on your tailnet.")
        origin = headers.get("origin")
        if origin is not None and urlsplit(origin).netloc.lower() != host:
            raise ApiError("forbidden_origin", "That request came from another website, so it was refused.")
        if path == "/api/health":
            return
        if path == DOOR:  # it has its own password, and is only for this computer
            if not _is_here(host):
                raise ApiError("forbidden_origin", "That only works on the hub's own computer.")
            return
        scheme, _, given = headers.get("authorization", "").partition(" ")
        token = self._store.secrets.token
        good = hmac.compare_digest(given.strip().encode(), token.encode())
        if scheme.lower() != "bearer" or not token or not good:
            raise ApiError("unauthorized", "This device isn't paired with the hub. Scan the pairing code again.")


def _is_here(host: str) -> bool:
    return (urlsplit(f"//{host}").hostname or "") in ("localhost", "127.0.0.1", "::1")


def _is_ours(host: str) -> bool:
    return _is_here(host) or (urlsplit(f"//{host}").hostname or "").endswith(".ts.net")


async def _read_body(headers: Headers, receive: Receive) -> Receive:
    """Read the whole body, up to the limit, before any route sees it."""
    body = b""
    more = headers.get("content-length", "0") != "0" or "transfer-encoding" in headers
    while more:
        message = await receive()
        if message["type"] != "http.request":
            break
        body += message.get("body", b"")
        if len(body) > MAX_BODY:
            raise ApiError("bad_request", "That request is too large.")
        more = message.get("more_body", False)
    sent = False

    async def replay() -> Message:
        nonlocal sent
        if not sent:
            sent = True
            return {"type": "http.request", "body": body, "more_body": False}
        return await receive()

    return replay


def _error(exc: ApiError) -> Response:
    return JSONResponse({"error": {"code": exc.code, "message": exc.message}}, status_code=exc.status)


async def on_api_error(request: Request, exc: Exception) -> Response:
    assert isinstance(exc, ApiError)
    return _error(exc)


async def on_http_error(request: Request, exc: Exception) -> Response:
    # Wrong path or method. Everything is JSON, so no client ever has to parse a web page.
    return _error(ApiError("not_found", "There is nothing at that address."))


async def on_crash(request: Request, exc: Exception) -> Response:
    log.exception("request to %s failed", request.url.path, exc_info=exc)
    return _error(ApiError("internal", "Something went wrong in the hub. The details are in hub.log."))


async def no_web_app(request: Request) -> Response:
    return HTMLResponse("<!doctype html><title>Jarvis hub</title><p>The hub is running. The web app is missing.</p>")


def make_app(store: Store, timing: Timing | None = None) -> Starlette:
    @asynccontextmanager
    async def lifespan(app: Starlette) -> AsyncIterator[None]:
        hub = Hub(store, timing or Timing())
        app.state.hub = hub
        hub.recorder.resume()
        hub.sessions.close_leftovers()
        try:
            yield
        finally:
            await hub.close()

    has_web_app = (WEB / "index.html").is_file()
    return Starlette(
        routes=[
            Route("/api/health", health),
            Route("/api/status", status),
            Route("/api/sessions", create_session, methods=["POST"]),
            Route(DOOR, tools, methods=["POST"]),
            Route("/api/sessions/{session_id}", get_session, methods=["GET"]),
            Route("/api/sessions/{session_id}", delete_session, methods=["DELETE"]),
            Mount("/", StaticFiles(directory=WEB, html=True)) if has_web_app else Route("/", no_web_app),
        ],
        middleware=[Middleware(Guard, store=store)],
        exception_handlers={ApiError: on_api_error, HTTPException: on_http_error, Exception: on_crash},
        lifespan=lifespan,
    )
