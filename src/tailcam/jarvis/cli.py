"""The commands: setup, run, login, logout, brain, doctor, pair, token."""

from __future__ import annotations

import argparse
import asyncio
import hmac
import logging
import os
import secrets
import signal
import socket
import sys
import threading
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from typing import Any
from urllib.parse import urlsplit

import httpx2
import qrcode  # type: ignore[import-untyped]
import uvicorn

from tailcam.jarvis import __version__, accounts
from tailcam.jarvis.accounts import WAYS, ask
from tailcam.jarvis.app import WEB, make_app
from tailcam.jarvis.config import (
    BRAINS,
    DEFAULT_TAILCAM_URL,
    Config,
    ConfigError,
    Store,
    command,
    new_token,
    proof,
    tailcam_url,
)
from tailcam.jarvis.redact import set_up_logging
from tailcam.jarvis.sessions import check_brain, check_key
from tailcam.jarvis.tailcam import TailCam, TailCamError
from tailcam.jarvis.tailscale import NOT_SHARED, Link, Tailscale

HOST = "127.0.0.1"
BROKEN_SETTINGS = 78  # the usual exit code for it. A service manager shouldn't try again until they are fixed.

log = logging.getLogger(__name__)


def to_start() -> str:
    """The command that starts Jarvis: in a window, or in the background where that has been set up."""
    return command(os.environ.get("JARVIS_START", "run"))


# setup


def setup(store: Store, *, interactive: bool) -> int:
    print("\nJarvis setup\n")
    if interactive:
        print("1 of 3: the voice, which is your OpenAI API key")
        accounts.ask_for_openai_key(store)
        print("2 of 3: the brain")
        accounts.choose_brain_in_setup(store)
        print("3 of 3: TailCam, your home cameras")
        _ask_for_tailcam(store)
    else:
        if key := os.environ.get("OPENAI_API_KEY", "").strip():
            store.save_secrets(openai_key=key)
        if key := os.environ.get("ANTHROPIC_API_KEY", "").strip():
            store.save_secrets(anthropic_key=key)
        store.save_config()
        print("  Saved without asking anything.")
    if not store.secrets.token:
        store.save_secrets(token=new_token())
    print(f"\nSetup is done. Your settings are in {store.home}\n")
    return 0


def _ask_for_tailcam(store: Store) -> None:
    url, typed = tailcam_url(store.config), False
    first = ""  # the one that stays in use without an answer
    while True:
        found, message = asyncio.run(_try_tailcam(url))
        if found and typed:
            print(f"  Found it at {url}: {message}.")
            if url == DEFAULT_TAILCAM_URL != tailcam_url(Config()):
                url += "/"  # as it stands it would mean "find it yourself", and that is another one here
            store.save_config(tailcam_url=url)
            return
        if found:
            first = url
            print(f"  Found it at {url}: {message}.")
            answer = ask(input, "  Enter to use that one, or the address of another TailCam: ").strip()
        else:
            print(f"  {message}")
            print("  If TailCam runs on another computer, paste the address you open it with.")
            otherwise = f"use {first}" if first else "go on without cameras"
            answer = ask(input, f"  Address, or Enter to {otherwise}: ").strip()
        if not answer or (first and answer.lower() in ("y", "yes")):
            store.save_config()
            if not first:
                print("  Going on without cameras. Jarvis will use TailCam if it starts later.")
            elif typed:
                print(f"  Using {first}.")
            return
        try:
            url, typed = _as_url(answer), True
        except ValueError:
            url, typed = answer, True  # no address at all, and that is what the next round says


def _as_url(answer: str) -> str:
    """Take what a person would paste: with or without http, with or without a page."""
    if "://" not in answer:
        tailnet = ".ts.net" in answer
        answer = ("https://" if tailnet else "http://") + answer
        if tailnet and ":" not in urlsplit(answer).netloc:
            return f"https://{urlsplit(answer).hostname}:8443"  # where TailCam puts itself
    parts = urlsplit(answer)
    netloc = parts.netloc
    if parts.scheme == "http" and ":" not in netloc:
        netloc += ":8088"
    return f"{parts.scheme}://{netloc}"


