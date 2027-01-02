"""A stand-in for "Sign in with ChatGPT" and for thinking on a ChatGPT plan.

It refuses whatever OpenAI's pages say is refused:
https://developers.openai.com/siwc/token-sharing-open-source (read 2026-12-31).
"""

from __future__ import annotations

import asyncio
import base64
import hashlib
import json
import re
import time
import uuid
from collections.abc import AsyncIterator
from typing import Any
from urllib.parse import parse_qs, urlencode, urlsplit

import httpx2
import jwt
from cryptography.hazmat.primitives.asymmetric import rsa
from starlette.applications import Starlette
from starlette.requests import Request
from starlette.responses import JSONResponse, RedirectResponse, Response, StreamingResponse
from starlette.routing import Route

SCOPES = "chatgpt.tokens.use.direct email offline_access openid profile resource.invoke"
RESOURCE = "https://api.openai.com/v1"
_REFUSED = {
    "background", "conversation", "max_output_tokens", "max_tool_calls", "metadata", "moderation", "multi_agent",
    "previous_response_id", "prompt", "prompt_cache_retention", "safety_identifier", "temperature", "top_logprobs",
    "top_p", "truncation", "user",
}  # fmt: skip


def new_key() -> rsa.RSAPrivateKey:
    return rsa.generate_private_key(public_exponent=65537, key_size=2048)


