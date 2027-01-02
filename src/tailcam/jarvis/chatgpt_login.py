"""Signing in with ChatGPT, so that the owner's plan pays for the thinking.

This follows OpenAI's "Sign in with ChatGPT" for open-source apps that run on the owner's
own computer: https://developers.openai.com/siwc/token-sharing-open-source. OpenAI's page
in the browser asks for the login. Jarvis never sees the password; it gets tokens, which
stay in one private file on this computer and can be taken back in ChatGPT's settings.
"""

from __future__ import annotations

import asyncio
import base64
import hashlib
import logging
import os
import secrets
import sys
import time
import uuid
import webbrowser
from collections.abc import AsyncIterator, Callable
from contextlib import asynccontextmanager, suppress
from pathlib import Path
from typing import IO, Any
from urllib.parse import parse_qs, urlencode, urlsplit

import httpx2
import jwt

from tailcam.jarvis.brains import BrainError
from tailcam.jarvis.config import Store, command, openai_url

log = logging.getLogger(__name__)

ISSUER = "https://auth.openai.com"
RESOURCE = "https://api.openai.com/v1"
PLAN = "chatgpt.tokens.use.direct"  # the permission to use the plan
SCOPES = f"openid profile email offline_access resource.invoke {PLAN}"
FIRST_TIME = "dynamic_agent_client"  # OpenAI gives Jarvis an id of its own the first time
CALLBACK = "/auth/callback"
USAGE = "https://chatgpt.com/settings/usage"

_LOGIN = command("login chatgpt")
SIGNED_OUT = f"Jarvis isn't signed in to ChatGPT. Run '{_LOGIN}' on this computer."
NOT_ALLOWED = f"ChatGPT hasn't allowed Jarvis to use your plan. Run '{_LOGIN}' on this computer and allow it."
UNREACHABLE = "This computer can't reach OpenAI. Check its internet connection."
# What OpenAI answers when a refresh token has had its day. Anything else may pass.
_OVER = {
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
}
_DONE = (
    "<!doctype html><meta charset=utf-8><title>Jarvis</title>"
    "<body style='font:18px system-ui;margin:20vh auto;max-width:26em;text-align:center'>"
    "<p>That's all here. Go back to the Jarvis window.</p>"
)


class LoginError(BrainError):
    """A plain sentence for the owner."""


def _auth_url() -> str:
    return os.environ.get("JARVIS_OPENAI_AUTH_URL") or ISSUER


# signing in


