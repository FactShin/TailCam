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
def test_home_flags_are_saved_before_the_service_starts(platform, tmp_path, isolated_env):
    script = (ROOT / f"install-{platform}.sh").read_text()
    start = script.index("configure_node() {")
    body = "set -eu\n" + script[start:script.index("\ninstall_tailcam()", start)]
    venv = tmp_path / "venv"
    (venv / "bin").mkdir(parents=True)
    executable(
        venv / "bin/tailcam", f'#!/bin/sh\nexec {shlex.quote(sys.executable)} -m tailcam "$@"\n'
    )
    env = dict(os.environ, VENV_DIR=str(venv), PRESET="", NODE_NAME="", PORT="",
               NONINTERACTIVE="1", DO_HOMEKIT="0", DO_HOMEASSISTANT="0")
    from tailcam.config import AppConfig

    subprocess.run(["bash", "-c", body + "\nconfigure_node\n"], env=env, check=True)
    config = AppConfig.load()
    assert not config.homekit.enabled and not config.homeassistant.discover
    # A later run without the flags must not turn them back on.
    env.update(DO_HOMEKIT="1", DO_HOMEASSISTANT="1")
    subprocess.run(["bash", "-c", body + "\nconfigure_node\n"], env=env, check=True)
    config = AppConfig.load()
    assert not config.homekit.enabled and not config.homeassistant.discover


@pytest.mark.parametrize("platform", ["linux", "macos"])
@pytest.mark.parametrize("unattended", ["0", "1"])
def test_home_network_steps_never_fail_the_install(platform, unattended, tmp_path):
    script = (ROOT / f"install-{platform}.sh").read_text()
    start = script.index("open_home_network() {")
    body = script[start:script.index("\n# --- AI motion", start)]
    executable(tmp_path / "tailcam", '#!/bin/sh\necho "$*" >> "$CALLS"\nexit 1\n')
    env = dict(os.environ, TAILCAM_BIN=str(tmp_path / "tailcam"), CALLS=str(tmp_path / "calls"),
               NONINTERACTIVE=unattended, DO_SERVICE="1", DO_HOMEKIT="1", DO_HOMEASSISTANT="0")
    run = "set -eu\nlog() { :; }\n" + body + "\nopen_home_network\nshow_home_summary\n"
    subprocess.run(["bash", "-c", run], env=env, check=True, capture_output=True)
    first, last = (tmp_path / "calls").read_text().splitlines()
    assert first == "network-setup" + (" --non-interactive" if unattended == "1" else "")
    assert last == "network-setup --summary"
    env["DO_HOMEKIT"] = "0"
    (tmp_path / "calls").unlink()
    subprocess.run(["bash", "-c", run], env=env, check=True, capture_output=True)
    assert not (tmp_path / "calls").exists()
    # The firewall comes after the new service proved itself, the summary last.
    driver = script[script.index('trap \'rc=$?'):]
    assert driver.index("\nsetup_service\n") < driver.index("\nopen_home_network\n")
    assert driver.index('"$TAILCAM_BIN" status') < driver.index("show_home_summary")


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


@pytest.mark.parametrize("answer,kept", [("y", False), ("", True)])
def test_linux_uninstaller_shows_its_question_and_uses_the_answer(tmp_path, answer, kept):
    data = tmp_path / ".local/share/tailcam"
    venv = data / "venv/bin"
    venv.mkdir(parents=True)
    executable(venv / "tailcam", '#!/bin/sh\necho "$*" >> "$CALLS"\n')
    env = dict(os.environ, HOME=str(tmp_path), CALLS=str(tmp_path / "calls"))
    env.pop("TAILCAM_DATA_DIR", None)
    script = (ROOT / "uninstall-linux.sh").read_text().replace("[ -t 0 ]", "true")
    result = subprocess.run(
        ["bash", "-c", "systemctl() { :; }\n" + script], env=env, input=answer + "\n",
        text=True, capture_output=True, timeout=30,
    )
    assert result.returncode == 0, result.stderr
    assert f"Delete stored media and database at {data}?" in result.stderr
    assert data.exists() is kept
    # The firewall rules go while TailCam is still there to remember them.
    calls = (tmp_path / "calls").read_text().splitlines()
    assert calls[:2] == ["network-setup --remove", "uninstall-service"]


