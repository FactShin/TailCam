"""The brain on the owner's ChatGPT plan, once they have signed in with ChatGPT.

OpenAI allows less on this road than with a key: nothing is stored, everything is
streamed, and every request carries all it needs.
"""

from __future__ import annotations

import asyncio
import logging
from collections.abc import Callable
from typing import Any

import openai
from openai import AsyncOpenAI

from tailcam.jarvis import chatgpt_login
from tailcam.jarvis.brains import BrainError, Host, Transcript, question
from tailcam.jarvis.config import Store, openai_url
from tailcam.jarvis.tools import ToolBox

log = logging.getLogger(__name__)

MOST_ROUNDS = 8


class ChatGPTBrain:
    def __init__(self, *, store: Store, instructions: str, tools: ToolBox, clean: Callable[[str], str]) -> None:
        self._store = store
        self._clean = clean
        self._host: Host
        self._model = ""
        self._warming: asyncio.Task[None] | None = None
        self._request: dict[str, Any] = {
            "instructions": instructions,
            "store": False,
            "reasoning": {"effort": "low"},  # someone is waiting in silence
            "tools": [
                {
                    "type": "namespace",
                    "name": "jarvis",
                    "description": "The wearer's home cameras and saved notes.",
                    "tools": tools.definitions,
                },
                {"type": "web_search"},
            ],
        }

    def open(self, host: Host) -> None:
        self._host = host
        self._warming = asyncio.create_task(self._warm_up())

    async def _warm_up(self) -> None:
        """Renewing the login and asking for the models takes a second. Better now than at the first question."""
        try:
            await self._choose_model()
        except BrainError as exc:
            log.warning("ChatGPT is not ready: %s", exc)  # the first question will say so out loud

    async def close(self) -> None:
        if self._warming is not None:
            self._warming.cancel()
            await asyncio.wait({self._warming})

    async def _choose_model(self) -> str:
        if not self._model:
            config = self._store.config
            if config.chatgpt_model != "auto":
                self._model = config.chatgpt_model
                return self._model
            offered = await chatgpt_login.models(self._store)
            if not offered:
                raise BrainError("This ChatGPT account has no model that Jarvis can use.")
            self._model = config.brain_model if config.brain_model in offered else offered[0]
        return self._model

    async def answer(self, said: Transcript) -> str:
        if self._warming is not None:
            await asyncio.wait({self._warming})
        history: list[dict[str, Any]] = [{"role": "user", "content": question(said.since())}]
        for _ in range(MOST_ROUNDS):
            items = await self._ask(history)
            if any(item.type == "web_search_call" for item in items):
                self._host.note("tool", "Searching the web")
            calls = [item for item in items if item.type == "function_call"]
            if not calls:
                return _words(items)
            history.extend(item.to_dict() for item in items)
            history.extend(await asyncio.gather(*map(self._call, calls)))
        raise BrainError("ChatGPT took too many steps, so I stopped it.")

    async def _call(self, call: Any) -> dict[str, Any]:
        output, _ = await self._host.use_tool(call.name, call.arguments)
        return {"type": "function_call_output", "call_id": call.call_id, "output": output}

    async def _ask(self, history: list[dict[str, Any]]) -> list[Any]:
        model = await self._choose_model()
        token = await chatgpt_login.access_token(self._store)
        renewed = False
        while True:
            try:
                return await self._stream(token, model, history)
            except openai.AuthenticationError as exc:
                if renewed:
                    raise BrainError(chatgpt_login.SIGNED_OUT) from exc
                renewed, token = True, await chatgpt_login.access_token(self._store, refused=token)
            except openai.APIStatusError as exc:
                if exc.status_code != 400 or not self._drop_extra(str(exc.param or exc.message)):
                    raise BrainError(self._clean(chatgpt_login.explain(str(exc.code or ""), _reason(exc)))) from exc
                log.warning("OpenAI refused an optional part, trying without it: %s", self._clean(exc.message))
            except openai.APIConnectionError as exc:
                raise BrainError(chatgpt_login.UNREACHABLE) from exc
            except openai.APIError as exc:  # an error in the middle of the stream
                raise BrainError(self._clean(chatgpt_login.explain(str(exc.code or ""), exc.message))) from exc

    async def _stream(self, token: str, model: str, history: list[dict[str, Any]]) -> list[Any]:
        items: list[Any] = []
        request: dict[str, Any] = {**self._request, "model": model, "input": history, "stream": True}
        async with AsyncOpenAI(api_key=token, base_url=openai_url(), timeout=45, max_retries=0) as client:
            stream: Any = await client.responses.create(**request)
            async with stream as events:
                async for event in events:
                    if event.type == "response.output_item.done":
                        items.append(event.item)
                    elif event.type == "response.completed":
                        return items or list(event.response.output)
                    elif event.type == "response.failed":
                        error = event.response.error
                        code, reason = (str(error.code), error.message) if error else ("", "")
                        raise BrainError(self._clean(chatgpt_login.explain(code, reason)))
                    elif event.type == "response.incomplete":
                        break
        raise BrainError("ChatGPT stopped before it had an answer.")

    def _drop_extra(self, said: str) -> bool:
        """Not every model thinks at every effort, and a workspace can switch web search off."""
        said = said.lower()
        if "reasoning" in said and "reasoning" in self._request:
            del self._request["reasoning"]
            return True
        if ("tools[1]" in said or "web_search" in said) and len(self._request["tools"]) > 1:
            self._request["tools"] = self._request["tools"][:1]
            return True
        return False


def _words(items: list[Any]) -> str:
    """The answer, or OpenAI's own words for why there is none."""
    final = [item for item in items if item.type == "message"][-1:]
    words = "".join(
        part.text if part.type == "output_text" else part.refusal for item in final for part in item.content
    ).strip()
    if not words:
        raise BrainError("ChatGPT came back without an answer.")
    return words


def _reason(exc: openai.APIStatusError) -> str:
    """Before a request gets as far as the model, the reason is in 'detail' instead."""
    body = exc.body if isinstance(exc.body, dict) else {}
    return str(body.get("message") or body.get("detail") or exc.message)
