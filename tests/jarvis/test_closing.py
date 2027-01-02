"""What happens when the owner closes the window the hub runs in, tried on a real hub in a process of its own."""

from __future__ import annotations

import asyncio
import json
import os
import signal
import socket
import subprocess
import sys
import venv
from pathlib import Path
from typing import Any

import pytest

from tailcam.jarvis.config import Store

from .conftest import KEY, TOKEN, World, make_world, until
from .fake_openai import close_peer
from .test_parts import RUNNING, TailscaleScript

pytestmark = pytest.mark.anyio

# Asks the window of another process to close, as the X does. It has to join that window to find it.
PRESS_THE_X = """
import ctypes, sys
kernel, user = ctypes.windll.kernel32, ctypes.windll.user32
kernel.GetConsoleWindow.restype = ctypes.c_void_p
user.PostMessageW.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_void_p, ctypes.c_void_p]
kernel.FreeConsole()
assert kernel.AttachConsole(int(sys.argv[1])), "could not join the window"
window = kernel.GetConsoleWindow()
kernel.FreeConsole()
assert window and user.PostMessageW(window, 0x0010, None, None), "the window took no message"
"""


def start(home: Path) -> subprocess.Popen[bytes]:
    command = [sys.executable, "-m", "tailcam.jarvis", "run", "--no-tailscale"]
    env = {**os.environ, "JARVIS_HOME": str(home)}
    options: dict[str, Any] = {}
    if sys.platform == "win32":
        # As start.ps1 does it: PowerShell, then a .venv Python, which starts the real one. All three
        # share the window, and each is told that it closes.
        venv.create(home / "venv")
        env["PYTHONPATH"] = os.pathsep.join(path for path in sys.path if path)
        script = f"& '{home / 'venv' / 'Scripts' / 'python.exe'}' -m tailcam.jarvis run --no-tailscale"
        command = ["powershell", "-NoProfile", "-Command", script]
        look = subprocess.STARTUPINFO(dwFlags=subprocess.STARTF_USESHOWWINDOW, wShowWindow=0)
        options = {"creationflags": subprocess.CREATE_NEW_CONSOLE, "startupinfo": look}
    return subprocess.Popen(command, cwd=Path(__file__).parents[1], env=env, **options)


def close_the_window(hub: subprocess.Popen[bytes]) -> None:
    if sys.platform == "win32":
        subprocess.run([sys.executable, "-c", PRESS_THE_X, str(hub.pid)], check=True, timeout=20)
    else:
        os.kill(hub.pid, signal.SIGHUP)


@pytest.mark.skipif(sys.platform == "win32", reason="Windows has no such signal; there the service just ends it")
async def test_in_the_background(tmp_path: Path) -> None:
    """As a service manager runs it: nobody to ask, output that is kept, and a polite signal at the end."""
    home, programs = tmp_path / "home", tmp_path / "programs"
    programs.mkdir()
    tailscale = TailscaleScript(programs)
    tailscale.state.write_text(json.dumps({"calls": [], "status": RUNNING, "serve": {}}))
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    Store(home).save_config(port=port)
    Store(home).save_secrets(token=TOKEN)
    env = {**os.environ, "JARVIS_HOME": str(home), "PATH": f"{programs}{os.pathsep}{os.environ['PATH']}"}
    command = [sys.executable, "-m", "tailcam.jarvis", "run", "--background"]
    with (tmp_path / "output").open("wb") as output:
        hub = subprocess.Popen(
            command, cwd=Path(__file__).parents[1], env=env, stdin=subprocess.DEVNULL, stdout=output, stderr=output
        )
    store = Store(home)
    try:
        await until(lambda: store.log_path.exists() and "phones reach" in store.log_path.read_text(), 30, "the hub")
        assert tailscale.serving == ["laptop.tail1.ts.net:8444"]
        hub.send_signal(signal.SIGTERM)
        await until(lambda: hub.poll() is not None, 10, "the hub to stop")
    finally:
        hub.kill()
        hub.wait()
    assert tailscale.serving == []  # its address must not lead to whatever takes its port next
    kept = (tmp_path / "output").read_text() + store.log_path.read_text()
    assert store.secrets.token and store.secrets.token not in kept


async def test_closing_the_window(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    async with make_world(tmp_path / "unused", monkeypatch) as world:
        home = tmp_path / "home"
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            port = probe.getsockname()[1]
        store = Store(home)
        store.save_secrets(openai_key=KEY, token=TOKEN)
        store.save_config(tailcam_url=world.store.config.tailcam_url, port=port)
        outside = World(
            store, world.openai, world.anthropic, world.chatgpt, world.tailcam, f"http://127.0.0.1:{port}", world.app
        )
        hub = await asyncio.to_thread(start, home)
        try:
            await until(lambda: store.log_path.exists() and "running on" in store.log_path.read_text(), 30, "the hub")
            _, fake, _ = await outside.start()
            await fake.call_tools(fake.delegate(), [("start_recording", {"camera": "Front Door", "minutes": 5})])
            assert world.tailcam.recording == {"Front Door"}
            await asyncio.to_thread(close_the_window, hub)
            await until(lambda: hub.poll() is not None, 10, "the hub to stop")
            assert fake.closed_reason == "close_requested"
            assert world.tailcam.recording == set()
            assert "Finished server process" in store.log_path.read_text()
        finally:
            if hub.poll() is None:
                if sys.platform == "win32":
                    subprocess.run(["taskkill", "/F", "/T", "/PID", str(hub.pid)], check=False)
                hub.kill()
            hub.wait()
            await outside.http.aclose()
            for phone in outside.phones:
                await close_peer(phone.pc)
