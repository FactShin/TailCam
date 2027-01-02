"""Logging in, saving keys and choosing the brain from the command line."""

from __future__ import annotations

from collections.abc import Callable
from pathlib import Path

import pytest

from tailcam.jarvis import accounts, cli
from tailcam.jarvis.brains import claude_key
from tailcam.jarvis.config import ConfigError, Store
from tailcam.jarvis.redact import redact

from .conftest import CLAUDE_KEY, KEY, PLAN, FakeClaude

Answers = Callable[..., None]


@pytest.fixture
def store(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Store:
    monkeypatch.setenv("JARVIS_HOME", str(tmp_path / "home"))
    monkeypatch.setenv("JARVIS_OPENAI_BASE_URL", "http://127.0.0.1:9/v1")
    monkeypatch.setenv("JARVIS_ANTHROPIC_BASE_URL", "http://127.0.0.1:9")
    made = Store()
    made.save_secrets(openai_key=KEY)
    return made


@pytest.fixture
def types(monkeypatch: pytest.MonkeyPatch) -> Answers:
    def answers(*given: str) -> None:
        left = list(given)
        monkeypatch.setattr("getpass.getpass", lambda prompt: left.pop(0))
        monkeypatch.setattr("builtins.input", lambda prompt: left.pop(0))

    return answers


def test_login_with_the_claude_plan(store: Store, program: FakeClaude, capsys: pytest.CaptureFixture[str]) -> None:
    program.plays(auth={"loggedIn": False})
    assert cli.main(["login", "claude"]) == 0
    said = capsys.readouterr().out
    assert "signed in as owner@example.com, on the max plan" in said and "thinks with your Claude login" in said
    assert store.config.brain == "claude"
    assert ["login"] in program.seen("auth")
    assert not [name for name in program.seen("env")[0] if name.startswith(("ANTHROPIC", "CLAUDE"))]
    # Nothing of the login is kept here.
    assert "owner@example.com" not in "".join(path.read_text() for path in store.home.iterdir())

    before = len(program.seen("auth"))
    assert cli.main(["login", "claude"]) == 0
    assert ["login"] not in program.seen("auth")[before:]  # signed in already


def test_the_claude_login_is_called_off(store: Store, program: FakeClaude, capsys: pytest.CaptureFixture[str]) -> None:
    program.plays(auth={"loggedIn": False}, after_login={"loggedIn": False})
    assert cli.main(["login", "claude"]) == 1
    said = capsys.readouterr().out
    assert "isn't signed in" in said and "thinks with your OpenAI API key" in said
    assert store.config.brain == "openai-key"


def test_claude_code_is_not_installed(
    store: Store, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    monkeypatch.setattr("tailcam.jarvis.brains.claude_login.program", lambda: "")
    assert cli.main(["login", "claude"]) == 1
    assert "claude.ai/install" in capsys.readouterr().out


def test_login_with_an_anthropic_key(store: Store, types: Answers, capsys: pytest.CaptureFixture[str]) -> None:
    types(KEY, CLAUDE_KEY)
    assert cli.main(["login", "claude-key"]) == 0
    said = capsys.readouterr().out
    assert "doesn't look like an Anthropic key" in said and "Saved, but: This computer can't reach Anthropic" in said
    assert CLAUDE_KEY not in said
    assert store.secrets.anthropic_key == CLAUDE_KEY and store.config.brain == "claude-key"

    types(CLAUDE_KEY, "")
    assert cli.main(["login", "openai-key"]) == 0  # an Anthropic key is no OpenAI key; Enter keeps the saved one
    assert store.secrets.openai_key == KEY and store.config.brain == "openai-key"


def test_a_refused_key_is_asked_again(
    store: Store, types: Answers, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    async def check(key: str, model: str) -> str:
        return claude_key.BAD_KEY if key.endswith("typo") else ""

    monkeypatch.setattr(claude_key, "check_key", check)
    types(CLAUDE_KEY + "typo", CLAUDE_KEY)
    assert cli.main(["login", "claude-key"]) == 0
    assert "does not accept that key" in capsys.readouterr().out and store.secrets.anthropic_key == CLAUDE_KEY


def test_choosing_from_the_list(store: Store, types: Answers, capsys: pytest.CaptureFixture[str]) -> None:
    types("7", "4", CLAUDE_KEY)
    assert cli.main(["login"]) == 0
    said = capsys.readouterr().out
    assert "1. ChatGPT login" in said and "3. OpenAI API key" in said and "<- now" in said
    assert store.config.brain == "claude-key"
    types("")
    assert cli.main(["login"]) == 0
    assert store.config.brain == "claude-key"
    types("4", "")  # Enter alone, with a key saved before
    assert cli.main(["login"]) == 0
    assert store.secrets.anthropic_key == CLAUDE_KEY


def test_setup_offers_the_choice(store: Store, types: Answers, program: FakeClaude) -> None:
    store.save_config(tailcam_url="http://127.0.0.1:9")
    types("", "2", "")
    assert cli.main(["setup"]) == 0
    assert store.config.brain == "claude"


def test_logout(store: Store, capsys: pytest.CaptureFixture[str]) -> None:
    store.save_secrets(anthropic_key=CLAUDE_KEY)
    store.save_config(brain="claude-key")
    assert cli.main(["logout", "claude-key"]) == 0
    assert store.secrets.anthropic_key == "" and store.secrets.openai_key == KEY and store.config.brain == "openai-key"
    store.save_config(brain="claude")
    assert cli.main(["logout", "claude"]) == 0
    assert "claude auth logout" in capsys.readouterr().out and store.config.brain == "openai-key"
    assert cli.main(["logout", "openai-key"]) == 0
    assert "can't talk without one" in capsys.readouterr().out and store.secrets.openai_key == ""


def test_showing_and_changing_the_brain(store: Store, program: FakeClaude, capsys: pytest.CaptureFixture[str]) -> None:
    assert cli.main(["brain"]) == 0
    lines = capsys.readouterr().out.splitlines()
    assert any(line.startswith("  * openai-key") for line in lines)
    assert any("claude " in line and line.endswith("ready") for line in lines)
    assert any("claude-key" in line and "No Anthropic key" in line for line in lines)
    assert cli.main(["brain", "claude-key"]) == 1
    assert "login claude-key" in capsys.readouterr().out and store.config.brain == "openai-key"
    assert cli.main(["brain", "claude"]) == 0
    assert store.config.brain == "claude"


def test_doctor_looks_at_the_chosen_brain(
    store: Store, program: FakeClaude, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    store.save_config(brain="claude", tailcam_url="http://127.0.0.1:9", port=9)
    monkeypatch.setattr(cli, "_tailnet_link", lambda store, set_up: cli.Link(problem="No tailnet.", fix="Join one."))
    cli.main(["doctor"])
    assert "PASS  Claude login works" in capsys.readouterr().out
    program.plays(auth={**PLAN, "loggedIn": False})
    cli.main(["doctor"])
    assert "Fix: Run: jarvis login claude" in capsys.readouterr().out


def test_a_brain_nobody_knows(store: Store) -> None:
    store.save_config(brain="hal")
    with pytest.raises(ConfigError, match='"brain"'):
        Store().config  # noqa: B018


def test_the_anthropic_key_stays_out_of_messages(store: Store) -> None:
    store.save_secrets(anthropic_key="unusual-key-without-the-prefix")
    assert "unusual" not in redact("refused unusual-key-without-the-prefix", store.secrets)
    assert "abcdef" not in redact(f"refused {CLAUDE_KEY}", Store().secrets)
    assert accounts.WAYS.keys() == set(cli.BRAINS)
