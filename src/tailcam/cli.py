"""TailCam command-line interface."""

from __future__ import annotations

import os
import subprocess
import sys

import typer
from rich.console import Console
from rich.table import Table

from tailcam import __version__, paths
from tailcam.config import AppConfig, NodeConfig
from tailcam.logging_setup import setup_logging
from tailcam.node import ROLE_PRESETS, NodeConfigError, validate_node_name, validate_roles

app = typer.Typer(
    help="TailCam — view any webcam from anywhere over Tailscale.",
    no_args_is_help=True,
    rich_markup_mode="rich",
)
tailscale_app = typer.Typer(help="Tailscale integration commands.", no_args_is_help=True)
app.add_typer(tailscale_app, name="tailscale")
mcp_app = typer.Typer(help="Model Context Protocol server for agents.", no_args_is_help=True)
app.add_typer(mcp_app, name="mcp")
ha_app = typer.Typer(
    help="Home Assistant: find it, connect it, see its status.", invoke_without_command=True
)
app.add_typer(ha_app, name="homeassistant")
homekit_app = typer.Typer(
    help="Apple HomeKit: setup code, state, on and off.", invoke_without_command=True
)
app.add_typer(homekit_app, name="homekit")
desktop_app = typer.Typer(
    help="Desktop app: menu-bar/tray icon + dashboard window (pip install 'tailcam[desktop]').",
    invoke_without_command=True,
)
app.add_typer(desktop_app, name="app")

console = Console()

_STATUS_COLOR = {"online": "green", "degraded": "yellow", "offline": "red"}


def _version_callback(value: bool) -> None:
    if value:
        typer.echo(__version__)
        raise typer.Exit()


@app.callback()
def _root(
    ctx: typer.Context,
    version: bool = typer.Option(
        False,
        "--version",
        "-V",
        help="Show the TailCam version and exit.",
        callback=_version_callback,
        is_eager=True,
    ),
) -> None:
    """TailCam — view any webcam from anywhere over Tailscale.

    Run [bold]tailcam run[/bold] to start the server, or [bold]tailcam status[/bold]
    to see your cameras and tailnet nodes.
    """
    # Setup owns its preflight and migration ordering: its dry-run must never
    # move legacy configuration, media, or the database.
    if ctx.invoked_subcommand == "setup":
        return
    _migrate_legacy()


def _migrate_legacy(*, quiet: bool = False) -> None:
    # First run after a clean reinstall from the old AnyCam build: pull the old
    # config/media/database across. Cheap marker check, then a one-time move.
    from tailcam import migrate

    if migrate.needs_migration():
        for line in migrate.migrate():
            if not quiet:
                Console(stderr=True).print(f"[dim]· {line}[/dim]")


@app.command()
def setup(
    preset: str | None = typer.Option(None, help="hub, camera, storage, compute, all-in-one"),
    roles: str | None = typer.Option(None, help="Comma-separated roles; empty means hub."),
    node_name: str | None = typer.Option(None, help="Display name for this node."),
    port: int | None = typer.Option(None, min=1, max=65535),
    interactive: bool = typer.Option(False, "--interactive", help="Choose this node's purpose."),
    if_missing: bool = typer.Option(False, "--if-missing", help="Preserve existing setup."),
    dry_run: bool = typer.Option(False, "--dry-run", help="Validate without saving."),
    homekit: bool | None = typer.Option(
        None, "--homekit/--no-homekit", help="Show the cameras in Apple Home."
    ),
    homeassistant: bool | None = typer.Option(
        None, "--homeassistant/--no-homeassistant", help="Look for Home Assistant."
    ),
    json_output: bool = typer.Option(False, "--json", help="Print a machine-readable summary."),
    quiet: bool = typer.Option(False, "--quiet", help="Only print errors."),
) -> None:
    """Configure before service startup; preserve existing media, identity and settings."""
    import json

    from tailcam.setup import configure

    if interactive:
        if preset is not None or roles is not None or json_output or quiet:
            raise typer.BadParameter(
                "Interactive setup cannot be combined with roles or quiet/JSON"
            )
        if not sys.stdin.isatty():
            raise typer.BadParameter("Interactive setup requires a terminal; use --preset instead")
        typer.echo("TAILCAM  /  What runs on this machine?")
        typer.echo("hub: fleet view | camera: capture + storage | storage: save media")
        typer.echo("compute: analysis + training | all-in-one: all four workloads")
        preset = typer.prompt("Preset (leave blank to keep existing settings)", default="") or None
    try:
        # Validate both options and the config that would be migrated before
        # moving any files. The preview reads legacy config without changing it.
        result = configure(
            preset=preset, roles=roles, node_name=node_name, port=port,
            if_missing=if_missing, dry_run=True, homekit=homekit, homeassistant=homeassistant,
        )
        if not dry_run:
            _migrate_legacy(quiet=quiet)
            result = configure(
                preset=preset, roles=roles, node_name=node_name, port=port,
                if_missing=if_missing, homekit=homekit, homeassistant=homeassistant,
            )
    except (NodeConfigError, OSError, ValueError) as exc:
        raise typer.BadParameter(str(exc)) from exc
    if json_output:
        typer.echo(json.dumps(result))
    elif not quiet:
        typer.echo(f"TAILCAM {result['version']}  /  Setup {'preview' if dry_run else 'ready'}")
        typer.echo("Workloads: " + (", ".join(result["roles"]) or "hub (fleet view only)"))
        typer.echo(f"Config: {result['config']}")
        typer.echo(f"Dashboard when running: {result['url']}")
        typer.echo("Start or restart TailCam to apply this setup.")


