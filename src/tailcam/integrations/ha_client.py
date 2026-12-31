"""Talking to one Home Assistant: sign-in tokens, its web API and its websocket."""

from __future__ import annotations

import json
import logging
import socket
import ssl
import time
from functools import lru_cache
from inspect import signature
from typing import Any
from urllib.parse import quote, urlsplit

import httpx

from tailcam.logging_setup import get_logger

log = get_logger(__name__)

# httpx logs every address it calls. A webhook address is a secret, and the
# manifest is asked for every minute to see whether Home Assistant is there.
_UNLOGGED = ("/api/webhook/", "/manifest.json")
logging.getLogger("httpx").addFilter(
    lambda rec: not any(part in rec.getMessage() for part in _UNLOGGED)
)
# At debug level the websocket library logs what it sends, the access token included.
_QUIET = logging.getLogger("tailcam.homeassistant.websocket")
_QUIET.setLevel(logging.WARNING)

# Home Assistant tries the camera's addresses before it answers a form, up to
# 10 seconds for each.
_FORM_TIMEOUT = 45.0


class LinkError(Exception):
    """A problem in plain words, ready to show."""


class Unreachable(LinkError):
    """Home Assistant did not answer, or is still starting."""


class NeedsApproval(LinkError):
    """The approval is missing, was taken back, or is not enough."""


class CommandError(LinkError):
    """Home Assistant refused one websocket command."""


@lru_cache(maxsize=1)
def tls_context() -> ssl.SSLContext:
    """Trust what this computer trusts (a home certificate authority too), plus
    the usual list for systems that keep none."""
    import certifi

    context = ssl.create_default_context()
    context.load_verify_locations(certifi.where())
    return context


def new_client(timeout: float = 10.0) -> httpx.Client:
    # trust_env=False: a proxy meant for the internet must not see the home network.
    return httpx.Client(timeout=timeout, trust_env=False, verify=tls_context())


def send_webhook(
    client: httpx.Client, url: str, webhook_id: str, kind: str, data: Any
) -> httpx.Response:
    """Send one message to TailCam's own device in Home Assistant."""
    return client.post(
        f"{url}/api/webhook/{quote(webhook_id, safe='')}", json={"type": kind, "data": data}
    )


def exchange_code(
    client: httpx.Client, url: str, client_id: str, code: str, verifier: str
) -> dict[str, Any]:
    """Trade the code from the approval page for tokens."""
    try:
        resp = client.post(f"{url}/auth/token", data={
            "grant_type": "authorization_code", "code": code,
            "client_id": client_id, "code_verifier": verifier,
        })
        tokens = resp.json() if resp.status_code == 200 else {}
    except (httpx.HTTPError, ValueError):
        raise Unreachable("Home Assistant stopped answering. Press Connect again.") from None
    if not tokens.get("refresh_token"):
        raise NeedsApproval("Home Assistant did not accept the approval. Press Connect again.")
    return tokens


