"""Apple HomeKit: the bridge a camera node runs without being asked (1.11).

From 1.11 a node with cameras shows them to Apple Home by itself: it picks a
setup code, a name that says which computer it is and a free port, and keeps
the bridge in step with the network and the cameras from then on. These tests
run a real bridge, so they need the HomeKit library. A build that borrows a
Python for it is given one that has the library (``CONFORMANCE_HOMEKIT_PYTHON``,
or the Python running the tests); where none has it the tests that need a
running bridge are skipped, unless ``CONFORMANCE_REQUIRE_HOMEKIT=1`` says that
must not happen, as CI does.

What the bridge says to an iPhone is HAP-python's business and is not tested
here. What is: when it runs, what it is called, where it listens, what it
remembers, and the sentence it gives when it cannot run.
"""

from __future__ import annotations

import json
import os
import re
import socket
import subprocess
import sys
from collections.abc import Callable
from typing import Any

import pytest
from harness.node import Node, free_port, is_reference, wait_for

CAMERA_ID = "/dev/video0"
PIN = re.compile(r"\d{3}-\d{2}-\d{3}")
KEPT_OFF = "HomeKit is kept off on this computer by TAILCAM_HOMEKIT=0."
NO_CAMERA = "No camera yet. Plug one in and HomeKit starts by itself."
ON_A_HUB = (
    "This TailCam has no cameras of its own. Use HomeKit on the computer the cameras "
    "are plugged into."
)
PAIRED_WITH = "5d9f1e8a-7a53-4c2d-9b0f-0f6a6f3b7c11"

# Why the build under test has no such bridge, once that is known.
_TOO_OLD: list[str] = []
# The Python a borrowing build is given, or why there is none.
_LIBRARY: list[str | None] = []


def library_python() -> str | None:
    """A Python with a HomeKit library new enough to be safe, or None."""
    if not _LIBRARY:
        chosen = os.environ.get("CONFORMANCE_HOMEKIT_PYTHON", "").strip() or sys.executable
        probe = (
            "import pyhap.const as c, pyqrcode\n"
            "raise SystemExit(0 if (c.MAJOR_VERSION, c.MINOR_VERSION) >= (5, 2) else 1)"
        )
        found = subprocess.run([chosen, "-c", probe], capture_output=True, check=False)
        _LIBRARY.append(chosen if found.returncode == 0 else None)
    return _LIBRARY[0]


def a_node(
    make_node: Callable[..., Node], name: str = "attic-pi", *, bridge: bool = True, **kwargs: Any
) -> Node:
    """A camera node with HomeKit switched on, or a skip where that cannot be.

    ``bridge=False`` is a node that is not allowed to run one, which needs no
    library.
    """
    if _TOO_OLD:
        pytest.skip(_TOO_OLD[0])
    env = {"TAILCAM_HOMEKIT": "1" if bridge else "0", **kwargs.pop("env", {})}
    if bridge and not is_reference():
        python = library_python()
        if python is None:
            reason = "no Python here has the HomeKit library (HAP-python 5.2 or newer)"
            if os.environ.get("CONFORMANCE_REQUIRE_HOMEKIT", "").strip() == "1":
                pytest.fail(reason)
            pytest.skip(reason)
        env["TAILCAM_PYTHON"] = python
    config = kwargs.pop("config", {})
    homekit = config.setdefault("homekit", {})
    homekit.setdefault("enabled", True)
    homekit.setdefault("port", free_port())
    kwargs.setdefault("synthetic_id", CAMERA_ID)
    node = make_node(name, config=config, env=env, **kwargs)
    version = node.system()["version"]
    if version.startswith("1.") and tuple(int(n) for n in version.split(".")[:2]) < (1, 11):
        _TOO_OLD.append(f"the reference is {version}; this HomeKit bridge is new in 1.11")
        pytest.skip(_TOO_OLD[0])
    return node


def homekit(node: Node) -> dict[str, Any]:
    return node.client.get("/api/integrations", expect=200).json()["homekit"]


