"""`tailcam jarvis` as TailCam's side of it: what works without Jarvis's packages, and what it
tells Jarvis. What the commands themselves do is tested in tests/jarvis."""

from __future__ import annotations

import os
import subprocess
import sys
import types
from importlib import metadata
from importlib.util import find_spec
from pathlib import Path

import pytest
from typer.testing import CliRunner

from tailcam import cli, jarvis_cli
from tailcam.service import jarvis as service

COMMANDS = {
    "install", "setup", "run", "login", "logout", "brain", "pair", "token", "doctor",
    "install-service", "uninstall-service", "start", "stop", "restart",
}  # fmt: skip
ONLY_JARVIS = ("anthropic", "openai", "httpx2", "jwt", "qrcode", "tailcam.jarvis")


def jarvis(*words: str, answers: str = ""):
    return CliRunner().invoke(cli.app, ["jarvis", *words], input=answers)


@pytest.fixture(autouse=True)
def jarvis_as_it_was(monkeypatch):
    """These commands tell Jarvis about TailCam. Its own tests don't want to know."""
    for name in ("LAUNCHER", "PHONE_APP", "HOME", "START"):
        monkeypatch.setenv(f"JARVIS_{name}", "")  # so that it is put back afterwards
        monkeypatch.delenv(f"JARVIS_{name}")
    if find_spec("platformdirs"):  # else Jarvis's packages aren't here, and it can't be told
        from tailcam.jarvis import config

        monkeypatch.setattr(config, "find_tailcam", config.find_tailcam)


@pytest.fixture
def pip(monkeypatch):
    """pip that works, and a look at what it was asked."""
    asked = []

    def run(command, **kwargs):
        asked.append(command[1:])
        return subprocess.CompletedProcess(command, 0)

    monkeypatch.setattr(jarvis_cli.subprocess, "run", run)
    monkeypatch.setattr(
        "importlib.util.find_spec", lambda name: name if name == "pip" else find_spec(name)
    )
    return asked


@pytest.fixture
def hub(monkeypatch, isolated_env):
    """Jarvis itself, as far as these commands are concerned."""
    pytest.importorskip("platformdirs", reason="Jarvis's packages aren't here")
    heard = []
    module = types.ModuleType("tailcam.jarvis.cli")
    module.main = lambda words: heard.append(words) or len(heard[-1]) + 2
    monkeypatch.setitem(sys.modules, "tailcam.jarvis.cli", module)
    monkeypatch.setattr(jarvis_cli, "_missing", lambda: [])
    monkeypatch.setattr(service, "is_installed", lambda: False)
    return heard


def test_tailcam_loads_nothing_of_jarvis():
    """Not for its commands, its help or its server."""
    look = (
        "import sys, tailcam.cli, tailcam.web.app, tailcam.service.installer\n"
        "from typer.testing import CliRunner\n"
        "run = CliRunner().invoke\n"
        "assert run(tailcam.cli.app, ['jarvis', '--help']).exit_code == 0\n"
        "assert run(tailcam.cli.app, ['jarvis', 'setup', '--help']).exit_code == 0\n"
        f"print([name for name in {ONLY_JARVIS!r} if name in sys.modules])"
    )
    done = subprocess.run([sys.executable, "-c", look], capture_output=True, text=True, timeout=90)
    assert done.stdout.strip() == "[]", done.stdout + done.stderr


def test_its_packages_are_an_extra():
    """A plain TailCam must not grow by them."""
    tomllib = pytest.importorskip("tomllib")
    from pathlib import Path

    project = tomllib.loads((Path(__file__).parents[1] / "pyproject.toml").read_text())["project"]
    plain = " ".join(project["dependencies"])
    for need in project["optional-dependencies"]["jarvis"]:
        name = need.split(">")[0].split("[")[0]
        assert name == "uvicorn" or name not in plain
        assert ">=" in need and ";" not in need  # all that _missing() understands


def test_every_command_is_listed():
    done = jarvis("--help")
    assert done.exit_code == 0
    for command in COMMANDS:
        assert command in done.output
    assert "--background" not in jarvis("run", "--help").output