async def _try_tailcam(url: str) -> tuple[bool, str]:
    try:
        tailcam = TailCam(url)
    except TailCamError as exc:
        return False, str(exc)
    try:
        count = len(await tailcam.cameras())
        return True, f"{count} camera{'' if count == 1 else 's'}"
    except TailCamError as exc:
        return False, str(exc)
    finally:
        await tailcam.close()


# pairing


def tailscale(store: Store) -> Tailscale:
    config = store.config
    return Tailscale(config.port, config.https_port, notes=store.home / "shared.json")


def _tailnet_link(store: Store, *, set_up: bool) -> Link:
    return tailscale(store).link(set_up=set_up)


def print_pairing(store: Store, link: Link, then: str = "") -> None:
    """'then' is what to do once the reason there is no link has been dealt with."""
    token = store.secrets.token
    local = f"http://{HOST}:{store.config.port}/#token={token}"
    if link.ok:
        address = f"{link.url}/#token={token}"
        print("\nScan this with your phone's camera. The phone needs Tailscale on.\n")
        code = qrcode.QRCode(error_correction=qrcode.constants.ERROR_CORRECT_L, border=2)
        code.add_data(address)
        code.print_ascii(invert=True)
        print(f"\n  On your phone:     {address}")
    else:
        print(f"\n  Your phone can't reach Jarvis yet. {link.problem}")
        print(f"  {link.fix}\n" + (f"  {then}\n" if then else ""))
    print(f"  On this computer:  {local}")
    print("  Anyone with this link can use Jarvis, so don't share it.\n")


def show_pairing(store: Store) -> None:
    """For a hub that is running elsewhere. Shares it too, in case Tailscale wasn't ready when it started."""
    if answers(store):
        print_pairing(store, _tailnet_link(store, set_up=True), f"After that, run: {command('pair')}")
    elif _port_in_use(store.config.port):
        print(f"\n{_port_taken(store)}\n")
    else:
        print_pairing(store, _tailnet_link(store, set_up=False))
        print(f"  Jarvis isn't running, so nothing above works yet. Start it with: {to_start()}\n")


# run


class _Server(uvicorn.Server):
    shared: Tailscale | None = None

    async def shutdown(self, sockets: list[socket.socket] | None = None) -> None:
        await super().shutdown(sockets)
        if self.shared:
            await asyncio.to_thread(self.shared.stop_sharing)


def run(store: Store, *, tailnet: bool, check: bool, background: bool = False) -> int:
    """'background' is for a service manager: nobody reads what it prints or can answer a question,
    and it is started again when it gives an error."""
    set_up_logging(store.log_path, lambda: store.secrets)
    store.config  # noqa: B018 - a broken settings file should say so now, not later
    if not store.secrets.token:  # the first time
        if background:  # this may also be another settings folder than the owner set up, so don't start anew
            _give_up(f"Jarvis isn't set up yet in {store.home}. Run: {command('setup')}")
            return BROKEN_SETTINGS
        setup(store, interactive=sys.stdin.isatty() and not check)
    port = store.config.port
    if _port_in_use(port):
        if answers(store):
            if background:
                return _give_up("Jarvis is already running in a window.")
            print("Jarvis is already running, in another window or in the background. Leave it on.")
            if tailnet and not check:
                show_pairing(store)
            return 0
        return _give_up(_port_taken(store))
    if refused := _port_refused(port):
        # Windows keeps ranges of ports for itself when Hyper-V, WSL or Docker is installed.
        return _give_up(
            f"This computer won't let Jarvis use port {port}: {refused}\n"
            f'Put another number, such as 18765, at "port" in {store.config_path}'
        )
    server = _Server(
        uvicorn.Config(
            make_app(store),
            host=HOST,
            port=port,
            log_config=None,
            access_log=False,
            server_header=False,
            # Tailscale's forwarded headers are not used for anything, so don't trust them either.
            proxy_headers=False,
            timeout_graceful_shutdown=10,
        )
    )
    try:
        with _closing_the_window_stops(server):
            return asyncio.run(_serve(server, store, tailnet=tailnet, check=check, background=background))
    except KeyboardInterrupt:  # how uvicorn passes on Ctrl+C once it has shut down cleanly
        print("\nJarvis has stopped.")
        return 0
    except SystemExit:  # how uvicorn gives up when it can't start
        print(f"Jarvis could not start. The reason is in {store.log_path}")
        return 1