def switch(node: Node, **change: Any) -> dict[str, Any]:
    return node.client.post("/api/integrations/homekit", json=change, expect=200).json()


def running(node: Node, timeout: float = 40.0) -> dict[str, Any]:
    """The bridge's status once it runs."""
    wait_for(lambda: homekit(node)["running"], timeout=timeout, what="the HomeKit bridge")
    return homekit(node)


def stopped_saying(node: Node, sentence: str, timeout: float = 30.0) -> None:
    def there() -> bool:
        status = homekit(node)
        return not status["running"] and status["error"] == sentence

    wait_for(there, timeout=timeout, what=f"HomeKit to stop and say {sentence!r}")


def numbers(node: Node) -> dict[str, Any]:
    return json.loads((node.config_dir / "homekit-cameras.json").read_text())


def answers_on(port: int) -> str:
    """The first line the bridge answers a plain request with, on whichever of
    this computer's addresses it listens."""
    names = {"127.0.0.1"}
    try:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as way_out:
            way_out.connect(("8.8.8.8", 80))
            names.add(way_out.getsockname()[0])
    except OSError:
        pass
    try:
        names.update(info[4][0] for info in socket.getaddrinfo(socket.gethostname(), None, 2))
    except OSError:
        pass
    for address in sorted(names):
        try:
            with socket.create_connection((address, port), timeout=2) as sock:
                sock.sendall(b"GET /accessories HTTP/1.1\r\nHost: bridge\r\n\r\n")
                sock.settimeout(5)
                return sock.recv(200).decode("latin-1").split("\r\n")[0]
        except OSError:
            continue
    return ""


def taken(port: int) -> socket.socket:
    """Another program that got there first, on every address."""
    sock = socket.socket()
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind(("0.0.0.0", port))
    sock.listen()
    return sock


def test_the_first_start_needs_no_settings(make_node: Callable[..., Node]) -> None:
    node = a_node(make_node)
    status = running(node)
    # Two TailCams in one home can be told apart.
    assert status["bridge_name"] == "TailCam attic-pi"
    assert PIN.fullmatch(status["pin"])
    assert status["setup_uri"].startswith("X-HM://")
    assert "<svg" in status["setup_qr"]
    assert (status["enabled"], status["available"], status["paired"]) == (True, True, False)
    assert status["error"] == ""
    assert status["cameras"] == [{"id": CAMERA_ID, "name": "Synthetic Camera"}]

    # What it chose is kept: the code on the box must not change at a restart.
    saved = node.read_config()["homekit"]
    assert (saved["pin"], saved["port"], saved["bridge_name"]) == (
        status["pin"],
        status["port"],
        "TailCam attic-pi",
    )
    # A home remembers cameras by number. 1 is the bridge itself.
    remembered = numbers(node)
    assert re.fullmatch(r"[0-9A-Z]{4}", remembered["setup_id"])
    assert list(remembered["cameras"]) == [CAMERA_ID]
    assert remembered["cameras"][CAMERA_ID]["aid"] == 2
    assert remembered["cameras"][CAMERA_ID]["name"] == "Synthetic Camera"
    if os.name == "posix":
        assert (node.config_dir / "homekit-cameras.json").stat().st_mode & 0o777 == 0o600

    # Something is really listening, and it is not giving the cameras to
    # whoever asks: HomeKit answers only over a paired, encrypted session.
    answer = answers_on(status["port"])
    assert answer.startswith("HTTP/1.1 4"), answer

    # The setup code is for the owner's eyes, not for the service log.
    assert status["pin"] not in node.log_path.read_text(errors="replace")

    # The command says the same as the page.
    said = node.cli("homekit").stdout
    assert status["pin"] in said and "TailCam attic-pi" in said


def test_the_first_start_avoids_a_port_in_use(make_node: Callable[..., Node]) -> None:
    wanted = free_port()
    with taken(wanted):
        node = a_node(make_node, config={"homekit": {"port": wanted}})
        status = running(node)
        assert wanted < status["port"] < wanted + 20
        assert node.read_config()["homekit"]["port"] == status["port"]


