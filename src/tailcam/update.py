"""Self-update: check GitHub for a newer release and install it.

POSIX (Linux/macOS): pip-install the new build into the current venv in place,
then restart the background service.

Windows: a running ``tailcam.exe`` holds a lock on itself, so pip can't replace
it from within. Instead we spawn the official installer in a detached
PowerShell and exit; it stops the service, wipes/recreates the venv, and
restarts.
"""

from __future__ import annotations

import importlib.util
import re
import subprocess
import sys
import time

import httpx

from tailcam import __version__

_CACHE_TTL = 3600.0  # don't hammer GitHub from the dashboard banner
_cache: tuple[float, str | None] | None = None

# Self-update fetches the version/zip from the GitHub repo on `main`.
RAW_VERSION_URL = "https://raw.githubusercontent.com/factshin/tailcam/main/src/tailcam/__init__.py"
ZIP_URL = "https://github.com/factshin/tailcam/archive/refs/heads/main.zip"
# TAILCAM_INSTALL_NONINTERACTIVE stops the installer's pause-on-error prompt —
# this runs detached with no console, so a Read-Host would hang forever.
PS_INSTALL_CMD = (
    "$env:TAILCAM_INSTALL_NONINTERACTIVE='1'; "
    "irm https://raw.githubusercontent.com/factshin/tailcam/main/install.ps1 | iex"
)


def parse_version(v: str) -> tuple[int, ...]:
    """'0.2.4' -> (0, 2, 4); tolerant of suffixes.

    All numeric components count, so a four-part hotfix (1.8.1.1) sorts
    after 1.8.1 — truncating to three parts made such releases invisible.
    """
    m = re.search(r"\d+(?:\.\d+)*", v)
    if not m:
        return (0,)
    return tuple(int(p) for p in m.group(0).split("."))


def latest_version(timeout: float = 6.0) -> str | None:
    """Fetch the version on main, or None if GitHub is unreachable."""
    try:
        r = httpx.get(RAW_VERSION_URL, timeout=timeout, follow_redirects=True)
        r.raise_for_status()
        m = re.search(r'__version__\s*=\s*"([^"]+)"', r.text)
        return m.group(1) if m else None
    except Exception:
        return None


def update_available(use_cache: bool = True) -> tuple[str, str | None, bool]:
    """Returns (current, latest_or_None, newer_available). Result cached 1h."""
    global _cache
    now = time.monotonic()
    if use_cache and _cache and (now - _cache[0]) < _CACHE_TTL:
        latest = _cache[1]
    else:
        latest = latest_version()
        if latest is not None:  # only cache successful lookups
            _cache = (now, latest)
    newer = latest is not None and parse_version(latest) > parse_version(__version__)
    return __version__, latest, newer


def jarvis_installed() -> bool:
    """Whether the packages of the optional [jarvis] extra are in this environment.

    Both have to be there. The AI extras (training, florence2, qwen-vl) bring in
    httpx2 as well, through packages they depend on; only Jarvis needs qrcode too.
    """
    return all(importlib.util.find_spec(name) is not None for name in ("httpx2", "qrcode"))


def run_pip_upgrade() -> bool:
    """In-place upgrade of the current environment (POSIX)."""
    # With the bare address pip leaves an extra's packages at their old versions
    # without a word, even when the new TailCam needs newer ones. Naming the
    # extra makes it follow the new requirements.
    target = f"tailcam[jarvis] @ {ZIP_URL}" if jarvis_installed() else ZIP_URL
    # --no-cache-dir: the zip URL never changes, so a cached download would
    # happily reinstall the version we already have.
    proc = subprocess.run(
        [sys.executable, "-m", "pip", "install", "--no-cache-dir", "--upgrade", target]
    )
    return proc.returncode == 0


def installed_version() -> str | None:
    """The version now on disk, read by a fresh interpreter (this process still
    has the old module loaded). None if it can't be determined."""
    try:
        proc = subprocess.run(
            [sys.executable, "-c", "import tailcam; print(tailcam.__version__)"],
            capture_output=True,
            text=True,
            timeout=30,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    if proc.returncode != 0:
        return None
    out = proc.stdout.strip()
    return out or None


def spawn_windows_installer() -> None:
    """Run the official installer detached, so it can replace this process's files."""
    DETACHED_PROCESS = 0x00000008
    CREATE_NEW_PROCESS_GROUP = 0x00000200
    subprocess.Popen(  # noqa: S603 - fixed command
        ["powershell", "-NoProfile", "-Command", PS_INSTALL_CMD],
        creationflags=DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
        close_fds=True,
    )
