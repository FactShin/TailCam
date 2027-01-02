"""A stand-in for Anthropic's Messages API, for tests on a machine without a key.

It plays a script: each request takes the next step, which is either words, tool calls
or a refusal. Requests from the hub are checked against the SDK's own types, so a field
the API doesn't know fails here too. Claude Code talks to it as well, streamed.
"""

from __future__ import annotations

import json
from collections.abc import AsyncIterator
from dataclasses import dataclass, field
from typing import Any

from anthropic.types.beta import message_create_params
from pydantic import TypeAdapter, ValidationError
from starlette.applications import Starlette
from starlette.requests import Request
from starlette.responses import JSONResponse, Response, StreamingResponse
from starlette.routing import Route

PARAMS = TypeAdapter(message_create_params.MessageCreateParamsNonStreaming)
KNOWN = set(message_create_params.MessageCreateParamsNonStreaming.__annotations__) | set(
    message_create_params.MessageCreateParamsBase.__annotations__
)


@dataclass
class Step:
    text: str = ""
    calls: list[tuple[str, dict[str, Any]]] = field(default_factory=list)
    stop: str = ""  # '' works it out
    status: int = 200
    message: str = ""
    usage: dict[str, int] = field(default_factory=lambda: {"input_tokens": 100, "output_tokens": 50})
    blocks: list[dict[str, Any]] = field(default_factory=list)  # anything else, sent before the words
    model: str = ""  # '' is the one that was asked for


class FakeAnthropic:
    def __init__(self, *, key: str | None = None) -> None:
        self.key = key
        self.script: list[Step] = []
        self.requests: list[dict[str, Any]] = []
        self.betas: list[str] = []
        self.violations: list[str] = []
        self.no_access: set[str] = set()
        self._count = 0
        self.app = Starlette(
            routes=[
                Route("/v1/models/{model}", self._model),
                Route("/v1/messages", self._messages, methods=["POST"]),
            ]
        )

    def say(self, text: str, **more: Any) -> None:
        self.script.append(Step(text=text, **more))

    def call(self, *calls: tuple[str, dict[str, Any]], **more: Any) -> None:
        self.script.append(Step(calls=list(calls), **more))

    def _refused(self, request: Request) -> Response | None:
        given = request.headers.get("authorization", "").removeprefix("Bearer ") or request.headers.get("x-api-key", "")
        if given and (self.key is None or given == self.key):
            return None
        return _error(401, "authentication_error", f"invalid x-api-key {given}")

    async def _model(self, request: Request) -> Response:
        name = request.path_params["model"]
        if refused := self._refused(request):
            return refused
        if name in self.no_access:
            return _error(404, "not_found_error", f"model: {name}")
        return JSONResponse({"id": name, "type": "model", "display_name": name, "created_at": "2026-12-01T00:00:00Z"})

    async def _messages(self, request: Request) -> Response:
        if refused := self._refused(request):
            return refused
        body = await request.json()
        self.requests.append(body)
        self.betas.append(request.headers.get("anthropic-beta", ""))
        if not body.get("stream"):
            self._check(body)
        step = self.script.pop(0) if self.script else Step(text="OK.")
        if step.status != 200:
            return _error(step.status, "api_error", step.message)
        message = self._message(step, body["model"])
        if body.get("stream"):
            return StreamingResponse(_stream(message), media_type="text/event-stream")
        return JSONResponse(message)

    def _check(self, body: dict[str, Any]) -> None:
        if unknown := set(body) - KNOWN:
            self.violations.append(f"unknown fields: {sorted(unknown)}")
        try:
            PARAMS.validate_python(body)
        except ValidationError as exc:
            self.violations.append(str(exc.errors()[0]))
        # Every call must be answered in the very next message, all of them together.
        messages = body["messages"]
        for index, message in enumerate(messages):
            asked = _ids(message, "tool_use", "id") if message["role"] == "assistant" else set()
            if asked and (
                index + 1 == len(messages) or _ids(messages[index + 1], "tool_result", "tool_use_id") != asked
            ):
                self.violations.append(f"tool calls without an answer: {asked}")

    def _message(self, step: Step, model: str) -> dict[str, Any]:
        self._count += 1
        content: list[dict[str, Any]] = list(step.blocks)
        if step.text:
            content.append({"type": "text", "text": step.text, "citations": None})
        for index, (name, args) in enumerate(step.calls):
            content.append({"type": "tool_use", "id": f"toolu_{self._count}_{index}", "name": name, "input": args})
        return {
            "id": f"msg_{self._count:04d}",
            "type": "message",
            "role": "assistant",
            "model": step.model or model,
            "content": content,
            "stop_reason": step.stop or ("tool_use" if step.calls else "end_turn"),
            "stop_sequence": None,
            "usage": {"cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, **step.usage},
        }


def _ids(message: dict[str, Any], kind: str, name: str) -> set[str]:
    content = message["content"]
    return {block[name] for block in content if block["type"] == kind} if isinstance(content, list) else set()


async def _stream(message: dict[str, Any]) -> AsyncIterator[str]:
    def event(kind: str, **data: Any) -> str:
        return f"event: {kind}\ndata: {json.dumps({'type': kind, **data})}\n\n"

    yield event("message_start", message={**message, "content": [], "stop_reason": None})
    for index, block in enumerate(message["content"]):
        if block["type"] == "tool_use":
            yield event("content_block_start", index=index, content_block={**block, "input": {}})
            delta = {"type": "input_json_delta", "partial_json": json.dumps(block["input"])}
            yield event("content_block_delta", index=index, delta=delta)
        elif block["type"] == "text":
            yield event("content_block_start", index=index, content_block={"type": "text", "text": ""})
            yield event("content_block_delta", index=index, delta={"type": "text_delta", "text": block["text"]})
        yield event("content_block_stop", index=index)
    stop = {"stop_reason": message["stop_reason"], "stop_sequence": None}
    yield event("message_delta", delta=stop, usage={"output_tokens": message["usage"]["output_tokens"]})
    yield event("message_stop")


def _error(status: int, kind: str, message: str) -> Response:
    return JSONResponse({"type": "error", "error": {"type": kind, "message": message}}, status_code=status)
