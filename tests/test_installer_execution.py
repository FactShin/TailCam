"""Run real shell installer paths with OS/package-manager boundaries replaced."""

from __future__ import annotations

import json
import os
import shlex
import subprocess
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).parents[1]
pytestmark = pytest.mark.skipif(sys.platform == "win32", reason="POSIX shell installer")


def executable(path, text):
    path.write_text(text, encoding="utf-8")
    path.chmod(0o755)


@pytest.mark.parametrize("platform", ["linux", "macos"])
def test_installer_setup_uses_shared_config_and_preserves_reruns(platform, tmp_path, isolated_env):
    script = (ROOT / f"install-{platform}.sh").read_text()
    # Exercise the actual function on the installed Python package. Never run the
    # top-level OS driver, touch real services, or use the developer's HOME.
    start = script.index("configure_node() {")
    end = script.index("\ninstall_tailcam()", start)
    venv = tmp_path / "venv"
    (venv / "bin").mkdir(parents=True)
    executable(
        venv / "bin/tailcam", f'#!/bin/sh\nexec {shlex.quote(sys.executable)} -m tailcam "$@"\n'
    )
    env = dict(
        os.environ,
        VENV_DIR=str(venv),
        PRESET="hub",
        NODE_NAME="Workshop hub",
        PORT="9123",
        NONINTERACTIVE="1",
    )
    body = "set -eu\n" + script[start:end] + "\nconfigure_node\n"
    result = subprocess.run(["bash", "-c", body], env=env, text=True, capture_output=True)
    assert result.returncode == 0, result.stderr
    from tailcam import paths
    from tailcam.config import AppConfig

    assert AppConfig.load().node.roles == []
    assert AppConfig.load().server.port == 9123
    original = paths.config_file().read_bytes()
    env.update(PRESET="", NODE_NAME="", PORT="")
    result = subprocess.run(["bash", "-c", body], env=env, text=True, capture_output=True)
    assert result.returncode == 0, result.stderr
    assert paths.config_file().read_bytes() == original
    env["PRESET"] = "typo"
    result = subprocess.run(["bash", "-c", body], env=env, text=True, capture_output=True)
    assert result.returncode != 0
    assert paths.config_file().read_bytes() == original


@pytest.mark.parametrize("platform", ["linux", "macos"])
def test_failed_config_restores_install_but_never_starts_old_service(platform, tmp_path):
    script = (ROOT / f"install-{platform}.sh").read_text()
    start = script.index("rollback_install() {")
    end = script.index("\n# Remove a pre-rename", start)
    venv = tmp_path / "venv"
    venv.mkdir()
    (venv / "previous").write_text("keep")
    fake_python = tmp_path / "python"
    executable(
        fake_python,
        """#!/bin/sh
while [ "$#" -gt 1 ]; do shift; done
mkdir -p "$1/bin"
printf '#!/bin/sh\nexit 0\n' > "$1/bin/pip"
chmod +x "$1/bin/pip"
""",
    )
    service_calls = tmp_path / "services"
    body = (
        "set -eu\n"
        + script[start:end]
        + """
log() { :; }; warn() { :; }; err() { :; }
have() { return 1; }
configure_node() { return 1; }
systemctl() { printf '%s\n' "$*" >> "$SERVICE_CALLS"; }
launchctl() { printf '%s\n' "$*" >> "$SERVICE_CALLS"; }
install_tailcam
"""
    )
    env = dict(
        os.environ,
        VENV_DIR=str(venv),
        REF="",
        VERSION="1.9.1",
        DO_DESKTOP="0",
        PYTHON=str(fake_python),
        SERVICE_CALLS=str(service_calls),
        HOME=str(tmp_path),
    )
    result = subprocess.run(["bash", "-c", body], env=env, text=True, capture_output=True)
    assert result.returncode != 0
    assert (venv / "previous").read_text() == "keep"
    calls = service_calls.read_text()
    assert "--user start" not in calls and not calls.startswith("load ")