def _give_up(why: str) -> int:
    print(why)
    log.error(why)
    return 1


_window_handlers: list[Any] = []  # Windows calls these on a thread of its own, so they are never let go


@contextmanager
def _closing_the_window_stops(server: uvicorn.Server) -> Iterator[None]:
    """Closing the window is how many people stop a program. Without this the hub would be killed on
    the spot, with a session still open at OpenAI and a camera still recording."""
    if sys.platform == "win32":
        import ctypes

        stopped = threading.Event()

        def on_event(event: int) -> bool:
            if event != 2:  # CTRL_CLOSE_EVENT; the others already work
                return False
            server.should_exit = True
            stopped.wait(4.7)  # Windows ends the program when this returns, or after 5 seconds
            return True

        handler = ctypes.WINFUNCTYPE(ctypes.c_int, ctypes.c_uint)(on_event)
        _window_handlers.append(handler)
        ctypes.windll.kernel32.SetConsoleCtrlHandler(handler, True)
        try:
            yield
        finally:
            stopped.set()
        return
    before = signal.getsignal(signal.SIGHUP)
    if before is not signal.SIG_IGN:  # ignored means nohup, and then the hub should live on
        signal.signal(signal.SIGHUP, lambda *_: setattr(server, "should_exit", True))
    try:
        yield
    finally:
        signal.signal(signal.SIGHUP, before)


async def _serve(server: _Server, store: Store, *, tailnet: bool, check: bool, background: bool) -> int:
    serving = asyncio.create_task(server.serve())
    while not server.started and not serving.done():
        await asyncio.sleep(0.05)
    if serving.done():
        print(f"Jarvis could not start. The reason is in {store.log_path}")
        return 1
    if check:
        good = await _is_hub(store)
        server.should_exit = True
        await serving
        print("Check passed: the hub starts and answers." if good else "Check failed: the hub does not answer.")
        return 0 if good else 1
    if tailnet:
        server.shared = tailscale(store)
    else:  # an address left over from a hub that was killed
        await asyncio.to_thread(tailscale(store).stop_sharing)
    if background:
        log.info("Jarvis %s is running in the background", __version__)
        sharing = asyncio.create_task(_share_when_possible(store)) if tailnet else None
        await serving
        if sharing:
            sharing.cancel()
        return 0
    if tailnet:
        link = await asyncio.to_thread(_tailnet_link, store, set_up=True)
    else:
        link = Link(problem="It was started with --no-tailscale.", fix="Start it without that to use your phone.")
    print(f"\nJarvis {__version__} is running.")
    if sys.stdout.isatty():
        print_pairing(store, link, "After that, press Ctrl+C here and start Jarvis again." if tailnet else "")
    else:  # this is going into a file, where the pairing token doesn't belong
        print(f"  To see the pairing code, run: {command('pair')}")
    if not store.secrets.openai_key:
        print(f"  There is no OpenAI key yet, so sessions can't start. Add one with: {command('setup')}\n")
    print("Keep this window open and the computer awake. To stop Jarvis, press Ctrl+C here.")
    await serving
    return 0


async def _share_when_possible(store: Store) -> None:
    """When the computer starts, Tailscale may come up after Jarvis. It may also be set up a week later."""
    problem = ""
    while not (link := await asyncio.to_thread(_tailnet_link, store, set_up=True)).ok:
        if link.problem != problem:
            problem = link.problem
            log.warning("phones can't reach Jarvis yet: %s %s", problem, link.fix)
        await asyncio.sleep(60)
    log.info("phones reach Jarvis at %s", link.url)


