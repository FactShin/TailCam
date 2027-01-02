"""Who does the careful thinking when the voice hands over a question.

With an OpenAI key the brain runs inside OpenAI's Live session and needs nothing from
here. The other three live on this side: the hub writes down what is said, puts the
question to the brain, runs its tools and passes the answer back to be spoken.
"""

from __future__ import annotations

import time
from collections.abc import Mapping
from datetime import datetime
from typing import Any, Protocol

from tailcam.jarvis.tools import Output


class BrainError(Exception):
    """A plain sentence for the wearer."""


class Host(Protocol):
    """What a session does for its brain."""

    def note(self, kind: str, text: str) -> None: ...

    async def use_tool(self, name: str, arguments: str) -> tuple[Output, bool]:
        """What came back, and whether it worked."""

    def spent(self, response_id: str, model: str, usage: Mapping[str, Any]) -> None: ...


class Transcript:
    """The words of one session, as they were heard and spoken."""

    def __init__(self) -> None:
        self._text = ""
        self._who = ""
        self.changed = 0.0

    def add(self, who: str, words: str) -> None:
        self.changed = time.monotonic()
        if who != self._who:
            self._who = who
            self._text += f"\n{who}: "
            words = words.lstrip()
        self._text += words

    def mark(self) -> int:
        """Where the words are now. What comes next starts on a line of its own."""
        self._who = ""
        return len(self._text)

    def since(self, mark: int = 0, *, most: int = 12_000) -> str:
        return self._text[mark:][-most:].strip()


class Brain(Protocol):
    def open(self, host: Host) -> None:
        """The session has started. A brain that is slow to wake can begin now."""

    async def answer(self, said: Transcript) -> str:
        """Settle the wearer's latest request. Raises BrainError when it can't."""

    async def close(self) -> None: ...


def question(words: str, *, more: bool = False) -> str:
    """The time goes here and not in the instructions, which can then be reused from one question to the next."""
    now = datetime.now().astimezone()
    head = "Said since then" if more else "The conversation so far"
    words = words or "(nothing was written down)"
    return f"{head}:\n{words}\n\nIt is now {now:%H:%M}. Settle the wearer's latest request."


def fit_to_speak(text: str, most: int = 450) -> str:
    """OpenAI takes 500 tokens at a time. Nobody wants to listen for longer than that either."""
    size = 0.0
    for index, char in enumerate(text):
        size += 0.3 if char.isascii() else 1.2  # a careful guess at tokens
        if size > most:
            kept = text[:index]
            end = max(kept.rfind(mark) for mark in (". ", "! ", "? ", "\u3002"))
            return kept[: end + 1] if end > 0 else kept
    return text