@app.command()
def run(
    host: str | None = typer.Option(None, help="Bind address (default from config)."),
    port: int | None = typer.Option(None, help="Bind port (default from config / $TAILCAM_PORT)."),
    no_tailscale: bool = typer.Option(False, "--no-tailscale", help="Do not run tailscale serve."),
) -> None:
    """Start the TailCam web server."""
    import uvicorn

    paths.ensure_dirs()
    if sys.stdout is None or sys.stderr is None:
        # Windowless service (pythonw on Windows): stdout/stderr don't exist,
        # which breaks uvicorn's logging and hides crashes. Send both to a log
        # file so the service runs reliably and failures are inspectable.
        log_file = open(  # noqa: SIM115 - lives for the process lifetime
            paths.data_dir() / "tailcam.log", "a", buffering=1, encoding="utf-8"
        )
        sys.stdout = sys.stdout or log_file
        sys.stderr = sys.stderr or log_file

    setup_logging()
    if not paths.config_file().exists():
        AppConfig().save()  # write an editable default config on first run
    config = AppConfig.load()
    if host:
        config.server.host = host
    env_port = os.environ.get("TAILCAM_PORT")
    if port:
        config.server.port = port
    elif env_port and env_port.isdigit():
        config.server.port = int(env_port)
    if no_tailscale:
        config.tailscale.auto_serve = False

    # Friendly guard: if the port is taken, TailCam is probably already running
    # as the background service (don't dump a bind traceback).
    import socket

    probe = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        # SO_REUSEADDR: without it, TIME_WAIT sockets left by the previous
        # instance make this probe fail for ~60s after every restart, so the
        # service's own restart looked like "port already in use".
        probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        probe.bind((config.server.host, config.server.port))
    except OSError:
        typer.echo(
            f"Port {config.server.port} is already in use — TailCam is likely already "
            f"running (the background service). Check it with `tailcam doctor`, or use "
            f"a different port: `tailcam run --port <N>`."
        )
        raise typer.Exit(code=1) from None
    finally:
        probe.close()

    # Preflight OpenCV before importing the app: several modules import cv2 at
    # module level, so a broken/missing build (e.g. a hand-built native ARM64
    # Windows env — no cv2 wheels exist there) would otherwise die in a raw
    # ImportError traceback instead of an actionable message.
    try:
        import cv2  # noqa: F401
    except Exception as exc:
        typer.echo(f"OpenCV (cv2) failed to load: {exc}")
        typer.echo(
            "TailCam's camera stack needs OpenCV. Re-run the installer; on an "
            "ARM64 Windows PC (Surface/Snapdragon X) it must use x64 Python — "
            "OpenCV publishes no native ARM64 wheels yet."
        )
        raise typer.Exit(code=1) from None

    from tailcam.web.app import create_app

    application = create_app(config)
    # proxy_headers=False so request.client.host is always the real socket peer.
    # The management API's principal parser trusts Tailscale identity headers only
    # on loopback (Tailscale Serve -> 127.0.0.1); honoring X-Forwarded-For here
    # would let a forwarded address spoof that loopback anchor.
    uvicorn.run(
        application,
        host=config.server.host,
        port=config.server.port,
        log_level="info",
        proxy_headers=False,
    )


def _fleet_tables(config: AppConfig, local_descriptors) -> None:
    """Render the cameras + tailnet-nodes tables (shared by status/doctor)."""
    from tailcam.cluster.fleet import gather_fleet

    fleet = gather_fleet(config, len(local_descriptors))

    cams = Table(title="Cameras", title_style="bold", header_style="bold cyan", expand=False)
    cams.add_column("Host")
    cams.add_column("Name")
    cams.add_column("Backend")
    cams.add_column("Status")
    for d in local_descriptors:
        cams.add_row(fleet.local_host, d.name, d.backend, "[dim]local[/dim]")
    for c in fleet.remote_cameras:
        color = _STATUS_COLOR.get(c.get("status", "offline"), "red")
        cams.add_row(c.get("host", "?"), c.get("name", "?"), c.get("backend", "?"),
                     f"[{color}]{c.get('status', '?')}[/{color}]")
    if local_descriptors or fleet.remote_cameras:
        console.print(cams)
    else:
        console.print("[yellow]No cameras detected.[/yellow]")

    if len(fleet.nodes) > 1:
        nodes = Table(title="Tailnet nodes", title_style="bold", header_style="bold cyan")
        nodes.add_column("Host")
        nodes.add_column("Role")
        nodes.add_column("Reachable")
        nodes.add_column("Version")
        nodes.add_column("Cameras", justify="right")
        for n in fleet.nodes:
            ok = "[green]yes[/green]" if n.reachable else "[red]no[/red]"
            nodes.add_row(n.host, n.role, ok, n.version or "[dim]?[/dim]", str(n.camera_count))
        console.print(nodes)


@app.command()
def status() -> None:
    """Show cameras, tailnet nodes, and the access URL."""
    setup_logging("WARNING")
    paths.ensure_dirs()
    config = AppConfig.load()

    from tailcam.camera import enumerate as cam_enumerate
    from tailcam.tailscale.client import TailscaleClient

    console.print(f"[bold]TailCam {__version__}[/bold]")
    local = cam_enumerate.discover() if "capture" in config.node.roles else []
    if "capture" not in config.node.roles:
        console.print("Local camera discovery disabled by node roles.")
    _fleet_tables(config, local)

    ts = TailscaleClient()
    st = ts.status()
    serve_port = config.tailscale.serve_port
    ts_state = "[green]running[/green]" if st.running else (
        "[yellow]installed, stopped[/yellow]" if st.installed else "[red]not installed[/red]"
    )
    console.print(f"\nTailscale: {ts_state}")
    access = ts.access_url(config.server.port, st.running, serve_port)
    console.print(f"Local URL:  [cyan]http://localhost:{config.server.port}/[/cyan]")
    console.print(f"Access URL: [cyan]{access}[/cyan]")


