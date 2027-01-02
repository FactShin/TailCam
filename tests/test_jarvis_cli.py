"""`tailcam jarvis` as TailCam's side of it: what works without Jarvis's packages, and what it
tells Jarvis. What the commands themselves do is tested in tests/jarvis."""

from __future__ import annotations

import subprocess
import sys
import types
from importlib import metadata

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


@pytest.fixture
def pip(monkeypatch):
    """pip that works, and a look at what it was asked."""
    asked = []

    def run(command, **kwargs):
        asked.append(command[1:])
        return subprocess.CompletedProcess(command, 0)

    monkeypatch.setattr(jarvis_cli.subprocess, "run", run)
    return asked


@pytest.fixture
def hub(monkeypatch, isolated_env):
    """Jarvis itself, as far as these commands are concerned."""
    heard = []
    module = types.ModuleType("tailcam.jarvis.cli")
    module.main = lambda words: heard.append(words) or len(heard[-1]) + 2
    monkeypatch.setitem(sys.modules, "tailcam.jarvis.cli", module)
    monkeypatch.setattr(jarvis_cli, "_missing", lambda: [])
    monkeypatch.setattr(service, "is_installed", lambda: False)
    for name in ("LAUNCHER", "PHONE_APP", "TAILCAM_URL", "HOME", "START"):
        monkeypatch.setenv(f"JARVIS_{name}", "")
        monkeypatch.delenv(f"JARVIS_{name}")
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

    config = AppConfig()
    config.server.port = 9123
    config.save()
    jarvis("doctor")
    import os

    assert os.environ["JARVIS_LAUNCHER"] == "tailcam jarvis"
    assert os.environ["JARVIS_TAILCAM_URL"] == "http://127.0.0.1:9123"
    assert os.environ["JARVIS_HOME"] == str((isolated_env / "data").resolve() / "jarvis")
    assert "JARVIS_START" not in os.environ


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
        ["-m", "pip", "install", "tailcam[jarvis]"],
        ["-m", "tailcam", "jarvis", "setup"],
    ]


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
    assert done.exit_code == 1 and "-m pip install tailcam[jarvis]" in done.output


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


def test_control_needs_the_service(monkeypatch, isolated_env):
    monkeypatch.setattr(service, "is_installed", lambda: False)
    for command in ("start", "stop", "restart"):
        done = jarvis(command)
        assert done.exit_code == 1 and "install-service" in done.output