class FakeChatGPT:
    def __init__(self) -> None:
        self.key = self.signs_with = new_key()
        self.url = ""
        self.email, self.subject = "owner@example.com", "user-1"
        self.scopes = SCOPES
        self.decline = False
        self.claims: dict[str, Any] = {}  # put over the ones in the next identity
        self.models = ["gpt-6.2-sol", "gpt-6.3-astra"]
        self.authorizations: list[dict[str, str]] = []
        self.token_requests: list[dict[str, str]] = []
        self.revoked: list[str] = []
        self.revoke_status = 200
        self.requests: list[dict[str, Any]] = []
        self.script: list[Any] = []
        self.violations: list[str] = []
        self.access: set[str] = set()
        self.refresh: dict[str, str] = {}  # refresh token -> client id
        self.lifetime = 3600
        self._codes: dict[str, dict[str, str]] = {}
        self._clients: dict[str, str] = {}  # client id -> subject
        self.app = Starlette(
            routes=[
                Route("/api/accounts/authorize", self._authorize),
                Route("/api/accounts/oauth/token", self._token, methods=["POST"]),
                Route("/.well-known/jwks.json", self._keys),
                Route("/.well-known/openid-configuration", self._discovery),
                Route("/revoke", self._revoke, methods=["POST"]),
            ]
        )
        # The hub asks for these at the same address as everything else of OpenAI's.
        self.api_routes = [
            Route("/v1/models", self._models),
            Route("/v1/responses", self._responses, methods=["POST"]),
        ]

    # what the owner does

    def browser(self, url: str) -> bool:
        """In place of webbrowser.open: the owner signs in, and the browser goes where it is sent."""
        with httpx2.Client(trust_env=False) as http:
            reply = http.get(url)
            assert reply.status_code in (302, 307), reply.text
            back = reply.headers["location"]
            # Another page guesses at the address first. It has to be ignored.
            guess = back.split("?")[0]
            assert http.get(f"{guess}?code=stolen&state=wrong").status_code == 404
            assert http.get(guess.replace("/auth/callback", "/")).status_code == 404
            assert "Go back to the Jarvis window" in http.get(back).text
        return True

    # signing in

    async def _authorize(self, request: Request) -> Response:
        ask = dict(request.query_params)
        self.authorizations.append(ask)
        first = ask["client_id"] == "dynamic_agent_client"
        target = urlsplit(ask["redirect_uri"])
        wrong = [
            problem
            for problem, found in {
                "redirect_uri": f"{target.scheme}://{target.hostname}{target.path}" != "http://127.0.0.1/auth/callback",
                "scope": set(ask["scope"].split()) != set(SCOPES.split()),
                "resource": ask["resource"] != RESOURCE,
                "response_type": ask["response_type"] != "code",
                "code_challenge": ask["code_challenge_method"] != "S256" or len(ask["code_challenge"]) != 43,
                "state": len(ask["state"]) < 32 or len(ask["nonce"]) < 32,
                "ext_agent_host_id": not re.fullmatch(r"urn:uuid:[0-9a-f-]{36}", ask["ext_agent_host_id"]),
                "agent_name_hint": first != ("agent_name_hint" in ask),
                "client_id": not first and ask["client_id"] not in self._clients,
            }.items()
            if found
        ]
        if wrong:
            self.violations.append(f"authorize: {wrong}")
            return JSONResponse({"error": "invalid_request"}, status_code=400)
        if self.decline:
            no = {"error": "access_denied", "state": ask["state"]}
            return RedirectResponse(f"{ask['redirect_uri']}?{urlencode(no)}")
        client = f"oaiapp_{uuid.uuid4().hex}" if first else ask["client_id"]
        self._clients.setdefault(client, self.subject)
        code = f"code-{uuid.uuid4().hex}"
        self._codes[code] = {**ask, "client_id": client}
        back = {"code": code, "scope": self.scopes, "state": ask["state"], **({"client_id": client} if first else {})}
        return RedirectResponse(f"{ask['redirect_uri']}?{urlencode(back)}")

    async def _token(self, request: Request) -> Response:
        form = {name: values[0] for name, values in parse_qs((await request.body()).decode()).items()}
        self.token_requests.append(form)
        await asyncio.sleep(0.05)
        if form["resource"] != RESOURCE or "client_secret" in form:
            self.violations.append("token: resource or client_secret")
        if form["grant_type"] == "refresh_token":
            if self.refresh.pop(form["refresh_token"], None) != form["client_id"]:
                return JSONResponse({"error": "refresh_token_reused"}, status_code=400)
            return JSONResponse(self._issue(form["client_id"]))
        ask = self._codes.pop(form["code"], None)
        digest = base64.urlsafe_b64encode(hashlib.sha256(form["code_verifier"].encode()).digest()).rstrip(b"=").decode()
        same = ask and all(form[name] == ask[name] for name in ("client_id", "redirect_uri"))
        if not ask or not same or digest != ask["code_challenge"]:
            return JSONResponse({"error": "invalid_grant"}, status_code=400)
        now = int(time.time())
        claims = {
            "iss": "https://auth.openai.com",
            "aud": form["client_id"],
            "sub": self.subject,
            "email": self.email,
            "nonce": ask["nonce"],
            "iat": now,
            "exp": now + 3600,
            **self.claims,
        }
        identity = jwt.encode(claims, self.signs_with, algorithm="RS256", headers={"kid": "k1"})
        return JSONResponse({**self._issue(form["client_id"]), "id_token": identity})

    def _issue(self, client: str) -> dict[str, Any]:
        access, refresh = f"eyJhY2Nlc3M.{uuid.uuid4().hex}.sig", f"rt_{uuid.uuid4().hex}"
        self.access.add(access)
        self.refresh[refresh] = client
        return {
            "access_token": access,
            "refresh_token": refresh,
            "token_type": "Bearer",
            "expires_in": self.lifetime,
            "scope": self.scopes,
        }

    async def _keys(self, request: Request) -> Response:
        public = json.loads(jwt.algorithms.RSAAlgorithm.to_jwk(self.key.public_key()))
        return JSONResponse({"keys": [{**public, "kid": "k1", "alg": "RS256", "use": "sig"}]})

    async def _discovery(self, request: Request) -> Response:
        return JSONResponse({"issuer": "https://auth.openai.com", "revocation_endpoint": f"{self.url}/revoke"})

    async def _revoke(self, request: Request) -> Response:
        form = {name: values[0] for name, values in parse_qs((await request.body()).decode()).items()}
        assert form["token_type_hint"] == "refresh_token" and form["client_id"] in self._clients
        if self.revoke_status == 200:
            self.revoked.append(form["token"])
            self.refresh.pop(form["token"], None)
        return Response(status_code=self.revoke_status)

    # thinking

    def say(self, text: str, *items: dict[str, Any]) -> None:
        content = [{"type": "output_text", "text": text, "annotations": []}]
        message = {"type": "message", "id": "msg_1", "role": "assistant", "status": "completed", "content": content}
        self.script.append([*items, message])

    def call(self, *calls: tuple[str, dict[str, Any]]) -> None:
        thought = {"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "sealed"}
        items = [
            {
                "type": "function_call",
                "id": f"fc_{number}",
                "call_id": f"call_{number}",
                "namespace": "jarvis",
                "name": name,
                "arguments": json.dumps(arguments),
                "status": "completed",
            }
            for number, (name, arguments) in enumerate(calls)
        ]
        self.script.append([thought, *items])

    def refuse(self, status: int, code: str = "", *, param: str = "", detail: str = "") -> None:
        error = {"message": "No.", "code": code, "param": param or None, "type": "invalid_request_error"}
        self.script.append((status, {"detail": detail} if detail else {"error": error}))

    def fail(self, code: str) -> None:
        self.script.append({"code": code, "message": "No."})

    def _signed_in(self, request: Request) -> bool:
        return request.headers.get("authorization", "").removeprefix("Bearer ") in self.access

    async def _models(self, request: Request) -> Response:
        if not self._signed_in(request):
            return JSONResponse({"detail": "Unauthorized"}, status_code=401)
        hidden = {"slug": "internal", "display_name": "Internal", "visibility": "hide"}
        listed = [{"slug": slug, "display_name": slug, "visibility": "list"} for slug in self.models]
        return JSONResponse({"models": [hidden, *listed]})

    async def _responses(self, request: Request) -> Response:
        if not self._signed_in(request):
            return JSONResponse({"detail": "Unauthorized"}, status_code=401)
        body = await request.json()
        self.requests.append(body)
        if problem := self._problem(body):
            self.violations.append(problem)
            error = {"message": problem, "code": "subscription_sharing_unsupported_capability", "param": problem}
            return JSONResponse({"error": error}, status_code=400)
        step = self.script.pop(0) if self.script else []
        if isinstance(step, tuple):
            return JSONResponse(step[1], status_code=step[0])
        return StreamingResponse(self._stream(step, body), media_type="text/event-stream")

    def _problem(self, body: dict[str, Any]) -> str:
        if body.get("store") is not False or body.get("stream") is not True:
            return "store must be false and stream true"
        if used := _REFUSED & body.keys():
            return f"not supported here: {used}"
        if not isinstance(body["input"], list) or any(item.get("role") == "system" for item in body["input"]):
            return "input must be a list without system messages"
        if body["model"] not in self.models:
            return f"model: {body['model']}"
        calls = {item["call_id"] for item in body["input"] if item.get("type") == "function_call"}
        answers = {item["call_id"] for item in body["input"] if item.get("type") == "function_call_output"}
        if calls != answers:
            return "every call needs its answer"
        for tool in body["tools"]:
            if tool["type"] not in ("namespace", "web_search"):
                return f"tools: {tool['type']}"
        return ""

    async def _stream(self, step: Any, body: dict[str, Any]) -> AsyncIterator[str]:
        def event(kind: str, **more: Any) -> str:
            return f"event: {kind}\ndata: {json.dumps({'type': kind, 'sequence_number': 0, **more})}\n\n"

        shell = {"id": "resp_1", "object": "response", "created_at": 0, "model": body["model"], "tools": []}
        shell |= {"parallel_tool_calls": True, "tool_choice": "auto", "output": []}
        yield event("response.created", response={**shell, "status": "in_progress"})
        if isinstance(step, dict):
            yield event("response.failed", response={**shell, "status": "failed", "error": step})
        elif step == "cut":
            return
        else:
            for index, item in enumerate(step):
                yield event("response.output_item.done", output_index=index, item=item)
            yield event("response.completed", response={**shell, "status": "completed"})