@app.command()
def doctor() -> None:
    """Run diagnostic checks (Python, OpenCV, cameras, Tailscale, fleet)."""
    setup_logging("ERROR")
    paths.ensure_dirs()
    config = AppConfig.load()

    def ok(label: str, detail: str = "") -> None:
        console.print(f"[green]✓[/green] {label}" + (f"  [dim]{detail}[/dim]" if detail else ""))

    def bad(label: str, detail: str = "") -> None:
        console.print(f"[red]✗[/red] {label}" + (f"  [dim]{detail}[/dim]" if detail else ""))

    pyv = f"{sys.version_info.major}.{sys.version_info.minor}.{sys.version_info.micro}"
    (ok if sys.version_info[:2] >= (3, 10) else bad)("Python 3.10+", pyv)

    from tailcam import hostinfo

    prof = hostinfo.profile()
    ok(
        "Host",
        f"{prof.model or 'generic'} · {prof.total_ram_gb} GB RAM · {prof.cpu_count} CPU · "
        + ("low-power profile" if prof.low_power else "standard profile"),
    )
    if prof.is_raspberry_pi and "capture" in config.node.roles:
        from tailcam.camera.source import uvc_bandwidth_quirk_active

        if uvc_bandwidth_quirk_active():
            ok("USB webcam bandwidth fix", "uvcvideo quirks=0x80 active")
        else:
            bad(
                "USB webcam bandwidth fix",
                "not set — a second USB camera may refuse to stream. Run: "
                "echo 'options uvcvideo quirks=0x80' | sudo tee "
                "/etc/modprobe.d/tailcam-uvcvideo.conf && sudo reboot",
            )
    if config.storage.node:
        ok("Storage node", f"recordings/timelapses go to {config.storage.node}")
    if config.detection.node:
        ok("Detection node", f"object detection runs on {config.detection.node}")

    # Desktop app backends (optional — the server runs fine without them).
    from tailcam.desktop import have_tray, have_webview

    tray_ok, tray_detail = have_tray()
    web_ok, web_detail = have_webview()
    if tray_ok:
        ok("Desktop tray backend", tray_detail)
    else:
        console.print(
            f"[dim]·[/dim] Desktop tray backend  "
            f"[dim]{tray_detail} — pip install 'tailcam\\[desktop]'[/dim]"
        )
    if web_ok:
        ok("Desktop webview backend", web_detail)
    elif tray_ok:
        console.print(
            f"[dim]·[/dim] Desktop webview  "
            f"[dim]{web_detail} — dashboard opens in the browser[/dim]"
        )
    if sys.platform.startswith("linux") and not (tray_ok and web_ok):
        from tailcam.desktop.linux_desktop import gui_diagnostics

        for row_ok, label, hint in gui_diagnostics():
            if row_ok:
                ok(label)
            else:
                console.print(f"[dim]·[/dim] {label}  [dim]{hint}[/dim]")

    try:
        import cv2

        ok("OpenCV import", f"cv2 {cv2.__version__}")
    except Exception as exc:
        bad("OpenCV import", str(exc))

    from tailcam.camera import enumerate as cam_enumerate

    descriptors = cam_enumerate.discover() if "capture" in config.node.roles else []
    real = [d for d in descriptors if d.backend != "synthetic"]
    cam_detail = f"{len(real)} device(s)" if real else "none (synthetic only)"
    if "capture" in config.node.roles:
        (ok if real else bad)("Cameras detected", cam_detail)
    else:
        ok("Camera discovery skipped", "capture role disabled")
    if "capture" in config.node.roles and not real and sys.platform == "darwin":
        console.print(
            "  [dim]macOS: if you see 'not authorized to capture video' above, grant camera "
            "access in[/dim]\n"
            "  [dim]System Settings › Privacy & Security › Camera (enable Terminal, or the "
            "TailCam/Python entry), then re-run.[/dim]"
        )

    data_writable = os.access(paths.data_dir(), os.W_OK)
    (ok if data_writable else bad)("Data dir writable", str(paths.data_dir()))
    ok("Config file", str(paths.config_file()))

    # Is a server (the background service) actually serving on the configured port?
    import httpx

    port = config.server.port
    try:
        r = httpx.get(f"http://127.0.0.1:{port}/api/system", timeout=2.0)
        if r.status_code == 200:
            ok("Server running", f"serving on http://localhost:{port}/")
        else:
            bad("Server running", f"port {port} returned HTTP {r.status_code}")
    except Exception:
        bad("Server running", f"nothing on :{port} (start it: `tailcam install-service`)")

    from tailcam import netsetup

    net = netsetup.check(config)
    if net.closed:
        bad("Home network access", netsetup.closed_sentence(net))
    elif netsetup.needed_ports(config):
        ok("Home network access", net.firewall or "no firewall in the way")
    for note in net.notes:
        console.print(f"[dim]·[/dim] {note}", highlight=False)

    # HomeKit and Home Assistant: only the running service knows.
    try:
        r = httpx.get(f"http://127.0.0.1:{port}/api/integrations", timeout=10.0, trust_env=False)
        homekit, link = r.json()["homekit"], r.json()["homeassistant"]["link"]
    except Exception:
        pass  # said above: nothing is running
    else:
        if "capture" in config.node.roles:
            good, line, hint = _homekit_summary(homekit)
            (ok if good else bad)("HomeKit", line)
            if hint:
                console.print(f"  [dim]{hint}[/dim]", highlight=False)
            good, line, hint = _ha_summary(link)
            if good or link["state"] not in ("found", "not_found"):
                (ok if good else bad)("Home Assistant", line)
            else:  # nobody has to have one
                console.print(f"[dim]·[/dim] Home Assistant  [dim]{line}[/dim]", highlight=False)
            if hint:
                console.print(f"  [dim]{hint}[/dim]", highlight=False)

    from tailcam.tailscale.client import TailscaleClient

    st = TailscaleClient().status()
    if st.running:
        ok("Tailscale running", st.magic_dns or st.ipv4 or "")
    elif st.installed:
        bad("Tailscale", "installed but not running (run `tailscale up`)")
    else:
        bad("Tailscale", "not installed")

    from tailcam.cluster.fleet import gather_fleet

    fleet = gather_fleet(config, len(descriptors))
    peers = [n for n in fleet.nodes if n.role == "peer"]
    reachable = [n for n in peers if n.reachable]
    if peers:
        ok("Tailnet peers", f"{len(reachable)}/{len(peers)} reachable")
    else:
        console.print("[dim]·[/dim] No peer nodes discovered (single-host).")


