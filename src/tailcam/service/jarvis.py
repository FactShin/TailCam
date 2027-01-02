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
import time
from pathlib import Path

from tailcam import jarvis_cli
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
_KEEP = ("PATH", "JARVIS_CLAUDE", "TAILCAM_URL")
# These are paths, and a service starts in another folder than that window.
_KEEP_PATHS = ("CLAUDE_CONFIG_DIR", "TAILCAM_CONFIG", "TAILCAM_CONFIG_DIR", "TAILCAM_DATA_DIR")
_SECONDS_TO_STOP = 45  # it may be ending a session and a recording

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
# 2: an older TailCam was put back, and it doesn't know this command.
RestartPreventExitStatus=2 78
TimeoutStopSec={seconds_to_stop}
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


def install(home: Path) -> tuple[bool, str]:
    """Register the service and start it. Says whether that worked, and what to tell the owner.

    'home' is the settings folder that was set up. The service is told, so that it can't end up
    with another one.
    """
    if sys.platform == "win32":
        return _install_windows(home)
    path = _path()
    path.parent.mkdir(parents=True, exist_ok=True)
    if sys.platform == "darwin":
        if path.exists() and not _unload():
            return False, "The Jarvis that was running doesn't stop. Try this again in a minute."
        path.write_bytes(_plist(home))
        if not _load():
            return False, f"launchd did not start it. The service is written to {path}."
        return True, f"Installed the Jarvis service at {path}"
    path.write_text(_unit(home), encoding="utf-8")
    for step in (
        ["systemctl", "--user", "daemon-reload"],
        ["systemctl", "--user", "enable", SYSTEMD_LABEL],
        ["systemctl", "--user", "restart", SYSTEMD_LABEL],
    ):
        ok, err = installer._run_checked(step)
        if not ok:
            return False, f"`{' '.join(step)}` failed: {err}\nThe service is written to {path}."
    return True, f"Installed the Jarvis service at {path}"


def uninstall() -> str:
    """Stop the service and remove it. Jarvis's settings stay."""
    if not is_installed():
        return "There is no Jarvis service."
    if sys.platform == "win32":
        installer._powershell(
            f"Stop-ScheduledTask -TaskName '{SCHTASK_NAME}' -ErrorAction SilentlyContinue; "
            f"Unregister-ScheduledTask -TaskName '{SCHTASK_NAME}' -Confirm:$false "
            "-ErrorAction SilentlyContinue"
        )
        if is_installed():
            return f"Windows did not remove the task '{SCHTASK_NAME}'."
    elif sys.platform == "darwin":
        _unload()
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
    """It starts again with the computer, at the next login or after an update."""
    return _control("stop")


def restart() -> bool:
    return _control("restart")


def bring_along() -> str:
    """For TailCam's installer: an update replaced the files that a running Jarvis came from, and
    may have stopped it. '' if it isn't there. A problem with it never fails TailCam's update."""
    try:
        if not is_installed():
            return ""
        if jarvis_cli._missing():
            return "\nJarvis is off: some of its packages are missing. Run: tailcam jarvis install"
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
        if what in ("stop", "restart") and not _unload():
            return False
        return what == "stop" or _load()
    return installer._run_checked(["systemctl", "--user", what, SYSTEMD_LABEL])[0]


def _unload() -> bool:
    """`launchctl stop` would leave it loaded; this is the real stop. Waits until it is gone,
    because launchd doesn't load it again before that. False if it is still there, which is after
    the time at which launchd kills it."""
    run_hidden(["launchctl", "unload", str(_path())], check=False, capture_output=True)
    until = time.monotonic() + _SECONDS_TO_STOP + 15
    while there := _loaded():
        if time.monotonic() > until:
            break
        time.sleep(0.5)
    return not there


def _load() -> bool:
    """`launchctl load` can fail and still say that it worked, so look afterwards."""
    if not _loaded():
        installer._run_checked(["launchctl", "load", str(_path())])
    return _loaded()


def _loaded() -> bool:
    look = run_hidden(["launchctl", "list", LAUNCHD_LABEL], check=False, capture_output=True)
    return getattr(look, "returncode", 1) == 0


def _path() -> Path:
    if sys.platform == "darwin":
        return installer._launchd_plist_path(LAUNCHD_LABEL)
    return installer._systemd_unit_path(SYSTEMD_LABEL)


def _environment(home: Path) -> dict[str, str]:
    kept = {name: os.environ[name] for name in _KEEP if os.environ.get(name)}
    for name in _KEEP_PATHS:
        if path := os.environ.get(name):
            kept[name] = str(Path(path).expanduser().resolve())
    return {**kept, "JARVIS_HOME": str(home)}


def _unit(home: Path) -> str:
    lines = [f"Environment={_quoted(f'{n}={value}')}" for n, value in _environment(home).items()]
    return _SYSTEMD_UNIT.format(
        exec_start=" ".join([_quoted(sys.executable), *_WORDS]),
        environment="\n".join(lines),
        seconds_to_stop=_SECONDS_TO_STOP,
    )


def _quoted(text: str) -> str:
    text = text.replace("\\", "\\\\").replace('"', '\\"').replace("%", "%%")
    return f'"{text}"'


def _plist(home: Path) -> bytes:
    return plistlib.dumps(
        {
            "Label": LAUNCHD_LABEL,
            "ProgramArguments": [sys.executable, *_WORDS],
            "RunAtLoad": True,
            "KeepAlive": {"SuccessfulExit": False},
            "ThrottleInterval": 30,
            "ExitTimeOut": _SECONDS_TO_STOP,
            "EnvironmentVariables": _environment(home),
        }
    )


def _install_windows(home: Path) -> tuple[bool, str]:
    exe = installer._ps_quote(str(installer._windows_pythonw()))
    words = installer._ps_quote(subprocess.list2cmdline([*_WORDS, "--home", str(home)]))
    installer._powershell(
        f"$a = New-ScheduledTaskAction -Execute {exe} -Argument {words}; "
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
