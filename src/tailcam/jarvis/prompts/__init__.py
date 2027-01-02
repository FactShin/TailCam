"""The words that tell the two models who they are. Edit the .md files."""

from __future__ import annotations

import re
from datetime import datetime
from pathlib import Path

_HERE = Path(__file__).parent
_CHOICE = re.compile(r"\{\{if sees\}\}(.*?)\{\{else\}\}(.*?)\{\{end\}\}", re.DOTALL)


def voice(mode: str, *, sees: bool = True) -> str:
    """'sees' is whether the brain gets pictures from the glasses. Only OpenAI's own does."""
    text = (_HERE / "voice.md").read_text(encoding="utf-8")
    shared, _, rest = text.partition("=== listen ===")
    listen, _, watch = rest.partition("=== watch ===")
    return _fill(f"{shared.strip()}\n\n{(watch if mode == 'watch' else listen).strip()}\n", sees)


def brain(*, sees: bool = True) -> str:
    return _fill((_HERE / "brain.md").read_text(encoding="utf-8"), sees)


def _fill(text: str, sees: bool) -> str:
    now = datetime.now().astimezone()
    offset = f"{now:%z}"
    stamp = f"{now:%A} {now.day} {now:%B %Y}, {now:%H:%M}, time zone {now.tzname()} (UTC{offset[:3]}:{offset[3:]})"
    return _CHOICE.sub(lambda found: found[1 if sees else 2], text).replace("{{now}}", stamp)