class Attempt:
    """One try at signing in. The owner opens 'url', and what the browser brings back goes to finish().
    'other' is for another account than the one that was used before."""

    def __init__(self, store: Store, *, other: bool = False, port: int = 1455) -> None:
        self._before = store.chatgpt
        self._known = known = {} if other or not self._before.get("client_id") else self._before
        # Names this computer to OpenAI. It says nothing about the owner, and stays the same for good.
        self._host_id = self._before.get("ext_agent_host_id") or f"urn:uuid:{uuid.uuid4()}"
        self._state, self._nonce, self._verifier = (secrets.token_urlsafe(48) for _ in range(3))
        self._address = f"http://127.0.0.1:{port}{CALLBACK}"
        ask = {
            "client_id": known.get("client_id") or FIRST_TIME,
            "ext_agent_host_id": self._host_id,
            "response_type": "code",
            "scope": SCOPES,
            "resource": RESOURCE,
            "state": self._state,
            "nonce": self._nonce,
            "code_challenge_method": "S256",
            "code_challenge": _unpadded(hashlib.sha256(self._verifier.encode()).digest()),
            "redirect_uri": self._address,
        }
        if not known:
            ask["agent_name_hint"] = "Jarvis"
        elif known.get("email"):
            ask["login_hint"] = known["email"]
        if known.get("scopes") and PLAN not in known["scopes"]:
            ask["prompt"] = "consent"  # it was declined before, and now the owner is asking for it
        self.url = f"{_auth_url()}/api/accounts/authorize?{urlencode(ask)}"
        # Skips choosing the account. Not for showing on a screen.
        hint = {"id_token_hint": known["id_token"]} if known.get("id_token") else {}
        self.url_for_browser = f"{self.url}&{urlencode(hint)}" if hint else self.url

    def answer_in(self, address: str) -> dict[str, str]:
        """What OpenAI said in the address the browser ended on. Empty if it isn't the answer to this try."""
        parts = urlsplit(address)
        given = {name: values[0] for name, values in parse_qs(parts.query).items()}
        # Any page in the browser can come up with an address. Only OpenAI's answer knows the state.
        good = secrets.compare_digest(given.get("state", "").encode(), self._state.encode())
        return given if good and parts.path == CALLBACK else {}

    async def finish(self, store: Store, given: dict[str, str]) -> None:
        if problem := given.get("error"):
            if problem == "access_denied":
                raise LoginError("The login was declined in the browser.")
            raise LoginError(f"OpenAI didn't finish the login ({problem[:80]}).")
        known = self._known
        client_id = given.get("client_id") or known.get("client_id")
        if not client_id or client_id == FIRST_TIME or (known and client_id != known["client_id"]):
            raise LoginError("OpenAI's answer didn't fit this login. Try again.")
        form = {
            "grant_type": "authorization_code",
            "client_id": client_id,
            "code": given.get("code", ""),
            "code_verifier": self._verifier,
            "redirect_uri": self._address,
            "resource": RESOURCE,
        }
        async with _http() as http:
            try:
                reply = await http.post(f"{_auth_url()}/api/accounts/oauth/token", data=form)
                if reply.status_code != 200:
                    why = _code(reply) or reply.status_code
                    raise LoginError(f"OpenAI didn't finish the login ({why}). Try again.")
                tokens = _object(reply)
                keys = _object(await http.get(f"{_auth_url()}/.well-known/jwks.json"))
            except httpx2.HTTPError as exc:
                raise LoginError(UNREACHABLE) from exc
        who = _check_identity(str(tokens.get("id_token")), keys, client_id, self._nonce)
        if known and who["sub"] != known.get("subject"):
            raise LoginError("That was another ChatGPT account than before, so nothing was changed.")
        account = {
            "issuer": ISSUER,
            "subject": who["sub"],
            "email": who.get("email") if isinstance(who.get("email"), str) else "",
            "client_id": client_id,
            "ext_agent_host_id": self._host_id,
            "id_token": tokens["id_token"],
        }
        async with _one_at_a_time(store):
            store.save_chatgpt({**account, **_tokens(tokens, {})})
        if self._before.get("refresh_token") and self._before.get("client_id") != client_id:
            await _take_back(self._before)


def has_browser() -> bool:
    """Whether a browser opened from here ends up in front of the owner."""
    if os.environ.get("SSH_CONNECTION") or os.environ.get("SSH_TTY"):
        return False
    return sys.platform in ("win32", "darwin") or bool(
        os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY") or os.environ.get("BROWSER")
    )


async def sign_in(store: Store, say: Callable[[str], None], *, other: bool = False, wait: float = 300) -> None:
    """Through the browser on this computer, which comes back here with the answer."""
    answer: asyncio.Future[dict[str, str]] = asyncio.get_running_loop().create_future()
    attempt: Attempt

    async def serve(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        with suppress(OSError, asyncio.TimeoutError, asyncio.IncompleteReadError, asyncio.LimitOverrunError):
            head = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), 10)
            method, _, rest = head.decode("latin-1").partition(" ")
            given = attempt.answer_in(rest.split(" ")[0]) if method == "GET" else {}
            body = (_DONE if given else "Not found").encode()
            writer.write(
                f"HTTP/1.1 {'200 OK' if given else '404 Not Found'}\r\nContent-Type: text/html; charset=utf-8\r\n"
                f"Content-Length: {len(body)}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n"
                "Connection: close\r\n\r\n".encode()
                + body
            )
            await writer.drain()
            if given and not answer.done():
                answer.set_result(given)
        writer.close()

    # On this computer only.
    server = await asyncio.start_server(serve, "127.0.0.1", 0, start_serving=False)
    try:
        attempt = Attempt(store, other=other, port=server.sockets[0].getsockname()[1])
        await server.start_serving()
        say(attempt.url)
        await asyncio.to_thread(webbrowser.open, attempt.url_for_browser)
        try:
            given = await asyncio.wait_for(answer, wait)
        except asyncio.TimeoutError:
            raise LoginError("Nobody finished the login in the browser.") from None
    finally:
        server.close()
    await attempt.finish(store, given)


