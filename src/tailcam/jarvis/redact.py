"""Keeps keys, logins and the pairing token out of logs and messages."""

from __future__ import annotations

import logging
import re
from collections.abc import Callable
from logging.handlers import RotatingFileHandler
from pathlib import Path

from tailcam.jarvis.config import ConfigError, Secrets

# OpenAI's own messages quote part of a refused key, starred out in the middle.
_KEY = re.compile(r"\bsk-[\w*.-]{6,}")
# The tokens of a login. They all start like this, being JSON inside.
_TOKEN = re.compile(r"\beyJ[\w-]{8,}(\.[\w-]+)*")
_BEARER = re.compile(r"(?i)(bearer\s+)[\w.~+/=-]{8,}")


def redact(text: str, secrets: Secrets) -> str:
    for secret in (secrets.openai_key, secrets.anthropic_key, secrets.token):
        if len(secret) >= 8:
            text = text.replace(secret, "[hidden]")
    return _BEARER.sub(r"\1[hidden]", _TOKEN.sub("[hidden]", _KEY.sub("[hidden]", text)))


class _Formatter(logging.Formatter):
    def __init__(self, secrets: Callable[[], Secrets]) -> None:
        super().__init__("%(asctime)s %(levelname)s %(name)s: %(message)s")
        self._secrets = secrets

    def format(self, record: logging.LogRecord) -> str:
        # Runs after tracebacks are added, so those are cleaned too.
        try:
            known = self._secrets()
        except ConfigError:  # this may be the very thing that is being reported
            known = Secrets()
        return redact(super().format(record), known)


def set_up_logging(path: Path, secrets: Callable[[], Secrets]) -> None:
    """Everything goes to one small file. The window stays readable."""
    path.touch(mode=0o600, exist_ok=True)
    handler = RotatingFileHandler(path, maxBytes=1_000_000, backupCount=1, encoding="utf-8")
    handler.setFormatter(_Formatter(secrets))
    logging.basicConfig(level=logging.INFO, handlers=[handler], force=True)
    # Their debug output includes request headers.
    for name in ("openai", "anthropic", "httpx2", "httpcore2", "websockets", "asyncio"):
        logging.getLogger(name).setLevel(logging.WARNING)