def _port_in_use(port: int) -> bool:
    with socket.socket() as probe:
        probe.settimeout(1)
        return probe.connect_ex((HOST, port)) == 0


def _port_taken(store: Store) -> str:
    """Something else has the hub's port, so an address left over in the tailnet would bring phones and
    their token to it. Takes that away, and gives the reason in words."""
    tailscale(store).stop_sharing()
    return (
        f"Another program, or the Jarvis of another user, is using port {store.config.port}. "
        f'Close it, or change the port here:\n  "port" in {store.config_path}'
    )


def _port_refused(port: int) -> str:
    """'' if the hub may listen there, else the reason."""
    with socket.socket() as probe:
        if os.name == "posix":  # as the server does, so that a hub that has just stopped is not in the way
            probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            probe.bind((HOST, port))
        except OSError as exc:
            return str(exc)
    return ""


def answers(store: Store) -> bool:
    """Whether a hub is running with these settings."""
    return asyncio.run(_is_hub(store))


async def _is_hub(store: Store, url: str = "", timeout: float = 5) -> bool:
    """Whether the owner's own hub answers there. Any program can say that it is one, so it has to show
    that it knows the token."""
    token, asked = store.secrets.token, secrets.token_urlsafe(16)
    try:
        async with httpx2.AsyncClient(timeout=timeout, trust_env=False) as http:
            where = url or f"http://{HOST}:{store.config.port}"
            answer = (await http.get(f"{where}/api/health", params={"prove": asked})).json()
            return bool(token) and hmac.compare_digest(str(answer.get("proof")).encode(), proof(token, asked).encode())
    except (httpx2.HTTPError, ValueError, AttributeError, TypeError):
        return False


# doctor


@dataclass(frozen=True)
class Finding:
    good: bool
    what: str
    fix: str = ""
    needed: bool = True  # False: Jarvis still works on this computer without it


async def _examine(store: Store) -> list[Finding]:
    config = store.config
    found = [Finding(True, f"Python {sys.version.split()[0]}"), Finding(True, f"Settings in {store.home}")]
    found.append(
        Finding((WEB / "index.html").is_file(), "Web app files", "Some of them are missing. Install Jarvis again.")
    )
    inside = config.brain == "openai-key"  # then the brain is part of what the key can do
    problem, limit = await check_key(store.secrets.openai_key, config.brain_model if inside else "")
    # Some problems aren't about the saved key, and then the sentence itself says what to check.
    fix = "Then run this again." if ". Check " in problem else f"Run: {command('setup')}"
    found.append(Finding(not problem, problem or "OpenAI key works", fix))
    if not inside:
        trouble = await check_brain(store, config.brain)
        fix = f"Run: {command(f'login {config.brain}')}"
        found.append(Finding(not trouble, trouble or f"{WAYS[config.brain].title} works", fix, needed=False))
    if limit:
        fix = "Allow that model for the project at https://platform.openai.com/settings"
        found.append(Finding(False, limit, fix, needed=False))
    good, message = await _try_tailcam(tailcam_url(config))
    found.append(
        Finding(good, f"TailCam: {message}", f"Start TailCam, or give its address: {command('setup')}", needed=False)
    )
    running = await _is_hub(store)
    found.append(Finding(running, "The hub is running" if running else "The hub is not running", f"Run: {to_start()}"))
    link = await asyncio.to_thread(_tailnet_link, store, set_up=False)
    fix = f"Run: {command('pair')}" if running and link.problem == NOT_SHARED else link.fix
    found.append(Finding(link.ok, f"Tailscale shares it at {link.url}" if link.ok else link.problem, fix, False))
    if link.ok and running:
        reached = await _is_hub(store, link.url, timeout=20)
        found.append(
            Finding(
                reached,
                f"{link.url} answers" if reached else f"{link.url} does not answer from this computer",
                "Turn on HTTPS certificates at https://login.tailscale.com/admin/dns, then wait a minute.",
                False,
            )
        )
    return found


