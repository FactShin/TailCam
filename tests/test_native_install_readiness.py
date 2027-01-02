"""Execute native handoff/rollback paths with all service boundaries mocked."""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).parents[1]


def executable(path, text):
    path.write_text(text, encoding="utf-8")
    path.chmod(0o755)


JARVIS_SERVICE = {
    "linux": ".config/systemd/user/tailcam-jarvis.service",
    "macos": "Library/LaunchAgents/com.tailcam.jarvis.plist",
}


def add_jarvis_packages(venv):
    for name in ("httpx2", "qrcode"):
        (venv / "lib/python3.12/site-packages" / name).mkdir(parents=True)


def run_native_install(platform, stage, tmp_path, **env):
    """Run the install and service steps over a venv that is already there; gives what was called.

    Jarvis's service runs while the file "jarvis-up" exists. Its stops and starts are logged
    with the venv that was in place at that moment: the previous one, the new one or none.
    """
    script = (ROOT / f"install-{platform}.sh").read_text()
    functions = script[script.index("rollback_install() {"):script.index("\n# Remove a pre-rename")]
    service = script[script.index("setup_service() {"):]
    service = service[:service.index("\n}\n") + 3]
    venv = tmp_path / "venv"
    (venv / "previous").write_text("keep")
    fake_python = tmp_path / "python"
    executable(fake_python, f'''#!{sys.executable}
import os, pathlib, shutil, sys
args = sys.argv[1:]
venv = pathlib.Path(os.environ["VENV_DIR"])
stage = os.environ["STAGE"]
name = pathlib.Path(sys.argv[0]).name
def call(text):
    with open(os.environ["CALLS"], "a") as out:
        out.write(text + "\\n")
if args[:2] == ["-m", "venv"]:
    (venv / "bin").mkdir(parents=True)
    for name in ("pip", "python", "tailcam"):
        shutil.copy2(__file__, venv / "bin" / name)
    if stage != "no-extra":  # a release from before Jarvis
        (venv / "lib/python3.12/site-packages/tailcam").mkdir(parents=True)
        (venv / "lib/python3.12/site-packages/tailcam/jarvis_cli.py").touch()
elif name == "pip":
    call("pip " + " ".join(args))
    if "jarvis" in args[-1] and stage != "no-extra":
        for package in ("httpx2", "qrcode"):
            (venv / "lib/python3.12/site-packages" / package).mkdir(parents=True)
    sys.exit(1 if stage == "pip" or stage == "jarvis-pip" and "jarvis" in args[-1] else 0)
else:
    action = "registration" if name == "tailcam" else "readiness"
    assert pathlib.Path(str(venv) + ".bak", "previous").read_text() == "keep"
    call(action + " " + " ".join(args))
    if action == "registration" and "JARVIS_FILE" in os.environ:
        pathlib.Path(os.environ["JARVIS_UP"]).touch()  # TailCam's install() brings it along
    sys.exit(1 if stage == action else 0)
''')
    body = "set -eu\n" + functions + service + '''
log() { printf '%s\n' "$*"; }; warn() { printf '%s\n' "$*"; }; err() { printf '%s\n' "$*"; }
have() { [ "$1" = "${HAVE:-}" ]; }; git() { return 0; }
can_sudo() { return 1; }; node_has_role() { return 1; }
configure_node() { [ "$STAGE" != config ]; }
jarvis_call() {
    local venv=none
    [ ! -d "$VENV_DIR" ] || venv=new
    [ ! -e "$VENV_DIR/previous" ] || venv=previous
    printf 'jarvis %s (%s venv)\n' "$1" "$venv" >> "$CALLS"
}
systemctl() {
    case "$*" in
        "--user is-active tailcam-jarvis.service")
            if [ -e "$JARVIS_UP" ]; then echo active; else echo inactive; return 3; fi ;;
        "--user stop tailcam-jarvis.service") jarvis_call stop; rm -f "$JARVIS_UP" ;;
        "--user start tailcam-jarvis.service") jarvis_call start; : > "$JARVIS_UP" ;;
        *) printf 'systemctl %s\n' "$*" >> "$CALLS" ;;
    esac
}
launchctl() {
    case "$*" in
        "list com.tailcam.jarvis") [ -e "$JARVIS_UP" ] ;;
        "unload $JARVIS_PLIST") jarvis_call stop; rm -f "$JARVIS_UP" ;;
        "load $JARVIS_PLIST") jarvis_call start; : > "$JARVIS_UP" ;;
        *) printf 'launchctl %s\n' "$*" >> "$CALLS" ;;
    esac
}
install_tailcam
setup_service
'''
    variables = dict(
        os.environ, VENV_DIR=str(venv), REPO="factshin/tailcam", REF="", VERSION="1.9.1",
        DO_DESKTOP="0", DO_SERVICE="0" if stage == "no-service" else "1",
        PYTHON=str(fake_python), STAGE=stage, CALLS=str(tmp_path / "calls"),
        JARVIS_UP=str(tmp_path / "jarvis-up"), HOME=str(tmp_path),
    )
    if (tmp_path / JARVIS_SERVICE[platform]).exists():
        variables["JARVIS_FILE"] = "1"
    result = subprocess.run(
        ["bash", "-c", body], env=dict(variables, **env), text=True, capture_output=True,
    )
    return result, (tmp_path / "calls").read_text()


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX installer")
@pytest.mark.parametrize("platform", ["linux", "macos"])
@pytest.mark.parametrize(
    "stage", ["pip", "config", "registration", "readiness", "success", "no-service"]
)
def test_native_install_keeps_previous_until_startup(platform, stage, tmp_path):
    venv = tmp_path / "venv"
    # httpx2 without qrcode is an AI training extra, not Jarvis.
    (venv / "lib/python3.12/site-packages/httpx2").mkdir(parents=True)
    plist = tmp_path / "Library/LaunchAgents/com.tailcam.plist"
    if platform == "macos":
        plist.parent.mkdir(parents=True)
        plist.write_text("previous service")
    result, calls = run_native_install(platform, stage, tmp_path)
    backup = Path(str(venv) + ".bak")
    if stage in {"success", "no-service"}:
        assert result.returncode == 0, result.stdout + result.stderr
        assert not (venv / "previous").exists()
        if stage == "success":
            assert not backup.exists()
            assert calls.index("registration install-service") < calls.index("readiness -m")
            assert "readiness -m tailcam.service.readiness --timeout 30" in calls
        else:
            assert (backup / "previous").read_text() == "keep"
            assert "registration" not in calls and "readiness" not in calls
            assert "Service not started" in result.stdout
    else:
        assert result.returncode != 0
        assert (venv / "previous").read_text() == "keep"
        assert not backup.exists()
        assert "left stopped" in result.stdout
        assert "tailcam install-service" in result.stdout
        if stage == "registration":
            assert "readiness -m" not in calls
        if platform == "linux":
            assert "systemctl --user disable --now tailcam.service" in calls
        else:
            assert not plist.exists()
            assert plist.with_suffix(".plist.failed").read_text() == "previous service"
    assert "--user start" not in calls and "launchctl load " not in calls
    # Without Jarvis there is no word about it and no extra pip call.
    assert "jarvis" not in (calls + result.stdout + result.stderr).lower()
    assert calls.count("pip ") == (1 if stage == "pip" else 2)


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX installer")
@pytest.mark.parametrize("platform", ["linux", "macos"])
@pytest.mark.parametrize(
    "stage",
    ["success", "jarvis-pip", "no-extra", "no-service", "pip", "config", "registration",
     "readiness"],
)
def test_native_install_takes_jarvis_along(platform, stage, tmp_path):
    venv = tmp_path / "venv"
    add_jarvis_packages(venv)
    service = tmp_path / JARVIS_SERVICE[platform]
    service.parent.mkdir(parents=True)
    service.write_text("registered")
    (tmp_path / "jarvis-up").touch()
    result, calls = run_native_install(platform, stage, tmp_path)
    jarvis = [line for line in calls.splitlines() if line.startswith("jarvis ")]
    # It stops while the venv it runs from is still there, and before TailCam does.
    assert jarvis[0] == "jarvis stop (previous venv)"
    assert calls.index("jarvis stop") < calls.index("tailcam.")
    again = "pip install tailcam[jarvis]==1.9.1"
    if stage in {"success", "jarvis-pip", "no-extra", "no-service"}:
        assert result.returncode == 0, result.stdout + result.stderr
        assert jarvis == ["jarvis stop (previous venv)"]
        assert "pip install tailcam==1.9.1" in calls
        if stage == "no-extra":  # an older TailCam: its service could only fail from now on
            assert again not in calls and not service.exists()
            assert "has no Jarvis" in result.stdout
            return
        assert service.exists() and "has no Jarvis" not in result.stdout
        assert calls.index("pip install tailcam==1.9.1") < calls.index(again)
        if stage != "no-service":
            assert calls.index(again) < calls.index("registration install-service")
        # A failure says what to do, and the new TailCam stays.
        assert ("run: tailcam jarvis install" in result.stdout) is (stage == "jarvis-pip")
        assert not (venv / "previous").exists()
        assert (tmp_path / "jarvis-up").exists() is (stage != "no-service")
        # It doesn't send the owner to TailCam's service, which they asked not to have.
        assert ("with: tailcam jarvis start" in result.stdout) is (stage == "no-service")
    else:
        assert result.returncode != 0
        assert (venv / "previous").read_text() == "keep"
        if stage in {"registration", "readiness"}:
            assert jarvis[1] == "jarvis stop (new venv)"
        else:
            assert again not in calls
        assert jarvis[-1] == "jarvis start (previous venv)"
        assert (tmp_path / "jarvis-up").exists()
        assert "Started Jarvis again." in result.stdout


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX installer")
@pytest.mark.parametrize("platform", ["linux", "macos"])
def test_packages_that_got_lost_come_back(platform, tmp_path):
    """An earlier run could not put them back. The service still shows that Jarvis is wanted."""
    (tmp_path / "venv").mkdir()
    service = tmp_path / JARVIS_SERVICE[platform]
    service.parent.mkdir(parents=True)
    service.write_text("registered")
    result, calls = run_native_install(platform, "success", tmp_path)
    assert result.returncode == 0 and "pip install tailcam[jarvis]==1.9.1" in calls


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX installer")
@pytest.mark.parametrize("platform", ["linux", "macos"])
def test_rollback_leaves_a_stopped_jarvis_stopped(platform, tmp_path):
    add_jarvis_packages(tmp_path / "venv")
    service = tmp_path / JARVIS_SERVICE[platform]
    service.parent.mkdir(parents=True)
    service.write_text("registered")
    result, calls = run_native_install(platform, "readiness", tmp_path)
    assert result.returncode != 0
    assert "jarvis start" not in calls and not (tmp_path / "jarvis-up").exists()


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX installer")
@pytest.mark.parametrize("platform", ["linux", "macos"])
@pytest.mark.parametrize("have, source", [
    ("git", "git+https://github.com/factshin/tailcam.git@main"),
    ("", "https://github.com/factshin/tailcam/archive/main.zip"),
])
def test_jarvis_packages_come_from_where_tailcam_came_from(platform, have, source, tmp_path):
    # No service here: the packages alone are put back too, and no service is touched.
    add_jarvis_packages(tmp_path / "venv")
    result, calls = run_native_install(platform, "success", tmp_path, REF="main", HAVE=have)
    assert result.returncode == 0, result.stdout + result.stderr
    assert [line for line in calls.splitlines() if line.startswith("pip ")] == [
        "pip install --upgrade pip",
        f"pip install {source}",
        f"pip install tailcam[jarvis] @ {source}",
    ]
    assert "jarvis stop" not in calls and "jarvis start" not in calls


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX installer")
def test_macos_noninteractive_sudo_never_opens_terminal(tmp_path):
    script = (ROOT / "install-macos.sh").read_text()
    block = script[script.index("install_tailscale() {"):script.index("\nts_explain_state()")]
    body = "set -eu\n" + block + '''
log() { :; }; warn() { printf '%s\n' "$*"; }; have() { return 0; }
brew() { return 0; }
sudo() { printf '%s\n' "$*" > "$CALLS"; [ "$1" = -n ]; return 1; }
install_tailscale
'''
    result = subprocess.run(
        ["bash", "-c", body], text=True, capture_output=True,
        env=dict(os.environ, DO_TAILSCALE_INSTALL="1", NONINTERACTIVE="1",
                 CALLS=str(tmp_path / "sudo")),
    )
    assert result.returncode == 0
    assert (tmp_path / "sudo").read_text().strip() == "-n tailscaled install-system-daemon"
    assert "Passwordless sudo unavailable" in result.stdout


