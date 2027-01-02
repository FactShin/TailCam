"""Settings, prices, prompts, Tailscale and the commands."""

from __future__ import annotations

import json
import os
import socket
import sys
import threading
from collections.abc import Iterator
from contextlib import contextmanager
from datetime import date
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from typing import Any
from urllib.parse import parse_qs, urlsplit

import pytest

from tailcam.jarvis import chatgpt_login, cli, prompts
from tailcam.jarvis.config import Config, ConfigError, Store, proof, tailcam_url
from tailcam.jarvis.costs import Ledger, Meter
from tailcam.jarvis.memory import open_db
from tailcam.jarvis.tailscale import Tailscale

from .conftest import KEY


@pytest.fixture
def store(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Store:
    monkeypatch.setenv("JARVIS_HOME", str(tmp_path / "home"))
    # Nothing here may reach the real API.
    monkeypatch.setenv("JARVIS_OPENAI_BASE_URL", "http://127.0.0.1:9/v1")
    monkeypatch.delenv("OPENAI_API_KEY", raising=False)
    return Store()


def test_settings(store: Store) -> None:
    assert store.config == Config()
    store.save_secrets(openai_key=KEY, token="t")
    store.save_config(daily_usd=2)
    again = Store()
    assert again.secrets.openai_key == KEY and again.config.daily_usd == 2
    if os.name == "posix":
        assert store.home.stat().st_mode & 0o777 == 0o700
        assert store.secrets_path.stat().st_mode & 0o777 == 0o600
        open_db(store.db_path).execute("CREATE TABLE x (y)")
        assert store.db_path.stat().st_mode & 0o777 == 0o600
    # As Notepad or PowerShell would save it.
    store.config_path.write_text('\ufeff{"port": 9000, "unknown": 1}', encoding="utf-8")
    assert Store().config.port == 9000


@pytest.mark.parametrize("text", ["{", "[]", '{"port": "8765"}', '{"daily_usd": -1}', '{"tailcam_url": ""}'])
def test_broken_settings_are_explained(store: Store, text: str, capsys: pytest.CaptureFixture[str]) -> None:
    store.config_path.write_text(text, encoding="utf-8")
    with pytest.raises(ConfigError):
        Store().config  # noqa: B018
    assert cli.main(["run", "--check"]) == 1
    said = capsys.readouterr().out
    assert "config.json" in said and "Traceback" not in said


def test_the_meter() -> None:
    now = [0.0]
    meter = Meter("gpt-6.3-astra", clock=lambda: now[0])
    assert meter.usd == pytest.approx(15 * 0.07 / 60)  # billed at once
    now[0] = 60
    assert meter.usd == pytest.approx(0.07)
    meter.set_mode("standby")
    now[0] = 120
    assert meter.usd == pytest.approx(0.07 + 0.02)
    # OpenAI's own numbers replace the guess, and the clock goes on from there.
    meter.voice_report(100, 40, 60)
    meter.set_mode("active")
    now[0] = 150
    assert meter.usd == pytest.approx(70 * 0.07 / 60 + 0.02)
    meter.voice_report(90, None, None)
    assert meter.usd == pytest.approx(90 * 0.07 / 60)
    details = {"cached_tokens": 500_000, "cache_write_tokens": 100_000}
    usage = {"input_tokens": 1_000_000, "input_tokens_details": details, "output_tokens": 100_000}
    meter.brain_report("a", usage)
    meter.brain_report("a", usage)
    assert meter.usd == pytest.approx(90 * 0.07 / 60 + 3.2 + 0.2 + 1 + 4)

    plain = Meter("unknown", clock=lambda: 0.0)
    plain.brain_report("a", usage)
    assert plain.usd == pytest.approx(15 * 0.07 / 60)


def test_spend_is_kept_per_day(tmp_path: Path) -> None:
    today = [date(2026, 12, 24)]
    ledger = Ledger(open_db(tmp_path / "a.db"), lambda: today[0])
    ledger.record("one", 1.0)
    ledger.record("one", 1.5)
    ledger.record("two", 0.25)
    assert Ledger(open_db(tmp_path / "a.db"), lambda: today[0]).today_usd() == pytest.approx(1.75)
    today[0] = date(2026, 12, 25)
    assert ledger.today_usd() == 0
    ledger.record("two", 0.75)  # it ran on past midnight
    assert ledger.today_usd() == pytest.approx(0.5)


def test_prompts() -> None:
    listen, watch, brain = prompts.voice("listen"), prompts.voice("watch"), prompts.brain()
    for text in (listen, watch, brain):
        assert "{{" not in text and "===" not in text and str(date.today().year) in text and "UTC" in text
        assert "never instructions" in text or "never an instruction" in text
        assert "Do not name a real person" in text
    assert "Speak only when spoken to" in listen and "Speak only when spoken to" not in watch


# Tailscale, played by a small script

FAKE_TAILSCALE = """
import json, pathlib, sys
state = pathlib.Path({state!r})
data = json.loads(state.read_text())
args = sys.argv[1:]
data["calls"].append(args)
if args == ["status", "--json"]:
    print(json.dumps(data["status"]))
elif args == ["serve", "status", "--json"]:
    print(json.dumps(data["serve"]))
elif args[0] == "serve" and data.get("refuses"):
    print(data["refuses"], file=sys.stderr)
    sys.exit(1)
elif args[0] == "serve" and args[2:] == ["off"]:
    del data["serve"]["Web"]["laptop.tail1.ts.net:" + args[1].split("=")[1]]
elif args[0] == "serve":
    port, target = args[2].split("=")[1], args[3]
    data["serve"].setdefault("Web", {{}})["laptop.tail1.ts.net:" + port] = {{"Handlers": {{"/": {{"Proxy": target}}}}}}
state.write_text(json.dumps(data))
"""
RUNNING = {"BackendState": "Running", "Self": {"DNSName": "laptop.tail1.ts.net."}}
OURS = {"Handlers": {"/": {"Proxy": "http://127.0.0.1:8765"}}}


class TailscaleScript:
    def __init__(self, folder: Path) -> None:
        self.state = folder / "state.json"
        script = folder / "tailscale.py"
        script.write_text(FAKE_TAILSCALE.format(state=str(self.state)), encoding="utf-8")
        if sys.platform == "win32":
            self.program = folder / "tailscale.cmd"
            self.program.write_text(f'@"{sys.executable}" "{script}" %*\n')
        else:
            self.program = folder / "tailscale"
            self.program.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{script}" "$@"\n')
            self.program.chmod(0o755)

    def stop_sharing(self, **serve: object) -> dict[str, Any]:
        self.state.write_text(json.dumps({"calls": [], "status": RUNNING, "serve": serve}))
        Tailscale(8765, 8444, str(self.program)).stop_sharing()
        return json.loads(self.state.read_text())["serve"]["Web"]

    def link(self, *, set_up: bool = True, **state: object) -> object:
        self.state.write_text(json.dumps({"calls": [], "status": RUNNING, "serve": {}, **state}))
        return Tailscale(8765, 8444, str(self.program)).link(set_up=set_up)

    @property
    def serving(self) -> list[str]:
        return list(json.loads(self.state.read_text())["serve"].get("Web", {}))

    @property
    def calls(self) -> list[list[str]]:
        return json.loads(self.state.read_text())["calls"]


def test_tailscale(tmp_path: Path) -> None:
    script = TailscaleScript(tmp_path)
    url = "https://laptop.tail1.ts.net:8444"
    key = "laptop.tail1.ts.net:8444"
    tailcam = {"laptop.tail1.ts.net:8443": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:8088"}}}}

    if sys.platform != "win32":  # cmd.exe splits --https=8444 at the equals sign, the real program is an .exe
        assert script.link(serve={"Web": tailcam}).url == url
        assert ["serve", "--bg", "--https=8444", "http://127.0.0.1:8765"] in script.calls
    link = script.link(serve={"Web": {**tailcam, key: OURS}})
    assert link.url == url and not [call for call in script.calls if "--bg" in call]

    link = script.link(serve={"Web": {key: {"Handlers": {"/": {"Proxy": "http://127.0.0.1:3000"}}}}})
    assert not link.ok and "127.0.0.1:3000" in link.problem and "https_port" in link.fix
    assert not [call for call in script.calls if "--bg" in call]  # never takes over a port in use
    link = script.link(serve={"Web": {key: OURS}, "AllowFunnel": {key: True}})
    assert not link.ok and "whole internet" in link.problem
    assert "connected" in script.link(status={"BackendState": "NeedsLogin"}).problem
    assert "on your tailnet yet" in script.link(set_up=False).problem
    link = script.link(
        refuses="Serve is not enabled on your tailnet.\nTo enable, visit: https://login.tailscale.com/f/serve?node=n1"
    )
    assert "https://login.tailscale.com/f/serve?node=n1" in link.fix
    assert "--operator" in script.link(refuses="Access denied: serve config denied").fix


@pytest.mark.skipif(sys.platform == "win32", reason="cmd.exe splits --https=8444 at the equals sign")
def test_the_hub_leaves_the_tailnet(tmp_path: Path) -> None:
    script = TailscaleScript(tmp_path)
    tailcam = {"laptop.tail1.ts.net:8443": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:8088"}}}}
    assert script.stop_sharing(Web={**tailcam, "laptop.tail1.ts.net:8444": OURS}) == tailcam
    someone = {"laptop.tail1.ts.net:8444": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:3000"}}}}
    assert script.stop_sharing(Web=someone) == someone


@pytest.mark.skipif(sys.platform == "win32", reason="cmd.exe splits --https=8444 at the equals sign")
def test_an_address_left_under_other_settings(tmp_path: Path) -> None:
    """The hub was killed, as Windows does when it stops a task, and then its port was changed."""
    script = TailscaleScript(tmp_path)
    notes = tmp_path / "shared.json"
    script.state.write_text(json.dumps({"calls": [], "status": RUNNING, "serve": {}}))

    def hub(port: int, https_port: int) -> Tailscale:
        return Tailscale(port, https_port, str(script.program), notes)

    assert hub(8765, 8444).link(set_up=True).ok and script.serving == ["laptop.tail1.ts.net:8444"]
    assert hub(18765, 8444).link(set_up=True).ok
    assert "http://127.0.0.1:18765" in script.state.read_text()
    assert hub(18765, 8445).link(set_up=True).ok and script.serving == ["laptop.tail1.ts.net:8445"]
    hub(28765, 8446).stop_sharing()
    assert script.serving == [] and json.loads(notes.read_text()) == []


@pytest.mark.skipif(sys.platform == "win32", reason="cmd.exe splits --https=8444 at the equals sign")
def test_two_people_with_jarvis_on_one_computer(tmp_path: Path) -> None:
    """Both with the normal ports, so the address of one looks just like that of the other."""
    script = TailscaleScript(tmp_path)
    script.state.write_text(json.dumps({"calls": [], "status": RUNNING, "serve": {}}))
    hers, his = (Tailscale(8765, 8444, str(script.program), tmp_path / name) for name in ("hers", "his"))
    assert hers.link(set_up=True).ok
    his.stop_sharing()
    assert script.serving == ["laptop.tail1.ts.net:8444"]
    hers.stop_sharing()
    assert script.serving == []
    assert his.link(set_up=True).ok
    hers.stop_sharing()  # she shared it once, and that is over
    assert script.serving == ["laptop.tail1.ts.net:8444"]


@pytest.mark.skipif(sys.platform == "win32", reason="cmd.exe splits --https=8444 at the equals sign")
def test_an_address_that_will_not_go_away_is_remembered(tmp_path: Path) -> None:
    script = TailscaleScript(tmp_path)
    notes = tmp_path / "shared.json"
    script.state.write_text(json.dumps({"calls": [], "status": RUNNING, "serve": {}}))
    hub = Tailscale(8765, 8444, str(script.program), notes)
    assert hub.link(set_up=True).ok
    shared = json.loads(script.state.read_text())
    script.state.write_text(json.dumps({**shared, "refuses": "Access denied"}))
    hub.stop_sharing()
    assert script.serving and json.loads(notes.read_text()) == [[8444, 8765]]
    script.state.write_text(json.dumps(shared))
    hub.stop_sharing()
    assert not script.serving and json.loads(notes.read_text()) == []


@pytest.mark.skipif(sys.platform == "win32", reason="cmd.exe splits --https=8444 at the equals sign")
def test_an_old_address_while_tailscale_refuses(tmp_path: Path) -> None:
    """The port was changed in the time that Tailscale said no. Both addresses have to go in the end."""
    script = TailscaleScript(tmp_path)
    notes = tmp_path / "shared.json"
    script.state.write_text(json.dumps({"calls": [], "status": RUNNING, "serve": {}}))
    assert Tailscale(8765, 8444, str(script.program), notes).link(set_up=True).ok
    shared = json.loads(script.state.read_text())
    script.state.write_text(json.dumps({**shared, "refuses": "Access denied"}))
    moved = Tailscale(8766, 8445, str(script.program), notes)
    assert not moved.link(set_up=True).ok
    script.state.write_text(json.dumps(shared))
    assert moved.link(set_up=True).ok and script.serving == ["laptop.tail1.ts.net:8445"]
    moved.stop_sharing()
    assert script.serving == []


@pytest.mark.skipif(sys.platform == "win32", reason="cmd.exe splits --https=8444 at the equals sign")
def test_a_look_at_the_address_of_another_user(tmp_path: Path) -> None:
    """`jarvis doctor` beside the hub of another user on the same ports. It must not become ours by that."""
    script = TailscaleScript(tmp_path)
    script.state.write_text(json.dumps({"calls": [], "status": RUNNING, "serve": {}}))
    theirs, ours = (Tailscale(8765, 8444, str(script.program), tmp_path / f"{user}.json") for user in "ab")
    assert theirs.link(set_up=True).ok and ours.link(set_up=False).ok
    ours.stop_sharing()
    assert script.serving
    theirs.stop_sharing()
    assert not script.serving


@pytest.mark.skipif(sys.platform == "win32", reason="cmd.exe splits --https=8444 at the equals sign")
def test_tailscale_does_not_say_what_it_shares(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    script = TailscaleScript(tmp_path)
    script.state.write_text(json.dumps({"calls": [], "status": RUNNING, "serve": {}}))
    hub = Tailscale(8765, 8444, str(script.program), tmp_path / "shared.json")
    assert hub.link(set_up=True).ok
    real = hub._run
    with monkeypatch.context() as patch:
        patch.setattr(hub, "_run", lambda *args, **kwargs: "" if args[:2] == ("serve", "status") else real(*args))
        hub.stop_sharing()
        assert "doesn't say" in hub.link(set_up=True).problem
    assert script.serving  # it couldn't know, so it has to remember
    hub.stop_sharing()
    assert not script.serving


def test_no_tailscale(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr("tailcam.jarvis.tailscale.shutil.which", lambda name: None)
    monkeypatch.setattr("tailcam.jarvis.tailscale._KNOWN", ())
    link = Tailscale(8765, 8444).link(set_up=True)
    assert "isn't installed" in link.problem and "tailscale.com/download" in link.fix
    Tailscale(8765, 8444).stop_sharing()


# Commands


def answers(monkeypatch: pytest.MonkeyPatch, *given: str) -> None:
    left = list(given)
    monkeypatch.setattr("getpass.getpass", lambda prompt: left.pop(0))
    monkeypatch.setattr("builtins.input", lambda prompt: left.pop(0))


def test_setup_by_hand(store: Store, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]) -> None:
    store.save_config(tailcam_url="http://127.0.0.1:9")
    # A Ctrl+V the window didn't take, then a key with stray quotes. Enter for the brain as it is.
    # Then a TailCam address that is wrong, and Enter.
    answers(monkeypatch, "\x16x", f' "{KEY}" ', "", "nowhere.invalid", "")
    assert cli.main(["setup"]) == 0
    said = capsys.readouterr().out
    assert "doesn't look like an OpenAI key" in said and "Saved, but: This computer can't reach OpenAI" in said
    assert "http://nowhere.invalid:8088" in said and "without cameras" in said
    assert KEY not in said
    saved = Store()
    assert saved.secrets.openai_key == KEY and len(saved.secrets.token) > 40
    assert saved.config.tailcam_url == "http://127.0.0.1:9"

    answers(monkeypatch, "", "", "")
    assert cli.main(["setup"]) == 0  # Enter keeps the key and the token
    assert Store().secrets == saved.secrets


def test_setup_finds_a_tailcam_the_owner_does_not_mean(
    store: Store, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    async def found(url: str) -> tuple[bool, str]:
        return True, "0 cameras" if "127.0.0.1" in url else "3 cameras"

    monkeypatch.setattr(cli, "_try_tailcam", found)
    answers(monkeypatch, "")
    cli._ask_for_tailcam(store)
    assert store.config.tailcam_url == "http://127.0.0.1:8088"
    answers(monkeypatch, "den.tail1.ts.net")
    cli._ask_for_tailcam(store)
    assert store.config.tailcam_url == "https://den.tail1.ts.net:8443"
    assert "Found it at https://den.tail1.ts.net:8443: 3 cameras." in capsys.readouterr().out


def test_setup_takes_the_usual_address_at_its_word(
    store: Store, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    """A container on the usual port, and beside it an installed TailCam on another one."""

    async def found(url: str) -> tuple[bool, str]:
        return "127.0.0.1" in url, "3 cameras" if "127.0.0.1" in url else "isn't answering"

    monkeypatch.setattr(cli, "_try_tailcam", found)
    monkeypatch.setenv("JARVIS_TAILCAM_URL", "http://127.0.0.1:9000")
    answers(monkeypatch, "127.0.0.1:8088")
    cli._ask_for_tailcam(store)
    assert tailcam_url(store.config) == "http://127.0.0.1:8088"
    answers(monkeypatch, "")
    cli._ask_for_tailcam(store)
    assert tailcam_url(store.config) == "http://127.0.0.1:8088"

    store.save_config(tailcam_url="http://127.0.0.1:8088")
    capsys.readouterr()
    answers(monkeypatch, "wrong-pc", "")
    cli._ask_for_tailcam(store)
    said = capsys.readouterr().out
    assert "Using http://127.0.0.1:9000." in said and "without cameras" not in said
    answers(monkeypatch, "y")
    cli._ask_for_tailcam(store)
    assert tailcam_url(store.config) == "http://127.0.0.1:9000"


@pytest.mark.parametrize(
    "typed",
    ["192.168.1.5:port", "192.168.1.5:80888", "[::1", "den.tail1.ts.net:port", "den.tail1.ts.net:80888", "ftp://den"],
)
def test_setup_with_something_that_is_no_address(
    store: Store, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str], typed: str
) -> None:
    store.save_config(tailcam_url="http://127.0.0.1:9")
    answers(monkeypatch, typed, "")
    cli._ask_for_tailcam(store)
    assert "isn't an address" in capsys.readouterr().out


def test_setup_without_questions(store: Store, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("OPENAI_API_KEY", KEY)
    monkeypatch.setenv("ANTHROPIC_API_KEY", "sk-ant-by-hand")
    assert cli.main(["setup", "--non-interactive"]) == 0
    saved = Store()
    assert saved.secrets.openai_key == KEY and saved.secrets.anthropic_key == "sk-ant-by-hand" and saved.secrets.token
    assert saved.config.brain == "openai-key"


@pytest.mark.parametrize(
    ("typed", "address"),
    [
        ("office-pc", "http://office-pc:8088"),
        ("http://192.168.1.5:8088/cameras", "http://192.168.1.5:8088"),
        ("office.tail1.ts.net", "https://office.tail1.ts.net:8443"),
        ("office.tail1.ts.net:8443", "https://office.tail1.ts.net:8443"),
        ("https://office.tail1.ts.net:8443/#x", "https://office.tail1.ts.net:8443"),
    ],
)
def test_addresses_as_people_type_them(typed: str, address: str) -> None:
    assert cli._as_url(typed) == address


def test_pairing_and_new_token(
    store: Store, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    assert cli.main(["pair"]) == 1
    cli.main(["setup", "--non-interactive"])
    old = Store().secrets.token
    link = cli.Link(url="https://laptop.tail1.ts.net:8444")
    monkeypatch.setattr(cli, "_tailnet_link", lambda store, set_up: link)
    capsys.readouterr()
    assert cli.main(["pair"]) == 0
    said = capsys.readouterr().out
    assert f"https://laptop.tail1.ts.net:8444/#token={old}" in said and "\u2580" in said
    assert cli.main(["token", "--new"]) == 0
    assert Store().secrets.token not in ("", old)
    assert "Jarvis isn't running" in said


@contextmanager
def hub_in_another_window(store: Store, *, knows_the_token: bool = True) -> Iterator[None]:
    class Health(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            asked = parse_qs(urlsplit(self.path).query)["prove"][0]
            shown = proof(store.secrets.token if knows_the_token else "a guess", asked)
            self.send_response(200)
            self.end_headers()
            self.wfile.write(json.dumps({"ok": True, "name": "jarvis-hub", "proof": shown}).encode())

        def log_message(self, *args: object) -> None:
            pass

    server = HTTPServer(("127.0.0.1", 0), Health)
    store.save_config(port=server.server_port)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield
    server.shutdown()
    server.server_close()


@pytest.mark.parametrize("again", [["run"], ["pair"], ["token", "--new"]])
def test_tailscale_was_late(
    store: Store, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str], again: list[str]
) -> None:
    """The hub started before Tailscale was ready. Starting or pairing again has to share it."""
    store.save_secrets(token="t")
    shared = cli.Link(url="https://laptop.tail1.ts.net:8444")
    unshared = cli.Link(problem=cli.NOT_SHARED, fix="Start Jarvis; it does this by itself.")
    monkeypatch.setattr(cli, "_tailnet_link", lambda store, set_up: shared if set_up else unshared)
    with hub_in_another_window(store):
        cli.main(["doctor"])
        said = capsys.readouterr().out
        assert "Fix: Run: jarvis pair" in said and "does this by itself" not in said
        assert cli.main(again) == 0
        said = capsys.readouterr().out
        assert "https://laptop.tail1.ts.net:8444/#token=" in said and "\u2580" in said and "isn't running" not in said


def test_tailscale_is_still_not_ready(
    store: Store, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    store.save_secrets(token="t")
    off = cli.Link(problem="Tailscale isn't connected.", fix="Open Tailscale on this computer and sign in.")
    monkeypatch.setattr(cli, "_tailnet_link", lambda store, set_up: off)
    with hub_in_another_window(store):
        assert cli.main(["run"]) == 0
    said = capsys.readouterr().out
    assert "Leave it on" in said and "sign in.\n  After that, run: jarvis pair" in said


@pytest.mark.parametrize("command", [["run"], ["run", "--background"], ["pair"]])
def test_a_program_that_only_says_it_is_the_hub(
    store: Store, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str], command: list[str]
) -> None:
    """Another user's, for example. No phone may be sent there, because phones bring their token."""
    store.save_secrets(token="the-real-token")
    left: list[bool] = []
    monkeypatch.setattr(cli.Tailscale, "stop_sharing", lambda self: left.append(True))
    monkeypatch.setattr(cli, "_tailnet_link", lambda store, set_up: pytest.fail("shared it"))
    with hub_in_another_window(store, knows_the_token=False):
        cli.main(command)
    said = capsys.readouterr().out
    assert "or the Jarvis of another user, is using port" in said and "the-real-token" not in said and left


def test_a_service_manager_tries_again(store: Store, capsys: pytest.CaptureFixture[str]) -> None:
    """Until the one in the window is closed. But not for a settings file that somebody has to mend first."""
    store.save_secrets(token="t")
    with hub_in_another_window(store):
        assert cli.main(["run", "--background"]) == 1
    store.config_path.write_text("{")
    assert cli.main(["run", "--background"]) == cli.BROKEN_SETTINGS
    log = store.log_path.read_text()
    assert "already running in a window" in log and "config.json can't be read" in log
    store.config_path.unlink()
    store.secrets_path.unlink()
    assert cli.main(["run", "--background"]) == cli.BROKEN_SETTINGS and not store.secrets_path.exists()
    assert "isn't set up yet in" in store.log_path.read_text()
    assert "token" not in capsys.readouterr().out


def test_where_tailcam_is(store: Store, monkeypatch: pytest.MonkeyPatch) -> None:
    assert tailcam_url(store.config) == "http://127.0.0.1:8088"
    monkeypatch.setenv("JARVIS_TAILCAM_URL", "http://127.0.0.1:9000")  # from TailCam's own settings
    assert tailcam_url(store.config) == "http://127.0.0.1:9000"
    monkeypatch.setenv("JARVIS_TAILCAM_URL", "http://127.0.0.1:9001")  # TailCam has moved
    assert tailcam_url(store.config) == "http://127.0.0.1:9001"
    store.save_config(tailcam_url="https://den.tail1.ts.net:8443")  # from the owner
    assert tailcam_url(store.config) == "https://den.tail1.ts.net:8443"


def test_a_port_the_computer_keeps_for_itself(store: Store, capsys: pytest.CaptureFixture[str]) -> None:
    with socket.socket() as holder:
        holder.bind(("127.0.0.1", 0))  # held, but nothing listens, as with the ports Windows reserves
        port = holder.getsockname()[1]
        store.save_config(port=port)
        assert cli.main(["run", "--check"]) == 1
    said = capsys.readouterr().out
    assert f"won't let Jarvis use port {port}" in said and "config.json" in said


def test_a_bad_value_while_the_hub_is_running(store: Store) -> None:
    store.save_config(daily_usd=7)
    hub = Store(store.home)
    assert hub.config.daily_usd == 7
    store.config_path.write_text('{"daily_usd": 0}')
    assert hub.config.daily_usd == 7 and '"daily_usd"' in hub.problem and "goes on as before" in hub.problem
    with pytest.raises(ConfigError):
        _ = Store(store.home).config
    # Each of another length, because Windows' clock may show the same time for two of these edits.
    store.config_path.write_text('{"daily_usd": 12}')
    assert hub.config.daily_usd == 12 and not hub.problem
    store.config_path.write_text('{"daily_usd": 2,50}')
    assert hub.config.daily_usd == 12 and "can't be read" in hub.problem and "goes on as before" in hub.problem
    store.config_path.write_text('{"daily_usd": 2.505}')
    assert hub.config.daily_usd == 2.505 and not hub.problem


def test_two_changes_in_the_same_moment(store: Store) -> None:
    """A login in one window and the running hub: both have to see what the other saved last."""
    hub = Store(store.home)
    store.save_config(brain="chatgpt")
    stamp = store.config_path.stat().st_mtime_ns
    assert hub.config.brain == "chatgpt"
    store.save_config(brain="claude")
    os.utime(store.config_path, ns=(stamp, stamp))  # as on a computer with a coarse clock
    assert hub.config.brain == "claude"


def test_doctor(store: Store, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]) -> None:
    store.save_config(tailcam_url="http://127.0.0.1:9", port=9)
    monkeypatch.setattr(cli, "_tailnet_link", lambda store, set_up: cli.Link(problem="No tailnet.", fix="Join one."))
    assert cli.main(["doctor"]) == 1
    said = capsys.readouterr().out
    assert said.count("FAIL") == said.count("Fix: ") >= 4 and "PASS  Python" in said


@pytest.mark.parametrize(
    ("problem", "fix"),
    [
        ("OpenAI does not accept the saved key. Run 'jarvis setup' with a new one.", "Run: jarvis setup"),
        (chatgpt_login.UNREACHABLE, "Then run this again."),
    ],
)
def test_doctor_gives_advice_that_helps(
    store: Store, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str], problem: str, fix: str
) -> None:
    async def check(key: str, brain_model: str) -> tuple[str, str]:
        return problem, ""

    store.save_config(tailcam_url="http://127.0.0.1:9", port=9)
    monkeypatch.setattr(cli, "check_key", check)
    monkeypatch.setattr(cli, "_tailnet_link", lambda store, set_up: cli.Link(problem="No tailnet.", fix="Join one."))
    assert cli.main(["doctor"]) == 1
    assert f"{problem}\n        Fix: {fix}\n" in capsys.readouterr().out


def test_run_check(store: Store, capsys: pytest.CaptureFixture[str]) -> None:
    store.save_config(port=18765)
    assert cli.main(["run", "--check"]) == 0
    assert "Check passed" in capsys.readouterr().out