def test_a_port_taken_later_is_explained_and_then_tried_again(
    make_node: Callable[..., Node],
) -> None:
    node = a_node(make_node)
    port = running(node)["port"]
    assert not switch(node, enabled=False)["running"]
    with taken(port):
        status = switch(node, enabled=True)
        assert not status["running"]
        assert status["error"] == (
            f"Another program on this computer uses port {port}. Close it, or set another "
            "port under [homekit] in TailCam's config.toml and restart TailCam."
        )
        # The port it was paired on is not given up for another one.
        assert status["port"] == port
    # Nobody has to press anything once the other program is gone.
    status = running(node)
    assert (status["port"], status["error"]) == (port, "")


def test_switching_and_forgetting_over_the_api(make_node: Callable[..., Node]) -> None:
    node = a_node(make_node)
    first = running(node)
    off = switch(node, enabled=False)
    assert (off["enabled"], off["running"], off["error"]) == (False, False, "")
    assert node.read_config()["homekit"]["enabled"] is False
    assert answers_on(first["port"]) == ""

    # An iPhone added it. Done in the file, while nothing has it open.
    file = node.config_dir / "homekit.state"
    state = json.loads(file.read_text())
    state["paired_clients"] = {PAIRED_WITH: "00" * 32}
    state["client_properties"] = {PAIRED_WITH: {"permissions": 1}}
    file.write_text(json.dumps(state))
    assert homekit(node)["paired"] is True  # known without running

    on = switch(node, enabled=True)
    assert (on["running"], on["paired"], on["pin"]) == (True, True, first["pin"])
    assert on["setup_uri"] == first["setup_uri"]  # the same code on the same box
    assert "added to a home" in node.cli("homekit").stdout

    forgotten = node.client.post("/api/integrations/homekit/reset", expect=200).json()
    assert (forgotten["running"], forgotten["paired"]) == (True, False)
    assert forgotten["pin"] == first["pin"]
    assert PAIRED_WITH not in file.read_text()


def test_it_follows_the_cameras(make_node: Callable[..., Node]) -> None:
    node = a_node(make_node)
    running(node)
    # A new name reaches the home without anyone restarting anything.
    node.client.patch(f"/api/cameras/{CAMERA_ID}", json={"name": "Front door"}, expect=200)
    wait_for(
        lambda: numbers(node)["cameras"][CAMERA_ID]["name"] == "Front door",
        timeout=30,
        what="the new name",
    )
    assert numbers(node)["cameras"][CAMERA_ID]["aid"] == 2
    assert running(node)["error"] == ""

    # The last camera is removed by its owner: nothing is left to show.
    node.client.delete(f"/api/cameras/{CAMERA_ID}", expect=200)
    stopped_saying(node, NO_CAMERA)
    assert homekit(node)["cameras"] == []


def test_kept_off_by_the_environment(make_node: Callable[..., Node]) -> None:
    node = a_node(make_node, bridge=False)
    status = homekit(node)
    assert (status["enabled"], status["running"], status["error"]) == (True, False, KEPT_OFF)
    # Nothing was chosen for a bridge that may not run.
    assert status["pin"] == ""
    assert not (node.config_dir / "homekit-cameras.json").exists()
    assert node.cli("homekit").stdout == f"HomeKit: not running\n{KEPT_OFF}\n"
    summary = node.cli("network-setup", "--summary").stdout
    assert f"Apple Home: not running yet. {KEPT_OFF}\n" in summary
    # Switching it on again in the settings does not get around it.
    assert switch(node, enabled=True)["error"] == KEPT_OFF


def test_a_hub_says_where_to_use_homekit(make_node: Callable[..., Node]) -> None:
    node = a_node(make_node, "hub", bridge=False, roles=[])
    status = homekit(node)
    assert (status["running"], status["error"]) == (False, ON_A_HUB)
    assert node.cli("homekit").stdout == f"HomeKit: not running\n{ON_A_HUB}\n"