def test_words_and_exit_codes_pass_through(hub):
    assert jarvis("login", "chatgpt").exit_code == 4
    assert jarvis("login").exit_code == 3
    jarvis("brain", "claude-key")
    jarvis("run", "--no-tailscale", "--check")
    jarvis("run", "--background")
    jarvis("setup", "--non-interactive")
    jarvis("token", "--new")
    assert hub == [
        ["login", "chatgpt"],
        ["login"],
        ["brain", "claude-key"],
        ["run", "--no-tailscale", "--check"],
        ["run", "--background"],
        ["setup", "--non-interactive"],
        ["token", "--new"],
    ]
    assert jarvis("token").exit_code == 2 and len(hub) == 7


def test_jarvis_is_told_about_this_tailcam(hub, monkeypatch, isolated_env):
    from tailcam.config import AppConfig
    from tailcam.jarvis.config import Config, tailcam_url

    monkeypatch.delenv("TAILCAM_URL", raising=False)
    config = AppConfig()
    config.server.port = 9123
    config.save()
    jarvis("doctor")
    assert os.environ["JARVIS_LAUNCHER"] == "tailcam jarvis"
    assert tailcam_url(Config()) == "http://127.0.0.1:9123"
    config.server.port = 9124  # moved, while Jarvis goes on running
    config.save()
    assert tailcam_url(Config()) == "http://127.0.0.1:9124"
    assert os.environ["JARVIS_HOME"] == str((isolated_env / "data").resolve() / "jarvis")
    assert "JARVIS_START" not in os.environ


def test_the_settings_folder(hub, monkeypatch):
    """The same one wherever a command is typed, and the one a Windows task was told."""
    monkeypatch.setenv("TAILCAM_DATA_DIR", "~/cams")
    jarvis("doctor")
    assert os.environ["JARVIS_HOME"] == str(Path("~/cams").expanduser().resolve() / "jarvis")
    jarvis("run", "--background", "--home", "/srv/jarvis")
    assert os.environ["JARVIS_HOME"] == "/srv/jarvis" and hub[-1] == ["run", "--background"]


@pytest.mark.parametrize(
    ("host", "address"),
    [
        ("127.0.0.1", "http://127.0.0.1:8088"),
        ("0.0.0.0", "http://127.0.0.1:8088"),
        ("::", "http://[::1]:8088"),
        ("192.168.1.9", "http://192.168.1.9:8088"),
    ],
)
def test_where_tailcam_listens(isolated_env, monkeypatch, host, address):
    from tailcam.config import AppConfig

    monkeypatch.delenv("TAILCAM_URL", raising=False)
    config = AppConfig()
    config.server.host = host
    config.save()
    assert jarvis_cli._tailcam_url() == address
    monkeypatch.setenv("TAILCAM_URL", "http://127.0.0.1:7000")
    assert jarvis_cli._tailcam_url() == "http://127.0.0.1:7000"


@pytest.mark.parametrize("line", ["port = 'abc'", "host = 5", "port = ", "host = ['a']"])
def test_where_tailcam_listens_with_a_mistake_in_its_settings(isolated_env, monkeypatch, line):
    """Jarvis asks this all the time, and a recording of its own may be running meanwhile."""
    from tailcam import paths

    monkeypatch.delenv("TAILCAM_URL", raising=False)
    paths.config_file().parent.mkdir(parents=True, exist_ok=True)
    paths.config_file().write_text(f"[server]\n{line}\n")
    assert jarvis_cli._tailcam_url() == "http://127.0.0.1:8088"


def test_without_its_packages(monkeypatch, pip, isolated_env):
    monkeypatch.setattr(jarvis_cli, "_missing", lambda: ["openai"])
    monkeypatch.setattr(service, "is_installed", lambda: False)
    for words in (["setup"], ["doctor"], ["install-service"], ["start"]):
        done = jarvis(*words)
        assert done.exit_code == 1
        if words != ["start"]:
            assert "tailcam jarvis install" in done.output
    assert jarvis("run", "--background").exit_code == 78  # so that systemd doesn't try for ever
    assert pip == []


def test_offered_in_a_window(monkeypatch, pip, isolated_env):
    """One yes, and the command goes on by itself."""
    answers = iter([["openai"], []])
    monkeypatch.setattr(jarvis_cli, "_missing", lambda: next(answers))
    monkeypatch.setattr(jarvis_cli.sys, "argv", ["tailcam", "jarvis", "setup"])
    monkeypatch.setattr(jarvis_cli.typer, "confirm", lambda *args, **kwargs: True)
    monkeypatch.setattr(jarvis_cli.sys, "stdin", types.SimpleNamespace(isatty=lambda: True))
    with pytest.raises(jarvis_cli.typer.Exit) as done:
        jarvis_cli._need_packages(1)
    assert done.value.exit_code == 0
    assert pip == [
        ["-m", "pip", "install", f"tailcam[jarvis]=={metadata.version('tailcam')}"],
        ["-m", "tailcam", "jarvis", "setup"],
    ]