def mock_docker(tmp_path, *, capture=False, failure=False):
    bindir = tmp_path / "bin"
    bindir.mkdir()
    executable(
        bindir / "docker",
        f"""#!{sys.executable}
import json, os, sys
args=sys.argv[1:]
with open(os.environ["CALLS"],"a") as f: f.write(json.dumps(args)+"\\n")
if args[:2]==["image","inspect"]: print("ghcr.io/factshin/tailcam@sha256:"+"a"*64)
if args and args[0]=="run" and "--rm" in args:
    print("capture={int(capture)}")
    sys.exit({int(failure)})
""",
    )
    executable(bindir / "uname", '#!/bin/sh\nprintf "Linux\\n"\n')
    # Use ordinary shell helpers but never a real Docker daemon.
    return dict(
        os.environ,
        PATH=str(bindir) + os.pathsep + os.environ["PATH"],
        CALLS=str(tmp_path / "calls"),
    )


@pytest.mark.parametrize("preset,capture", [("hub", False), ("storage", False), ("camera", True)])
def test_docker_mounts_follow_saved_roles_and_use_immutable_image(tmp_path, preset, capture):
    env = mock_docker(tmp_path, capture=capture)
    result = subprocess.run(
        ["bash", str(ROOT / "install-docker.sh"), "--preset", preset, "--no-tailscale"],
        env=env,
        text=True,
        capture_output=True,
    )
    assert result.returncode == 0, result.stderr
    calls = [json.loads(line) for line in (tmp_path / "calls").read_text().splitlines()]
    runtime = next(c for c in calls if c[:2] == ["run", "-d"])
    assert ("/dev:/dev" in runtime) is capture
    assert ("c 81:* rmw" in runtime) is capture
    assert "@sha256:" in runtime[-1]
    assert ("TAILCAM_PRESET=" + preset) in next(c for c in calls if "--rm" in c)


def test_docker_setup_failure_does_not_stop_or_delete_existing_container(tmp_path):
    env = mock_docker(tmp_path, failure=True)
    result = subprocess.run(
        ["bash", str(ROOT / "install-docker.sh"), "--preset", "hub"],
        env=env,
        text=True,
        capture_output=True,
    )
    assert result.returncode != 0
    calls = [json.loads(line) for line in (tmp_path / "calls").read_text().splitlines()]
    assert not any(c[0] in {"stop", "rm", "rename"} for c in calls)


UNINSTALL = {
    "linux": {
        "jarvis": ".config/systemd/user/tailcam-jarvis.service",
        "data": ".local/share/tailcam",
        "settings": ".local/share/jarvis-hub",
    },
    "macos": {
        "jarvis": "Library/LaunchAgents/com.tailcam.jarvis.plist",
        "data": "Library/Application Support/TailCam",
        "settings": "Library/Application Support/jarvis-hub",
    },
}


def run_uninstaller(platform, tmp_path, *answers, command_works=True, **env):
    """The whole script, in a home of its own, with the answers typed on a terminal."""
    import pty

    home, bindir = tmp_path / "home", tmp_path / "bin"
    bindir.mkdir()
    for name in ("systemctl", "launchctl", "loginctl", "tailscale", "sudo"):
        executable(bindir / name, f'''#!/bin/sh
echo "{name} $*" >> "$CALLS"
if [ "{name} $*" = "tailscale serve status" ]; then echo "https://box.ts.net:8444 (tailnet)"; fi
''')
    tailcam = home / ".local/share/tailcam/venv/bin/tailcam"
    tailcam.parent.mkdir(parents=True)
    # Reading stdin would swallow the answers, or the script itself under `curl | bash`.
    executable(tailcam, f'''#!/bin/sh
echo "tailcam $*" >> "$CALLS"
if [ "$*" = "jarvis uninstall-service" ]; then
    cat > /dev/null
    {'rm -f "$HOME/' + UNINSTALL[platform]["jarvis"] + '"' if command_works else "exit 1"}
fi
''')
    variables = {k: v for k, v in os.environ.items()
                 if not k.startswith(("TAILCAM_", "ANYCAM_", "JARVIS_", "XDG_"))}
    variables.update(HOME=str(home), CALLS=str(tmp_path / "calls"), **env)
    variables["PATH"] = f"{bindir}{os.pathsep}/usr/bin{os.pathsep}/bin"
    terminal, stdin = pty.openpty()
    try:
        os.write(terminal, "".join(answer + "\n" for answer in answers).encode())
        result = subprocess.run(
            ["bash", str(ROOT / f"uninstall-{platform}.sh")], env=variables, stdin=stdin,
            text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=30,
        )
    finally:
        os.close(terminal)
        os.close(stdin)
    assert result.returncode == 0, result.stdout
    assert not tailcam.exists()
    return result.stdout, (tmp_path / "calls").read_text().splitlines()


