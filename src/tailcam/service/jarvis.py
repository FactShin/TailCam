"""The background service for Jarvis, the optional voice assistant (`tailcam jarvis`).

It is a service of its own, next to TailCam's: a fault in Jarvis can't touch the cameras, and
`tailcam restart` doesn't cut off a conversation. Like TailCam's, it belongs to the user and
needs no root:
- Linux: systemd user unit at ~/.config/systemd/user/tailcam-jarvis.service
- macOS: launchd agent at ~/Library/LaunchAgents/com.tailcam.jarvis.plist
- Windows: logon task "TailCam Jarvis"
"""

from __future__ import annotations

import os
import plistlib
import subprocess
import sys
from pathlib import Path

from tailcam.logging_setup import get_logger
from tailcam.proc import run as run_hidden
from tailcam.service import installer

log = get_logger(__name__)

SYSTEMD_LABEL = "tailcam-jarvis.service"
LAUNCHD_LABEL = "com.tailcam.jarvis"
SCHTASK_NAME = "TailCam Jarvis"
NOT_INSTALLED = "Jarvis isn't set up to run in the background. Run: tailcam jarvis install-service"

_WORDS = ["-m", "tailcam", "jarvis", "run", "--background"]
# A service doesn't get the environment of the window it was installed from. PATH is for the
# `tailscale` and `claude` programs. None of these holds a secret.
_KEEP = (
    "PATH",
    "JARVIS_HOME",
    "JARVIS_CLAUDE",
    "CLAUDE_CONFIG_DIR",
    "TAILCAM_CONFIG",
    "TAILCAM_CONFIG_DIR",
    "TAILCAM_DATA_DIR",
    "TAILCAM_URL",
)

_SYSTEMD_UNIT = """[Unit]
Description=Jarvis voice assistant for TailCam
After=tailcam.service
# It keeps trying: whatever is in the way may be gone in an hour.
StartLimitIntervalSec=0

[Service]
Type=simple
ExecStart={exec_start}
Restart=on-failure
RestartSec=30
# 78: the settings file is broken or packages are missing. Somebody has to fix that first.
RestartPreventExitStatus=78
TimeoutStopSec=45
UMask=0077
{environment}

[Install]
WantedBy=default.target
"""


def is_installed() -> bool:
    if sys.platform == "win32":
        query = run_hidden(
            ["schtasks", "/Query", "/TN", SCHTASK_NAME], check=False, capture_output=True
        )
        return getattr(query, "returncode", 1) == 0
    return _path().exists()


def install() -> tuple[bool, str]:
    """Register the service and start it. Says whether that worked, and what to tell the owner."""
    if sys.platform == "win32":
        return _install_windows()
    path = _path()
    path.parent.mkdir(parents=True, exist_ok=True)
    if sys.platform == "darwin":
        path.write_bytes(_plist())
        run_hidden(["launchctl", "unload", str(path)], check=False, capture_output=True)
        steps = [["launchctl", "load", str(path)]]
    else:
        path.write_text(_unit(), encoding="utf-8")
        steps = [
            ["systemctl", "--user", "daemon-reload"],
            ["systemctl", "--user", "enable", SYSTEMD_LABEL],
            ["systemctl", "--user", "restart", SYSTEMD_LABEL],
        ]
    for step in steps:
        ok, err = installer._run_checked(step)
        if not ok:
            return False, f"`{' '.join(step)}` failed: {err}\nThe service is written to {path}."
    return True, f"Installed the Jarvis service at {path}"


def uninstall() -> str:
    """Stop the service and remove it. Jarvis's settings stay."""
    if sys.platform == "win32":
        installer._powershell(
            f"Stop-ScheduledTask -TaskName '{SCHTASK_NAME}' -ErrorAction SilentlyContinue; "
            f"Unregister-ScheduledTask -TaskName '{SCHTASK_NAME}' -Confirm:$false "
            "-ErrorAction SilentlyContinue"
        )
    elif sys.platform == "darwin":
        run_hidden(["launchctl", "unload", str(_path())], check=False, capture_output=True)
        _path().unlink(missing_ok=True)
    else:
        run_hidden(
            ["systemctl", "--user", "disable", "--now", SYSTEMD_LABEL],
            check=False,
            capture_output=True,
        )
        _path().unlink(missing_ok=True)
        run_hidden(["systemctl", "--user", "daemon-reload"], check=False, capture_output=True)
    return "Removed the Jarvis service."