@app.command(name="network-setup")
def network_setup(
    check: bool = typer.Option(False, "--check", help="Only say what is closed; change nothing."),
    remove: bool = typer.Option(False, "--remove", help="Take back the rules TailCam added."),
    summary: bool = typer.Option(
        False, "--summary", help="Say how to add TailCam to Apple Home and Home Assistant."
    ),
    non_interactive: bool = typer.Option(
        False, "--non-interactive", help="Never ask for a password or permission."
    ),
) -> None:
    """Let Apple Home and Home Assistant on your home network reach TailCam."""
    setup_logging("ERROR")
    from tailcam import netsetup

    if check + remove + summary > 1:
        raise typer.BadParameter("Choose one of --check, --remove and --summary")
    ask = not (non_interactive or netsetup.unattended())
    if remove:
        if not netsetup.remove(ask=ask):
            typer.echo(f"TailCam's firewall rules are still there. Run `{netsetup.COMMAND} "
                       "--remove` in a terminal on this computer.")
            raise typer.Exit(code=1)
        typer.echo("No firewall rules from TailCam are left.")
        return
    config = AppConfig.load()
    status = netsetup.check(config)
    if summary:
        lines = netsetup.home_lines(config)
        if status.closed:
            lines.append(netsetup.closed_sentence(status))
        for line in lines + status.notes:
            typer.echo(line)
        return
    ports = netsetup.needed_ports(config)
    if status.closed and ask and not check:
        typer.echo(f"Opening {status.firewall} for {netsetup.listed(status.closed)}, "
                   "from your local network only. This needs permission once.")
    if not check:  # also closes what is no longer needed
        was_closed = bool(status.closed)
        status = netsetup.open_ports(config, ask=ask and was_closed)
        if was_closed and not status.closed:
            netsetup.try_again(config)
    if status.closed:
        typer.echo(netsetup.closed_sentence(status))
    elif not ports:
        typer.echo("Nothing here needs your home network.")
    elif status.firewall:
        typer.echo(f"{status.firewall} lets your home network in: {netsetup.listed(ports)}.")
    elif not status.notes:
        typer.echo("No firewall is in the way.")
    for note in status.notes:
        typer.echo(note)
    if status.closed:
        raise typer.Exit(code=1)


@app.command()
def cameras() -> None:
    """List detected cameras when this node has the capture role."""
    if "capture" not in AppConfig.load().node.roles:
        typer.echo("Local camera discovery disabled by node roles.")
        return
    from tailcam.camera import enumerate as cam_enumerate

    for desc in cam_enumerate.discover():
        typer.echo(f"{desc.id}\t{desc.backend}\t{desc.name}")


@app.command(name="install-service")
def install_service() -> None:
    """Install and start the TailCam background service (uses the configured port)."""
    setup_logging()
    from tailcam.service import installer

    msg = installer.install()
    typer.echo(msg)
    if msg.startswith("FAILED"):
        raise typer.Exit(code=1)


@app.command(name="uninstall-service")
def uninstall_service() -> None:
    """Stop and remove the TailCam background service."""
    setup_logging()
    from tailcam.service import installer

    typer.echo(installer.uninstall())


def _wait_for_server(port: int, timeout: float = 8.0) -> bool:
    """Poll the local API until the server answers (used after start/restart)."""
    import time

    import httpx

    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            if httpx.get(f"http://127.0.0.1:{port}/api/system", timeout=1.5).status_code == 200:
                return True
        except Exception:
            pass
        time.sleep(0.4)
    return False


def _report_server(port: int) -> None:
    if _wait_for_server(port):
        console.print(f"[green]✓[/green] Serving on [cyan]http://localhost:{port}/[/cyan]")
    else:
        console.print(
            f"[yellow]![/yellow] Server not answering on :{port} yet — check `tailcam doctor`."
        )


@app.command()
def start() -> None:
    """Start the TailCam background service."""
    setup_logging("WARNING")
    from tailcam.service import installer

    msg = installer.start()
    typer.echo(msg)
    if "install-service" not in msg:
        _report_server(AppConfig.load().server.port)


@app.command()
def stop() -> None:
    """Stop the TailCam background service (it starts again at next login/boot)."""
    setup_logging("WARNING")
    from tailcam.service import installer

    typer.echo(installer.stop())


@app.command()
def restart() -> None:
    """Restart the TailCam background service (e.g. after changing config)."""
    setup_logging("WARNING")
    from tailcam.service import installer

    msg = installer.restart()
    typer.echo(msg)
    if "install-service" not in msg:
        _report_server(AppConfig.load().server.port)


@tailscale_app.command("serve")
def tailscale_serve(
    https_port: int | None = typer.Option(
        None, "--https-port", help="Tailnet HTTPS port (443, 8443, or 10000). Saved to config."
    ),
) -> None:
    """Expose the TailCam web UI over HTTPS within your tailnet.

    By default TailCam serves on port 8443 (https://<host>.ts.net:8443/) so it
    won't take over the root URL another app may be using.
    """
    from tailcam.tailscale.client import TailscaleClient

    config = AppConfig.load()
    if https_port is not None:
        config.tailscale.serve_port = https_port
        config.save()
    serve_port = config.tailscale.serve_port

    ts = TailscaleClient()
    if not ts.status().running:
        typer.echo("Tailscale is not running. Run `sudo tailscale up` first.")
        raise typer.Exit(code=1)
    if ts.serve(config.server.port, serve_port):
        typer.echo(f"Serving on {ts.access_url(config.server.port, True, serve_port)}")
    else:
        typer.echo("Failed to start tailscale serve.")
        if sys.platform != "win32":
            import getpass

            typer.echo(
                f"  If it says 'Access denied', grant operator rights: "
                f"sudo tailscale set --operator={getpass.getuser()}"
            )
        raise typer.Exit(code=1)