def doctor(store: Store) -> int:
    findings = asyncio.run(_examine(store))
    print()
    for finding in findings:
        print(f"  {'PASS' if finding.good else 'FAIL'}  {finding.what}")
        if not finding.good:
            print(f"        Fix: {finding.fix}")
    failed = [finding for finding in findings if not finding.good]
    if not failed:
        print("\nEverything is fine.\n")
    elif any(finding.needed for finding in failed):
        print("\nJarvis can't work until the failures above are fixed.\n")
        return 1
    else:
        print("\nJarvis works on this computer. The failures above limit what it can do.\n")
    return 0


# the command line


def main(argv: list[str] | None = None) -> int:
    if sys.stdout is None or sys.stderr is None:  # Windows, started without a window
        sys.stdout = sys.stderr = open(os.devnull, "w", encoding="utf-8")  # noqa: SIM115
    for stream in (sys.stdout, sys.stderr):
        # The pairing code is drawn with block characters that some Windows code pages lack.
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")
    parser = argparse.ArgumentParser(prog=command(""), description="The Jarvis hub.")
    parser.add_argument("--version", action="version", version=__version__)
    commands = parser.add_subparsers(dest="command", metavar="command")
    first = commands.add_parser("setup", help="save your OpenAI key, choose the brain and find TailCam")
    first.add_argument(
        "--non-interactive",
        action="store_true",
        help="ask nothing; take the keys from OPENAI_API_KEY and ANTHROPIC_API_KEY",
    )
    start = commands.add_parser("run", help="start Jarvis")
    start.add_argument("--no-tailscale", action="store_true", help="only on this computer")
    start.add_argument("--check", action="store_true", help="start, make sure it answers, and stop")
    start.add_argument("--background", action="store_true", help=argparse.SUPPRESS)
    account: dict[str, Any] = {"choices": BRAINS, "metavar": "name"}
    one = commands.add_parser("login", help="log in with ChatGPT or Claude, or save an API key, for the brain")
    one.add_argument("name", nargs="?", help=f"{', '.join(BRAINS)}; leave it out to choose from a list", **account)
    one = commands.add_parser("logout", help="forget one of them")
    one.add_argument("name", help=", ".join(BRAINS), **account)
    one = commands.add_parser("brain", help="show or change which of them does the thinking")
    one.add_argument("name", nargs="?", help=", ".join(BRAINS), **account)
    commands.add_parser("doctor", help="check everything and say how to fix it")
    commands.add_parser("pair", help="show the pairing code again")
    token = commands.add_parser("token", help="replace the pairing token, so old phones must pair again")
    token.add_argument("--new", action="store_true", required=True, help="make a new token")
    args = parser.parse_args(argv)
    if args.command is None:
        parser.print_help()
        return 0
    logging.getLogger().addHandler(logging.NullHandler())
    try:
        store = Store()
        if args.command == "setup":
            return setup(store, interactive=not args.non_interactive)
        if args.command == "run":
            return run(store, tailnet=not args.no_tailscale, check=args.check, background=args.background)
        if args.command == "doctor":
            return doctor(store)
        if args.command == "login":
            return accounts.login(store, args.name)
        if args.command == "logout":
            return accounts.logout(store, args.name)
        if args.command == "brain":
            return accounts.show_brain(store, args.name)
        if args.command == "token":
            store.save_secrets(token=new_token())
            print("\nThere is a new token. Every phone and browser has to pair again.")
        elif not store.secrets.token:
            print(f"Jarvis isn't set up yet. Run: {command('setup')}")
            return 1
        show_pairing(store)
        return 0
    except ConfigError as exc:
        print(f"\n{exc}\n")
        log.error("%s", exc)
        return BROKEN_SETTINGS if getattr(args, "background", False) else 1
    except KeyboardInterrupt:
        print("\nStopped.")
        return 130