@pytest.mark.skipif(sys.platform == "win32", reason="Ctrl+C can't be sent to one program there")
def test_ctrl_c_lets_jarvis_finish(monkeypatch):
    """It has to end its session and leave the tailnet. Ctrl+C goes to both programs."""
    ending = """
import signal, sys, time
try:
    signal.pause()
except KeyboardInterrupt:
    time.sleep(1)
    sys.exit(5)
"""
    run = subprocess.run

    def both(command, **kwargs):
        program = subprocess.Popen([sys.executable, "-c", ending])
        run(["sh", "-c", f"sleep 1; kill -INT {os.getpid()} {program.pid}"])
        return types.SimpleNamespace(returncode=program.wait(10))

    monkeypatch.setattr(jarvis_cli.subprocess, "run", both)
    with pytest.raises(jarvis_cli.typer.Exit) as done:
        jarvis_cli._start_again()
    assert done.value.exit_code == 5


def test_nobody_there_to_answer(monkeypatch, pip, isolated_env, capsys):
    """Windows says its null device is a terminal, and then there is no answer to read."""

    def nobody(*args, **kwargs):
        raise jarvis_cli.typer.Abort

    monkeypatch.setattr(jarvis_cli, "_missing", lambda: ["openai"])
    monkeypatch.setattr(jarvis_cli.typer, "confirm", nobody)
    monkeypatch.setattr(jarvis_cli.sys, "stdin", types.SimpleNamespace(isatty=lambda: True))
    with pytest.raises(jarvis_cli.typer.Exit) as done:
        jarvis_cli._need_packages(1)
    assert done.value.exit_code == 1 and pip == []
    assert "tailcam jarvis install" in capsys.readouterr().out


def test_install(monkeypatch, pip, isolated_env):
    monkeypatch.setattr(jarvis_cli, "_missing", lambda: [])
    monkeypatch.setattr(service, "is_installed", lambda: False)
    done = jarvis("install")
    assert done.exit_code == 0 and "tailcam jarvis setup" in done.output
    assert "tailcam restart" not in done.output
    versions = iter([["0.115", "0.41", "0.34"], ["0.160", "1.7", "0.50"]])
    monkeypatch.setattr(jarvis_cli, "_versions", lambda: next(versions))
    assert "tailcam restart" in jarvis("install").output  # it shares those packages
    monkeypatch.setattr(jarvis_cli, "_versions", lambda: [])
    monkeypatch.setattr(jarvis_cli, "_missing", lambda: ["openai"])
    done = jarvis("install")
    assert done.exit_code == 1 and "-m pip install" in done.output
    if sys.platform != "win32":  # zsh would look for files called tailcamj, tailcama, ...
        assert f"'tailcam[jarvis]=={metadata.version('tailcam')}'" in done.output


@pytest.mark.parametrize("uv", ["/usr/bin/uv", None])
def test_install_without_pip(monkeypatch, pip, isolated_env, uv):
    """uv makes environments like that, and pipx does too where there is uv."""
    monkeypatch.setattr(jarvis_cli, "_missing", lambda: ["openai"])
    monkeypatch.setattr("importlib.util.find_spec", lambda name: None)
    monkeypatch.setattr(jarvis_cli.shutil, "which", lambda name: uv)
    done = jarvis("install")
    package = f"tailcam[jarvis]=={metadata.version('tailcam')}"
    if uv:
        assert pip == [["pip", "install", "--python", sys.executable, package]]
    else:
        assert pip == [["-m", "ensurepip"], ["-m", "pip", "install", package]]
    assert done.exit_code == 1 and "pipx inject tailcam" in done.output


def test_install_with_a_service_that_does_not_come_back(monkeypatch, pip, isolated_env):
    monkeypatch.setattr(jarvis_cli, "_missing", lambda: [])
    monkeypatch.setattr(service, "is_installed", lambda: True)
    monkeypatch.setattr(service, "restart", lambda: False)
    done = jarvis("install")
    assert done.exit_code == 1 and "tailcam jarvis restart" in done.output


