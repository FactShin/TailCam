"""The brain on the owner's own Claude plan, through the Claude Code program.

Anthropic doesn't let other programs ask for a Claude login or hold one. So Jarvis never
sees it: the owner signs in to Anthropic's own program, and the hub runs that program,
unchanged, and talks to it. It gets Jarvis's tools and web search, and nothing else on
this computer: no files, no commands, none of the owner's other Claude Code settings.
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import shutil
import tempfile
from collections.abc import Callable, Mapping
from contextlib import suppress
from pathlib import Path
from typing import Any

from tailcam.jarvis.brains import BrainError, Host, Transcript, question
from tailcam.jarvis.config import command
from tailcam.jarvis.door import ToolDoor
from tailcam.jarvis.tailscale import NO_WINDOW

log = logging.getLogger(__name__)

_LOGIN = command("login claude")
NO_PROGRAM = (
    "Claude Code isn't installed on this computer, and the Claude login works through it. "
    f"Get it at https://claude.com/claude-code, then run '{_LOGIN}'."
)
SIGNED_OUT = f"Claude Code isn't signed in on this computer. Run '{_LOGIN}'."
# These would make it use a key, a cloud provider or another session instead of the login.
_KEEP = {"CLAUDE_CONFIG_DIR", "CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CODE_GIT_BASH_PATH"}
_SERVER = "jarvis"
_TOOLS = {
    "mcpServers": {
        _SERVER: {
            "type": "http",
            "url": "${JARVIS_TOOLS_URL}",
            "headers": {"Authorization": "Bearer ${JARVIS_TOOLS_PASSWORD}"},
        }
    }
}


def program() -> str:
    """'' if it isn't installed. JARVIS_CLAUDE points at a copy that isn't on the path."""
    if chosen := os.environ.get("JARVIS_CLAUDE"):
        return chosen
    # Where Anthropic's installer puts it. A window that was open at the time doesn't know yet.
    usual = Path.home() / ".local" / "bin" / ("claude.exe" if os.name == "nt" else "claude")
    return shutil.which("claude") or (str(usual) if usual.is_file() else "")


def environment() -> dict[str, str]:
    """This computer's, without anything that would get in the way of the login."""
    return {
        name: value
        for name, value in os.environ.items()
        if name.upper() in _KEEP or not name.upper().startswith(("ANTHROPIC", "CLAUDE"))
    }


async def sign_in_status() -> dict[str, Any]:
    """What Claude Code says about its login. Raises BrainError if it can't be asked."""
    claude = program()
    if not claude:
        raise BrainError(NO_PROGRAM)
    try:
        process = await asyncio.create_subprocess_exec(
            claude,
            "auth",
            "status",
            env=environment(),
            stdin=asyncio.subprocess.DEVNULL,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.DEVNULL,
            creationflags=NO_WINDOW,
        )
    except OSError as exc:
        raise BrainError(f"Claude Code could not be started: {exc}") from exc
    try:
        output, _ = await asyncio.wait_for(process.communicate(), 20)
        said = json.loads(output)
    except asyncio.TimeoutError:
        process.kill()
        raise BrainError("Claude Code did not say whether it is signed in.") from None
    except ValueError:
        raise BrainError("This Claude Code is too old for Jarvis. Run: claude update") from None
    return said if isinstance(said, dict) else {}


async def check_login() -> str:
    """'' or one plain sentence."""
    try:
        said = await sign_in_status()
    except BrainError as exc:
        return str(exc)
    if not said.get("loggedIn"):
        return SIGNED_OUT
    if said.get("authMethod") in ("api_key", "api_key_helper", "third_party"):
        return f"Claude Code is set up with a key, not with a Claude plan. Run '{_LOGIN}' to sign in with your plan."
    return ""


