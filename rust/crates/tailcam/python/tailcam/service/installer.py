"""What TailCam 1.x's updater calls once the new version is on disk.

``tailcam update`` in 1.x installs the new package with pip, and only then
imports ``tailcam.service.installer`` to re-register and restart the
background service. By that point the package on disk is this one, so these
are the functions it gets. Each hands the job to the native program, which
rewrites the service to start the program directly and keeps its name.
"""

from __future__ import annotations

import subprocess
import sys
from pathlib import Path

from tailcam.__main__ import find_native

# The names 1.x registered the service under, and the ones from before the
# project was renamed, which it still looked for.
_SYSTEMD_UNITS = ("tailcam.service", "anycam.service")
_LAUNCHD_AGENTS = ("com.tailcam.plist", "com.anycam.plist")


def is_installed() -> bool:
    """Whether a TailCam (or legacy AnyCam) service is registered."""
    if sys.platform == "win32":
        return True  # as in 1.x: the task scheduler answers for itself
    if sys.platform == "darwin":
        folder = Path.home() / "Library" / "LaunchAgents"
        return any((folder / name).exists() for name in _LAUNCHD_AGENTS)
    folder = Path.home() / ".config" / "systemd" / "user"
    return any((folder / name).exists() for name in _SYSTEMD_UNITS)


def _native(command: str) -> str:
    try:
        done = subprocess.run(  # noqa: S603 - our own program, fixed arguments
            [find_native(), command], capture_output=True, text=True, check=False
        )
    except OSError as error:
        return f"Could not run tailcam {command}: {error}"
    said = (done.stdout.strip() + "\n" + done.stderr.strip()).strip()
    return said or f"tailcam {command} finished with status {done.returncode}."


def install() -> str:
    return _native("install-service")


def uninstall() -> str:
    return _native("uninstall-service")


def start() -> str:
    return _native("start")


def stop() -> str:
    return _native("stop")


def restart() -> str:
    return _native("restart")
