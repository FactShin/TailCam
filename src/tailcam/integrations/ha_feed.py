"""The camera feed: live pictures for a Home Assistant that is not on Tailscale.

TailCam's own web server only listens on this computer. This second, tiny server
listens on one address of the local network and knows nothing but the live
picture and the snapshot of this node's cameras. It runs only while Home
Assistant uses it, and every request needs the password TailCam gave it.
"""

from __future__ import annotations

import base64
import hmac
import ipaddress
import socket
import threading
import time
from typing import TYPE_CHECKING

import uvicorn
from fastapi import FastAPI, Request, Response
from starlette.types import ASGIApp, Receive, Scope, Send

from tailcam.integrations.ha_client import LinkError
from tailcam.logging_setup import get_logger

if TYPE_CHECKING:
    from tailcam.web.context import AppContext

log = get_logger(__name__)

_TAILNET = ipaddress.ip_network("100.64.0.0/10")


def nearby(ip: str) -> bool:
    """Whether ``ip`` is on the local network (or Tailscale), not the internet."""
    try:
        addr = ipaddress.ip_address(ip)
    except ValueError:
        return False
    return addr.is_private or addr.is_loopback or addr.is_link_local or (
        addr.version == 4 and addr in _TAILNET
    )


def _password(authorization: bytes) -> bytes:
    """The user name only says which computer an entry in Home Assistant is for."""
    scheme, _, login = authorization.partition(b" ")
    try:
        return base64.b64decode(login).partition(b":")[2] if scheme.lower() == b"basic" else b""
    except ValueError:
        return b""


class _Guard:
    """Lets a request through only from nearby, read-only, and with the password."""

    def __init__(self, app: ASGIApp, password: str) -> None:
        self._app = app
        self._expected = password.encode()

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        if scope["type"] != "http":
            return  # no websockets here; uvicorn answers with an error
        client = scope.get("client")
        given = next((v for k, v in scope["headers"] if k == b"authorization"), b"")
        refused: Response | None = None
        if client is None or not nearby(client[0]):
            refused = Response(status_code=403)
        elif not hmac.compare_digest(_password(given), self._expected):
            refused = Response(
                status_code=401, headers={"WWW-Authenticate": 'Basic realm="TailCam"'}
            )
        elif scope["method"] not in ("GET", "HEAD"):
            refused = Response(status_code=405, headers={"Allow": "GET, HEAD"})
        await (refused or self._app)(scope, receive, send)


def create_feed_app(ctx: AppContext, password: str) -> ASGIApp:
    from tailcam.web import routes_stream

    app = FastAPI(docs_url=None, redoc_url=None, openapi_url=None)
    app.state.ctx = ctx

    def head(camera_id: str, request: Request) -> Response:
        known = ctx.manager.get(camera_id) is not None
        video = request.url.path.endswith(".mjpg")
        return Response(
            status_code=200 if known else 404,
            media_type=ctx.mjpeg.media_type if video else "image/jpeg",
        )

    for path, picture in (
        ("/stream/{camera_id:path}.mjpg", routes_stream.mjpeg_stream),
        ("/stream/{camera_id:path}/snapshot.jpg", routes_stream.snapshot_jpg),
    ):
        app.add_api_route(path, head, methods=["HEAD"])
        app.add_api_route(path, picture, methods=["GET"])
    return _Guard(app, password)


class CameraFeed:
    def __init__(self, ctx: AppContext, ip: str, port: int, password: str) -> None:
        """Start listening on ``ip``. Raises LinkError when that is not possible."""
        self.ip, self.port = ip, port
        if not nearby(ip):
            raise LinkError("This computer has no local network address to share the cameras on.")
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            if hasattr(socket, "SO_EXCLUSIVEADDRUSE"):  # Windows: never share the port
                sock.setsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE, 1)
            else:
                sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            sock.bind((ip, port))
        except OSError as exc:
            sock.close()
            log.debug("camera feed for Home Assistant: %s:%s: %s", ip, port, exc)
            raise LinkError(
                f"Port {port} on this computer is in use, so the cameras cannot be shared with "
                "Home Assistant. Set another feed_port under [homeassistant] in config.toml."
            ) from None
        # The log settings stay untouched: uvicorn's are shared by the whole
        # process and belong to the main server.
        config = uvicorn.Config(
            create_feed_app(ctx, password), log_config=None, log_level=None, lifespan="off",
            proxy_headers=False, server_header=False, limit_concurrency=100,
        )
        self._server = uvicorn.Server(config)
        self._thread = threading.Thread(
            target=self._server.run, kwargs={"sockets": [sock]}, name="ha-feed", daemon=True
        )
        self._thread.start()
        deadline = time.monotonic() + 10
        while not self._server.started and self._thread.is_alive() and time.monotonic() < deadline:
            time.sleep(0.02)
        log.info("Camera feed for Home Assistant on %s:%s", ip, port)

    @property
    def running(self) -> bool:
        return self._thread.is_alive()

    def stop(self) -> None:
        self._server.should_exit = True
        self._server.force_exit = True  # a live picture never ends by itself
        self._thread.join(timeout=5.0)