def test_linux_uninstaller_leaves_a_way_to_remove_the_firewall_rules(tmp_path):
    venv = tmp_path / ".local/share/tailcam/venv/bin"
    venv.mkdir(parents=True)
    executable(venv / "tailcam", '#!/bin/sh\n[ "$1" != network-setup ] || '
                                 '{ echo "Run tailcam network-setup"; exit 1; }\n')
    executable(venv / "python", f'#!/bin/sh\nexec {shlex.quote(sys.executable)} "$@"\n')
    (tmp_path / "firewall.json").write_text('{"firewall": "ufw", "ports": ["tcp/51826"]}')
    env = dict(os.environ, HOME=str(tmp_path), TAILCAM_CONFIG_DIR=str(tmp_path))
    env.pop("TAILCAM_DATA_DIR", None)
    script = (ROOT / "uninstall-linux.sh").read_text()
    result = subprocess.run(
        ["bash", "-c", "systemctl() { :; }\n" + script], env=env, stdin=subprocess.DEVNULL,
        text=True, capture_output=True, timeout=60, start_new_session=True,
    )
    assert result.returncode == 0, result.stderr
    assert not venv.exists() and "network-setup" not in result.stdout
    assert result.stdout.endswith("""To remove them, run:
sudo ufw delete allow proto tcp from 10.0.0.0/8 to any port 51826
sudo ufw delete allow proto tcp from 172.16.0.0/12 to any port 51826
sudo ufw delete allow proto tcp from 192.168.0.0/16 to any port 51826
""")


def docker_calls(tmp_path):
    return [json.loads(line) for line in (tmp_path / "calls").read_text().splitlines()]


@pytest.mark.parametrize("capture", [True, False])
def test_docker_default_keeps_its_own_network_and_says_what_is_missing(tmp_path, capture):
    result = subprocess.run(
        ["bash", str(ROOT / "install-docker.sh"), "--port", "9000"],
        env=mock_docker(tmp_path, capture=capture), text=True, capture_output=True,
    )
    assert result.returncode == 0, result.stderr
    runtime = next(c for c in docker_calls(tmp_path) if c[:2] == ["run", "-d"])
    assert runtime[runtime.index("-p") + 1] == "9000:8088" and "--network" not in runtime
    # A hub has no cameras to show, so there is nothing to miss.
    assert ("--host-network" in result.stdout) is capture


def test_docker_host_network_reaches_the_home_network(tmp_path):
    result = subprocess.run(
        ["bash", str(ROOT / "install-docker.sh"), "--host-network", "--port", "9000",
         "--authkey", "tskey-x", "--no-homekit"],
        env=mock_docker(tmp_path, capture=True), text=True, capture_output=True,
    )
    assert result.returncode == 0, result.stderr
    calls = docker_calls(tmp_path)
    runtime = next(c for c in calls if c[:2] == ["run", "-d"])
    assert runtime[runtime.index("--network") + 1] == "host" and "-p" not in runtime
    # Never change the host's own network from inside the container.
    assert "NET_ADMIN" not in runtime and "c 10:200 rwm" not in runtime
    setup = next(c for c in calls if "--rm" in c)
    assert "TAILCAM_INNER_PORT=9000" in setup and "TAILCAM_SETUP_HOMEKIT=0" in setup
    assert "TAILCAM_SETUP_HOMEASSISTANT=" in setup
    assert calls[-1] == ["exec", "tailcam", "tailcam", "network-setup", "--summary"]


def test_docker_desktop_refuses_host_network_before_changing_anything(tmp_path):
    env = mock_docker(tmp_path)
    executable(tmp_path / "bin/uname", "#!/bin/sh\necho Darwin\n")
    result = subprocess.run(
        ["bash", str(ROOT / "install-docker.sh"), "--host-network"],
        env=env, text=True, capture_output=True,
    )
    assert result.returncode == 2 and "without Docker" in result.stderr
    assert [c[0] for c in docker_calls(tmp_path)] == ["info"]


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


@pytest.mark.parametrize(
    "script", ["install-linux.sh", "install-macos.sh", "install-docker.sh", "docker/entrypoint.sh"]
)
def test_shell_syntax(script):
    subprocess.run(["bash", "-n", str(ROOT / script)], check=True)