@tailscale_app.command("serve-off")
def tailscale_serve_off(
    https_port: int | None = typer.Option(
        None, "--https-port", help="Port to stop serving (defaults to the configured one)."
    ),
) -> None:
    """Remove TailCam's tailnet handler on its HTTPS port (leaves other apps intact)."""
    from tailcam.tailscale.client import TailscaleClient

    config = AppConfig.load()
    port = https_port if https_port is not None else config.tailscale.serve_port
    if TailscaleClient().serve_off(port):
        typer.echo(f"Stopped serving on tailnet port {port}.")
    else:
        typer.echo(f"Could not stop serving on port {port} (was it active?).")


@tailscale_app.command("status")
def tailscale_status() -> None:
    """Show Tailscale status."""
    from tailcam.tailscale.client import TailscaleClient

    st = TailscaleClient().status()
    typer.echo(
        f"installed={st.installed} running={st.running} ip={st.ipv4} magicdns={st.magic_dns}"
    )


@app.command()
def config(
    init: bool = typer.Option(False, "--init", help="Write a default config file if missing."),
    port: int | None = typer.Option(None, "--port", help="Set the local web UI port and save."),
    serve_port: int | None = typer.Option(
        None, "--serve-port", help="Set the tailnet HTTPS port and save."
    ),
    host: str | None = typer.Option(None, "--host", help="Set the bind address and save."),
    roles: str | None = typer.Option(
        None, "--roles", help="Comma-separated workload roles; empty means hub. Requires restart."
    ),
    preset: str | None = typer.Option(
        None, "--preset", help="Node preset: hub, camera, storage, compute, all-in-one."
    ),
    node_name: str | None = typer.Option(
        None, "--node-name", help="Display name (up to 64 characters)."
    ),
    reset: bool = typer.Option(False, "--reset", help="Overwrite config.toml with clean defaults."),
    edit: bool = typer.Option(False, "--edit", help="Open config.toml in your $EDITOR."),
) -> None:
    """Show or configure this node. Workload role changes take effect after restart."""
    if roles is not None and preset is not None:
        raise typer.BadParameter("Use either --roles or --preset, not both")
    selected_roles = None
    try:
        if preset is not None:
            if preset not in ROLE_PRESETS:
                raise NodeConfigError("Unknown preset; choose " + ", ".join(ROLE_PRESETS))
            selected_roles = list(ROLE_PRESETS[preset])
        elif roles is not None:
            selected_roles = validate_roles(
                [part.strip() for part in roles.split(",")] if roles else []
            )
        if node_name is not None:
            node_name = validate_node_name(node_name)
    except NodeConfigError as exc:
        raise typer.BadParameter(str(exc)) from exc
    paths.ensure_dirs()
    cfg_path = paths.config_file()
    existed = cfg_path.exists()
    has_values = any(
        value is not None for value in (port, host, serve_port, selected_roles, node_name)
    )

    def apply_values(cfg: AppConfig) -> None:
        if port is not None:
            cfg.server.port = port
        if host is not None:
            cfg.server.host = host
        if serve_port is not None:
            cfg.tailscale.serve_port = serve_port
        if selected_roles is not None or node_name is not None:
            cfg.node = NodeConfig(
                name=cfg.node.name if node_name is None else node_name,
                roles=cfg.node.roles if selected_roles is None else selected_roles,
            )

    # A fresh/editable file must contain the requested roles on its FIRST
    # write. Publishing defaults first could enable all workloads if startup
    # races initialization or the final write fails.
    prepared_for_editor = edit and (reset or not existed)
    if prepared_for_editor:
        draft = AppConfig() if reset else AppConfig.load()
        apply_values(draft)
        draft.save()
    if edit:
        # Existing malformed files can be repaired without loading them first.
        editor = os.environ.get("EDITOR") or ("notepad" if sys.platform == "win32" else "nano")
        subprocess.run([editor, str(cfg_path)], check=False)
    cfg = AppConfig() if reset and not edit else AppConfig.load()
    apply_values(cfg)
    if has_values or (not prepared_for_editor and (reset or (init and not existed))):
        cfg.save()
        typer.echo("Saved config. Restart TailCam to apply changes.")

    typer.echo(f"Config file: {cfg_path}  (exists={cfg_path.exists()})")
    typer.echo(f"  node.name            = {cfg.node.name}")
    typer.echo(f"  node.roles           = {cfg.node.roles}  # [] = hub")
    typer.echo(f"  server.host          = {cfg.server.host}")
    typer.echo(f"  server.port          = {cfg.server.port}        # local web UI port")
    typer.echo(f"  tailscale.auto_serve = {cfg.tailscale.auto_serve}")
    typer.echo(f"  tailscale.serve_port = {cfg.tailscale.serve_port}     # tailnet HTTPS port")
    typer.echo(f"  peers.auto_discover  = {cfg.peers.auto_discover}     # find other TailCam nodes")
    typer.echo(f"  peers.static         = {cfg.peers.static}")