class HomeAssistant:
    """A signed-in connection. Use it in a ``with`` block; it closes its websocket."""

    def __init__(self, url: str, client_id: str, refresh_token: str) -> None:
        self.url = url
        self._client_id = client_id
        self._refresh_token = refresh_token
        self._access_token = ""
        self._expires = 0.0  # time.monotonic()
        self._expires_at = 0.0  # time.time()
        self._http = new_client()
        self._ws: Any = None
        self._ws_id = 0

    def __enter__(self) -> HomeAssistant:
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close_socket()

    def close_socket(self) -> None:
        ws, self._ws = self._ws, None
        if ws is not None:
            try:
                ws.close()
            except Exception as exc:
                log.debug("closing the Home Assistant websocket: %s", exc)

    def close(self) -> None:
        self.close_socket()
        self._http.close()

    # -- sign-in -----------------------------------------------------------
    def _token(self) -> str:
        # Both clocks: the first stands still while a laptop sleeps, and Home
        # Assistant warns its owner about every expired token it is sent.
        if self._access_token and (
            time.monotonic() < self._expires and time.time() < self._expires_at
        ):
            return self._access_token
        resp = self._send("POST", "/auth/token", data={
            "grant_type": "refresh_token", "refresh_token": self._refresh_token,
            "client_id": self._client_id,
        })
        try:
            body = resp.json()
        except ValueError:
            body = {}
        if resp.status_code == 200 and body.get("access_token"):
            self._access_token = body["access_token"]
            lasts = max(30, int(body.get("expires_in", 1800)) - 60)
            self._expires, self._expires_at = time.monotonic() + lasts, time.time() + lasts
            return self._access_token
        if resp.status_code in (400, 403) and "error" in body:
            raise NeedsApproval("Home Assistant no longer accepts TailCam. Press Connect again.")
        raise Unreachable("Home Assistant is not ready yet. TailCam keeps trying.")

    def revoke(self) -> None:
        self._send("POST", "/auth/revoke", data={"token": self._refresh_token})

    # -- web API -----------------------------------------------------------
    def _send(self, method: str, path: str, **kwargs: Any) -> httpx.Response:
        try:
            return self._http.request(method, self.url + path, **kwargs)
        except httpx.HTTPError as exc:
            log.debug("Home Assistant %s: %s", method, type(exc).__name__)
            raise Unreachable("Home Assistant is not answering. TailCam keeps trying.") from None

    def request(self, method: str, path: str, **kwargs: Any) -> httpx.Response:
        """One signed-in request; signs in again once if the token went stale."""
        for attempt in (1, 2):
            resp = self._send(
                method, path, headers={"Authorization": f"Bearer {self._token()}"}, **kwargs
            )
            if resp.status_code != 401:
                break
            self._access_token = ""
            if attempt == 2:
                # Home Assistant answers 401 to anyone who is not an administrator.
                raise NeedsApproval(
                    "That Home Assistant account is not an administrator. Press Connect and "
                    "sign in with an administrator account."
                )
        if resp.status_code in (502, 503, 504):
            raise Unreachable("Home Assistant is not ready yet. TailCam keeps trying.")
        return resp

    def json(self, method: str, path: str, **kwargs: Any) -> Any:
        resp = self.request(method, path, **kwargs)
        try:
            if resp.status_code < 400:
                return resp.json()
        except ValueError:
            pass
        # 404 is what Home Assistant says for parts it has not loaded yet.
        raise Unreachable("Home Assistant is not ready yet. TailCam keeps trying.")

    # -- forms (adding an integration, changing its options) ---------------
    def open_form(self, handler: str, *, options: bool = False) -> str:
        """Start an "add integration" form, or with ``options`` the settings form
        of the entry ``handler``. Returns the form's path."""
        return self._open_form(handler, options)[0]

    def _open_form(self, handler: str, options: bool) -> tuple[str, dict[str, Any]]:
        base = "/api/config/config_entries" + ("/options/flow" if options else "/flow")
        body = self.json("POST", base, json={"handler": handler}, timeout=_FORM_TIMEOUT)
        return f"{base}/{body['flow_id']}", body

    def options(self, entry_id: str) -> dict[str, Any]:
        """What an entry's settings form is filled in with."""
        form, body = self._open_form(entry_id, options=True)
        self.drop_form(form)
        return {
            f["name"]: f.get("default", (f.get("description") or {}).get("suggested_value"))
            for f in body.get("data_schema") or []
        }

    def submit_form(self, form: str, data: dict[str, Any]) -> dict[str, Any]:
        return self.json("POST", form, json=data, timeout=_FORM_TIMEOUT)

    def drop_form(self, form: str) -> None:
        try:
            self.request("DELETE", form)
        except LinkError as exc:
            log.debug("dropping a Home Assistant form: %s", exc)

    def delete_entry(self, entry_id: str) -> None:
        resp = self.request("DELETE", f"/api/config/config_entries/entry/{entry_id}")
        if resp.status_code not in (200, 404):  # 404: already gone
            raise LinkError("Home Assistant did not remove everything. Try again.")

    # -- websocket ---------------------------------------------------------
    def command(self, kind: str, **fields: Any) -> Any:
        """Run one websocket command and return its result."""
        from websockets.exceptions import WebSocketException

        try:
            if self._ws is None:
                self._open_socket()
            self._ws_id += 1
            self._ws.send(json.dumps({"id": self._ws_id, "type": kind, **fields}))
            while True:
                msg = json.loads(self._ws.recv(timeout=20))
                if msg.get("id") == self._ws_id and msg.get("type") == "result":
                    break
        except (OSError, WebSocketException, ValueError):  # TimeoutError is an OSError
            self.close_socket()
            raise Unreachable("Home Assistant is not answering. TailCam keeps trying.") from None
        if not msg.get("success"):
            raise CommandError(str((msg.get("error") or {}).get("message") or kind))
        return msg.get("result")

    def _open_socket(self) -> None:
        from websockets.sync.client import connect

        token = self._token()
        secure = self.url.startswith("https://")
        # Never through a proxy. Before version 15 it had none, and no such setting;
        # an update leaves such a version in place.
        direct: dict[str, Any] = (
            {"proxy": None} if "proxy" in signature(connect).parameters else {}
        )
        # On a socket of our own it cannot be redirected to another address, which
        # would then get the token.
        parts = urlsplit(self.url)
        sock = socket.create_connection(
            (parts.hostname or "", parts.port or (443 if secure else 80)), timeout=10
        )
        sock.settimeout(None)
        ws = connect(
            "ws" + self.url.removeprefix("http") + "/api/websocket",
            ssl=tls_context() if secure else None, open_timeout=10, sock=sock,
            max_size=None, logger=_QUIET, **direct,
        ).__enter__()  # newer versions only connect here; close_socket() is the other end
        self._ws, self._ws_id = ws, 0
        json.loads(ws.recv(timeout=10))  # auth_required
        ws.send(json.dumps({"type": "auth", "access_token": token}))
        if json.loads(ws.recv(timeout=10)).get("type") != "auth_ok":
            self.close_socket()
            raise NeedsApproval("Home Assistant no longer accepts TailCam. Press Connect again.")
