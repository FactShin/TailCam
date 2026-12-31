"""Let the home network reach this computer (``tailcam network-setup``).

iPhones and Home Assistant connect *to* TailCam, so a firewall on this computer
stops both. This opens exactly the ports they need, for the local network only.
The installers, ``tailcam update`` and ``tailcam doctor`` all use this one module.

- Linux: only when ufw or firewalld is on. Needs sudo.
- Windows: rules by port, because the venv's python.exe only starts the real
  one and a rule for it would never match. One permission prompt.
- macOS: nothing to open, but two system settings can get in the way.
"""

from __future__ import annotations

import base64
import json
import os
import platform
import shlex
import shutil
import subprocess
import sys
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, NamedTuple

from tailcam import paths
from tailcam.config import AppConfig
from tailcam.logging_setup import get_logger
from tailcam.proc import run

log = get_logger(__name__)

# The addresses home networks use. Windows has its own word for it (LocalSubnet).
LOCAL_NETWORKS = ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16")
RULE_GROUP = "TailCam"
COMMAND = "tailcam network-setup"
_UFW_CONF = Path("/etc/ufw/ufw.conf")


class Port(NamedTuple):
    protocol: str  # "tcp" | "udp"
    number: int
    use: str

    @property
    def key(self) -> str:
        return f"{self.protocol}/{self.number}"

    def __str__(self) -> str:
        return f"{self.use} ({self.protocol.upper()} {self.number})"


@dataclass
class Status:
    firewall: str = ""  # the firewall that is on, or "" when there is none to open
    closed: list[Port] = field(default_factory=list)  # needed, but not opened yet
    notes: list[str] = field(default_factory=list)  # what only the person can do


def needed_ports(config: AppConfig) -> list[Port]:
    if "capture" not in config.node.roles:
        return []  # no cameras here, so nothing to show
    from tailcam.integrations.homekit import switched_off_here

    ports = []
    if config.homekit.enabled and not switched_off_here():
        ports.append(Port("tcp", config.homekit.port, "Apple Home"))
    if config.homeassistant.discover or (paths.config_dir() / "homeassistant.json").exists():
        ports.append(Port("tcp", config.homeassistant.feed_port, "Home Assistant video"))
    if ports:
        ports.append(Port("udp", 5353, "being found"))
    return ports


def in_container() -> bool:
    return Path("/.dockerenv").exists() or Path("/run/.containerenv").exists()


def unattended() -> bool:
    return os.environ.get("TAILCAM_INSTALL_NONINTERACTIVE", "0") not in ("", "0")


# -- what TailCam opened -------------------------------------------------------
# Reading ufw's rules needs root, so remember what was opened. It also lets
# remove() undo exactly that, even after a port was changed.
def _marker() -> Path:
    return paths.config_dir() / "firewall.json"


