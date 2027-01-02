"""`tailcam jarvis`: the optional voice assistant that lives in ``tailcam.jarvis``.

Its packages are an extra, ``tailcam[jarvis]``. Nothing of it is imported before one of these
commands needs it, so TailCam itself is the same with and without it.
"""

from __future__ import annotations

import importlib
import os
import re
import shlex
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path
from typing import TYPE_CHECKING, NoReturn

import typer

if TYPE_CHECKING:
    from tailcam.jarvis.config import Store

jarvis_app = typer.Typer(
    help="Jarvis, the optional voice assistant: talk to your cameras from your phone.",
    no_args_is_help=True,
)

CANT_RUN = 78  # tells a service manager that trying again is no use
CANT_STOP = (
    "Jarvis could not be stopped. If it runs in a window, press Ctrl+C there and try this again."
)
# TailCam's own web server uses these too.
_SHARED = ("fastapi", "starlette", "uvicorn")


@jarvis_app.command()
def install() -> None:
    """Add Jarvis's packages to this TailCam, or repair them."""
    if not _install_packages():
        raise typer.Exit(code=1)
    from tailcam.service import jarvis as service

    if not service.is_installed():
        typer.echo("Jarvis's packages are ready. Next: `tailcam jarvis setup`")
    elif service.restart():
        typer.echo("Restarted the Jarvis service.")
    else:
        typer.echo("The packages are ready, but the Jarvis service did not restart.")
        typer.echo("Run: tailcam jarvis restart")
        raise typer.Exit(code=1)


@jarvis_app.command()
def setup(
    non_interactive: bool = typer.Option(
        False,
        "--non-interactive",
        help="Ask nothing; take the keys from OPENAI_API_KEY and ANTHROPIC_API_KEY.",
    ),
) -> None:
    """Save your OpenAI key, choose what does the thinking, and find TailCam."""
    code = _hub("setup", *(["--non-interactive"] if non_interactive else []))
    if code == 0:
        from tailcam.service import jarvis as service

        if not service.is_installed():
            typer.echo("Next: `tailcam jarvis install-service` keeps Jarvis running in the")
            typer.echo("background and shows the code for your phone. Or try it in this window")
            typer.echo("first: `tailcam jarvis run`")
        elif not _answers():
            typer.echo("Jarvis isn't running at the moment. Next: `tailcam jarvis start`")
    raise typer.Exit(code)


@jarvis_app.command()
def run(
    no_tailscale: bool = typer.Option(
        False, "--no-tailscale", help="Only on this computer, not on your tailnet."
    ),
    check: bool = typer.Option(False, "--check", help="Start, make sure it answers, and stop."),
    background: bool = typer.Option(False, "--background", hidden=True),
    home: str = typer.Option("", "--home", hidden=True),
) -> None:
    """Run Jarvis in this window, until you close it or press Ctrl+C."""
    if home:  # a Windows task can't be given environment variables
        os.environ["JARVIS_HOME"] = home
    words = ["--no-tailscale"] * no_tailscale + ["--check"] * check + ["--background"] * background
    _exit_with("run", *words)


@jarvis_app.command()
def login(
    name: str = typer.Argument(
        "", help="chatgpt, claude, openai-key or claude-key. Leave it out to choose from a list."
    ),
) -> None:
    """Choose what does the thinking: your ChatGPT or Claude plan, or an API key."""
    _exit_with("login", *filter(None, [name]))


@jarvis_app.command()
def logout(
    name: str = typer.Argument(..., help="chatgpt, claude, openai-key or claude-key."),
) -> None:
    """Forget one of those logins or keys."""
    _exit_with("logout", name)


@jarvis_app.command()
def brain(
    name: str = typer.Argument("", help="chatgpt, claude, openai-key or claude-key."),
) -> None:
    """Show how each login and key is doing, or switch to another one."""
    _exit_with("brain", *filter(None, [name]))


@jarvis_app.command()
def pair() -> None:
    """Show the pairing code for your phone again."""
    _exit_with("pair")


@jarvis_app.command()
def token(
    new: bool = typer.Option(..., "--new", help="Make a new token. Every phone must pair again."),
) -> None:
    """Replace the pairing token, for example when a phone is lost."""
    _exit_with("token", *(["--new"] if new else []))


@jarvis_app.command()
def doctor() -> None:
    """Check everything Jarvis needs and say how to fix it."""
    _exit_with("doctor")


@jarvis_app.command("install-service")
def install_service() -> None:
    """Keep Jarvis running in the background, also after this computer restarts."""
    store = _store()
    if not store.secrets.token:
        typer.echo("Jarvis isn't set up yet. Run: tailcam jarvis setup")
        raise typer.Exit(code=1)
    from tailcam.jarvis.cli import answers, show_pairing
    from tailcam.service import jarvis as service

    stopped = not service.is_installed() or service.stop()
    if answers(store):
        if stopped:
            typer.echo("Jarvis is running in a window. Stop it there with Ctrl+C,")
            typer.echo("then run this again.")
        else:
            typer.echo(CANT_STOP)
        raise typer.Exit(code=1)
    ok, message = service.install(store.home.resolve())
    typer.echo(message)
    if not ok or not _wait_until_it_answers(store):
        raise typer.Exit(code=1)
    when = "this computer starts" if sys.platform.startswith("linux") else "you log in"
    typer.echo(f"Jarvis is running, and starts by itself when {when}.")
    if warning := _stops_at_logout():
        typer.echo(warning)
    show_pairing(store)