def _check_identity(id_token: str, keys: dict[str, Any], client_id: str, nonce: str) -> dict[str, Any]:
    try:
        name = jwt.get_unverified_header(id_token).get("kid")
        key = next(key for key in jwt.PyJWKSet.from_dict(keys).keys if name and key.key_id == name)
        who: dict[str, Any] = jwt.decode(
            id_token,
            key.key,
            algorithms=["RS256"],
            issuer=ISSUER,
            audience=client_id,
            leeway=5,
            options={"require": ["iss", "aud", "sub", "exp", "iat", "nonce"]},
        )
    except (jwt.PyJWTError, StopIteration) as exc:
        log.warning("the identity in the ChatGPT login is not valid: %s", type(exc).__name__)
        raise LoginError("OpenAI's answer couldn't be verified. Check this computer's clock, then try again.") from exc
    if not secrets.compare_digest(str(who["nonce"]).encode(), nonce.encode()) or not str(who["sub"]).strip():
        raise LoginError("OpenAI's answer didn't fit this login. Try again.")
    return who


# staying signed in


async def access_token(store: Store, *, refused: str = "") -> str:
    """A token that works for the next few minutes. 'refused' is one that OpenAI just turned down."""
    if good := _still_good(store.chatgpt, refused):
        return good
    # A refresh token works once. The hub and a command in another window must not both use it.
    async with _one_at_a_time(store):
        account = store.chatgpt
        if good := _still_good(account, refused):
            return good
        form = {
            "grant_type": "refresh_token",
            "client_id": account["client_id"],
            "refresh_token": account["refresh_token"],
            "resource": RESOURCE,
        }
        try:
            async with _http() as http:
                reply = await http.post(f"{_auth_url()}/api/accounts/oauth/token", data=form)
        except httpx2.HTTPError as exc:
            raise BrainError(UNREACHABLE) from exc
        if reply.status_code != 200:
            code = _code(reply)
            log.warning("ChatGPT login could not be renewed: %s %s", reply.status_code, code)
            if code in _OVER:
                store.save_chatgpt(_without_tokens(account))
                raise BrainError(SIGNED_OUT)
            raise BrainError("OpenAI couldn't renew the ChatGPT login just now. Try again in a minute.")
        account = {**account, **_tokens(_object(reply), account)}
        store.save_chatgpt(account)
        return str(account["access_token"])


def _still_good(account: dict[str, Any], refused: str) -> str:
    """Raises BrainError if there is no login to renew."""
    token = str(account.get("access_token") or "")
    if not token or not account.get("refresh_token"):
        raise BrainError(SIGNED_OUT)
    if PLAN not in account.get("scopes", []):
        raise BrainError(NOT_ALLOWED)
    return token if token != refused and account.get("expires_at", 0) - time.time() > 300 else ""


def _tokens(reply: dict[str, Any], before: dict[str, Any]) -> dict[str, Any]:
    if not isinstance(reply.get("access_token"), str):
        raise LoginError("OpenAI's answer had no token in it. Try again.")
    scope = reply.get("scope")
    return {
        "access_token": reply["access_token"],
        "refresh_token": reply.get("refresh_token") or before.get("refresh_token", ""),
        "token_type": "Bearer",
        "expires_at": time.time() + float(reply.get("expires_in") or 3600),
        "scopes": scope.split() if isinstance(scope, str) else before.get("scopes", []),
    }


def _without_tokens(account: dict[str, Any]) -> dict[str, Any]:
    """What is kept after signing out, so that signing in again doesn't make a second Jarvis in ChatGPT."""
    kept = ("issuer", "subject", "email", "client_id", "ext_agent_host_id", "scopes")
    return {name: account[name] for name in kept if name in account}


async def models(store: Store) -> list[str]:
    """What this account can use, in OpenAI's order. Free, so it also shows whether the login works."""
    token = await access_token(store)
    for last in (False, True):
        try:
            async with _http() as http:
                reply = await http.get(f"{openai_url()}/models", headers={"Authorization": f"Bearer {token}"})
        except httpx2.HTTPError as exc:
            raise BrainError(UNREACHABLE) from exc
        if reply.status_code != 401 or last:
            break
        token = await access_token(store, refused=token)
    if reply.status_code == 401:
        raise BrainError(SIGNED_OUT)
    if reply.status_code != 200:
        raise BrainError(explain(_code(reply), _reason(reply)))
    listed = _object(reply).get("models")
    return [
        str(model["slug"])
        for model in (listed if isinstance(listed, list) else [])
        if isinstance(model, dict) and model.get("visibility") == "list" and model.get("slug")
    ]


