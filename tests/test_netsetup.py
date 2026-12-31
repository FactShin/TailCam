"""Opening the firewall for Apple Home and Home Assistant, with every firewall
command replaced. The one test that changes a real firewall runs only on a
throwaway GitHub Windows machine."""

from __future__ import annotations

import base64
import json
import os
import re
import shutil
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer

import pytest
from typer.testing import CliRunner

from tailcam import netsetup, paths
from tailcam.cli import app
from tailcam.config import AppConfig

runner = CliRunner()
HOMEKIT = netsetup.Port("tcp", 51826, "Apple Home")
FEED = netsetup.Port("tcp", 8089, "Home Assistant video")
MDNS = netsetup.Port("udp", 5353, "being found")
ALL = [HOMEKIT, FEED, MDNS]


@pytest.fixture(autouse=True)
def plain_computer(monkeypatch, isolated_env):
    monkeypatch.delenv("TAILCAM_HOMEKIT", raising=False)
    monkeypatch.delenv("TAILCAM_INSTALL_NONINTERACTIVE", raising=False)
    monkeypatch.setattr(netsetup, "in_container", lambda: False)


@pytest.fixture
def firewall(monkeypatch, tmp_path):
    """A pretend Linux computer: records commands, answers questions."""
    class Fake:
        root = True
        sudo_password = False
        anyone_may_ask = True
        firewalld: dict[str, str] | None = None
        fail = ""

        def __init__(self) -> None:
            self.commands: list[str] = []

        def ufw(self, on: bool) -> None:
            conf.write_text(f"# ufw\nENABLED={'yes' if on else 'no'}\nLOGLEVEL=low\n")

        def output(self, cmd):
            if cmd == ["sudo", "-n", "true"]:
                return None if self.sudo_password else ""
            if cmd[0] == "systemctl":
                assert cmd[1:] == ["is-active", "--quiet", "firewalld"]
                return None if self.firewalld is None else ""
            rest = cmd[2:] if cmd[:2] == ["sudo", "-n"] else cmd
            if rest[0] == "firewall-cmd" and "rich-rule" not in " ".join(rest):
                assert self.firewalld is not None
                allowed = self.root or cmd[0] == "sudo" or self.anyone_may_ask
                return self.firewalld.get(rest[-1], "") if allowed else None
            self.commands.append(" ".join(cmd))
            return None if self.fail and self.fail in " ".join(cmd) else ""

    fake = Fake()
    conf = tmp_path / "ufw.conf"
    monkeypatch.setattr(netsetup, "_UFW_CONF", conf)
    monkeypatch.setattr(netsetup, "_output", fake.output)
    monkeypatch.setattr(os, "geteuid", lambda: 0 if fake.root else 1000, raising=False)
    monkeypatch.setattr(shutil, "which", lambda name, *a, **k: f"/usr/bin/{name}")
    monkeypatch.setattr(subprocess, "run", lambda *a, **k: pytest.fail(f"real command: {a}"))
    return fake


def test_only_what_is_used_is_opened():
    config = AppConfig()
    assert netsetup.needed_ports(config) == ALL
    config.homekit.port, config.homeassistant.feed_port = 51900, 8099
    assert [p.key for p in netsetup.needed_ports(config)] == ["tcp/51900", "tcp/8099", "udp/5353"]
    config.homekit.enabled = False
    assert [p.number for p in netsetup.needed_ports(config)] == [8099, 5353]
    config.homeassistant.discover = False
    assert netsetup.needed_ports(config) == []
    # An approved connection keeps working after the search was turned off.
    (paths.config_dir() / "homeassistant.json").write_text("{}")
    assert [p.number for p in netsetup.needed_ports(config)] == [8099, 5353]
    config.node.roles = ["storage"]
    assert netsetup.needed_ports(config) == []


def test_homekit_kept_off_needs_no_port(monkeypatch):
    monkeypatch.setenv("TAILCAM_HOMEKIT", "0")
    assert HOMEKIT not in netsetup.needed_ports(AppConfig())


def test_no_firewall_means_nothing_to_do(firewall):
    for on in (None, False):
        if on is not None:
            firewall.ufw(on)
        assert netsetup._linux_check(ALL) == netsetup.Status()
        assert netsetup._linux_change(ALL, ask=True)
    assert firewall.commands == []