@jarvis_app.command("uninstall-service")
def uninstall_service() -> None:
    """Stop Jarvis in the background and don't start it again. Its settings stay."""
    from tailcam.service import jarvis as service

    if service.is_installed() and not service.stop() and _answers_to_us():
        # Without the service nobody could stop it any more.
        typer.echo(f"{CANT_STOP}\nIts service was not removed.")
        raise typer.Exit(code=1)
    typer.echo(service.uninstall())
    _still_runs_in_a_window()


@jarvis_app.command()
def start() -> None:
    """Start the background service."""
    _control("start")


@jarvis_app.command()
def stop() -> None:
    """Stop the background service, until the next start of this computer or the next update."""
    from tailcam.service import jarvis as service

    if not service.is_installed():
        typer.echo(service.NOT_INSTALLED)
        raise typer.Exit(code=1)
    if not service.stop():
        typer.echo(CANT_STOP)
        raise typer.Exit(code=1)
    if _still_runs_in_a_window():
        raise typer.Exit(code=1)
    typer.echo("Jarvis has stopped.")


@jarvis_app.command()
def restart() -> None:
    """Restart the background service."""
    _control("restart")


def _control(what: str) -> None:
    from tailcam.service import jarvis as service

    if not service.is_installed():
        typer.echo(service.NOT_INSTALLED)
        raise typer.Exit(code=1)
    store = _store()
    if not (service.start if what == "start" else service.restart)():
        typer.echo(f"Could not {what} the Jarvis service.")
        raise typer.Exit(code=1)
    if not _wait_until_it_answers(store):
        raise typer.Exit(code=1)
    typer.echo("Jarvis is running.")


# Jarvis's own commands


def _hub(*words: str) -> int:
    """Run one of Jarvis's own commands. It prints for itself and gives an exit code."""
    _need_packages(CANT_RUN if "--background" in words else 1)
    try:
        _introduce_tailcam()
        from tailcam.jarvis.cli import main
    except ImportError as exc:
        _packages_are_broken(exc)
    return main(list(words))


def _exit_with(*words: str) -> NoReturn:
    raise typer.Exit(_hub(*words))


def _store() -> Store:
    _need_packages(1)
    try:
        _introduce_tailcam()
        from tailcam.jarvis.config import ConfigError, Store

        store = Store()
        _ = store.config, store.secrets
    except ImportError as exc:
        _packages_are_broken(exc)
    except ConfigError as exc:
        typer.echo(str(exc))
        raise typer.Exit(code=1) from None
    return store


def _introduce_tailcam() -> None:
    """Tell Jarvis which TailCam it belongs to."""
    from tailcam.jarvis import config
    from tailcam.service import jarvis as service

    os.environ.setdefault("JARVIS_LAUNCHER", "tailcam jarvis")
    os.environ.setdefault("JARVIS_PHONE_APP", "none")
    if data := os.environ.get("TAILCAM_DATA_DIR"):
        home = Path(data).expanduser().resolve() / "jarvis"
        os.environ.setdefault("JARVIS_HOME", str(home))
    if service.is_installed():
        os.environ.setdefault("JARVIS_START", "start")
    config.find_tailcam = _tailcam_url


def _tailcam_url() -> str:
    """Where this computer's TailCam listens, for a program on the same computer."""
    if url := os.environ.get("TAILCAM_URL"):
        return url
    from tailcam.config import AppConfig

    here = {"": "127.0.0.1", "0.0.0.0": "127.0.0.1", "localhost": "127.0.0.1", "::": "::1"}
    try:
        server = AppConfig.load().server
        host, port = here.get(server.host, server.host), int(server.port)
        return f"http://{f'[{host}]' if ':' in host else host}:{port}"
    except Exception:  # a typing mistake in the file can show up as anything
        return "http://127.0.0.1:8088"  # TailCam's own commands say what is wrong with it


def _wait_until_it_answers(store: Store, seconds: float = 45) -> bool:
    from tailcam.jarvis.cli import answers

    until = time.monotonic() + seconds
    while time.monotonic() < until:
        if answers(store):
            return True
        time.sleep(0.5)
    typer.echo("The service is there, but Jarvis doesn't answer. The reason is in")
    typer.echo(f"{store.log_path} or shows when you run it here: tailcam jarvis run")
    return False


def _still_runs_in_a_window() -> bool:
    """To be asked once the service has stopped. If nothing answers any more, this also takes
    Jarvis off the tailnet. It does that itself when it is stopped politely, but a Windows task
    is not."""
    try:
        _introduce_tailcam()
        from tailcam.jarvis.cli import answers, tailscale
        from tailcam.jarvis.config import ConfigError, Store
    except ImportError:
        return False
    try:
        store = Store()
        until = time.monotonic() + 3  # Windows may still be ending the task
        while answers(store):
            if time.monotonic() > until:
                typer.echo("Jarvis also runs in a window. To stop that one, press Ctrl+C there.")
                return True
            time.sleep(0.3)
        tailscale(store).stop_sharing()
    except ConfigError as exc:
        typer.echo(str(exc))
    return False


