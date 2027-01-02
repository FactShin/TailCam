"""The brain on Anthropic's API, paid for with an API key."""

from __future__ import annotations

import asyncio
import json
import logging
from collections.abc import Callable
from typing import Any

import anthropic
from anthropic import AsyncAnthropic

from tailcam.jarvis.brains import BrainError, Host, Transcript, question
from tailcam.jarvis.config import anthropic_url, command
from tailcam.jarvis.tools import Output, ToolBox

log = logging.getLogger(__name__)

_LOGIN = command("login claude-key")
NO_KEY = f"No Anthropic key is saved yet. Run '{_LOGIN}' on this computer."
BAD_KEY = f"Anthropic does not accept the saved key. Run '{_LOGIN}' on this computer with a new one."
UNREACHABLE = "This computer can't reach Anthropic. Check its internet connection."
MOST_ROUNDS = 8


def make_client(key: str, timeout: float) -> AsyncAnthropic:
    return AsyncAnthropic(api_key=key, base_url=anthropic_url(), timeout=timeout)


async def check_key(key: str, model: str) -> str:
    """A free, read-only call. '' or one plain sentence."""
    if not key:
        return NO_KEY
    async with make_client(key, timeout=5) as client:
        try:
            await client.models.retrieve(model)
        except anthropic.AuthenticationError:
            return BAD_KEY
        except anthropic.NotFoundError:
            return f"This Anthropic account can't use {model}. Check the account the key belongs to."
        except anthropic.APIStatusError as exc:
            log.info("Anthropic key check inconclusive: %s", exc.status_code)
        except anthropic.APIConnectionError:
            return UNREACHABLE
    return ""


class ClaudeKeyBrain:
    def __init__(self, *, key: str, model: str, instructions: str, tools: ToolBox, clean: Callable[[str], str]) -> None:
        self._client = make_client(key, timeout=45) if key else None
        self._clean = clean
        self._host: Host
        self._request: dict[str, Any] = {
            "model": model,
            "max_tokens": 16_000,  # its thinking counts too; the instructions keep the answer short
            "system": instructions,
            "cache_control": {"type": "ephemeral"},
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "low"},  # someone is waiting in silence
            "tools": [*map(_tool, tools.definitions), {"type": "web_search_20260318", "name": "web_search"}],
            # If its safety filter stops a harmless question by mistake, Anthropic lets another Claude answer it.
            "fallbacks": "default",
            "betas": ["server-side-fallback-2026-07-01"],
        }

    def open(self, host: Host) -> None:
        self._host = host

    async def close(self) -> None:
        if self._client is not None:
            await self._client.close()

    async def answer(self, said: Transcript) -> str:
        messages: list[dict[str, Any]] = [{"role": "user", "content": question(said.since())}]
        container: dict[str, str] = {}
        for _ in range(MOST_ROUNDS):
            reply = await self._ask({"messages": messages, **container})
            self._host.spent(reply.id, reply.model, _usage(reply.usage))
            if reply.container is not None:  # where it works through search results
                container = {"container": reply.container.id}
            if any(block.type == "server_tool_use" and block.name == "web_search" for block in reply.content):
                self._host.note("tool", "Searching the web")
            if reply.stop_reason == "end_turn":
                return _last_words(reply.content)
            if reply.stop_reason == "schema_enforcement_failed":
                continue  # nothing in it can be used, and asking again usually works
            if reply.stop_reason not in ("tool_use", "pause_turn"):
                log.warning("Claude stopped: %s", reply.stop_reason)
                raise BrainError(
                    "Claude declined to answer that."
                    if reply.stop_reason == "refusal"
                    else "Claude stopped before it had an answer."
                )
            messages.append({"role": "assistant", "content": reply.content})
            if reply.stop_reason == "tool_use":
                calls = [block for block in reply.content if block.type == "tool_use"]
                messages.append({"role": "user", "content": await asyncio.gather(*map(self._call, calls))})
        raise BrainError("Claude took too many steps, so I stopped it.")

    async def _call(self, call: Any) -> dict[str, Any]:
        output, worked = await self._host.use_tool(call.name, json.dumps(call.input))
        return {
            "type": "tool_result",
            "tool_use_id": call.id,
            "content": _content(output),
            **({} if worked else {"is_error": True}),
        }

    async def _ask(self, more: dict[str, Any]) -> Any:
        if self._client is None:
            raise BrainError(NO_KEY)
        while True:
            try:
                return await self._client.beta.messages.create(**self._request, **more)
            except anthropic.AuthenticationError as exc:
                raise BrainError(BAD_KEY) from exc
            except anthropic.RateLimitError as exc:
                raise BrainError("Anthropic says this account has asked too much just now. Try in a minute.") from exc
            except anthropic.BadRequestError as exc:
                if not self._drop_extra(exc.message):
                    raise BrainError(f"Anthropic said: {self._clean(_reason(exc))}") from exc
                log.warning("Anthropic refused an optional part, trying without it: %s", self._clean(exc.message))
            except anthropic.APIStatusError as exc:
                if exc.status_code >= 500:
                    raise BrainError("Anthropic is having trouble right now. Try again in a minute.") from exc
                raise BrainError(f"Anthropic said: {self._clean(_reason(exc))}") from exc
            except anthropic.APIConnectionError as exc:
                raise BrainError(UNREACHABLE) from exc

    def _drop_extra(self, said: str) -> bool:
        """An organization can switch off web search, and not every account has fallbacks."""
        said = said.lower()
        if "fallback" in said and "fallbacks" in self._request:
            del self._request["fallbacks"], self._request["betas"]
            return True
        tools = self._request["tools"]
        if ("web_search" in said or "web search" in said) and tools[-1]["name"] == "web_search":
            self._request["tools"] = tools[:-1]
            return True
        return False


def _tool(definition: Any) -> dict[str, Any]:
    return {
        "name": definition["name"],
        "description": definition["description"],
        "input_schema": definition["parameters"],
        "strict": True,
    }


def _content(output: Output) -> str | list[dict[str, Any]]:
    if isinstance(output, str):
        return output
    parts: list[dict[str, Any]] = []
    for part in output:
        if part["type"] == "input_image":
            kind, _, data = str(part["image_url"]).removeprefix("data:").partition(";base64,")
            parts.append({"type": "image", "source": {"type": "base64", "media_type": kind, "data": data}})
        elif part["type"] == "input_text":
            parts.append({"type": "text", "text": part["text"]})
    return parts


def _usage(usage: Any) -> dict[str, Any]:
    """In the shape the meter knows. Anthropic counts cached words apart from the rest."""
    cached, written = usage.cache_read_input_tokens or 0, usage.cache_creation_input_tokens or 0
    return {
        "input_tokens": usage.input_tokens + cached + written,
        "input_tokens_details": {"cached_tokens": cached, "cache_write_tokens": written},
        "output_tokens": usage.output_tokens,
    }


def _last_words(content: Any) -> str:
    """What it said after its last search. Quoting a page splits one sentence over several blocks."""
    words = ""
    for block in content:
        if block.type == "text":
            words += block.text
        elif block.type != "thinking":
            words = ""
    if not words.strip():
        raise BrainError("Claude came back without an answer.")
    return words.strip()


def _reason(exc: anthropic.APIStatusError) -> str:
    body = exc.body if isinstance(exc.body, dict) else {}
    error = body.get("error")
    return str((error.get("message") if isinstance(error, dict) else None) or exc.message)[:300]