def start() -> bool:
    return _control("start")


def stop() -> bool:
    """It starts again with the computer, or at the next login."""
    return _control("stop")


def restart() -> bool:
    return _control("restart")


def bring_along() -> str:
    """For TailCam's installer: an update replaced the files that a running Jarvis came from, and
    may have stopped it. '' if it isn't there. A problem with it never fails TailCam's update."""
    try:
        if not is_installed():
            return ""
        if restart():
            return "\nRestarted the Jarvis service"
    except (OSError, subprocess.SubprocessError) as exc:
        log.warning("could not restart the Jarvis service: %s", exc)
    return "\nThe Jarvis service did not restart. Run: tailcam jarvis restart"


def _control(what: str) -> bool:
    if sys.platform == "win32":
        name = f"-TaskName '{SCHTASK_NAME}' -ErrorAction SilentlyContinue"
        if what in ("stop", "restart"):
            installer._powershell(f"Stop-ScheduledTask {name}")
        if what in ("start", "restart"):
            installer._powershell(f"Start-ScheduledTask {name}")
        return True
    if sys.platform == "darwin":
        path = str(_path())
        if what in ("stop", "restart"):
            # `launchctl stop` would leave it loaded; unload is the real stop.
            run_hidden(["launchctl", "unload", path], check=False, capture_output=True)
        return what == "stop" or installer._run_checked(["launchctl", "load", path])[0]
    return installer._run_checked(["systemctl", "--user", what, SYSTEMD_LABEL])[0]


def _path() -> Path:
    if sys.platform == "darwin":
        return installer._launchd_plist_path(LAUNCHD_LABEL)
    return installer._systemd_unit_path(SYSTEMD_LABEL)


def _environment() -> dict[str, str]:
    return {name: os.environ[name] for name in _KEEP if os.environ.get(name)}


def _unit() -> str:
    lines = [f"Environment={_quoted(f'{name}={value}')}" for name, value in _environment().items()]
    command = " ".join([_quoted(sys.executable).replace("$", "$$"), *_WORDS])
    return _SYSTEMD_UNIT.format(exec_start=command, environment="\n".join(lines))


def _quoted(text: str) -> str:
    text = text.replace("\\", "\\\\").replace('"', '\\"').replace("%", "%%")
    return f'"{text}"'


def _plist() -> bytes:
    return plistlib.dumps(
        {
            "Label": LAUNCHD_LABEL,
            "ProgramArguments": [sys.executable, *_WORDS],
            "RunAtLoad": True,
            "KeepAlive": {"SuccessfulExit": False},
            "ThrottleInterval": 30,
            "EnvironmentVariables": _environment(),
        }
    )


def _install_windows() -> tuple[bool, str]:
    exe = installer._ps_quote(str(installer._windows_pythonw()))
    installer._powershell(
        f"$a = New-ScheduledTaskAction -Execute {exe} -Argument '{' '.join(_WORDS)}'; "
        '$u = "$env:USERDOMAIN\\$env:USERNAME"; '
        "$t = New-ScheduledTaskTrigger -AtLogOn -User $u; "
        "$p = New-ScheduledTaskPrincipal -UserId $u -LogonType Interactive; "
        "$s = New-ScheduledTaskSettingsSet -StartWhenAvailable -AllowStartIfOnBatteries "
        "-DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero) "
        "-RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1); "
        f"Stop-ScheduledTask -TaskName '{SCHTASK_NAME}' -ErrorAction SilentlyContinue; "
        f"Register-ScheduledTask -TaskName '{SCHTASK_NAME}' -Action $a -Trigger $t "
        "-Principal $p -Settings $s -Force | Out-Null; "
        f"Start-ScheduledTask -TaskName '{SCHTASK_NAME}'"
    )
    if not is_installed():
        return False, f"Windows did not take the task '{SCHTASK_NAME}'."
    return True, f"Installed the Windows logon task '{SCHTASK_NAME}'"