@app.command()
def update(
    check: bool = typer.Option(
        False, "--check", help="Only check for a new version; don't install."
    ),
) -> None:
    """Update TailCam to the latest version and restart the service."""
    setup_logging("WARNING")
    from tailcam import update as upd

    current, latest, newer = upd.update_available(use_cache=False)
    if latest is None:
        typer.echo(f"Current version {current} — couldn't reach GitHub to check for updates.")
        raise typer.Exit(code=1)
    if not newer:
        typer.echo(f"Up to date ({current}).")
        return
    typer.echo(f"Update available: {current} → {latest}")
    if check:
        return

    if sys.platform == "win32":
        # A running tailcam.exe can't replace itself; hand off to the installer.
        upd.spawn_windows_installer()
        typer.echo("Updating via the installer in a background window.")
        typer.echo("Check `tailcam version` in a minute or two (open a new terminal).")
        return

    typer.echo("Installing…")
    if not upd.run_pip_upgrade():
        typer.echo("pip install failed — try re-running the install script.")
        raise typer.Exit(code=1)
    from tailcam.service import installer

    # install(), not restart(): re-rendering the unit migrates nodes still on
    # the legacy anycam.service/com.anycam names, and it restarts either way.
    msg = installer.install() if installer.is_installed() else installer.restart()
    typer.echo(msg)
    # This process still has the old module loaded; ask a fresh interpreter
    # what pip actually left on disk before claiming success.
    now = upd.installed_version()
    if now == latest:
        typer.echo(f"Updated to {latest}.")
        upd.home_setup()
    elif now is None:
        typer.echo(
            f"pip finished, but the installed version couldn't be read back; "
            f"check with `tailcam version` (expected {latest})."
        )
        raise typer.Exit(code=1)
    else:
        typer.echo(
            f"pip finished, but the installed version is {now}, not {latest} "
            f"(was {current}). Re-run the install script to force a clean upgrade."
        )
        raise typer.Exit(code=1)


@app.command()
def migrate() -> None:
    """Move data from a pre-rename AnyCam install into the TailCam locations.

    Runs automatically on the first command after a reinstall; use this to
    re-run it or to migrate explicitly.
    """
    from tailcam import migrate as mig

    if not mig.needs_migration():
        legacy = paths.legacy_config_dir()
        if legacy.exists() or paths.legacy_data_dir().exists():
            typer.echo("Nothing to migrate (TailCam already has its data).")
        else:
            typer.echo("No pre-rename AnyCam install found.")
        return
    actions = mig.migrate()
    for line in actions:
        typer.echo(line)
    typer.echo(f"Migrated {len(actions)} item(s) from AnyCam to TailCam.")


@mcp_app.command("stdio")
def mcp_stdio() -> None:
    """Run the TailCam MCP server over stdio (for Codex, Claude Desktop, Hermes).

    Connects to a running TailCam node at $TAILCAM_URL (default
    http://127.0.0.1:8088) and speaks MCP on stdin/stdout. Add this to your MCP
    client config as command "tailcam", args ["mcp", "stdio"].
    """
    setup_logging()
    config = AppConfig.load()
    if not config.mcp.enabled:
        typer.echo("MCP is disabled in config ([mcp] enabled = false).", err=True)
        raise typer.Exit(code=1)
    from tailcam.mcp.transport_stdio import run_stdio

    run_stdio(config)


@app.command()
def plugins() -> None:
    """List installed TailCam plugins (AI providers, channels, event hooks)."""
    from tailcam.plugins import sdk
    from tailcam.plugins.registry import PluginRegistry

    config = AppConfig.load()
    sdk._set_config(config)
    reg = PluginRegistry(
        disabled=config.plugins.disabled, load_dropins=config.plugins.load_dropins
    )
    table = Table(title="Plugins", title_style="bold", header_style="bold cyan")
    table.add_column("Plugin")
    table.add_column("Kind")
    table.add_column("Source")
    table.add_column("Description")
    for info in sorted(reg.plugin_infos(), key=lambda i: (i.kind, i.id)):
        table.add_row(
            info.name, info.kind,
            "built-in" if info.builtin else "external",
            info.description,
        )
    console.print(table)
    providers = ", ".join(p.id for p in reg.analyzer_providers())
    channels = ", ".join(c.id for c in reg.notification_channels())
    console.print(f"[dim]AI providers:[/dim] {providers}")
    console.print(f"[dim]Notification channels:[/dim] {channels}")
    console.print(f"[dim]Active AI provider:[/dim] {config.ai.provider}")
    if reg.errors:
        for err in reg.errors:
            console.print(f"[yellow]plugin error:[/yellow] {err}")


@app.command(name="plugin-install")
def plugin_install(plugin_id: str) -> None:
    """Install a plugin from the marketplace registry (sha256-verified)."""
    from tailcam.plugins.market import MarketError, PluginMarket

    config = AppConfig.load()
    market = PluginMarket(config.plugins)
    try:
        installed = market.install(plugin_id)
    except MarketError as exc:
        console.print(f"[red]install failed:[/red] {exc}")
        raise typer.Exit(1) from exc
    console.print(
        f"[green]installed[/green] {installed.id} v{installed.version} "
        f"({installed.file}) — restart the service (or hit Reload in the UI) to load it"
    )


@app.command(name="plugin-remove")
def plugin_remove(plugin_id: str) -> None:
    """Uninstall a drop-in plugin by id (file stem)."""
    from tailcam.plugins.market import MarketError, PluginMarket

    config = AppConfig.load()
    market = PluginMarket(config.plugins)
    try:
        removed = market.uninstall(plugin_id)
    except MarketError as exc:
        console.print(f"[red]remove failed:[/red] {exc}")
        raise typer.Exit(1) from exc
    if not removed:
        console.print(f"[yellow]no plugin named[/yellow] {plugin_id}")
        raise typer.Exit(1)
    console.print(f"[green]removed[/green] {plugin_id}")


def _homekit_status() -> dict | None:
    """What the running service says about HomeKit, or None when nothing runs."""
    import httpx

    url = f"http://127.0.0.1:{AppConfig.load().server.port}/api/integrations"
    try:
        return httpx.get(url, timeout=10.0, trust_env=False).raise_for_status().json()["homekit"]
    except (httpx.HTTPError, ValueError, KeyError):
        return None


def _homekit_summary(hk: dict) -> tuple[bool, str, str]:
    """(all is well, one line, what to do next)"""
    if not hk["enabled"]:
        return True, "off", "Turn it on with: tailcam homekit on"
    if not hk["running"]:
        return False, "not running", hk["error"] or "It is still starting. Try again in a moment."
    name = f'"{hk["bridge_name"]}"'
    line = f"{name} is added to a home" if hk["paired"] else (
        f"{name} is ready to add, setup code {hk['pin']}"
    )
    if not hk["ffmpeg_present"]:
        return False, line, "Live video needs ffmpeg, and this computer has none."
    return True, line, ""