@pytest.mark.parametrize("platform", ["linux", "macos"])
@pytest.mark.parametrize("command_works", [True, False])
def test_uninstaller_removes_jarvis_service_before_the_venv(platform, command_works, tmp_path):
    service = tmp_path / "home" / UNINSTALL[platform]["jarvis"]
    service.parent.mkdir(parents=True)
    service.write_text("registered")
    settings = tmp_path / "home" / UNINSTALL[platform]["settings"]
    settings.mkdir(parents=True)
    (settings / "secrets.json").write_text("{}")
    # One answer per question: TailCam's data (only Linux has it next to the venv), then Jarvis.
    answers = ["n"] * (platform == "linux") + [""]
    output, calls = run_uninstaller(platform, tmp_path, *answers, command_works=command_works)
    assert calls[0] == "tailcam jarvis uninstall-service"
    assert "tailcam uninstall-service" in calls
    assert not service.exists()
    by_hand = {
        "linux": "systemctl --user disable --now tailcam-jarvis.service",
        "macos": f"launchctl unload {service}",
    }[platform]
    assert (by_hand in calls) is not command_works
    assert ("tailscale serve --https=8444 off" in output) is not command_works
    # No answer means no.
    assert f"Delete Jarvis's settings, API keys and notes at {settings}? [y/N]" in output
    assert (settings / "secrets.json").exists()


@pytest.mark.parametrize("platform", ["linux", "macos"])
@pytest.mark.parametrize("media, keys", [("n", "y"), ("y", "n"), ("y", "y")])
def test_uninstaller_asks_about_media_and_keys_separately(platform, media, keys, tmp_path):
    home = tmp_path / "home"
    data, settings = (home / UNINSTALL[platform][name] for name in ("data", "settings"))
    for folder in (data, settings):
        folder.mkdir(parents=True)
        (folder / "file").write_text("keep")
    output, calls = run_uninstaller(platform, tmp_path, media, keys)
    assert f"Delete stored media and database at {data}? [y/N]" in output
    assert (data / "file").exists() is (media == "n")
    assert (settings / "file").exists() is (keys == "n")
    # No Jarvis service was registered, so nothing was called for one.
    assert not any("jarvis" in call for call in calls)


@pytest.mark.parametrize("platform", ["linux", "macos"])
@pytest.mark.parametrize("answers, left", [(["y"], []), (["n", "y"], ["data"]), (
    ["n", "n"], ["data", "data/jarvis"])])
def test_uninstaller_says_when_the_keys_are_inside_tailcams_folder(
    platform, answers, left, tmp_path
):
    # With TAILCAM_DATA_DIR, Jarvis keeps its settings in there.
    data = tmp_path / "my data"
    (data / "jarvis").mkdir(parents=True)
    answers = [answers[0], *["n"] * (platform == "linux"), *answers[1:]]
    output, _ = run_uninstaller(platform, tmp_path, *answers, TAILCAM_DATA_DIR=str(data))
    question = f"Delete stored media and database at {data}?"
    assert f"{question} Jarvis's settings and API keys are in there too. [y/N]" in output
    assert [n for n in ("data", "data/jarvis") if (tmp_path / f"my {n}").exists()] == left


@pytest.mark.parametrize("platform", ["linux", "macos"])
def test_uninstaller_never_mentions_jarvis_without_it(platform, tmp_path):
    output, calls = run_uninstaller(platform, tmp_path, "n")
    assert "jarvis" not in (output + "".join(calls)).lower()


@pytest.mark.parametrize("script", [
    "install-linux.sh", "install-macos.sh", "install-docker.sh", "docker/entrypoint.sh",
    "uninstall-linux.sh", "uninstall-macos.sh",
])
def test_shell_syntax(script):
    subprocess.run(["bash", "-n", str(ROOT / script)], check=True)