def _answers() -> bool:
    store = _store()
    from tailcam.jarvis.cli import answers

    return answers(store)


def _answers_to_us() -> bool:
    """Whether Jarvis is running, also for when its packages or settings may be gone."""
    try:
        _introduce_tailcam()
        from tailcam.jarvis.cli import answers
        from tailcam.jarvis.config import ConfigError, Store
    except ImportError:
        return False
    try:
        return answers(Store())
    except ConfigError:
        return False


def _stops_at_logout() -> str:
    """Linux ends a user's services when they log out, unless told otherwise."""
    if not sys.platform.startswith("linux"):
        return ""
    import getpass

    from tailcam.proc import run as run_hidden

    try:
        user = getpass.getuser()
        said = run_hidden(
            ["loginctl", "show-user", user, "-p", "Linger", "--value"],
            check=False,
            capture_output=True,
            text=True,
        )
    except (OSError, KeyError):
        return ""
    if (said.stdout or "").strip() != "no":
        return ""
    return (
        "It stops when you log out of this computer, though. To keep it on, run once:\n"
        f"    sudo loginctl enable-linger {user}"
    )


# Jarvis's packages


def _missing() -> list[str]:
    """The packages of the extra that aren't here, or are older than this TailCam asks for."""
    from importlib import metadata

    from tailcam.update import parse_version

    try:
        wanted = metadata.requires("tailcam") or []
    except metadata.PackageNotFoundError:  # run from a checkout that isn't installed
        return []
    missing = []
    for line in wanted:
        need, _, condition = line.partition(";")
        name = re.match(r"[\w.-]+", need)
        if not name or not re.search(r"""extra == ['"]jarvis['"]""", condition):
            continue
        least = re.search(r">=\s*([\d.]+)", need)
        try:
            have = metadata.version(name.group())
        except metadata.PackageNotFoundError:
            missing.append(name.group())
            continue
        if least and parse_version(have) < parse_version(least.group(1)):
            missing.append(name.group())
    return missing


def _need_packages(code: int) -> None:
    if not _missing():
        return
    typer.echo("Jarvis needs a few more packages than TailCam, and they aren't all here yet.")
    yes = False
    if sys.stdin is not None and sys.stdin.isatty():
        try:
            yes = typer.confirm("Install them now?", default=True)
        except typer.Abort:  # Ctrl+C, or nobody is there: Windows calls its null device a terminal
            typer.echo()
    if not yes:
        typer.echo("Install them with: tailcam jarvis install")
        raise typer.Exit(code)
    if not _install_packages():
        raise typer.Exit(code)
    _start_again()


def _start_again() -> NoReturn:
    """In a fresh Python: this one may hold older copies of what was just replaced."""
    # Ctrl+C reaches both. Without this, Jarvis gets a quarter of a second to end its session.
    before = signal.signal(signal.SIGINT, lambda *_: None)
    try:
        again = subprocess.run([sys.executable, "-m", "tailcam", *sys.argv[1:]])
    finally:
        signal.signal(signal.SIGINT, before)
    raise typer.Exit(again.returncode)


def _packages_are_broken(why: ImportError) -> NoReturn:
    typer.echo(f"Jarvis can't start: {why}")
    typer.echo("Repair its packages with: tailcam jarvis install")
    raise typer.Exit(CANT_RUN)


def _install_packages() -> bool:
    """The same as by hand: pip, in the environment that TailCam runs from."""
    from importlib import metadata, util

    before = _versions()
    # This version and no other: if pip can't get one of the packages, it would otherwise go back
    # to an older TailCam that doesn't ask for it.
    package = f"tailcam[jarvis]=={metadata.version('tailcam')}"
    command = by_hand = [sys.executable, "-m", "pip", "install", package]
    try:
        if util.find_spec("pip") is None:  # uv makes environments without it, and so pipx may too
            by_hand = ["pipx", "inject", "tailcam", package]
            if uv := shutil.which("uv"):
                command = [uv, "pip", "install", "--python", sys.executable, package]
            else:
                subprocess.run([sys.executable, "-m", "ensurepip"])
        done = subprocess.run(command).returncode == 0
    except OSError:
        done = False
    importlib.invalidate_caches()
    if not done or _missing():
        typer.echo("\nThat did not work. The reason is above. To try it by hand:")
        quoted = subprocess.list2cmdline if sys.platform == "win32" else shlex.join
        typer.echo("    " + quoted(by_hand))
        return False
    if before != _versions():
        typer.echo("\nTailCam uses some of these packages too, and they are newer now.")
        typer.echo("Restart it when it suits you: `tailcam restart`")
    return True


def _versions() -> list[str]:
    from importlib import metadata

    found = []
    for name in _SHARED:
        try:
            found.append(metadata.version(name))
        except metadata.PackageNotFoundError:
            found.append("")
    return found
