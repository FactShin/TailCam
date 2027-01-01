"""The command line: verbs, options, and the commands installers script.

``contract/golden/cli.json`` is the command tree of the Python CLI. Service
units, install scripts and users' muscle memory all depend on these names.
Source: src/tailcam/cli.py.
"""

from __future__ import annotations

import json
from collections.abc import Iterator

import pytest
from harness import openapi
from harness.node import Node

GOLDEN = json.loads((openapi.CONTRACT_DIR / "golden" / "cli.json").read_text(encoding="utf-8"))
HELP_ENV = {"COLUMNS": "200", "NO_COLOR": "1", "TERM": "dumb"}


def walk(tree: dict, path: tuple[str, ...] = ()) -> Iterator[tuple[tuple[str, ...], dict]]:
    yield path, tree
    for name, sub in tree.get("commands", {}).items():
        yield from walk(sub, (*path, name))


COMMANDS = list(walk(GOLDEN))


@pytest.fixture(scope="module")
def node(make_module_node) -> Node:
    node = make_module_node("cli", start=False)
    node.extra_env.update(HELP_ENV)
    node.configure()
    return node


@pytest.mark.parametrize(
    ("path", "spec"), COMMANDS, ids=[" ".join(path) or "(root)" for path, _ in COMMANDS]
)
def test_every_command_and_option_exists(node: Node, path: tuple[str, ...], spec: dict) -> None:
    result = node.cli(*path, "--help")
    assert result.returncode == 0, result.stderr
    text = result.stdout
    for name in spec.get("commands", {}):
        assert name in text, f"subcommand {name!r} missing from `{' '.join(path)} --help`"
    for param in spec["params"]:
        if param["kind"] != "option":
            continue
        for flag in (*param["opts"], *param["secondary_opts"]):
            assert flag in text, f"option {flag} missing from `{' '.join(path)} --help`"


def test_version_flag_and_command_agree(node: Node) -> None:
    flag = node.cli("--version")
    command = node.cli("version")
    assert flag.returncode == 0 and command.returncode == 0
    version = flag.stdout.strip().split()[-1]
    assert version[0].isdigit()
    assert version in command.stdout


def test_unknown_command_fails(node: Node) -> None:
    assert node.cli("no-such-command").returncode != 0


def test_cameras_lists_what_the_server_would_capture(node: Node) -> None:
    result = node.cli("cameras")
    assert result.returncode == 0, result.stderr
    assert "synthetic-0" in result.stdout


def test_setup_is_scriptable(make_node) -> None:
    # Installers call `setup` before the service first starts and read its JSON.
    node = make_node("scripted", start=False, setup=False)
    first = node.cli("setup", "--roles", "capture,storage", "--node-name", "Garage", "--json")
    assert first.returncode == 0, first.stderr
    summary = json.loads(first.stdout)
    assert {"version", "name", "roles", "config", "port", "url", "changed"} <= set(summary)
    assert (summary["name"], summary["roles"]) == ("Garage", ["capture", "storage"])
    assert summary["config"] == str(node.config_path)

    # Re-running without a preset preserves what is saved.
    again = json.loads(node.cli("setup", "--json").stdout)
    assert (again["name"], again["roles"]) == ("Garage", ["capture", "storage"])
    # --if-missing never overwrites an existing setup.
    kept = json.loads(node.cli("setup", "--preset", "hub", "--if-missing", "--json").stdout)
    assert kept["roles"] == ["capture", "storage"]

    bad = node.cli("setup", "--roles", "capture,everything")
    assert bad.returncode != 0
    assert node.read_config()["node"]["roles"] == ["capture", "storage"]
    quiet = node.cli("setup", "--quiet")
    assert quiet.returncode == 0 and quiet.stdout.strip() == ""


def test_run_refuses_a_port_that_is_taken(make_node) -> None:
    # The usual cause is the background service already running; say so
    # instead of dumping a bind error.
    first = make_node("holder")
    second = make_node("squatter", start=False)
    second.port = first.port
    second.url = first.url
    second.configure()
    second.start(wait=False)
    assert second.process is not None
    code = second.process.wait(timeout=60)
    second.stop()
    assert code == 1
    assert "already in use" in second.log_path.read_text(encoding="utf-8")
    assert first.system()["host"] == "holder"  # the running node was not disturbed