def test_ufw_opens_for_the_local_network_only_and_only_once(firewall):
    firewall.ufw(True)
    assert netsetup._linux_check(ALL).closed == ALL
    before = os.umask(0)
    try:
        assert netsetup._linux_change(ALL, ask=False)
    finally:
        os.umask(before)
    # Commands run as root come from this file, so nobody else may write it.
    if os.name == "posix":
        assert (paths.config_dir() / "firewall.json").stat().st_mode & 0o777 == 0o600
    assert len(firewall.commands) == 9
    assert (
        "ufw allow proto tcp from 192.168.0.0/16 to any port 51826 comment TailCam"
        in firewall.commands
    )
    assert all(" from 1" in c and " from any" not in c for c in firewall.commands)
    assert netsetup._linux_check(ALL) == netsetup.Status("ufw")
    firewall.commands.clear()
    assert netsetup._linux_change(ALL, ask=False)
    assert firewall.commands == []


def test_a_changed_port_closes_the_old_one_and_remove_undoes_everything(firewall):
    firewall.ufw(True)
    netsetup._linux_change(ALL, ask=False)
    firewall.commands.clear()
    moved = netsetup.Port("tcp", 51900, "Apple Home")
    assert netsetup._linux_check([moved, FEED, MDNS]).closed == [moved]
    assert netsetup._linux_change([moved, FEED, MDNS], ask=False)
    deleted = [c for c in firewall.commands if "delete" in c]
    assert len(deleted) == 3 and all(c.endswith("port 51826") for c in deleted)
    firewall.commands.clear()
    # The rules stay in ufw's files while it is off, so they are still removed.
    firewall.ufw(False)
    assert netsetup._linux_change([], ask=False)
    assert len(firewall.commands) == 9
    assert all(c.startswith("ufw delete allow") for c in firewall.commands)
    assert not (paths.config_dir() / "firewall.json").exists()
    firewall.commands.clear()
    assert netsetup._linux_change([], ask=False) and firewall.commands == []


def test_unattended_never_asks_for_the_sudo_password(firewall):
    firewall.ufw(True)
    firewall.root, firewall.sudo_password = False, True
    assert not netsetup._linux_change(ALL, ask=False)  # subprocess.run would fail the test
    assert firewall.commands == []
    assert netsetup._linux_check(ALL).closed == ALL
    firewall.sudo_password = False
    assert netsetup._linux_change(ALL, ask=False)
    assert all(c.startswith("sudo -n ufw allow") for c in firewall.commands)


def test_a_failed_command_is_not_remembered_as_open(firewall):
    firewall.ufw(True)
    firewall.fail = "port 8089"
    assert not netsetup._linux_change(ALL, ask=False)
    assert netsetup._linux_check(ALL).closed == ALL


def test_firewalld_rules_apply_now_and_after_a_restart(firewall):
    firewall.firewalld = {"--get-default-zone": "home"}
    assert netsetup._linux_change([HOMEKIT], ask=False)
    now, later = firewall.commands
    assert now.startswith("firewall-cmd --zone=home --add-rich-rule")
    assert "--permanent" in later and "--permanent" not in now
    assert now.count("source address=") == 3 and "0.0.0.0/0" not in now
    firewall.commands.clear()
    assert netsetup._linux_change([], ask=False)
    assert all("--zone=home" in c and "--remove-rich-rule" in c for c in firewall.commands)


def test_firewalld_that_a_normal_user_may_not_ask_is_not_taken_for_off(firewall):
    firewall.root, firewall.anyone_may_ask = False, False
    firewall.firewalld = {"--get-default-zone": "public"}
    assert netsetup._linux_check([HOMEKIT]) == netsetup.Status("firewalld", [HOMEKIT])
    assert netsetup._linux_change([HOMEKIT], ask=False)
    assert all(c.startswith("sudo -n firewall-cmd --zone=public") for c in firewall.commands)
    assert netsetup._linux_check([HOMEKIT]).closed == []


def test_firewalld_zone_that_is_already_open_is_left_alone(firewall):
    # Fedora Workstation lets in everything above 1024 and mDNS.
    firewall.firewalld = {
        "--get-default-zone": "FedoraWorkstation",
        "--list-ports": "1025-65535/udp 1025-65535/tcp", "--list-services": "dhcpv6-client mdns",
    }
    assert netsetup._linux_check(ALL) == netsetup.Status("firewalld")
    assert netsetup._linux_change(ALL, ask=False) and firewall.commands == []