@pytest.mark.skipif(sys.platform != "win32", reason="Windows PowerShell installer")
@pytest.mark.parametrize("stage", ["registration", "readiness", "success", "no-service"])
def test_windows_handoff_preserves_backup_and_failure_exit(stage, tmp_path):
    script = (ROOT / "install.ps1").read_text()
    restore = script[
        script.index("  function Restore-Previous"):script.index('  Info "Creating virtualenv')
    ]
    block = script[script.index("  # New install verified"):script.index("  # Legacy binaries")]
    venv = tmp_path / "venv"
    venv.mkdir()
    (venv / "candidate").write_text("candidate")
    backup = tmp_path / "venv.old"
    backup.mkdir()
    (backup / "previous").write_text("keep")
    stub = tmp_path / "python.ps1"
    stub.write_text('''
$action = if ($args[1] -eq "tailcam") { "registration" } else { "readiness" }
if (-not (Test-Path "$env:TEST_BACKUP/previous")) { throw "Backup discarded prematurely" }
Add-Content $env:TEST_CALLS ($action + " " + ($args -join " "))
$global:LASTEXITCODE = if ($env:TEST_STAGE -eq $action) { 1 } else { 0 }
''')
    harness = tmp_path / "handoff.ps1"
    harness.write_text('''
$ErrorActionPreference = "Stop"
$VenvDir = $env:TEST_VENV; $BackupDir = $env:TEST_BACKUP; $VenvPy = $env:TEST_PYTHON
$HadPrevious = $true; $NoService = $env:TEST_STAGE -eq "no-service"
function Info($text) { Write-Output $text }; function Warn($text) { Write-Output $text }
function Fail($text) { throw $text }
function Stop-TailCamProcesses { Add-Content $env:TEST_CALLS "stop" }
function Disable-ScheduledTask { Add-Content $env:TEST_CALLS "disable" }
''' + restore + block)
    result = subprocess.run(
        ["powershell", "-NoProfile", "-NonInteractive", "-File", str(harness)],
        env=dict(os.environ, TEST_VENV=str(venv), TEST_BACKUP=str(backup),
                 TEST_PYTHON=str(stub), TEST_STAGE=stage, TEST_CALLS=str(tmp_path / "calls")),
        text=True, capture_output=True,
    )
    calls_path = tmp_path / "calls"
    calls = calls_path.read_text() if calls_path.exists() else ""
    if stage in {"registration", "readiness"}:
        assert result.returncode != 0
        assert (venv / "previous").read_text() == "keep"
        assert "stop" in calls and "disable" in calls
    elif stage == "success":
        assert result.returncode == 0, result.stdout + result.stderr
        assert not backup.exists()
        assert calls.index("registration") < calls.index("readiness")
        assert "--timeout 30" in calls
    else:
        assert result.returncode == 0, result.stdout + result.stderr
        assert (backup / "previous").exists()
        assert not calls
        assert "Service not started" in result.stdout