def _opened() -> dict[str, Any]:
    try:
        data = json.loads(_marker().read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    return data if isinstance(data, dict) else {}


def _remember(firewall: str, keys: list[str], **extra: str) -> None:
    if keys:
        _marker().parent.mkdir(parents=True, exist_ok=True)
        data = {"firewall": firewall, "ports": keys, **extra}
        # For this user only: what it says ends up in commands run as root.
        fd = os.open(_marker(), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as out:
            json.dump(data, out)
    else:
        _marker().unlink(missing_ok=True)


# -- Linux ---------------------------------------------------------------------
def _output(cmd: list[str]) -> str | None:
    """What a command printed, or None when it failed or isn't there."""
    try:
        proc = run(cmd, capture_output=True, text=True, timeout=20, stdin=subprocess.DEVNULL)
    except (OSError, subprocess.SubprocessError):
        return None
    return proc.stdout.strip() if proc.returncode == 0 else None


def _linux_firewall() -> str:
    try:
        if "ENABLED=yes" in _UFW_CONF.read_text(encoding="utf-8").split():
            return "ufw"
    except OSError:
        pass
    # Not `firewall-cmd --state`: many systems don't let a normal user ask it.
    if _output(["systemctl", "is-active", "--quiet", "firewalld"]) is not None:
        return "firewalld"
    return ""


def _firewalld_zone(prefix: list[str] | None = None) -> str:
    """The zone of the network this computer uses, else the default zone."""
    ask = [*(prefix or []), "firewall-cmd"]
    try:
        for line in Path("/proc/net/route").read_text(encoding="ascii").splitlines()[1:]:
            interface, destination = line.split()[:2]
            if destination == "00000000":
                zone = _output([*ask, f"--get-zone-of-interface={interface}"])
                if zone:
                    return zone
    except (OSError, ValueError):
        pass
    return _output([*ask, "--get-default-zone"]) or "public"


def _firewalld_allows(port: Port, zone: str) -> bool:
    """Whether the zone already lets this in for everyone (Fedora does)."""
    if port.number == 5353 and "mdns" in (
        _output(["firewall-cmd", f"--zone={zone}", "--list-services"]) or ""
    ).split():
        return True
    for item in (_output(["firewall-cmd", f"--zone={zone}", "--list-ports"]) or "").split():
        numbers, _, protocol = item.partition("/")
        low, _, high = numbers.partition("-")
        if protocol == port.protocol and int(low) <= port.number <= int(high or low):
            return True
    return False


def _linux_commands(firewall: str, zone: str, keys: list[str], *, add: bool) -> list[list[str]]:
    rules = [(net, *key.split("/")) for key in keys for net in LOCAL_NETWORKS]
    if not rules:
        return []
    if firewall == "ufw":
        verb = ["allow"] if add else ["delete", "allow"]
        comment = ["comment", RULE_GROUP] if add else []
        return [
            ["ufw", *verb, "proto", proto, "from", net, "to", "any", "port", number, *comment]
            for net, proto, number in rules
        ]
    flag = "--add-rich-rule" if add else "--remove-rich-rule"
    rich = [
        f'{flag}=rule family="ipv4" source address="{net}" '
        f'port port="{number}" protocol="{proto}" accept'
        for net, proto, number in rules
    ]
    # Once for now and once for after a restart; a reload would drop other
    # programs' temporary rules.
    base = ["firewall-cmd", f"--zone={zone}"]
    return [[*base, *rich], [*base, "--permanent", *rich]]


def _root_prefix(ask: bool) -> list[str] | None:
    """How to run a command as root, or None when that isn't possible now."""
    if os.geteuid() == 0:
        return []
    if not shutil.which("sudo"):
        return None
    if _output(["sudo", "-n", "true"]) is not None:
        return ["sudo", "-n"]
    # sudo asks on the terminal itself, so this works under `curl | bash` too.
    if ask and os.path.exists("/dev/tty"):
        try:
            if subprocess.run(["sudo", "-v"], stdin=subprocess.DEVNULL).returncode == 0:
                return ["sudo"]
        except OSError:
            pass
    return None


def _run_as_root(commands: list[list[str]], prefix: list[str]) -> bool:
    ok = True
    for cmd in commands:
        if _output([*prefix, *cmd]) is None:
            log.warning("Firewall command failed: %s", " ".join(cmd))
            ok = False
    return ok


def _linux_check(ports: list[Port]) -> Status:
    firewall = _linux_firewall()
    if not firewall:
        return Status()
    opened = _opened()
    done = opened.get("ports", []) if opened.get("firewall") == firewall else []
    closed = [p for p in ports if p.key not in done]
    if closed and firewall == "firewalld":
        zone = _firewalld_zone()
        closed = [p for p in closed if not _firewalld_allows(p, zone)]
    return Status(firewall, closed)


def _linux_change(ports: list[Port], ask: bool) -> bool:
    """Open these ports and close any TailCam opened earlier that aren't listed."""
    before = _opened()
    old = before.get("ports", [])
    status = _linux_check(ports)
    wanted = [p.key for p in ports if p in status.closed or p.key in old]
    if not status.closed and set(old) <= set(wanted):
        return True
    prefix = _root_prefix(ask)
    if prefix is None:
        return False
    firewall = status.firewall or before.get("firewall", "")
    zone = _firewalld_zone(prefix) if firewall == "firewalld" else ""
    # Rules can only be taken back from the firewall and zone they were added to.
    same_place = (firewall, zone) == (before.get("firewall"), before.get("zone"))
    unwanted = [key for key in old if not same_place or key not in wanted]
    _run_as_root(
        _linux_commands(before.get("firewall", ""), before.get("zone", ""), unwanted, add=False),
        prefix,
    )
    if not _run_as_root(_linux_commands(firewall, zone, wanted, add=True), prefix):
        return False
    _remember(firewall, wanted, zone=zone)
    return True


# -- Windows -------------------------------------------------------------------
def _powershell(script: str, timeout: float = 60) -> subprocess.CompletedProcess[str] | None:
    try:
        return run(
            ["powershell", "-NoProfile", "-NonInteractive", "-EncodedCommand", _encode(script)],
            capture_output=True, text=True, timeout=timeout, stdin=subprocess.DEVNULL,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        log.warning("PowerShell failed: %s", exc)
        return None


def _encode(script: str) -> str:
    quiet = "$ErrorActionPreference='Stop'; $ProgressPreference='SilentlyContinue'\n"
    return base64.b64encode((quiet + script).encode("utf-16-le")).decode("ascii")


def _windows_check_script(programs: list[str]) -> str:
    names = ",".join("'" + p.replace("'", "''") + "'" for p in programs)
    return f"""
$on = @(Get-NetFirewallProfile -PolicyStore ActiveStore | Where-Object {{ $_.Enabled -eq 'True' }})
$open = @(Get-NetFirewallRule -Group '{RULE_GROUP}' -ErrorAction SilentlyContinue |
  Where-Object {{ $_.Enabled -eq 'True' }} | ForEach-Object {{
    $p = $_ | Get-NetFirewallPortFilter; "$($p.Protocol)/$($p.LocalPort)".ToLower() }})
$blocked = @(foreach ($program in @({names})) {{
  Get-NetFirewallApplicationFilter -Program $program -ErrorAction SilentlyContinue |
    Get-NetFirewallRule | Where-Object {{ $_.Enabled -eq 'True' -and
      $_.Direction -eq 'Inbound' -and $_.Action -eq 'Block' }} }})
@{{ on = $on.Count -gt 0; open = $open; blocked = $blocked.Count -gt 0 }} | ConvertTo-Json -Compress
"""


def _windows_change_script(ports: list[Port]) -> str:
    """Runs with administrator rights. Replaces TailCam's own rules, no others."""
    lines = [f"Remove-NetFirewallRule -Group '{RULE_GROUP}' -ErrorAction SilentlyContinue"]
    lines += [
        f"New-NetFirewallRule -Group '{RULE_GROUP}' -DisplayName 'TailCam: {p.use}' "
        f"-Direction Inbound -Action Allow -Protocol {p.protocol.upper()} "
        f"-LocalPort {p.number} -RemoteAddress LocalSubnet -Profile Any | Out-Null"
        for p in ports
    ]
    return "\n".join(lines)


def _windows_elevate_script(script: str) -> str:
    """Ask Windows for permission once, then run ``script`` in a hidden window."""
    return f"""
$p = Start-Process powershell.exe -Verb RunAs -WindowStyle Hidden -Wait -PassThru -ArgumentList `
  '-NoProfile', '-NonInteractive', '-EncodedCommand', '{_encode(script)}'
exit $p.ExitCode
"""


def _windows_is_admin() -> bool:
    try:
        import ctypes

        return bool(ctypes.windll.shell32.IsUserAnAdmin())  # type: ignore[attr-defined]
    except Exception:
        return False


def _python_programs() -> list[str]:
    """The real interpreter behind the venv's launcher: what Windows sees."""
    folder = Path(getattr(sys, "_base_executable", "") or sys.executable).parent
    return [str(folder / name) for name in ("python.exe", "pythonw.exe")]


def _windows_check(ports: list[Port]) -> Status:
    proc = _powershell(_windows_check_script(_python_programs()))
    try:
        if proc is None or proc.returncode != 0:
            raise ValueError((proc.stderr if proc else "no PowerShell").strip()[:300])
        found = json.loads(proc.stdout)
    except ValueError as exc:
        log.warning("Could not read Windows Firewall: %s", exc)
        return Status("Windows Firewall", ports)
    if not found["on"]:
        return Status()
    status = Status("Windows Firewall", [p for p in ports if p.key not in found["open"]])
    if ports and found["blocked"]:
        status.notes.append(
            "Windows Firewall blocks Python, which overrides TailCam's rules. Open "
            "Start > Allow an app through Windows Firewall, choose Change settings, "
            "and tick both boxes next to every Python entry."
        )
    return status


def _windows_change(ports: list[Port], ask: bool) -> bool:
    script = _windows_change_script(ports)
    if _windows_is_admin():
        proc = _powershell(script)
    elif ask:
        # The person may take a while to find the prompt.
        proc = _powershell(_windows_elevate_script(script), timeout=300)
    else:
        return False
    return proc is not None and proc.returncode == 0


# -- macOS ---------------------------------------------------------------------
def _macos_check() -> Status:
    status = Status()
    if int(platform.mac_ver()[0].split(".")[0] or 0) >= 15:
        status.notes.append(
            "If macOS asks whether Python may find devices on your local network, choose "
            "Allow. You can change it in System Settings > Privacy & Security > Local Network."
        )
    state = _output(["/usr/libexec/ApplicationFirewall/socketfilterfw", "--getglobalstate"]) or ""
    if "State = 2" in state:
        status.notes.append(
            "The macOS firewall blocks all incoming connections, so Apple Home can't reach "
            "TailCam. Turn that option off in System Settings > Network > Firewall > Options."
        )
    elif "State = 1" in state:
        status.notes.append(
            "The macOS firewall is on. If it asks whether Python may accept incoming "
            "connections, choose Allow."
        )
    return status


# -- one front door ------------------------------------------------------------
def check(config: AppConfig) -> Status:
    """What is still in the way. Changes nothing and never asks for anything."""
    ports = needed_ports(config)
    if in_container():
        from tailcam.integrations.base import isolated_container

        if not ports:
            return Status()
        if isolated_container():
            return Status(notes=[
                "TailCam runs in a container that your home network can't see. On Linux, run the "
                "Docker installer again with --host-network."
            ])
        return Status(notes=[
            "TailCam runs in a container and can't change the firewall of the computer around "
            f"it. If that has one, allow {listed(ports)} there, from your local network."
        ])
    if sys.platform == "win32":
        return _windows_check(ports)
    if sys.platform == "darwin":
        return _macos_check() if ports else Status()
    return _linux_check(ports)


def open_ports(config: AppConfig, *, ask: bool) -> Status:
    """Open what is missing and say what is left. ``ask`` allows one permission
    prompt (sudo or Windows); without it, only do what needs no prompt."""
    if in_container() or sys.platform == "darwin":
        return check(config)
    ports = needed_ports(config)
    if sys.platform == "win32":
        status = _windows_check(ports)
        if not status.closed or not _windows_change(ports, ask):
            return status
        return _windows_check(ports)
    _linux_change(ports, ask)
    return _linux_check(ports)


def remove(*, ask: bool) -> bool:
    """Take back every rule TailCam added. True when none are left."""
    if in_container() or sys.platform == "darwin":
        return True
    if sys.platform == "win32":
        proc = _powershell(
            f"@(Get-NetFirewallRule -Group '{RULE_GROUP}' -ErrorAction SilentlyContinue).Count"
        )
        if proc is not None and proc.stdout.strip() == "0":
            return True
        return _windows_change([], ask)
    return _linux_change([], ask)


def hand_over() -> list[str]:
    """For the uninstaller, when remove() was not allowed to: the commands that take
    the rules back without TailCam. Forgets them, so a later install adds its own."""
    before = _opened()
    keys = before.get("ports", [])
    commands = _linux_commands(before.get("firewall", ""), before.get("zone", ""), keys, add=False)
    _remember("", [])
    return ["sudo " + shlex.join(cmd) for cmd in commands]


def listed(ports: list[Port]) -> str:
    names = [str(p) for p in ports]
    return names[0] if len(names) == 1 else ", ".join(names[:-1]) + " and " + names[-1]


def closed_sentence(status: Status) -> str:
    return (
        f"{status.firewall} on this computer may keep out {listed(status.closed)}. "
        f"Run `{COMMAND}` in a terminal on this computer to let your home network in."
    )


# -- what the installers say at the end ---------------------------------------
def _printable(text: object) -> str:
    """Names come from the network; keep control characters off the terminal."""
    return "".join(c for c in str(text) if c.isprintable())


def _apple_home_line(homekit: dict[str, Any]) -> str:
    if not homekit.get("enabled"):
        return ""
    if homekit.get("paired"):
        return "Apple Home: already added."
    if homekit.get("running") and homekit.get("pin"):
        return (
            "Apple Home: on your iPhone open Home, tap +, Add Accessory, More options, pick "
            f'"{_printable(homekit.get("bridge_name"))}" and type {homekit["pin"]}.'
        )
    problem = _printable(homekit.get("error") or "")
    return f"Apple Home: not running yet. {problem}".rstrip()


def _home_assistant_line(link: dict[str, Any], page: str) -> str:
    state = link.get("state")
    home = link.get("home") or next(iter(link.get("found") or []), None)
    where = f'"{_printable(home["name"])}" at {_printable(home["url"])}' if home else ""
    if state == "connected":
        return f"Home Assistant: connected to {where}."
    if home:
        return f"Home Assistant: found {where}. To add your cameras, open {page} and press Connect."
    return (
        "Home Assistant: none found on your network. TailCam keeps looking. If you have one, "
        f"type its address here: {page}"
    )


def try_again(config: AppConfig) -> None:
    """Have the running server offer Home Assistant its cameras again right away.
    By itself it waits ten minutes after Home Assistant could not reach it."""
    import httpx

    url = f"http://127.0.0.1:{config.server.port}/api/integrations/homeassistant/sync"
    try:
        with httpx.Client(timeout=10.0, trust_env=False) as client:
            client.post(url, json={})
    except httpx.HTTPError as exc:
        log.debug("TailCam is not running or still busy: %s", exc)


def home_lines(config: AppConfig, *, wait: float = 20.0) -> list[str]:
    """How to add this TailCam to Apple Home and Home Assistant, asked from the
    running server. It has often only just started, so give it a moment."""
    import httpx

    if "capture" not in config.node.roles:
        return ["This computer shows no cameras of its own, so there is nothing to add."]
    if not needed_ports(config):
        return [
            "Both are switched off. To use them, open Settings, Integrations. Switch HomeKit on "
            "there, or press Search harder to find Home Assistant."
        ]

    deadline = time.monotonic() + wait
    info: dict[str, Any] = {}
    system: dict[str, Any] = {}
    with httpx.Client(
        base_url=f"http://127.0.0.1:{config.server.port}", timeout=5.0, trust_env=False
    ) as client:
        while True:
            try:
                system = client.get("/api/system").raise_for_status().json()
                info = client.get("/api/integrations").raise_for_status().json()
                homekit = info["homekit"]
                if (homekit["running"] or homekit["error"] or not homekit["enabled"]) and (
                    info["homeassistant"]["link"]["state"] != "searching"
                ):
                    break
            except (httpx.HTTPError, ValueError, KeyError):
                pass
            if time.monotonic() >= deadline:
                break
            time.sleep(1.0)
    if not info:
        return []
    access = str(system.get("access_url", ""))
    base = access if access.startswith("https://") else str(system.get("local_url", ""))
    lines = [_apple_home_line(info["homekit"])]
    if config.homeassistant.discover:
        page = base.rstrip("/") + "/settings#integrations"
        lines.append(_home_assistant_line(info["homeassistant"].get("link", {}), page))
    return [line for line in lines if line]