# -- Windows: the exact commands, checked without Windows ----------------------
def test_uninstaller_without_a_password_gets_commands_that_need_no_tailcam(firewall):
    assert netsetup.hand_over() == []
    firewall.ufw(True)
    netsetup._linux_change([HOMEKIT], ask=False)
    firewall.root, firewall.sudo_password = False, True
    assert not netsetup._linux_change([], ask=False)
    assert netsetup.hand_over() == [
        f"sudo ufw delete allow proto tcp from {net} to any port 51826"
        for net in netsetup.LOCAL_NETWORKS
    ]
    # A later install must not take them for open.
    assert netsetup._linux_check([HOMEKIT]).closed == [HOMEKIT]

    firewall.ufw(False)
    firewall.firewalld, firewall.root = {"--get-default-zone": "home"}, True
    netsetup._linux_change([HOMEKIT], ask=False)
    now, permanent = netsetup.hand_over()
    assert now.startswith("sudo firewall-cmd --zone=home '--remove-rich-rule=rule family=")
    assert " --permanent " in permanent


def decode(script: str) -> str:
    encoded = re.search(r"'-EncodedCommand', '([^']+)'", script)
    assert encoded
    return base64.b64decode(encoded.group(1)).decode("utf-16-le")


def test_windows_rules_are_by_port_for_the_local_subnet():
    script = netsetup._windows_change_script(ALL)
    first, *rules = script.splitlines()
    # Only TailCam's own rules are ever replaced.
    assert first == "Remove-NetFirewallRule -Group 'TailCam' -ErrorAction SilentlyContinue"
    assert len(rules) == 3
    for rule, port in zip(rules, ALL, strict=True):
        assert f"-Protocol {port.protocol.upper()} -LocalPort {port.number} " in rule
        assert "-RemoteAddress LocalSubnet -Profile Any" in rule
        assert "-Group 'TailCam'" in rule and "-Program" not in rule
    assert netsetup._windows_change_script([]) == first


def test_windows_asks_for_permission_once_and_reports_the_result():
    script = netsetup._windows_elevate_script(netsetup._windows_change_script(ALL))
    assert script.count("-Verb RunAs") == 1 and "-Wait" in script
    assert "exit $p.ExitCode" in script
    inner = decode(script)
    assert "$ErrorActionPreference='Stop'" in inner
    assert inner.count("New-NetFirewallRule") == 3


def test_windows_program_names_are_quoted():
    script = netsetup._windows_check_script([r"C:\Users\O'Neil\python.exe"])
    assert r"'C:\Users\O''Neil\python.exe'" in script


@pytest.mark.parametrize(
    ("answer", "closed", "firewall_name", "notes"),
    [
        ({"on": False, "open": [], "blocked": False}, [], "", 0),
        ({"on": True, "open": [], "blocked": False}, ALL, "Windows Firewall", 0),
        ({"on": True, "open": ["tcp/51826", "udp/5353"], "blocked": False}, [FEED],
         "Windows Firewall", 0),
        ({"on": True, "open": [p.key for p in ALL], "blocked": True}, [], "Windows Firewall", 1),
    ],
)
def test_windows_check_reads_the_answer(monkeypatch, answer, closed, firewall_name, notes):
    monkeypatch.setattr(
        netsetup, "_powershell",
        lambda script, timeout=60: subprocess.CompletedProcess([], 0, json.dumps(answer), ""),
    )
    status = netsetup._windows_check(ALL)
    assert (status.closed, status.firewall, len(status.notes)) == (closed, firewall_name, notes)


def test_windows_check_that_fails_never_claims_open(monkeypatch):
    monkeypatch.setattr(netsetup, "_powershell", lambda script, timeout=60: None)
    assert netsetup._windows_check(ALL).closed == ALL


def test_windows_unattended_never_shows_the_permission_prompt(monkeypatch):
    scripts = []
    monkeypatch.setattr(netsetup, "_windows_is_admin", lambda: False)
    monkeypatch.setattr(
        netsetup, "_powershell", lambda script, timeout=60: scripts.append(script)
    )
    assert not netsetup._windows_change(ALL, ask=False)
    assert scripts == []
    netsetup._windows_change(ALL, ask=True)
    assert "-Verb RunAs" in scripts[0]
    monkeypatch.setattr(netsetup, "_windows_is_admin", lambda: True)
    netsetup._windows_change(ALL, ask=False)
    assert "-Verb" not in scripts[1]