async def check_login(store: Store) -> str:
    """'' or one plain sentence."""
    try:
        return "" if await models(store) else "This ChatGPT account has no model that Jarvis can use."
    except BrainError as exc:
        return str(exc)


def explain(code: str, reason: str = "") -> str:
    """OpenAI's codes for using a plan, in words."""
    if code == "subscription_sharing_usage_limit_exceeded":
        return "Your ChatGPT plan's limit for Jarvis is used up for now. It is in ChatGPT's settings, under Usage."
    if code == "subscription_sharing_user_not_eligible":
        return "OpenAI doesn't let this ChatGPT account use its plan in other apps."
    if code in ("subscription_sharing_usage_unavailable", "subscription_sharing_user_unavailable"):
        return "OpenAI couldn't check your ChatGPT plan just now. Try again in a minute."
    if code.startswith("chatpass_v2_"):
        return NOT_ALLOWED
    return f"OpenAI said: {(reason or code or 'no reason given')[:300]}"


# signing out


async def sign_out(store: Store) -> bool:
    """False if OpenAI didn't confirm it. The tokens are gone from this computer either way."""
    async with _one_at_a_time(store):
        account = store.chatgpt
        confirmed = not account.get("refresh_token") or await _take_back(account)
        store.save_chatgpt(_without_tokens(account))
    return confirmed


async def _take_back(account: dict[str, Any]) -> bool:
    form = {
        "token": account["refresh_token"],
        "token_type_hint": "refresh_token",
        "client_id": account["client_id"],
    }
    for pause in (0, 1, 2):
        await asyncio.sleep(pause)
        try:
            async with _http() as http:
                found = _object(await http.get(f"{_auth_url()}/.well-known/openid-configuration"))
                reply = await http.post(str(found.get("revocation_endpoint")), data=form)
        except (httpx2.HTTPError, httpx2.InvalidURL) as exc:
            log.warning("could not end the ChatGPT login: %s", type(exc).__name__)
            continue
        if reply.status_code < 500:
            return reply.status_code == 200
    return False


# small things


def _http() -> httpx2.AsyncClient:
    return httpx2.AsyncClient(timeout=15)


def _unpadded(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def _object(reply: httpx2.Response) -> dict[str, Any]:
    try:
        data = reply.json()
    except ValueError:
        data = None
    return data if isinstance(data, dict) else {}


def _code(reply: httpx2.Response) -> str:
    """OAuth puts the code in 'error', the API in 'error.code'."""
    error = _object(reply).get("error")
    return str((error.get("code") if isinstance(error, dict) else error) or "")[:80]


def _reason(reply: httpx2.Response) -> str:
    data = _object(reply)
    error = data.get("error")
    return str((error.get("message") if isinstance(error, dict) else None) or data.get("detail") or "")


@asynccontextmanager
async def _one_at_a_time(store: Store) -> AsyncIterator[None]:
    """Between programs too, not only within this one."""
    path: Path = store.chatgpt_path.with_suffix(".lock")
    with path.open("a+b") as file:
        while not _grab(file):
            await asyncio.sleep(0.05)
        try:
            yield
        finally:
            _let_go(file)


if sys.platform == "win32":
    import msvcrt

    def _grab(file: IO[bytes]) -> bool:
        file.seek(0)
        try:
            msvcrt.locking(file.fileno(), msvcrt.LK_NBLCK, 1)
        except OSError:
            return False
        return True

    def _let_go(file: IO[bytes]) -> None:
        file.seek(0)
        msvcrt.locking(file.fileno(), msvcrt.LK_UNLCK, 1)

else:
    import fcntl

    def _grab(file: IO[bytes]) -> bool:
        try:
            fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            return False
        return True

    def _let_go(file: IO[bytes]) -> None:
        fcntl.flock(file, fcntl.LOCK_UN)
