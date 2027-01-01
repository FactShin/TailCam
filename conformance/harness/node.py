"""One TailCam node as a real operating-system process.

The node is set up only the way a user or installer could set it up: the
``setup`` command, edits to ``config.toml``, environment variables, and then
the HTTP API. Nothing here imports the implementation under test, so the same
harness drives the Python reference and a Rust binary.

``TAILCAM_BIN`` selects the implementation: a command line (split like a
shell would) that accepts the ``tailcam`` CLI arguments. It defaults to the
Python reference launcher, ``conformance/pyref.py``.
"""

from __future__ import annotations

import copy
import os
import re
import shlex
import socket
import subprocess
import sys
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any

import httpx
import tomli_w

try:  # Python 3.11+
    import tomllib
except ModuleNotFoundError:  # pragma: no cover - 3.10
    import tomli as tomllib  # type: ignore[no-redef]

from harness.client import Client

REPO = Path(__file__).resolve().parents[2]
READY_TIMEOUT = float(os.environ.get("CONFORMANCE_READY_TIMEOUT", "45"))

# Settings every conformance node starts from, so a run never reaches the
# network, a developer's own fleet, or a model download.
BASE_CONFIG: dict[str, dict[str, Any]] = {
    "tailscale": {"auto_serve": False},
    "peers": {"auto_discover": False},
    "ai": {"enabled": False, "base_url": "http://127.0.0.1:1"},
    "detection": {"enabled": False},
}


def command(name: str | None = None) -> list[str]:
    """The implementation to run for a node.

    ``TAILCAM_BIN_<NAME>`` (the node's name, upper-cased, other characters as
    ``_``) overrides ``TAILCAM_BIN`` for that one node, so a fleet can mix
    implementations: ``TAILCAM_BIN_CAM=/path/to/rust/tailcam`` puts a Rust
    camera node between a Python hub and a Python storage node.
    """
    candidates = ["TAILCAM_BIN"]
    if name:
        candidates.insert(0, "TAILCAM_BIN_" + re.sub(r"[^A-Za-z0-9]", "_", name).upper())
    for variable in candidates:
        raw = os.environ.get(variable, "").strip()
        if raw:
            return shlex.split(raw, posix=os.name != "nt")
    return [sys.executable, str(REPO / "conformance" / "pyref.py")]


def is_reference() -> bool:
    """True when the implementation under test is the Python reference."""
    return not os.environ.get("TAILCAM_BIN", "").strip()


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def wait_for(
    probe: Callable[[], Any],
    *,
    timeout: float = 20.0,
    interval: float = 0.1,
    what: str = "condition",
) -> Any:
    """Poll ``probe`` until it returns something truthy; return that value."""
    deadline = time.monotonic() + timeout
    last_error: Exception | None = None
    while time.monotonic() < deadline:
        try:
            value = probe()
            if value:
                return value
        except (httpx.HTTPError, AssertionError, KeyError, IndexError, ValueError) as exc:
            last_error = exc
        time.sleep(interval)
    suffix = f" (last error: {last_error!r})" if last_error else ""
    raise AssertionError(f"timed out after {timeout:.0f}s waiting for {what}{suffix}")


def _merge(target: dict[str, Any], patch: dict[str, Any]) -> None:
    for key, value in patch.items():
        if isinstance(value, dict) and isinstance(target.get(key), dict):
            _merge(target[key], value)
        else:
            target[key] = value