def test_stop_while_jarvis_also_runs_in_a_window(hub, monkeypatch):
    """That one keeps its address in the tailnet: the phone would lose it otherwise."""
    from tailcam.jarvis import config

    left = []
    module = sys.modules["tailcam.jarvis.cli"]
    module.tailscale = lambda store: types.SimpleNamespace(stop_sharing=lambda: left.append(1))
    monkeypatch.setattr(config, "Store", lambda: None)
    monkeypatch.setattr(service, "is_installed", lambda: True)
    monkeypatch.setattr(service, "stop", lambda: True)
    clock = iter(range(100))
    monkeypatch.setattr(jarvis_cli.time, "monotonic", lambda: next(clock))
    monkeypatch.setattr(jarvis_cli.time, "sleep", lambda seconds: None)
    module.answers = lambda store: True
    done = jarvis("stop")
    assert done.exit_code == 1 and "in a window" in done.output and not left
    module.answers = lambda store: False
    done = jarvis("stop")
    assert done.exit_code == 0 and "has stopped" in done.output and left


@pytest.mark.parametrize("command", ["stop", "uninstall-service", "install-service"])
def test_a_service_that_does_not_stop(hub, monkeypatch, command):
    from tailcam.jarvis import config

    store = types.SimpleNamespace(secrets=types.SimpleNamespace(token="t"))
    monkeypatch.setattr(config, "Store", lambda: store)
    monkeypatch.setattr(jarvis_cli, "_store", lambda: store)
    module = sys.modules["tailcam.jarvis.cli"]
    module.answers = lambda store: True
    module.show_pairing = lambda store: pytest.fail("went on")
    monkeypatch.setattr(service, "is_installed", lambda: True)
    monkeypatch.setattr(service, "stop", lambda: False)
    monkeypatch.setattr(service, "uninstall", lambda: pytest.fail("nobody could stop it then"))
    done = jarvis(command)
    assert done.exit_code == 1 and jarvis_cli.CANT_STOP in done.output
    assert "runs in a window." not in done.output and "running in a window" not in done.output


def test_a_service_that_never_worked_can_be_removed(hub, monkeypatch, isolated_env):
    """On Linux without systemd: nothing can be stopped there, and nothing is running."""
    module = sys.modules["tailcam.jarvis.cli"]
    module.answers = lambda store: False
    module.tailscale = lambda store: types.SimpleNamespace(stop_sharing=lambda: None)
    monkeypatch.setattr(service, "is_installed", lambda: True)
    monkeypatch.setattr(service, "stop", lambda: False)
    monkeypatch.setattr(service, "uninstall", lambda: "Removed the Jarvis service.")
    done = jarvis("uninstall-service")
    assert done.exit_code == 0 and "Removed" in done.output


def test_what_is_missing(monkeypatch):
    have = {"anthropic": "2.25.0", "openai": "3.9", "uvicorn": "0.50.1"}

    def version(name):
        if name not in have:
            raise metadata.PackageNotFoundError(name)
        return have[name]

    monkeypatch.setattr(
        metadata,
        "requires",
        lambda name: [
            "fastapi~=0.115",
            'aiortc>=1.14; extra == "jarvis-dev"',
            'anthropic<3,>=2.25; extra == "jarvis"',
            "openai[realtime]<4,>=3.76; extra == 'jarvis'",
            'qrcode<9,>=8; extra == "jarvis"',
            'uvicorn<1,>=0.40; extra == "jarvis"',
        ],
    )
    monkeypatch.setattr(metadata, "version", version)
    assert jarvis_cli._missing() == ["openai", "qrcode"]


def test_the_service_goes_without_the_packages(monkeypatch, isolated_env):
    """They may be gone already when somebody cleans up."""
    monkeypatch.setitem(sys.modules, "tailcam.jarvis.config", None)
    monkeypatch.setattr(service, "uninstall", lambda: "Removed the Jarvis service.")
    done = jarvis("uninstall-service")
    assert done.exit_code == 0 and done.output == "Removed the Jarvis service.\n"


def test_control_needs_the_service(monkeypatch, isolated_env):
    monkeypatch.setattr(service, "is_installed", lambda: False)
    for command in ("start", "stop", "restart"):
        done = jarvis(command)
        assert done.exit_code == 1 and "install-service" in done.output
