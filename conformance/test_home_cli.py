"""The commands 1.11 adds for the home: ``homeassistant``, ``homekit on|off``, ``network-setup``.

They are what the installers run and what a person types over ssh, so what
they print is held word for word: a sentence here is an instruction somebody
follows.

``network-setup`` opens this computer's firewall for the home network. No
test here lets it change one: every case is either a node that needs nothing
from the network, or a question (``--check``, ``--summary``).
"""

from __future__ import annotations

from collections.abc import Callable, Iterator

import pytest
from harness.homeassistant import HomeAssistant
from harness.node import Node, wait_for
from test_homeassistant import a_node, connect, link

NOT_RUNNING = "TailCam is not running. Start it with `tailcam start` and try again.\n"
NOTHING_NEEDED = "Nothing here needs your home network.\n"
NOT_FOUND = (
    "Home Assistant: not found on your network\n"
    "If you have one, run: tailcam homeassistant connect http://its-address:8123\n"
)
# Wide enough that no line is folded, and nothing coloured.
PLAIN = {"COLUMNS": "200", "NO_COLOR": "1", "TERM": "dumb"}

# Why the build under test has none of these commands, once that is known.
_TOO_OLD: list[str] = []


def has_the_commands(node: Node) -> None:
    """Skip where the build under test is older than the commands."""
    if not _TOO_OLD:
        version = node.cli("version").stdout.strip()
        old = version.startswith("1.") and tuple(int(n) for n in version.split(".")[:2]) < (1, 11)
        _TOO_OLD.append(
            f"the reference is {version}; these commands are new in 1.11" if old else ""
        )
    if _TOO_OLD[0]:
        pytest.skip(_TOO_OLD[0])


@pytest.fixture
def home() -> Iterator[HomeAssistant]:
    home = HomeAssistant()
    yield home
    home.close()


def said(node: Node, *args: str) -> tuple[int, str]:
    result = node.cli(*args)
    return result.returncode, result.stdout


def test_with_nothing_running_the_commands_say_so_and_the_switch_is_kept_for_later(
    make_node: Callable[..., Node],
) -> None:
    node = make_node("quiet", start=False)
    node.configure()
    has_the_commands(node)
    assert said(node, "homekit") == (1, NOT_RUNNING)
    assert said(node, "homeassistant") == (1, NOT_RUNNING)
    assert said(node, "homeassistant", "find") == (
        1,
        "Looking for Home Assistant...\n" + NOT_RUNNING,
    )
    assert said(node, "homeassistant", "connect") == (1, NOT_RUNNING)
    assert said(node, "homeassistant", "disconnect") == (1, NOT_RUNNING)

    # HomeKit can be switched before the service first starts: the installer does.
    assert said(node, "homekit", "off") == (
        0,
        "HomeKit is off from the next time TailCam starts.\n",
    )
    assert node.read_config()["homekit"]["enabled"] is False
    assert said(node, "homekit", "on") == (0, "HomeKit is on from the next time TailCam starts.\n")
    assert node.read_config()["homekit"]["enabled"] is True


def switches(node: Node) -> tuple[bool, bool]:
    """(HomeKit on, looking for Home Assistant), as the config file has them.

    Looking for Home Assistant is on unless the file says otherwise.
    """
    config = node.read_config()
    return config["homekit"]["enabled"], config["homeassistant"].get("discover", True)


def test_setup_takes_the_two_switches(make_node: Callable[..., Node]) -> None:
    node = make_node("switches", start=False, setup=False)
    has_the_commands(node)
    done = node.cli("setup", "--no-homekit", "--no-homeassistant", "--quiet")
    assert done.returncode == 0, done.stderr
    assert switches(node) == (False, False)
    # Without the switches nothing about them changes.
    assert node.cli("setup", "--quiet").returncode == 0
    assert switches(node) == (False, False)
    assert node.cli("setup", "--homekit", "--homeassistant", "--quiet").returncode == 0
    assert switches(node) == (True, True)
    # One at a time leaves the other alone.
    assert node.cli("setup", "--no-homeassistant", "--quiet").returncode == 0
    assert switches(node) == (True, False)


def test_network_setup_leaves_alone_a_node_that_needs_nothing(
    make_node: Callable[..., Node],
) -> None:
    # A hub shows no cameras of its own, so nothing has to reach it.
    hub = make_node("hub", start=False, roles=[])
    hub.configure()
    has_the_commands(hub)
    assert said(hub, "network-setup") == (0, NOTHING_NEEDED)
    assert said(hub, "network-setup", "--check") == (0, NOTHING_NEEDED)
    assert said(hub, "network-setup", "--non-interactive") == (0, NOTHING_NEEDED)
    assert said(hub, "network-setup", "--summary") == (
        0,
        "This computer shows no cameras of its own, so there is nothing to add.\n",
    )
    # Nor does a camera node with both switched off. (HomeKit is off for
    # every node of this suite; see harness/node.py.)
    node = make_node("neither", start=False, config={"homeassistant": {"discover": False}})
    node.configure()
    assert said(node, "network-setup") == (0, NOTHING_NEEDED)
    assert said(node, "network-setup", "--summary") == (
        0,
        "Both are switched off. To use them, open Settings, Integrations. Switch HomeKit on "
        "there, or press Search harder to find Home Assistant.\n",
    )
    # Nothing was opened, so nothing is there to take back, and nothing was written down.
    assert said(node, "network-setup", "--remove", "--non-interactive") == (
        0,
        "No firewall rules from TailCam are left.\n",
    )
    assert not (node.config_dir / "firewall.json").exists()

    # One thing at a time.
    for pair in (("--check", "--remove"), ("--check", "--summary"), ("--remove", "--summary")):
        confused = node.cli("network-setup", *pair)
        assert confused.returncode == 2, pair
        assert confused.stdout == ""
        assert "Choose one of --check, --remove and --summary" in confused.stderr