def _homekit_show(hk: dict) -> None:
    _, line, hint = _homekit_summary(hk)
    typer.echo(f"HomeKit: {line}")
    if hint:
        typer.echo(hint)
    if hk["running"] and not hk["paired"]:
        typer.echo("On your iPhone open Home, tap +, then Add Accessory, and scan the code.")
        typer.echo("Or tap More options, pick this TailCam and type the setup code.")
        if hk["setup_uri"] and sys.stdout.isatty():
            import pyqrcode

            code = pyqrcode.create(hk["setup_uri"])
            typer.echo(code.terminal(module_color="black", background="white", quiet_zone=2))


@homekit_app.callback()
def homekit(ctx: typer.Context) -> None:
    """Show the HomeKit setup code and whether it is running."""
    if ctx.invoked_subcommand is not None:
        return
    hk = _homekit_status()
    if hk is None:
        typer.echo("TailCam is not running. Start it with `tailcam start` and try again.")
        raise typer.Exit(code=1)
    _homekit_show(hk)


def _homekit_switch(on: bool) -> None:
    import httpx

    config = AppConfig.load()
    url = f"http://127.0.0.1:{config.server.port}/api/integrations/homekit"
    try:
        # Starting can take a while: it waits until the bridge answers.
        resp = httpx.post(url, json={"enabled": on}, timeout=60.0, trust_env=False)
        _homekit_show(resp.raise_for_status().json())
    except httpx.ConnectError:
        config.homekit.enabled = on
        config.save()
        typer.echo(f"HomeKit is {'on' if on else 'off'} from the next time TailCam starts.")
    except (httpx.HTTPError, ValueError):
        typer.echo("TailCam did not answer. Try again in a moment.")
        raise typer.Exit(code=1) from None


@homekit_app.command(name="on")
def homekit_on() -> None:
    """Show your cameras in Apple's Home app."""
    _homekit_switch(True)


@homekit_app.command(name="off")
def homekit_off() -> None:
    """Stop showing them. A home that is already paired stays paired."""
    _homekit_switch(False)


def _ha_call(action: str = "", timeout: float = 60.0, **body: object) -> dict:
    """Ask the running service about Home Assistant, or tell it to do something."""
    import httpx

    base = f"http://127.0.0.1:{AppConfig.load().server.port}/api/integrations"
    try:
        with httpx.Client(timeout=timeout, trust_env=False) as client:
            resp = (
                client.post(f"{base}/homeassistant/{action}", json=body) if action
                else client.get(base)
            )
        data = resp.json()
    except (httpx.HTTPError, ValueError):
        typer.echo("TailCam is not running. Start it with `tailcam start` and try again.")
        raise typer.Exit(code=1) from None
    if resp.status_code != 200:
        typer.echo(str(data.get("detail") or "That did not work."))
        raise typer.Exit(code=1)
    return (data if action else data["homeassistant"])["link"]


_HA_ROUTES = {
    "this_computer": "directly, on this computer",
    "tailscale": "over Tailscale",
    "local_network": "over your local network, with a password",
}


def _ha_summary(link: dict) -> tuple[bool, str, str]:
    """(all is well, one line, what to do next)"""
    home, found, problem = link["home"] or {}, link["found"], link["problem"]
    name = f"{home.get('name')} ({home.get('url')})"
    if link["state"] == "connected":
        added = sum(c["state"] == "added" for c in link["cameras"])
        line = f"connected to {name}, {added} of {len(link['cameras'])} camera(s) added"
        failed = next((c["problem"] for c in link["cameras"] if c["state"] == "failed"), "")
        return not (problem or failed), line, problem or failed
    if link["state"] == "connecting":
        return True, f"connecting to {name}", ""
    if link["state"] == "unreachable":
        return False, f"{name} is not answering", problem
    if link["state"] == "needs_approval":
        return False, f"{name} needs your approval", f"{problem} Run: tailcam homeassistant connect"
    if found:
        line = "found " + ", ".join(f"{f['name']} ({f['url']})" for f in found)
        return False, line, "Connect it with: tailcam homeassistant connect"
    if link["state"] == "searching":
        return True, "looking for it on your network", ""
    return False, "not found on your network", problem or (
        "If you have one, run: tailcam homeassistant connect http://its-address:8123"
    )


def _ha_show(link: dict) -> None:
    _, line, hint = _ha_summary(link)
    typer.echo(f"Home Assistant: {line}")
    if link["state"] in ("connected", "unreachable"):
        for cam in link["cameras"]:
            typer.echo(f"  {cam['name']}: {cam['state']}  {cam['problem']}".rstrip())
        if link["route"]:
            typer.echo(f"  It gets the pictures {_HA_ROUTES[link['route']]}.")
        if link["state"] == "connected":
            sensors = "there" if link["sensors"] else "not there (yet)"
            typer.echo(f"  Motion and online sensors: {sensors}")
    if hint:
        typer.echo(hint)


@ha_app.callback()
def homeassistant(ctx: typer.Context) -> None:
    """Show whether Home Assistant is found and connected."""
    if ctx.invoked_subcommand is None:
        _ha_show(_ha_call())


@ha_app.command(name="find")
def homeassistant_find(
    deep: bool = typer.Option(
        False, "--deep", help="Also try every address on your local network."
    ),
) -> None:
    """Look for Home Assistant now."""
    typer.echo("Looking for Home Assistant...")
    _ha_show(_ha_call("find", deep=deep))


