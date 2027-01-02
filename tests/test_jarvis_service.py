"""The background service for Jarvis, next to TailCam's own."""

from __future__ import annotations

import plistlib
import subprocess
import sys

import pytest

from tailcam.service import installer, jarvis


@pytest.fixture
def machine(monkeypatch, tmp_path):
    """A home folder and a service manager that write down what they are asked."""
    asked = []

    class Machine:
        home = tmp_path
        fails: str | None = None

        def on(self, platform):
            monkeypatch.setattr(jarvis.sys, "platform", platform)
            return asked

    made = Machine()

    def run(command, **kwargs):
        asked.append(command)
        failed = made.fails is not None and made.fails in " ".join(command)
        return subprocess.CompletedProcess(command, 1 if failed else 0, "", "no" if failed else "")

    monkeypatch.setattr(installer.Path, "home", lambda: tmp_path)
    monkeypatch.setattr(installer, "run_hidden", run)
    monkeypatch.setattr(jarvis, "run_hidden", run)
    monkeypatch.setattr(jarvis.sys, "executable", "/opt/my apps/100%/python")
    for name in jarvis._KEEP:
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv("PATH", "/home/me/.local/bin:/usr/bin")
    monkeypatch.setenv("JARVIS_HOME", '/srv/50% "jarvis"')
    monkeypatch.setenv("OPENAI_API_KEY", "sk-must-not-be-written-down")
    return made


def test_linux(machine):
    asked = machine.on("linux")
    assert not jarvis.is_installed()
    ok, message = jarvis.install()
    path = machine.home / ".config/systemd/user/tailcam-jarvis.service"
    unit = path.read_text()
    assert ok and str(path) in message and jarvis.is_installed()
    assert 'ExecStart="/opt/my apps/100%%/python" -m tailcam jarvis run --background\n' in unit
    assert 'Environment="PATH=/home/me/.local/bin:/usr/bin"\n' in unit
    assert 'Environment="JARVIS_HOME=/srv/50%% \\"jarvis\\""\n' in unit
    assert "RestartPreventExitStatus=78" in unit and "sk-must" not in unit
    assert [" ".join(command[2:]) for command in asked] == [
        "daemon-reload",
        "enable tailcam-jarvis.service",
        "restart tailcam-jarvis.service",
    ]
    jarvis.uninstall()
    assert not path.exists() and asked[3][2:] == ["disable", "--now", "tailcam-jarvis.service"]


def test_linux_without_a_service_manager(machine):
    machine.on("linux")
    machine.fails = "enable"
    ok, message = jarvis.install()
    assert not ok and "systemctl --user enable" in message and "no" in message


def test_mac(machine):
    asked = machine.on("darwin")
    assert jarvis.install()[0]
    path = machine.home / "Library/LaunchAgents/com.tailcam.jarvis.plist"
    plist = plistlib.loads(path.read_bytes())
    assert plist["ProgramArguments"][1:] == ["-m", "tailcam", "jarvis", "run", "--background"]
    assert plist["KeepAlive"] == {"SuccessfulExit": False} and plist["RunAtLoad"] is True
    assert set(plist["EnvironmentVariables"]) == {"PATH", "JARVIS_HOME"}
    assert [command[1] for command in asked] == ["unload", "load"]
    assert jarvis.restart() and [command[1] for command in asked[2:]] == ["unload", "load"]
    jarvis.uninstall()
    assert not path.exists()


def test_windows(machine):
    asked = machine.on("win32")
    assert jarvis.install()[0]
    script = asked[0][-1]
    assert "-Argument '-m tailcam jarvis run --background'" in script
    assert "-TaskName 'TailCam Jarvis'" in script and "ExecutionTimeLimit" in script
    machine.fails = "schtasks"
    assert not jarvis.install()[0] and not jarvis.is_installed()


@pytest.mark.parametrize("platform", ["linux", "darwin", "win32"])
def test_an_update_of_tailcam_brings_it_along(machine, monkeypatch, platform):
    asked = machine.on(platform)
    machine.fails = "schtasks"
    assert jarvis.bring_along() == "" and not [c for c in asked if c[0] != "schtasks"]
    machine.fails = None
    jarvis.install()
    asked.clear()
    assert jarvis.bring_along() == "\nRestarted the Jarvis service"
    assert any("arvis" in " ".join(command) for command in asked)
    if platform != "win32":  # its PowerShell doesn't say
        machine.fails = "arvis"
        message = jarvis.bring_along()
        assert "tailcam jarvis restart" in message and "FAILED" not in message


def test_tailcam_says_so(machine, monkeypatch):
    """After a failed Jarvis restart TailCam's own installation still counts as a success."""
    machine.on("linux")
    assert installer.install().count("\n") == 0
    jarvis.install()
    machine.fails = "restart tailcam-jarvis"
    message = installer.install()
    assert message.startswith("Installed systemd user service") and "tailcam jarvis" in message
    assert sys.platform == "linux" and not message.startswith("FAILED")