class ClaudeLoginBrain:
    """One Claude Code per session. It starts with the session, because starting takes a second or two,
    and it remembers the earlier questions by itself."""

    def __init__(self, *, instructions: str, door: ToolDoor, tools_url: str, clean: Callable[[str], str]) -> None:
        self._instructions = instructions
        self._door = door
        self._tools_url = tools_url
        self._clean = clean
        self._host: Host
        self._password = ""
        self._folder: Path | None = None
        self._process: asyncio.subprocess.Process | None = None
        self._told = 0  # how much of the transcript this process has had
        self._turn = asyncio.Lock()
        self._warming: asyncio.Task[None] | None = None

    def open(self, host: Host) -> None:
        self._host = host
        self._password = self._door.open(host)
        self._warming = asyncio.create_task(self._warm_up())

    async def _warm_up(self) -> None:
        try:
            async with self._turn:
                await self._ready()
        except BrainError as exc:
            log.warning("Claude Code is not ready: %s", exc)  # the first question will say so out loud

    async def answer(self, said: Transcript) -> str:
        async with self._turn:
            try:
                process = await self._ready()
                words, more = said.since(self._told), self._told > 0
                self._told = said.mark()
                return await self._ask(process, question(words, more=more))
            except BaseException:
                # Stopped halfway, it could give this answer to the next question. A new one starts clean.
                await self._stop()
                raise

    async def _ready(self) -> asyncio.subprocess.Process:
        if self._process is not None and self._process.returncode is None:
            return self._process
        await self._stop()
        claude = program()
        if not claude:
            raise BrainError(NO_PROGRAM)
        # A folder of its own, so that it doesn't look at anything of the owner's.
        folder = self._folder = Path(tempfile.mkdtemp(prefix="jarvis-claude-"))
        (folder / "instructions.md").write_text(self._instructions, encoding="utf-8")
        (folder / "tools.json").write_text(json.dumps(_TOOLS), encoding="utf-8")
        try:
            with (folder / "errors.txt").open("wb") as errors:
                self._process = await asyncio.create_subprocess_exec(
                    claude,
                    *("-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose"),
                    *("--system-prompt-file", "instructions.md", "--effort", "low"),
                    # Only these tools, and nothing from the owner's own settings.
                    *("--restricted", "--strict-mcp-config", "--mcp-config", "tools.json"),
                    *("--tools", "WebSearch", "--allowedTools", f"WebSearch,mcp__{_SERVER}"),
                    *("--permission-prompts", "none", "--disable-slash-commands", "--no-session-persistence"),
                    cwd=folder,
                    env={
                        **environment(),
                        "JARVIS_TOOLS_URL": self._tools_url,
                        "JARVIS_TOOLS_PASSWORD": self._password,
                    },
                    stdin=asyncio.subprocess.PIPE,
                    stdout=asyncio.subprocess.PIPE,
                    stderr=errors,
                    creationflags=NO_WINDOW,
                    limit=64 * 1024 * 1024,  # a line can hold a whole camera picture
                )
        except OSError as exc:
            raise BrainError(f"Claude Code could not be started: {exc}") from exc
        self._told = 0
        return self._process

    async def _ask(self, process: asyncio.subprocess.Process, text: str) -> str:
        assert process.stdin is not None and process.stdout is not None
        message = {"type": "user", "message": {"role": "user", "content": text}}
        with suppress(ConnectionError):  # it has already gone, and what it left behind says why
            process.stdin.write(json.dumps(message).encode() + b"\n")
            await process.stdin.drain()
        while line := await process.stdout.readline():
            try:
                event = json.loads(line)
            except ValueError:
                continue
            if event.get("type") == "assistant":
                self._note_searches(event)
            elif event.get("type") == "result":
                return self._result(event)
        raise BrainError(self._why_it_stopped())

    def _note_searches(self, event: Mapping[str, Any]) -> None:
        content = (event.get("message") or {}).get("content")
        for block in content if isinstance(content, list) else ():
            if block.get("type") == "tool_use" and block.get("name") == "WebSearch":
                self._host.note("tool", "Searching the web")

    def _result(self, event: Mapping[str, Any]) -> str:
        words = str(event.get("result") or "").strip()
        if event.get("is_error") or event.get("subtype") != "success":
            log.warning("Claude Code reported %s: %s", event.get("subtype"), self._clean(words))
            raise BrainError(self._explain(words))
        if not words:
            raise BrainError("Claude came back without an answer.")
        return words

    def _explain(self, words: str) -> str:
        said = words.lower()
        if "not logged in" in said or "/login" in said:
            return SIGNED_OUT
        # Reaching the plan's limit comes this way too, in Claude Code's own words with the time it ends.
        return f"Claude said: {self._clean(words)[:300]}" if words else "Claude could not finish that."

    def _why_it_stopped(self) -> str:
        words = ""
        if self._folder is not None:
            with suppress(OSError):
                words = (self._folder / "errors.txt").read_text(encoding="utf-8", errors="replace").strip()
        log.warning("Claude Code stopped by itself: %s", self._clean(words)[:1000])
        if "unknown option" in words:
            return "This Claude Code is too old for Jarvis. Run: claude update"
        return self._explain(words) if words else "Claude Code stopped unexpectedly."

    async def close(self) -> None:
        self._door.shut(self._password)
        if self._warming is not None:
            self._warming.cancel()
            await asyncio.wait({self._warming})
        async with self._turn:  # an answer that was called off may still be putting it away
            await self._stop()

    async def _stop(self) -> None:
        process, self._process = self._process, None
        if process is not None and process.returncode is None:
            # It leaves by itself when nobody can ask it anything more.
            assert process.stdin is not None
            process.stdin.close()
            try:
                await asyncio.wait_for(process.wait(), 1)
            except asyncio.TimeoutError:
                process.kill()
                await process.wait()
        folder, self._folder = self._folder, None
        if folder is not None:
            shutil.rmtree(folder, ignore_errors=True)
