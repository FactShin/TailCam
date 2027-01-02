"""Finds the tailscale program and puts the hub on the owner's tailnet.

Only ever 'tailscale serve' (tailnet only), never Funnel (the whole internet).
"""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import sys
from dataclasses import dataclass
from typing import Any
from urllib.parse import urlsplit

# The Windows and Mac installers don't always put it on PATH.
_KNOWN = (
    r"C:\Program Files\Tailscale\tailscale.exe",
    r"C:\Program Files (x86)\Tailscale\tailscale.exe",
    "/opt/homebrew/bin/tailscale",
    "/usr/local/bin/tailscale",
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    "/usr/bin/tailscale",
    "/usr/sbin/tailscale",
)
# No console window flashing up on Windows.
NO_WINDOW = getattr(subprocess, "CREATE_NO_WINDOW", 0) if sys.platform == "win32" else 0


NOT_SHARED = "Jarvis isn't on your tailnet yet."


@dataclass(frozen=True)
class Link:
    """The hub's address on the tailnet, or why there is none."""

    url: str = ""
    problem: str = ""
    fix: str = ""

    @property
    def ok(self) -> bool:
        return bool(self.url)


class Tailscale:
    def __init__(self, port: int, https_port: int, binary: str | None = None) -> None:
        self._port = port
        self._https_port = https_port
        self._binary = binary or shutil.which("tailscale") or next((p for p in _KNOWN if os.path.isfile(p)), None)

    def link(self, *, set_up: bool) -> Link:
        """The hub's https address. With set_up, turn it on if the port is free."""
        if self._binary is None:
            return Link(
                problem="Tailscale isn't installed on this computer, so a phone can't reach Jarvis.",
                fix="Install it from https://tailscale.com/download and sign in with the account your phone uses.",
            )
        status = self._json("status", "--json")
        if status.get("BackendState") != "Running":
            return Link(problem="Tailscale isn't connected.", fix="Open Tailscale on this computer and sign in.")
        name = str((status.get("Self") or {}).get("DNSName") or "").rstrip(".")
        if not name:
            return Link(
                problem="Tailscale gave this computer no name.",
                fix="Turn on MagicDNS at https://login.tailscale.com/admin/dns.",
            )
        url = f"https://{name}:{self._https_port}"

        state, target = self._port_state(name)
        if state == "public":
            return Link(
                problem=f"Port {self._https_port} is open to the whole internet through Tailscale Funnel.",
                fix=f"Turn that off: tailscale funnel --https={self._https_port} off",
            )
        if state == "taken":
            return Link(
                problem=f"Tailscale port {self._https_port} already belongs to something else ({target}).",
                fix='Set "https_port" to another number, such as 8445, in the hub\'s config.json.',
            )
        if state == "ours":
            return Link(url=url)
        if not set_up:
            return Link(problem=NOT_SHARED, fix="Start Jarvis; it does this by itself.")

        said = self._run("serve", "--bg", f"--https={self._https_port}", f"http://127.0.0.1:{self._port}")
        if self._port_state(name)[0] == "ours":
            return Link(url=url)
        return Link(problem="Tailscale would not share Jarvis with your phone.", fix=_serve_fix(said))

    def stop_sharing(self) -> None:
        """Takes the hub off the tailnet again. Left there while the hub is off, the address would lead to
        whatever else on this computer takes the hub's port, and phones would hand it their token."""
        if self._binary is None:
            return
        name = str((self._json("status", "--json").get("Self") or {}).get("DNSName") or "").rstrip(".")
        if name and self._port_state(name)[0] == "ours":
            self._run("serve", f"--https={self._https_port}", "off")

    def _port_state(self, name: str) -> tuple[str, str]:
        """'free', 'ours', 'taken' or 'public', and what is there now."""
        config = self._json("serve", "status", "--json")
        key = f"{name}:{self._https_port}"
        if (config.get("AllowFunnel") or {}).get(key):
            return "public", ""
        site = (config.get("Web") or {}).get(key)
        if site is None:
            tcp = (config.get("TCP") or {}).get(str(self._https_port))
            return ("taken", "a TCP forward") if tcp else ("free", "")
        handlers = site.get("Handlers") or {}
        target = str((handlers.get("/") or {}).get("Proxy") or "")
        if len(handlers) == 1 and target:
            parts = urlsplit(target if "://" in target else f"http://{target}")
            if parts.hostname in ("127.0.0.1", "localhost") and parts.port == self._port:
                return "ours", target
        return "taken", target or "a file share"

    def _json(self, *args: str) -> dict[str, Any]:
        try:
            data = json.loads(self._run(*args, errors=False) or "{}")
        except ValueError:
            return {}
        return data if isinstance(data, dict) else {}

    def _run(self, *args: str, errors: bool = True) -> str:
        """What the program printed, with its error text only if asked for."""
        assert self._binary is not None
        try:
            done = subprocess.run(  # noqa: S603 - fixed program, fixed arguments
                [self._binary, *args],
                stdin=subprocess.DEVNULL,
                capture_output=True,
                timeout=15,
                check=False,
                creationflags=NO_WINDOW,
            )
            out, err = done.stdout, done.stderr
        except subprocess.TimeoutExpired as exc:
            # 'serve' prints a link and waits when Serve is off for the tailnet; that text is the fix.
            out, err = exc.stdout or b"", exc.stderr or b""
        except OSError as exc:
            out, err = b"", str(exc).encode()
        return (out + (b"\n" + err if errors else b"")).decode("utf-8", "replace").strip()


def _serve_fix(said: str) -> str:
    link = re.search(r"https://login\.tailscale\.com/\S+", said)
    if link:
        return f"Open {link.group(0)} once and allow it."
    if "denied" in said.lower() or "operator" in said.lower():
        return "Run once: sudo tailscale set --operator=$USER"
    return f"Tailscale said: {said[:300] or 'nothing'}"