def test_network_setup_says_what_the_home_needs(make_node: Callable[..., Node]) -> None:
    node = make_node("needs", start=False, config={"homeassistant": {"feed_port": 18089}})
    node.configure()
    has_the_commands(node)
    wanted = "Home Assistant video (TCP 18089) and being found (UDP 5353)"
    code, text = said(node, "network-setup", "--check")
    # Which of the three it is depends on the computer the suite runs on; what
    # it asks for does not.
    if code == 0:
        assert text == "No firewall is in the way.\n" or text.endswith(
            f" lets your home network in: {wanted}.\n"
        ), text
    else:
        assert code == 1
        assert text.endswith(
            f" on this computer may keep out {wanted}. Run `tailcam network-setup` in a "
            "terminal on this computer to let your home network in.\n"
        ), text


def test_homeassistant_commands_follow_the_link(
    make_node: Callable[..., Node], home: HomeAssistant
) -> None:
    node = a_node(make_node)
    node.extra_env.update(PLAIN)
    node.camera_id()
    here = f"{node.url}/settings#integrations"
    assert said(node, "homeassistant") == (0, NOT_FOUND)

    # An address given by hand is checked, and the page to press Connect on is named.
    assert said(node, "homeassistant", "connect", home.url) == (
        0,
        f"Press Connect on this page, then approve TailCam in Home Assistant:\n  {here}\n",
    )
    found = (
        f"Home Assistant: found Home Assistant ({home.url})\n"
        "Connect it with: tailcam homeassistant connect\n"
    )
    assert said(node, "homeassistant") == (0, found)
    assert said(node, "homeassistant", "connect", "http://127.0.0.1:9") == (
        1,
        "Nothing answers at http://127.0.0.1:9. Check the address and that it is running.\n",
    )
    doctor = node.cli("doctor").stdout
    assert f"· Home Assistant  found Home Assistant ({home.url})\n" in doctor
    assert "  Connect it with: tailcam homeassistant connect\n" in doctor
    summary = node.cli("network-setup", "--summary").stdout.splitlines()
    assert summary[-1] == (
        f'Home Assistant: found "Home Assistant" at {home.url}. To add your cameras, open '
        f"{node.system()['local_url'].rstrip('/')}/settings#integrations and press Connect."
    )

    connect(node, home)
    connected = (
        f"Home Assistant: connected to My Home ({home.url}), 1 of 1 camera(s) added\n"
        "  Synthetic Camera: added\n"
        "  It gets the pictures directly, on this computer.\n"
        "  Motion and online sensors: there\n"
    )
    assert said(node, "homeassistant") == (0, connected)
    # Nothing left to connect: it says how things are.
    assert said(node, "homeassistant", "connect") == (0, connected)
    doctor = node.cli("doctor").stdout
    assert (
        f"✓ Home Assistant  connected to My Home ({home.url}), 1 of 1 camera(s) added\n" in doctor
    )
    summary = node.cli("network-setup", "--summary").stdout.splitlines()
    assert summary[-1] == f'Home Assistant: connected to "My Home" at {home.url}.'

    assert said(node, "homeassistant", "disconnect") == (0, "Disconnected from Home Assistant.\n")
    assert link(node)["state"] == "found"
    assert home.cameras(), "the cameras stay in Home Assistant unless --remove is said"
    assert said(node, "homeassistant") == (0, found)

    # Connected again, --remove takes the cameras and the sensors along.
    connect(node, home)
    assert said(node, "homeassistant", "disconnect", "--remove") == (
        0,
        "Disconnected from Home Assistant.\n",
    )
    wait_for(lambda: not home.cameras(), timeout=10, what="the cameras to be gone")
    assert home.of("mobile_app") == []


def test_a_home_that_stopped_answering_is_named_with_its_cameras(
    make_node: Callable[..., Node], home: HomeAssistant
) -> None:
    node = a_node(make_node)
    node.extra_env.update(PLAIN)
    node.camera_id()
    connect(node, home)
    url = home.url
    home.close()
    node.client.post("/api/integrations/homeassistant/sync", json={}, expect=200)
    wait_for(lambda: link(node)["state"] == "unreachable", timeout=20, what="it to be missed")
    code, text = said(node, "homeassistant")
    lines = text.splitlines()
    assert code == 0
    assert lines[:3] == [
        f"Home Assistant: My Home ({url}) is not answering",
        "  Synthetic Camera: added",
        "  It gets the pictures directly, on this computer.",
    ]
    # Then the reason, in the link's own words.
    assert lines[3:] == [link(node)["problem"]] and lines[3]
    doctor = node.cli("doctor").stdout
    assert f"✗ Home Assistant  My Home ({url}) is not answering\n" in doctor