class Node:
    def __init__(
        self,
        root: Path,
        name: str,
        *,
        roles: list[str] | None = None,
        preset: str | None = None,
        config: dict[str, dict[str, Any]] | None = None,
        peers: list[str] | None = None,
        env: dict[str, str] | None = None,
        synthetic_id: str | None = None,
        setup: bool = True,
    ) -> None:
        self.root = root
        self.name = name
        self.roles = roles
        self.preset = preset
        self.config_patch = config or {}
        self.peers = peers or []
        self.extra_env = env or {}
        self.synthetic_id = synthetic_id
        self.run_setup = setup
        self.port = free_port()
        self.url = f"http://127.0.0.1:{self.port}"
        self.data_dir = root / "data"
        self.config_dir = root / "config"
        self.config_path = self.config_dir / "config.toml"
        self.log_path = root / "server.log"
        self.process: subprocess.Popen[bytes] | None = None
        self._log: Any = None
        self.client = Client(self.url)
        self._configured = False

    # -- environment and CLI ------------------------------------------------
    def environment(self) -> dict[str, str]:
        env = dict(os.environ)
        for key in ("TAILCAM_CONFIG", "TAILCAM_PORT", "TAILCAM_RAW_V4L2", "TAILCAM_RIFE"):
            env.pop(key, None)
        loopback = "127.0.0.1,localhost,::1"
        for key in ("NO_PROXY", "no_proxy"):
            env[key] = f"{env[key]},{loopback}" if env.get(key) else loopback
        env.update(
            {
                "TAILCAM_DATA_DIR": str(self.data_dir),
                "TAILCAM_CONFIG_DIR": str(self.config_dir),
                "TAILCAM_SYNTHETIC": "1",
                "TAILCAM_LOW_POWER": "0",
                "TAILCAM_HOST": self.name,
                "TAILCAM_PEERS": ",".join(self.peers),
                "PYTHONUNBUFFERED": "1",
                # A build that is not Python may borrow one for optional
                # features (plugins, HomeKit, training). The suite describes a
                # node that has none of those libraries, whatever happens to
                # be installed on the machine running it; a test that wants a
                # Python names one itself.
                "TAILCAM_PYTHON": str(self.root / "no-python"),
                # From 1.11 a node looks for Home Assistant on the network and
                # shows its cameras to Apple Home without being asked. A test
                # node does neither: the network here is not a home, and two
                # nodes on one machine would announce the same thing. A test
                # of either feature gives the address, or switches it on.
                "TAILCAM_HOMEASSISTANT": "0",
                "TAILCAM_HOMEKIT": "0",
            }
        )
        if self.synthetic_id:
            env["TAILCAM_SYNTHETIC_ID"] = self.synthetic_id
        else:
            env.pop("TAILCAM_SYNTHETIC_ID", None)
        env.update(self.extra_env)
        return env

    def cli(
        self, *args: str, timeout: float = 60.0, stdin: str | None = None
    ) -> subprocess.CompletedProcess[str]:
        """Run a CLI command against this node's directories."""
        return subprocess.run(
            [*command(self.name), *args],
            env=self.environment(),
            capture_output=True,
            text=True,
            timeout=timeout,
            input=stdin,
        )

    # -- configuration ------------------------------------------------------
    def read_config(self) -> dict[str, Any]:
        with self.config_path.open("rb") as handle:
            return tomllib.load(handle)

    def write_config(self, data: dict[str, Any]) -> None:
        self.config_dir.mkdir(parents=True, exist_ok=True)
        self.config_path.write_text(tomli_w.dumps(data), encoding="utf-8")

    def patch_config(self, patch: dict[str, dict[str, Any]]) -> None:
        data = self.read_config()
        _merge(data, patch)
        self.write_config(data)

    def configure(self) -> None:
        """First-time setup through the CLI, then the conformance defaults."""
        if self._configured:
            return
        self.root.mkdir(parents=True, exist_ok=True)
        if self.run_setup:
            args = ["setup", "--port", str(self.port), "--node-name", self.name, "--quiet"]
            if self.preset is not None:
                args += ["--preset", self.preset]
            elif self.roles is not None:
                args += ["--roles", ",".join(self.roles)]
            result = self.cli(*args)
            assert result.returncode == 0, f"setup failed: {result.stdout}\n{result.stderr}"
            # A copy: merging a node's own settings into the shared defaults
            # would hand them to every node configured after it.
            patch: dict[str, dict[str, Any]] = copy.deepcopy(BASE_CONFIG)
            _merge(patch, self.config_patch)
            self.patch_config(patch)
        self._configured = True

    # -- lifecycle ----------------------------------------------------------
    def start(self, *, wait: bool = True) -> Node:
        self.configure()
        assert self.process is None, "node already running"
        self._log = self.log_path.open("ab")
        self.process = subprocess.Popen(
            [
                *command(self.name),
                "run",
                "--host",
                "127.0.0.1",
                "--port",
                str(self.port),
                "--no-tailscale",
            ],
            env=self.environment(),
            stdout=self._log,
            stderr=subprocess.STDOUT,
            stdin=subprocess.DEVNULL,
        )
        if wait:
            self.wait_ready()
        return self

    def wait_ready(self) -> None:
        deadline = time.monotonic() + READY_TIMEOUT
        while time.monotonic() < deadline:
            assert self.process is not None
            if self.process.poll() is not None:
                raise AssertionError(
                    f"node {self.name} exited with {self.process.returncode}:\n{self.log_tail()}"
                )
            try:
                if self.client.raw("GET", "/api/system", timeout=1.0).status_code == 200:
                    return
            except httpx.HTTPError:
                pass
            time.sleep(0.1)
        raise AssertionError(f"node {self.name} did not become ready:\n{self.log_tail()}")

    def stop(self, *, crash: bool = False) -> int | None:
        process, self.process = self.process, None
        code: int | None = None
        if process is not None:
            if crash:
                process.kill()
            else:
                process.terminate()
            try:
                code = process.wait(timeout=30)
            except subprocess.TimeoutExpired:
                process.kill()
                code = process.wait(timeout=10)
        if self._log is not None:
            self._log.close()
            self._log = None
        return code

    def restart(self) -> Node:
        self.stop()
        return self.start()

    def close(self) -> None:
        self.stop()
        self.client.close()

    def log_tail(self, lines: int = 40) -> str:
        try:
            text = self.log_path.read_text(encoding="utf-8", errors="replace")
        except OSError:
            return "<no log>"
        return "\n".join(text.splitlines()[-lines:])

    # -- conveniences used by many tests -------------------------------------
    def camera_id(self) -> str:
        """The id of this node's (single, synthetic) camera once it is online."""

        def online() -> str | None:
            cameras = self.client.get("/api/cameras", params={"scope": "local"}).json()
            return cameras[0]["id"] if cameras and cameras[0]["status"] == "online" else None

        return wait_for(online, timeout=30, what=f"{self.name} camera online")

    def system(self) -> dict[str, Any]:
        return self.client.get("/api/system").json()