POWERSHELL = shutil.which("powershell") or shutil.which("pwsh")


@pytest.mark.skipif(not POWERSHELL, reason="PowerShell is not installed")
def test_powershell_accepts_the_scripts():
    change = netsetup._windows_change_script(ALL)
    for script in (
        change, netsetup._windows_elevate_script(change),
        netsetup._windows_check_script([r"C:\O'Neil\python.exe"]),
    ):
        parse = (
            "$e=$null; [void][System.Management.Automation.Language.Parser]::ParseInput("
            "[Console]::In.ReadToEnd(), [ref]$null, [ref]$e); $e | Out-String; exit $e.Count"
        )
        proc = subprocess.run(
            [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", parse],
            input=script, capture_output=True, text=True, timeout=60,
        )
        assert proc.returncode == 0, proc.stdout + proc.stderr


@pytest.mark.skipif(
    sys.platform != "win32" or os.environ.get("GITHUB_ACTIONS") != "true",
    reason="changes the real Windows Firewall, so only on a throwaway GitHub machine",
)
def test_real_windows_firewall_opens_checks_and_removes():
    config = AppConfig()
    config.homekit.port, config.homeassistant.feed_port = 51926, 8189
    assert netsetup._windows_is_admin()  # GitHub's runner; no prompt can appear
    before = netsetup.check(config)
    if not before.firewall:
        pytest.skip("Windows Firewall is off on this runner")
    assert len(before.closed) == 3
    try:
        assert netsetup.open_ports(config, ask=False).closed == []
        shown = subprocess.run(
            ["powershell", "-NoProfile", "-Command",
             "Get-NetFirewallRule -Group TailCam | Get-NetFirewallAddressFilter | "
             "ForEach-Object RemoteAddress"],
            capture_output=True, text=True, check=True,
        )
        assert shown.stdout.split() == ["LocalSubnet"] * 3
        config.homekit.enabled = False
        netsetup.open_ports(config, ask=False)
    finally:
        assert netsetup.remove(ask=False)
    assert len(netsetup.check(AppConfig()).closed) == 3


# -- macOS ---------------------------------------------------------------------
@pytest.mark.parametrize(
    ("version", "state", "words"),
    [
        ("14.5", "Firewall is disabled. (State = 0)", []),
        ("15.1", "Firewall is disabled. (State = 0)", ["Local Network"]),
        ("26.0", "Firewall is enabled. (State = 1)", ["Local Network", "choose Allow"]),
        ("14.5", "Firewall is blocking all (State = 2)", ["blocks all incoming"]),
    ],
)
def test_macos_only_explains(monkeypatch, version, state, words):
    monkeypatch.setattr(netsetup.platform, "mac_ver", lambda: (version, ("", "", ""), ""))
    monkeypatch.setattr(netsetup, "_output", lambda cmd: state)
    status = netsetup._macos_check()
    assert status.closed == [] and len(status.notes) == len(words)
    for word, note in zip(words, status.notes, strict=True):
        assert word in note


# -- containers ----------------------------------------------------------------
@pytest.mark.parametrize("isolated", [True, False])
def test_container_never_touches_a_firewall(monkeypatch, isolated):
    from tailcam.integrations import base

    monkeypatch.setattr(netsetup, "in_container", lambda: True)
    monkeypatch.setattr(base, "isolated_container", lambda: isolated)
    monkeypatch.setattr(netsetup, "run", lambda *a, **k: pytest.fail("ran a command"))
    status = netsetup.open_ports(AppConfig(), ask=True)
    assert not status.closed and len(status.notes) == 1
    assert ("--host-network" if isolated else "TCP 51826") in status.notes[0]
    assert netsetup.remove(ask=True)


# -- the command ---------------------------------------------------------------
def test_command_reports_and_asks_only_when_allowed(monkeypatch):
    asked, told = [], []
    closed = netsetup.Status("ufw", [HOMEKIT, FEED])
    monkeypatch.setattr(netsetup, "try_again", told.append)
    monkeypatch.setattr(netsetup, "check", lambda config: closed)

    def open_ports(config, *, ask):
        asked.append(ask)
        return netsetup.Status("ufw") if ask else closed

    monkeypatch.setattr(netsetup, "open_ports", open_ports)
    result = runner.invoke(app, ["network-setup", "--check"])
    assert result.exit_code == 1 and asked == []
    assert "Apple Home (TCP 51826) and Home Assistant video (TCP 8089)" in result.stdout
    assert "tailcam network-setup" in result.stdout
    assert runner.invoke(app, ["network-setup"]).exit_code == 0
    assert runner.invoke(app, ["network-setup", "--non-interactive"]).exit_code == 1
    monkeypatch.setenv("TAILCAM_INSTALL_NONINTERACTIVE", "1")
    assert runner.invoke(app, ["network-setup"]).exit_code == 1
    assert asked == [True, False, False]
    assert len(told) == 1  # only when something was really opened
    assert runner.invoke(app, ["network-setup", "--check", "--remove"]).exit_code == 2


def test_command_remove(monkeypatch):
    monkeypatch.setattr(netsetup, "remove", lambda *, ask: False)
    result = runner.invoke(app, ["network-setup", "--remove"])
    assert result.exit_code == 1 and "--remove" in result.stdout
    monkeypatch.setattr(netsetup, "remove", lambda *, ask: True)
    assert runner.invoke(app, ["network-setup", "--remove"]).exit_code == 0


@pytest.fixture
def server():
    """A running TailCam, as far as the summary can tell."""
    answers = {
        "/api/system": {"access_url": "http://localhost:1/", "local_url": "http://localhost:8088/"},
        "/api/integrations": {
            "homekit": {"enabled": True, "running": True, "paired": False, "error": "",
                        "bridge_name": "TailCam shed", "pin": "123-45-678"},
            "homeassistant": {"link": {"state": "searching", "found": [], "home": None}},
        },
    }

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):  # noqa: N802
            body = json.dumps(answers.get(self.path, {})).encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_POST(self):  # noqa: N802
            answers["posted"] = self.path
            self.do_GET()

        def log_message(self, *args):
            pass

    httpd = HTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=httpd.serve_forever, daemon=True).start()
    config = AppConfig()
    config.server.port = httpd.server_port
    yield config, answers
    httpd.shutdown()
    httpd.server_close()