@ha_app.command(name="connect")
def homeassistant_connect(
    url: str | None = typer.Argument(None, help="Its address, if TailCam did not find it."),
) -> None:
    """Open the page where you connect Home Assistant and approve it."""
    import webbrowser

    from tailcam.tailscale.client import TailscaleClient

    link = _ha_call("find", url=url) if url else _ha_call()
    if link["state"] in ("not_found", "searching"):
        typer.echo("Looking for Home Assistant...")
        link = _ha_call("find")
    if url and link["problem"]:
        typer.echo(link["problem"])
        raise typer.Exit(code=1)
    if link["state"] in ("connected", "connecting") or not (link["found"] or link["home"]):
        _ha_show(link)
        return
    config = AppConfig.load()
    page = "settings#integrations"
    here = f"http://127.0.0.1:{config.server.port}/{page}"
    typer.echo("Press Connect on this page, then approve TailCam in Home Assistant:")
    typer.echo(f"  {here}")
    status = TailscaleClient().status()
    if status.running and status.magic_dns and config.tailscale.auto_serve:
        port = config.tailscale.serve_port
        there = f"https://{status.magic_dns}" + ("" if port == 443 else f":{port}")
        typer.echo(f"  From another device: {there}/{page}")
    if sys.stdout.isatty() and not os.environ.get("SSH_CONNECTION"):
        webbrowser.open(here)


@ha_app.command(name="disconnect")
def homeassistant_disconnect(
    remove: bool = typer.Option(
        False, "--remove", help="Also delete the cameras and sensors TailCam added there."
    ),
) -> None:
    """End the approval. The cameras stay in Home Assistant unless you say --remove."""
    link = _ha_call("disconnect", remove=remove)
    typer.echo("Disconnected from Home Assistant.")
    if link["problem"]:
        typer.echo(link["problem"])


@app.command()
def version() -> None:
    """Print the TailCam version."""
    typer.echo(__version__)


# --------------------------------------------------------------------------
# desktop app (issue #38) — `tailcam app`
# --------------------------------------------------------------------------
# Note the escaped bracket: rich would otherwise parse [desktop] as markup.
_DESKTOP_HINT = (
    "The desktop app needs its optional backends. Install them into this venv:\n"
    "    pip install 'tailcam\\[desktop]'"
)


@desktop_app.callback()
def desktop_run(
    ctx: typer.Context,
    url: str = typer.Option(
        "",
        "--url",
        help="Client mode: front a REMOTE node at its Tailscale Serve HTTPS URL.",
    ),
    no_window: bool = typer.Option(
        False, "--no-window", help="Start the tray without opening the dashboard window."
    ),
    check: bool = typer.Option(
        False, "--check", help="Verify GUI backends are importable and exit."
    ),
    smoke: bool = typer.Option(
        False, "--smoke", help="Build the real state + menu model headlessly and exit (CI)."
    ),
) -> None:
    """Run the TailCam desktop app (menu-bar on macOS, tray elsewhere)."""
    if ctx.invoked_subcommand is not None:
        return
    from tailcam.desktop import have_tray, have_webview

    if check:
        tray_ok, tray_detail = have_tray()
        web_ok, web_detail = have_webview()
        tray_flag = "[green]ok[/green]" if tray_ok else "[red]missing[/red]"
        web_flag = "[green]ok[/green]" if web_ok else "[yellow]missing[/yellow]"
        web_note = "" if web_ok else " (dashboard opens in the browser instead)"
        console.print(f"tray:    {tray_flag} — {tray_detail}")
        console.print(f"webview: {web_flag} — {web_detail}{web_note}")
        if not tray_ok:
            console.print(_DESKTOP_HINT)
        raise typer.Exit(0 if tray_ok else 1)

    from tailcam.desktop.app import DesktopApp

    application = DesktopApp(client_url=url or None)
    if smoke:
        result = application.smoke()
        console.print_json(data=result)
        raise typer.Exit(0)

    tray_ok, tray_detail = have_tray()
    if not tray_ok:
        console.print(f"[red]{tray_detail}[/red]")
        console.print(_DESKTOP_HINT)
        raise typer.Exit(1)
    raise typer.Exit(application.run(open_window_on_launch=not no_window))


@desktop_app.command("install")
def desktop_install(
    autostart: bool = typer.Option(
        False, "--autostart", help="Linux/Windows: also start the tray at login."
    ),
) -> None:
    """Create the OS launcher: TailCam.app (macOS) / .desktop entry (Linux) /
    Start-menu shortcut (Windows)."""
    if sys.platform == "darwin":
        from tailcam.desktop.macos_bundle import install_app

        bundle = install_app()
        console.print(f"[green]Installed[/green] {bundle}")
        console.print("Launch it from Spotlight/Launchpad as “TailCam”.")
        return
    if sys.platform.startswith("linux"):
        from tailcam.desktop.linux_desktop import install_entries

        entry = install_entries(autostart=autostart)
        console.print(f"[green]Installed[/green] {entry}")
        console.print(
            "Launch it from your app grid as “TailCam”"
            + (" — the tray also starts at login." if autostart else ".")
        )
        return
    if sys.platform == "win32":
        from tailcam.desktop.windows_shortcut import install_shortcut

        lnk = install_shortcut(autostart=autostart)
        console.print(f"[green]Installed[/green] {lnk}")
        console.print(
            "Launch it from the Start menu as “TailCam”"
            + (" — the tray also starts at login." if autostart else ".")
        )
        return
    console.print(f"`tailcam app install` doesn't support this platform ({sys.platform}).")
    raise typer.Exit(1)


@desktop_app.command("uninstall")
def desktop_uninstall() -> None:
    """Remove the desktop launcher."""
    if sys.platform == "darwin":
        from tailcam.desktop.macos_bundle import uninstall_app

        removed = uninstall_app()
    elif sys.platform.startswith("linux"):
        from tailcam.desktop.linux_desktop import uninstall_entries

        removed = uninstall_entries()
    elif sys.platform == "win32":
        from tailcam.desktop.windows_shortcut import uninstall_shortcut

        removed = uninstall_shortcut()
    else:
        console.print(f"`tailcam app uninstall` doesn't support this platform ({sys.platform}).")
        raise typer.Exit(1)
    console.print("[green]Removed[/green]" if removed else "Nothing was installed.")


def main() -> None:
    app()


if __name__ == "__main__":
    main()