@pytest.mark.skipif(sys.platform != "win32", reason="Windows PowerShell installer")
@pytest.mark.parametrize("stage", ["success", "jarvis-pip", "no-extra", "without"])
def test_windows_puts_jarvis_packages_back(stage, tmp_path):
    script = (ROOT / "install.ps1").read_text()
    look = script[script.index("function Test-JarvisPackages"):]
    look = look[:look.index("\n}\n") + 3]
    block = script[
        script.index("  # Releases before 1.11.0"):script.index("  # New install verified")
    ]
    retire = script[script.index("  if ($HadJarvis -and -not $HasJarvis) {"):]
    retire = retire[:retire.index("\n  }\n") + 5]
    package = tmp_path / "venv/Lib/site-packages/tailcam"
    package.mkdir(parents=True)
    if stage != "no-extra":
        (package / "jarvis_cli.py").touch()
    venv = tmp_path / "venv"
    stub = tmp_path / "python.ps1"
    stub.write_text('''
Add-Content $env:TEST_CALLS ($args -join " ")
if ($env:TEST_STAGE -eq "success") {
  foreach ($name in @("httpx2", "qrcode")) {
    New-Item -ItemType Directory -Force "$env:TEST_VENV/Lib/site-packages/$name" | Out-Null
  }
}
$global:LASTEXITCODE = if ($env:TEST_STAGE -eq "jarvis-pip") { 1 } else { 0 }
''')
    harness = tmp_path / "jarvis.ps1"
    harness.write_text('''
$ErrorActionPreference = "Stop"
$VenvDir = $env:TEST_VENV; $VenvPy = $env:TEST_PYTHON; $Version = "1.9.1"; $Ref = ""
$HadJarvis = $env:TEST_STAGE -ne "without"; $JarvisTask = $HadJarvis
function Info($text) { Write-Output $text }; function Warn($text) { Write-Output $text }
function Unregister-ScheduledTask { Write-Output "unregistered" }
''' + look + block + retire)
    result = subprocess.run(
        ["powershell", "-NoProfile", "-NonInteractive", "-File", str(harness)],
        env=dict(os.environ, TEST_VENV=str(venv), TEST_PYTHON=str(stub), TEST_STAGE=stage,
                 TEST_CALLS=str(tmp_path / "calls")),
        text=True, capture_output=True,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    if stage in {"without", "no-extra"}:
        assert not (tmp_path / "calls").exists()
        gone = "unregistered" in result.stdout and "has no Jarvis" in result.stdout
        assert gone if stage == "no-extra" else not result.stdout.strip()
        return
    calls = (tmp_path / "calls").read_text().split("\n")
    assert calls[0].strip() == "-m pip install tailcam[jarvis]==1.9.1"
    assert ("run: tailcam jarvis install" in result.stdout) is (stage != "success")


@pytest.mark.skipif(sys.platform != "win32", reason="Windows PowerShell installer")
def test_windows_top_level_failure_returns_nonzero_without_prompt(tmp_path):
    script = (ROOT / "install.ps1").read_text()
    driver = script[script.index("$TranscriptStarted = $false"):]
    harness = tmp_path / "driver.ps1"
    harness.write_text('''
$NonInteractive = $true
$LogPath = "mock-install.log"
function Start-Transcript { }; function Stop-Transcript { }
function Read-Host { throw "Unexpected interactive prompt" }
function Install-TailCam { throw "Mock service registration failed" }
''' + driver)
    result = subprocess.run(
        ["powershell", "-NoProfile", "-NonInteractive", "-File", str(harness)],
        text=True, capture_output=True,
    )
    assert result.returncode != 0
    assert "Mock service registration failed" in result.stdout + result.stderr
    assert "Full install log" in result.stdout
    assert "Unexpected interactive prompt" not in result.stdout + result.stderr


@pytest.mark.skipif(sys.platform != "win32", reason="Windows PowerShell installer")
@pytest.mark.parametrize("layout", ["current", "legacy", "both", "fresh"])
def test_windows_stops_legacy_only_install_before_migration(layout, tmp_path):
    script = (ROOT / "install.ps1").read_text()
    block = script[
        script.index("  $HadPrevious = $false"):script.index("  function Restore-Previous")
    ]
    venv = tmp_path / "venv"
    legacy = tmp_path / "anycam-venv"
    backup = tmp_path / "venv.old"
    if layout in {"current", "both"}:
        venv.mkdir()
        (venv / "current").write_text("keep")
    if layout in {"legacy", "both"}:
        legacy.mkdir()
        (legacy / "legacy").write_text("keep")
    harness = tmp_path / "stop-before-migration.ps1"
    harness.write_text('''
$ErrorActionPreference = "Stop"
$VenvDir = $env:TEST_VENV; $LegacyVenvDir = $env:TEST_LEGACY; $BackupDir = $env:TEST_BACKUP
function Info($text) { }; function Fail($text) { throw $text }
function Stop-TailCamProcesses {
  if (Test-Path $BackupDir) { throw "Stop happened after the current venv moved" }
  Add-Content $env:TEST_CALLS "stop"
}
''' + block + 'Add-Content $env:TEST_CALLS "configure-next"\n')
    result = subprocess.run(
        ["powershell", "-NoProfile", "-NonInteractive", "-File", str(harness)],
        env=dict(os.environ, TEST_VENV=str(venv), TEST_LEGACY=str(legacy),
                 TEST_BACKUP=str(backup), TEST_CALLS=str(tmp_path / "calls")),
        text=True, capture_output=True,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    calls = (tmp_path / "calls").read_text().splitlines()
    assert calls == (["configure-next"] if layout == "fresh" else ["stop", "configure-next"])
    if layout in {"legacy", "both"}:
        assert (legacy / "legacy").read_text() == "keep"
    if layout in {"current", "both"}:
        assert (backup / "current").read_text() == "keep"
