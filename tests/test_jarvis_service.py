"""The background service for Jarvis, next to TailCam's own."""

from __future__ import annotations

import plistlib
import subprocess
import sys
from pathlib import Path, PurePosixPath

import pytest

from tailcam import jarvis_cli
from tailcam.service import installer, jarvis

HOME = PurePosixPath('/srv/50% "jarvis"')


@pytest.fixture
def machine(monkeypatch, tmp_path):
    """A home folder and a service manager that write down what they are asked."""
    asked = []

    class Machine:
        home = tmp_path
        fails: str | None = None
        loaded = False  # what launchd says
        stopping = 0  # how often it still says so after an unload

        def on(self, platform):
            monkeypatch.setattr(jarvis.sys, "platform", platform)
            return asked

    made = Machine()

    def run(command, **kwargs):
        if command[:2] == ["launchctl", "list"]:
            made.stopping -= not made.loaded
            there = made.loaded or made.stopping >= 0
            return subprocess.CompletedProcess(command, 0 if there else 1)
        asked.append(command)
        failed = made.fails is not None and made.fails in " ".join(command)
        if command[0] == "launchctl":
            # As launchd does it: load says that it worked, whatever happened.
            made.loaded = command[1] == "load" and not failed and made.stopping <= 0
            return subprocess.CompletedProcess(command, 0, "", "")
        return subprocess.CompletedProcess(command, 1 if failed else 0, "", "no" if failed else "")

    monkeypatch.setattr(installer.Path, "home", lambda: tmp_path)
    monkeypatch.setattr(installer, "run_hidden", run)
    monkeypatch.setattr(jarvis, "run_hidden", run)
    monkeypatch.setattr(jarvis.sys, "executable", "/opt/my apps/100%/python")
    monkeypatch.setattr(jarvis.time, "sleep", lambda seconds: None)
    monkeypatch.setattr(jarvis_cli, "_missing", lambda: [])
    for name in (*jarvis._KEEP, *jarvis._KEEP_PATHS):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv("PATH", "/home/me/.local/bin:/usr/bin")
    monkeypatch.setenv("TAILCAM_CONFIG", "~/cams/../cams/config.toml")
    monkeypatch.setenv("OPENAI_API_KEY", "sk-must-not-be-written-down")
    return made


def test_linux(machine):
    asked = machine.on("linux")
    assert not jarvis.is_installed()
    ok, message = jarvis.install(HOME)
    path = machine.home / ".config/systemd/user/tailcam-jarvis.service"
    unit = path.read_text()
    assert ok and str(path) in message and jarvis.is_installed()
    assert 'ExecStart="/opt/my apps/100%%/python" -m tailcam jarvis run --background\n' in unit
    assert 'Environment="PATH=/home/me/.local/bin:/usr/bin"\n' in unit
    assert 'Environment="JARVIS_HOME=/srv/50%% \\"jarvis\\""\n' in unit
    assert "RestartPreventExitStatus=2 78" in unit and "sk-must" not in unit
    # The service starts in another folder than the window where that was typed.
    config = Path("~/cams/config.toml").expanduser().resolve()
    assert jarvis._quoted(f"TAILCAM_CONFIG={config}") in unit
    assert [" ".join(command[2:]) for command in asked] == [
        "daemon-reload",
        "enable tailcam-jarvis.service",
        "restart tailcam-jarvis.service",
    ]
    machine.fails = "disable"  # there may be no service manager at all
    jarvis.uninstall()
    assert not path.exists() and asked[3][2:] == ["disable", "--now", "tailcam-jarvis.service"]
    asked.clear()
    assert jarvis.uninstall() == "There is no Jarvis service." and not asked


def test_linux_without_a_service_manager(machine):
    machine.on("linux")
    machine.fails = "enable"
    ok, message = jarvis.install(HOME)
    assert not ok and "systemctl --user enable" in message and "no" in message


def test_mac(machine):
    asked = machine.on("darwin")
    assert jarvis.install(HOME)[0]
    path = machine.home / "Library/LaunchAgents/com.tailcam.jarvis.plist"
    plist = plistlib.loads(path.read_bytes())
    assert plist["ProgramArguments"][1:] == ["-m", "tailcam", "jarvis", "run", "--background"]
    assert plist["KeepAlive"] == {"SuccessfulExit": False} and plist["RunAtLoad"] is True
    assert set(plist["EnvironmentVariables"]) == {"PATH", "JARVIS_HOME", "TAILCAM_CONFIG"}
    assert plist["EnvironmentVariables"]["JARVIS_HOME"] == str(HOME)
    assert [command[1] for command in asked] == ["load"]
    machine.stopping = 3  # it is ending a session, and launchd refuses it until that is done
    assert jarvis.restart() and [command[1] for command in asked[1:]] == ["unload", "load"]
    assert machine.stopping <= 0
    assert jarvis.stop() and not machine.loaded
    machine.fails = "load"
    assert not jarvis.start() and not jarvis.install(HOME)[0]
    jarvis.uninstall()
    assert not path.exists()


def test_mac_when_the_old_one_does_not_end(machine, monkeypatch):
    """It would vanish a moment later, with nothing loaded in its place."""
    asked = machine.on("darwin")
    jarvis.install(HOME)
    passed = iter(range(0, 10_000, 10))
    monkeypatch.setattr(jarvis.time, "monotonic", lambda: next(passed))
    machine.stopping = 100
    assert not jarvis.restart() and "did not restart" in jarvis.bring_along()
    assert not jarvis.stop() and not jarvis.install(HOME)[0]
    assert jarvis.is_installed() and [c[1] for c in asked].count("load") == 1
    machine.stopping = 0
    assert jarvis.restart()


def test_windows(machine):
    asked = machine.on("win32")
    assert jarvis.install(Path("/Users/Ann O'Neil/jarvis"))[0]
    script = asked[0][-1]
    # A task can't be given environment variables, so the folder is on its command line.
    home = str(Path("/Users/Ann O'Neil/jarvis")).replace("'", "''")
    assert f"-Argument '-m tailcam jarvis run --background --home \"{home}\"'" in script
    assert "-TaskName 'TailCam Jarvis'" in script and "ExecutionTimeLimit" in script
    machine.fails = "schtasks"
    assert not jarvis.install(HOME)[0] and not jarvis.is_installed()


@pytest.mark.parametrize("platform", ["linux", "darwin", "win32"])
def test_an_update_of_tailcam_brings_it_along(machine, monkeypatch, platform):
    asked = machine.on(platform)
    machine.fails = "schtasks"
    assert jarvis.bring_along() == "" and not [c for c in asked if c[0] != "schtasks"]
    machine.fails = None
    jarvis.install(HOME)
    asked.clear()
    assert jarvis.bring_along() == "\nRestarted the Jarvis service"
    assert any("arvis" in " ".join(command) for command in asked)
    if platform != "win32":  # its PowerShell doesn't say
        machine.fails = "arvis"
        message = jarvis.bring_along()
        assert "tailcam jarvis restart" in message and "FAILED" not in message
    monkeypatch.setattr(jarvis_cli, "_missing", lambda: ["openai"])
    assert "tailcam jarvis install" in jarvis.bring_along()


def test_tailcam_says_so(machine, monkeypatch):
    """After a failed Jarvis restart TailCam's own installation still counts as a success."""
    machine.on("linux")
    assert installer.install().count("\n") == 0
    jarvis.install(HOME)
    machine.fails = "restart tailcam-jarvis"
    message = installer.install()
    assert message.startswith("Installed systemd user service") and "tailcam jarvis" in message
    assert sys.platform == "linux" and not message.startswith("FAILED")
