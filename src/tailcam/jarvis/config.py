"""Settings and secrets, kept in one folder that only this user can read.

Windows: %LOCALAPPDATA%\\jarvis-hub. Mac: ~/Library/Application Support/jarvis-hub.
Linux: ~/.local/share/jarvis-hub. JARVIS_HOME overrides all three.
"""

from __future__ import annotations

import hmac
import json
import logging
import os
import secrets
from collections.abc import Callable
from dataclasses import asdict, dataclass, fields
from pathlib import Path
from typing import Any

import platformdirs

log = logging.getLogger(__name__)

DEFAULT_OPENAI_URL = "https://api.openai.com/v1"
DEFAULT_ANTHROPIC_URL = "https://api.anthropic.com"
DEFAULT_TAILCAM_URL = "http://127.0.0.1:8088"

# Who does the careful thinking, and how the owner pays for it: a plan they are signed in to, or a key.
BRAINS = ("openai-key", "chatgpt", "claude", "claude-key")


def command(name: str) -> str:
    """How the owner runs one of these, through whatever started us."""
    return f"{os.environ.get('JARVIS_LAUNCHER', 'jarvis')} {name}".strip()


class ConfigError(Exception):
    """A settings file is wrong. The message is written for the owner."""


@dataclass(frozen=True)
class Config:
    tailcam_url: str = DEFAULT_TAILCAM_URL
    brain: str = "openai-key"
    brain_model: str = "gpt-6.3-astra"
    claude_model: str = "claude-opus-5-6"
    chatgpt_model: str = "auto"  # brain_model if the plan has it, else the first one the plan offers
    max_session_minutes: float = 15
    daily_usd: float = 5.0
    port: int = 8765
    https_port: int = 8444


@dataclass(frozen=True)
class Secrets:
    openai_key: str = ""
    token: str = ""
    anthropic_key: str = ""


def home_dir() -> Path:
    override = os.environ.get("JARVIS_HOME")
    return Path(override).expanduser() if override else Path(platformdirs.user_data_dir("jarvis-hub", appauthor=False))


def openai_url() -> str:
    """The real API, unless a test points the hub at a stand-in."""
    return os.environ.get("JARVIS_OPENAI_BASE_URL") or DEFAULT_OPENAI_URL


def anthropic_url() -> str:
    return os.environ.get("JARVIS_ANTHROPIC_BASE_URL") or DEFAULT_ANTHROPIC_URL


def tailcam_url(config: Config) -> str:
    """The address the owner gave, else the one this computer's TailCam is set to, else the usual one."""
    given = config.tailcam_url
    return (given if given != DEFAULT_TAILCAM_URL else find_tailcam()).rstrip("/")


def _tailcam_here() -> str:
    return os.environ.get("JARVIS_TAILCAM_URL") or DEFAULT_TAILCAM_URL


# The TailCam that comes with Jarvis puts its own way here. It is asked every time, because the owner may
# move TailCam to another port while the hub is running.
find_tailcam: Callable[[], str] = _tailcam_here


def new_token() -> str:
    return secrets.token_urlsafe(32)


def proof(token: str, asked: str) -> str:
    """Shows that a hub knows the token without giving the token away."""
    return hmac.new(token.encode(), f"jarvis-hub {asked}".encode(), "sha256").hexdigest()


class Store:
    """Reads the two files again whenever they change, so a new key or token
    works without restarting the hub."""

    def __init__(self, home: Path | None = None) -> None:
        self.home = home or home_dir()
        # On Windows too this keeps other users out, with a Python from the middle of 2024 or later.
        self.home.mkdir(mode=0o700, parents=True, exist_ok=True)
        if os.name == "posix":
            self.home.chmod(0o700)
        self._cache: dict[Path, tuple[tuple[int, int, int], dict[str, Any]]] = {}
        self._good: Config | None = None
        self.problem = ""  # what is wrong with config.json while the values from before are in use

    @property
    def config_path(self) -> Path:
        return self.home / "config.json"

    @property
    def secrets_path(self) -> Path:
        return self.home / "secrets.json"

    @property
    def chatgpt_path(self) -> Path:
        return self.home / "chatgpt.json"

    @property
    def db_path(self) -> Path:
        return self.home / "jarvis.db"

    @property
    def log_path(self) -> Path:
        return self.home / "hub.log"

    @property
    def config(self) -> Config:
        try:
            self._good = _checked_config(self._read(self.config_path, strict=True), self.config_path)
            self.problem = ""
        except ConfigError as exc:
            if self._good is None:
                raise
            problem = f"Jarvis goes on as before until this is fixed: {exc}"
            if problem != self.problem:
                log.warning("%s", problem)
            self.problem = problem
        return self._good

    @property
    def secrets(self) -> Secrets:
        raw = self._read(self.secrets_path)
        return Secrets(**{field.name: str(raw.get(field.name) or "") for field in fields(Secrets)})

    @property
    def chatgpt(self) -> dict[str, Any]:
        """The ChatGPT login, as chatgpt_login keeps it. Empty before the first one."""
        return dict(self._read(self.chatgpt_path))

    def save_config(self, **changes: Any) -> None:
        self._write(self.config_path, {**asdict(self.config), **changes})

    def save_secrets(self, **changes: str) -> None:
        self._write(self.secrets_path, {**asdict(self.secrets), **changes})

    def save_chatgpt(self, account: dict[str, Any]) -> None:
        self._write(self.chatgpt_path, account)

    def _read(self, path: Path, *, strict: bool = False) -> dict[str, Any]:
        try:
            now = path.stat()
        except FileNotFoundError:
            return {}
        # Windows' clock moves in steps of 15 ms, so the time alone misses the second of two quick
        # changes. Every save makes a new file, and that has another number.
        stamp = (now.st_mtime_ns, now.st_ino, now.st_size)
        cached = self._cache.get(path)
        if cached and cached[0] == stamp:
            return cached[1]
        try:
            # utf-8-sig: Notepad and PowerShell may put a byte order mark first.
            data = json.loads(path.read_text(encoding="utf-8-sig"))
            if not isinstance(data, dict):
                raise ValueError("it should hold one JSON object")
        except ValueError as exc:
            if cached and not strict:  # a half-finished edit must not break a hub that is running
                return cached[1]
            fix = f"Fix it, or delete it and run: {command('setup')}"
            raise ConfigError(f"{path} can't be read ({exc}). {fix}") from exc
        self._cache[path] = (stamp, data)
        return data

    def _write(self, path: Path, data: dict[str, Any]) -> None:
        temp = path.with_suffix(".tmp")
        temp.unlink(missing_ok=True)
        # Created private from the first byte, never readable and then locked down.
        handle = os.open(temp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(handle, "w", encoding="utf-8") as file:
            json.dump(data, file, indent=2)
        os.replace(temp, path)
        self._cache.pop(path, None)


def _checked_config(raw: dict[str, Any], path: Path) -> Config:
    known = {field.name: field for field in fields(Config)}
    values: dict[str, Any] = {}
    for name, value in raw.items():
        if name not in known:
            continue
        default = known[name].default
        if isinstance(default, str):
            good = isinstance(value, str) and bool(value.strip()) and (name != "brain" or value in BRAINS)
        else:
            good = isinstance(value, (int, float)) and not isinstance(value, bool) and value > 0
        if good and isinstance(default, int) and name.endswith("port"):
            good = isinstance(value, int) and value < 65536
        if not good:
            raise ConfigError(f'"{name}" in {path} is not usable: {value!r}. The normal value is {default!r}.')
        values[name] = value
    return Config(**values)
