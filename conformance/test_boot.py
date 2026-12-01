"""A node starts, identifies itself, and keeps its identity."""

from __future__ import annotations

import json
import re
import uuid

from harness import openapi
from harness.node import Node

VERSION = re.compile(r"^\d+\.\d+(\.\d+)*")


def test_system_reports_identity_and_roles(node: Node) -> None:
    info = node.system()
    assert VERSION.match(info["version"])
    # TAILCAM_HOST names the node; peers discover it by this value.
    assert info["host"] == node.name
    uuid.UUID(info["node_id"])
    assert info["node_name"] == node.name
    # /api/system lists roles alphabetically; /api/v1/node/config keeps the
    # canonical capture, storage, analysis, training order.
    assert info["node_roles"] == ["analysis", "capture", "storage", "training"]
    assert info["tailscale_running"] is False
    assert info["access_url"] == f"http://localhost:{node.port}/"
    assert info["local_url"] == f"http://localhost:{node.port}/"
    assert info["low_power"] is False


def test_first_run_writes_an_editable_config(node: Node) -> None:
    config = node.read_config()
    assert config["config_version"] == 3
    assert config["server"]["port"] == node.port
    assert config["node"]["roles"] == ["capture", "storage", "analysis", "training"]
    # Every section a fresh 1.10 node writes is present.
    golden = (openapi.CONTRACT_DIR / "golden" / "config.default.toml").read_text(encoding="utf-8")
    sections = set(re.findall(r"^\[([a-z_]+)\]", golden, flags=re.MULTILINE))
    assert sections <= set(config), sorted(sections - set(config))


def test_node_id_survives_restart_and_role_change(make_node) -> None:
    node = make_node("identity")
    first = node.system()["node_id"]
    node.stop()
    node.patch_config({"node": {"roles": ["capture"]}})
    node.start()
    again = node.system()
    assert again["node_id"] == first
    assert again["node_roles"] == ["capture"]


def test_setup_reports_what_it_configured(make_node) -> None:
    node = make_node("setup", start=False, setup=False)
    preview = node.cli("setup", "--preset", "hub", "--port", str(node.port), "--dry-run", "--json")
    assert preview.returncode == 0, preview.stderr
    summary = json.loads(preview.stdout)
    assert summary["roles"] == []
    assert summary["port"] == node.port
    assert summary["url"] == f"http://127.0.0.1:{node.port}/"
    # A dry run validates without writing anything.
    assert not node.config_path.exists()

    applied = node.cli("setup", "--preset", "camera", "--port", str(node.port), "--json")
    assert applied.returncode == 0, applied.stderr
    assert json.loads(applied.stdout)["roles"] == ["capture", "storage"]
    assert node.read_config()["node"]["roles"] == ["capture", "storage"]


def test_version_command_matches_the_server(node: Node) -> None:
    result = node.cli("version")
    assert result.returncode == 0
    assert node.system()["version"] in result.stdout