def test_summary_says_how_to_add_tailcam(server):
    config, answers = server
    link = answers["/api/integrations"]["homeassistant"]["link"]

    def found():
        # A name on the network must not be able to control the terminal.
        link.update(state="found", found=[{"id": "x", "name": "Home\x1b[2J", "version": "1",
                                           "url": "http://192.168.1.5:8123"}])

    threading.Timer(0.5, found).start()
    apple, ha = netsetup.home_lines(config, wait=10)
    assert "tap +" in apple and '"TailCam shed"' in apple and "123-45-678" in apple
    assert '"Home[2J" at http://192.168.1.5:8123' in ha
    assert "http://localhost:8088/settings#integrations" in ha and "Connect" in ha

    answers["/api/system"]["access_url"] = "https://pi.tail1.ts.net:8443/"
    assert "https://pi.tail1.ts.net:8443/settings#integrations" in netsetup.home_lines(config)[1]


def test_summary_in_every_other_state(server):
    config, answers = server
    info = answers["/api/integrations"]
    info["homekit"].update(paired=True)
    info["homeassistant"]["link"].update(state="not_found")
    apple, ha = netsetup.home_lines(config)
    assert apple == "Apple Home: already added."
    assert "none found" in ha and "type its address" in ha
    info["homekit"].update(paired=False, running=False, error="No camera yet.")
    info["homeassistant"]["link"].update(
        state="connected", home={"name": "Home", "url": "http://ha:8123", "version": "1"}
    )
    assert netsetup.home_lines(config) == [
        "Apple Home: not running yet. No camera yet.",
        'Home Assistant: connected to "Home" at http://ha:8123.',
    ]


def test_summary_when_there_is_nothing_to_add(server):
    config, _ = server
    config.homekit.enabled = config.homeassistant.discover = False
    [line] = netsetup.home_lines(config)
    assert "switched off" in line and "press Search harder" in line
    config.node.roles = []
    assert "no cameras of its own" in netsetup.home_lines(config)[0]


def test_opened_firewall_makes_the_server_try_home_assistant_again(server):
    config, answers = server
    netsetup.try_again(config)
    assert answers["posted"] == "/api/integrations/homeassistant/sync"
    config.server.port = 1
    netsetup.try_again(config)  # nobody there: not a problem


def test_summary_without_a_server_says_nothing(monkeypatch):
    config = AppConfig()
    config.server.port = 1
    assert netsetup.home_lines(config, wait=0) == []
