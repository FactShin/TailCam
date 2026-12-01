"""Extract the TailCam contract from the Python reference implementation.

Run with the Python package importable (``pip install -e ".[dev]"``):

    python contract/dump.py            # rewrite everything under contract/
    python contract/dump.py --check    # exit 1 if the committed contract is stale

This is the one place allowed to import the implementation: it turns what the
Python code *is* into files a second implementation can be checked against.

What it writes:

* ``openapi.json``            every HTTP route, in registration order
* ``schemas/storage.json``    models behind the 29 storage routes, which declare
                              no response model in OpenAPI
* ``golden/mcp.json``         MCP tools, resources, prompts, protocol constants
* ``golden/cli.json``         the CLI command tree and its options
* ``golden/config.default.toml``  the config a fresh 1.10 node writes
* ``golden/mqtt_discovery.json``  Home Assistant discovery topics and payloads
* ``fixtures/tailcam-1.10.sql``   a populated 1.10 database
* ``fixtures/tailcam-legacy.sql`` the same data in the pre-migration schema
* ``versions.json``           the package versions this contract was read from
"""

from __future__ import annotations

import argparse
import json
import os
import sqlite3
import sys
import tempfile
from pathlib import Path
from typing import Any

CONTRACT = Path(__file__).resolve().parent

# Fixed identity and clock so fixtures are byte-stable between runs.
FIXTURE_NODE_ID = "0f7c1b9e-52a4-4d1b-9c3e-7a6f2e8d4b10"
T0 = 1790000000.0
MEDIA = "{MEDIA}"  # replaced with the node's media directory when a fixture is loaded


def _isolate() -> tempfile.TemporaryDirectory:
    """Point the implementation at a throwaway directory before importing it."""
    tmp = tempfile.TemporaryDirectory(prefix="tailcam-contract-")
    os.environ.update(
        {
            "TAILCAM_DATA_DIR": str(Path(tmp.name) / "data"),
            "TAILCAM_CONFIG_DIR": str(Path(tmp.name) / "config"),
            "TAILCAM_SYNTHETIC": "1",
            "TAILCAM_LOW_POWER": "0",
            "TAILCAM_HOST": "contract",
            "TAILCAM_PEERS": "",
        }
    )
    os.environ.pop("TAILCAM_CONFIG", None)
    return tmp


def _json(data: Any) -> str:
    # Key order is preserved on purpose: OpenAPI path order is route order.
    return json.dumps(data, indent=2, ensure_ascii=False) + "\n"


# -- OpenAPI ---------------------------------------------------------------
def openapi() -> str:
    from tailcam.config import AppConfig
    from tailcam.web.app import create_app
    from tailcam.web.context import AppContext

    config = AppConfig()
    config.tailscale.auto_serve = False
    config.peers.auto_discover = False
    context = AppContext(config)
    try:
        return _json(create_app(config, context=context).openapi())
    finally:
        context.shutdown()


# -- route table -----------------------------------------------------------
def routes() -> str:
    """Every route in matching order, with its path convertors.

    OpenAPI drops two things a second implementation needs: the convertor on a
    path parameter (``{camera_id:path}`` swallows slashes) and the order routes
    are tried in, which decides the winner when two patterns fit one URL.
    """
    from starlette.routing import Mount

    from tailcam.config import AppConfig
    from tailcam.web.app import create_app
    from tailcam.web.context import AppContext

    config = AppConfig()
    config.tailscale.auto_serve = False
    config.peers.auto_discover = False
    context = AppContext(config)
    try:
        table: list[dict[str, Any]] = []

        def add(path: str, methods: Any) -> None:
            names = sorted(set(methods or ()) - {"HEAD"})
            table.append({"kind": "route", "methods": names, "path": path})

        for route in create_app(config, context=context).routes:
            if isinstance(route, Mount):
                table.append({"kind": "mount", "path": route.path})
            elif hasattr(route, "effective_route_contexts"):
                # Newer FastAPI keeps an included router as one nested entry.
                # Matching is still first-full-match in this flattened order.
                for nested in route.effective_route_contexts():
                    add(nested.path, nested.methods)
            else:
                add(route.path, route.methods)
        return _json(table)
    finally:
        context.shutdown()


# -- storage models --------------------------------------------------------
def storage_schemas() -> str:
    from pydantic import BaseModel

    from tailcam.storage import models

    out: dict[str, Any] = {
        "_comment": (
            "JSON Schema (serialization mode) for the models returned by the "
            "/api/v1 storage routes. Those routes declare no response_model, so "
            "openapi.json says nothing about their bodies."
        ),
        "constants": {
            "MAX_CHUNK_BYTES": models.MAX_CHUNK_BYTES,
            "MAX_INTEGER": models.MAX_INTEGER,
        },
        "models": {},
    }
    for name in sorted(vars(models)):
        value = getattr(models, name)
        if (
            isinstance(value, type)
            and issubclass(value, BaseModel)
            and value.__module__ == models.__name__
            and name != "Contract"
        ):
            out["models"][name] = value.model_json_schema(mode="serialization")
    return _json(out)


# -- MCP -------------------------------------------------------------------
def mcp() -> str:
    from tailcam import mcp as mcp_pkg
    from tailcam.mcp import prompts, resources
    from tailcam.mcp.server import INSTRUCTIONS
    from tailcam.mcp.tools import build_tools

    return _json(
        {
            "protocol_version": mcp_pkg.PROTOCOL_VERSION,
            "supported_protocol_versions": list(mcp_pkg.SUPPORTED_PROTOCOL_VERSIONS),
            "server_name": mcp_pkg.SERVER_NAME,
            "recommended_tools": list(mcp_pkg.RECOMMENDED_TOOLS),
            "instructions": INSTRUCTIONS,
            "tools": [
                {
                    "name": tool.name,
                    "title": tool.title,
                    "description": tool.description,
                    "min_role": tool.min_role.value,
                    "write": tool.write,
                    "inputSchema": tool.input_schema,
                }
                for tool in build_tools()
            ],
            "resources": [
                {"uri": r.uri, "name": r.name, "description": r.description}
                for r in resources.STATIC
            ],
            "resource_templates": [
                {"uriTemplate": t.uri_template, "name": t.name, "description": t.description}
                for t in resources.TEMPLATES
            ],
            "prompts": [
                {
                    "name": p.name,
                    "description": p.description,
                    "arguments": p.arguments,
                    "template": p.template,
                }
                for p in prompts.PROMPTS
            ],
        }
    )


# -- CLI -------------------------------------------------------------------
def _param(param: Any) -> dict[str, Any]:
    # Only facts that are stable across Typer releases: names, flags, help.
    return {
        "name": param.name,
        "kind": param.param_type_name,
        "opts": list(param.opts),
        "secondary_opts": list(param.secondary_opts),
        "required": bool(param.required),
        "is_flag": bool(getattr(param, "is_flag", False)),
        "help": getattr(param, "help", None),
    }


def _command(command: Any) -> dict[str, Any]:
    node: dict[str, Any] = {
        "help": (command.help or "").strip(),
        "params": [
            _param(p)
            for p in command.params
            if p.name not in ("install_completion", "show_completion", "help")
        ],
    }
    subcommands = getattr(command, "commands", None)
    if subcommands:
        node["commands"] = {name: _command(sub) for name, sub in sorted(subcommands.items())}
    return node


def cli() -> str:
    import typer

    from tailcam.cli import app

    return _json(_command(typer.main.get_command(app)))


# -- config ----------------------------------------------------------------
def default_config() -> str:
    import tomli_w

    from tailcam.config import AppConfig

    return tomli_w.dumps(AppConfig().to_dict())


# -- MQTT discovery --------------------------------------------------------
def mqtt_discovery() -> str:
    from tailcam.integrations.base import CameraRef, slugify
    from tailcam.integrations.homeassistant import _device_info, discovery_messages

    node_id, host = "tailcam", "garage-pi.tailnet.ts.net"
    cameras = [
        CameraRef(id=cid, name=name, slug=slugify(cid))
        for cid, name in (("/dev/video0", "Front Door"), ("synthetic-0", "Synthetic Camera"))
    ]
    messages = discovery_messages(
        node_id=node_id,
        prefix="homeassistant",
        cameras=cameras,
        device=_device_info(node_id, host),
        availability_topic=f"{node_id}/availability",
        publish_motion=True,
        publish_status=True,
    )
    for _, payload in messages:
        # sw_version tracks the release; it is checked against /api/system instead.
        payload["device"] = {**payload["device"], "sw_version": "{VERSION}"}
    return _json(
        {
            "inputs": {
                "node_id": node_id,
                "host": host,
                "discovery_prefix": "homeassistant",
                "cameras": [{"id": c.id, "name": c.name, "slug": c.slug} for c in cameras],
                "client_id": f"{node_id}-tailcam",
                "availability_topic": f"{node_id}/availability",
            },
            "messages": [{"topic": topic, "payload": payload} for topic, payload in messages],
        }
    )


# -- database fixtures -----------------------------------------------------
def _populate(db_path: Path) -> None:
    from tailcam.persistence import models as m
    from tailcam.persistence.store import Store

    store = Store(db_path)
    store.migrate()
    conn = store._conn()
    with conn:
        conn.execute(
            "INSERT OR REPLACE INTO node_identity (singleton, node_id) VALUES (1, ?)",
            (FIXTURE_NODE_ID,),
        )
    settings = {
        "properties": {"width": 1280, "height": 720, "fps": 30},
        "transform": {"rotation": 180, "flip_h": False, "flip_v": False},
        "motion_enabled": False,
        "stream": {"fps": 12},
    }
    store.upsert_camera(
        m.CameraRecord(
            id="synthetic-0",
            name="Workshop",
            backend="synthetic",
            settings_json=json.dumps(settings),
            last_seen=T0,
        )
    )
    snapshot = store.add_media(
        m.MediaRecord(
            id=None,
            camera_id="synthetic-0",
            media_type="snapshot",
            path=f"{MEDIA}/synthetic-0_20260921-100000-000.jpg",
            thumbnail=f"{MEDIA}/thumbnails/synthetic-0_20260921-100000-000.jpg",
            created_ts=T0 + 10,
            trigger="manual",
            size_bytes=2048,
        )
    )
    recording = store.add_media(
        m.MediaRecord(
            id=None,
            camera_id="synthetic-0",
            media_type="recording",
            path=f"{MEDIA}/synthetic-0_20260921-100100.mp4",
            thumbnail=f"{MEDIA}/thumbnails/synthetic-0_20260921-100100.mp4.jpg",
            created_ts=T0 + 70,
            trigger="motion",
            size_bytes=4096,
        )
    )
    event = store.add_motion_event(
        m.MotionEventRecord(
            id=None,
            camera_id="synthetic-0",
            start_ts=T0 + 70,
            end_ts=None,
            peak_score=0.0,
            recording_id=None,
        )
    )
    store.update_motion_event(event, T0 + 82, 0.37, recording)
    store.set_event_thumb(event, f"{MEDIA}/thumbnails/event_synthetic-0_20260921-100100-000.jpg")
    store.set_event_analysis(event, "person", "a person at the workbench", 0.91)
    # An event left open by a crash: startup must close it.
    store.add_motion_event(
        m.MotionEventRecord(
            id=None,
            camera_id="synthetic-0",
            start_ts=T0 + 300,
            end_ts=None,
            peak_score=0.12,
            recording_id=None,
        )
    )
    dataset = store.add_dataset(
        m.DatasetRecord(id=None, name="Workshop set", task="detection", created_ts=T0 + 400)
    )
    store.add_audit_event(
        m.AuditRecord(
            id=None,
            created_ts=T0 + 500,
            actor="local",
            source="local",
            action="node.config",
            target="node",
            result="ok",
            detail="roles updated",
            metadata_json="{}",
        )
    )
    assert (snapshot, recording, event, dataset) == (1, 2, 1, 1)
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    conn.close()


def _dump_sql(db_path: Path) -> str:
    conn = sqlite3.connect(str(db_path))
    try:
        lines = [line for line in conn.iterdump() if not line.startswith('INSERT INTO "sqlite_')]
    finally:
        conn.close()
    return "\n".join(lines) + "\n"


def _downgrade(db_path: Path) -> None:
    """Remove every column a later release added with ALTER TABLE, so loading
    this file exercises the whole migration path."""
    from tailcam.persistence import store as store_module

    added = {
        "motion_events": store_module._EVENT_COLUMNS,
        "timelapses": store_module._TIMELAPSE_COLUMNS,
        "media": store_module._MEDIA_COLUMNS,
        "models": store_module._MODEL_COLUMNS,
        "datasets": store_module._DATASET_COLUMNS,
    }
    conn = sqlite3.connect(str(db_path))
    try:
        with conn:
            for table, columns in added.items():
                present = {row[1] for row in conn.execute(f"PRAGMA table_info({table})")}
                for column in columns:
                    if column in present:
                        conn.execute(f"ALTER TABLE {table} DROP COLUMN {column}")
            conn.execute("UPDATE schema_version SET version = 1")
            # Storage tables did not exist before 1.10.
            for (name,) in conn.execute(
                "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'storage_%'"
            ).fetchall():
                conn.execute(f"DROP TABLE {name}")
    finally:
        conn.close()


def database_fixtures() -> dict[str, str]:
    with tempfile.TemporaryDirectory(prefix="tailcam-fixture-") as tmp:
        current = Path(tmp) / "current.db"
        _populate(current)
        modern = _dump_sql(current)
        _downgrade(current)
        legacy = _dump_sql(current)
    return {"fixtures/tailcam-1.10.sql": modern, "fixtures/tailcam-legacy.sql": legacy}


# -- structural comparison -------------------------------------------------
_NOISE = {"description", "title", "summary", "examples", "example", "operationId"}


def _structure(node: Any) -> Any:
    """Drop wording that changes between FastAPI/pydantic releases; keep shape."""
    if isinstance(node, dict):
        out = {k: _structure(v) for k, v in node.items() if k not in _NOISE}
        if isinstance(out.get("required"), list):
            out["required"] = sorted(out["required"])
        return out
    if isinstance(node, list):
        return [_structure(item) for item in node]
    return node


def _database_shape(sql: str) -> Any:
    """Tables, columns and rows of a dump, independent of how it was written."""
    if not sql.strip():
        return None
    conn = sqlite3.connect(":memory:")
    try:
        conn.executescript(sql)
        shape = {}
        tables = [
            row[0]
            for row in conn.execute(
                "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'"
            )
        ]
        for table in sorted(tables):
            columns = [tuple(row[1:]) for row in conn.execute(f"PRAGMA table_info({table})")]
            rows = sorted(conn.execute(f"SELECT * FROM {table}").fetchall(), key=repr)
            shape[table] = (columns, rows)
        indexes = sorted(
            row[0]
            for row in conn.execute(
                "SELECT name FROM sqlite_master WHERE type='index' AND name NOT LIKE 'sqlite_%'"
            )
        )
        return shape, indexes
    finally:
        conn.close()


def _same(path: str, committed: str, fresh: str) -> bool:
    if committed == fresh:
        return True
    if path == "openapi.json":
        old, new = json.loads(committed), json.loads(fresh)
        return _structure(old) == _structure(new) and list(old["paths"]) == list(new["paths"])
    if path == "schemas/storage.json":
        return _structure(json.loads(committed)) == _structure(json.loads(fresh))
    if path.endswith(".sql"):
        # The text of a dump varies with the Python and SQLite release.
        return _database_shape(committed) == _database_shape(fresh)
    if path == "versions.json":
        # Informational: only the TailCam version must match.
        try:
            return json.loads(committed)["tailcam"] == json.loads(fresh)["tailcam"]
        except (ValueError, KeyError):
            return False
    return False


def versions() -> str:
    """What produced this contract. FastAPI and pydantic are not pinned by the
    package (``fastapi~=0.115`` admits every later 0.x), and some behaviour
    follows the installed version, so the reference is "1.10 with these"."""
    import platform
    from importlib import metadata

    import tailcam

    packages = [
        "fastapi",
        "starlette",
        "pydantic",
        "uvicorn",
        "typer",
        "httpx",
        "opencv-python-headless",
        "numpy",
        "pluggy",
    ]
    return _json(
        {
            "tailcam": tailcam.__version__,
            "python": platform.python_version(),
            "packages": {name: metadata.version(name) for name in packages},
        }
    )


def build() -> dict[str, str]:
    outputs = {
        "openapi.json": openapi(),
        "golden/routes.json": routes(),
        "schemas/storage.json": storage_schemas(),
        "golden/mcp.json": mcp(),
        "golden/cli.json": cli(),
        "golden/config.default.toml": default_config(),
        "golden/mqtt_discovery.json": mqtt_discovery(),
    }
    outputs.update(database_fixtures())
    outputs["versions.json"] = versions()
    return outputs


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--check", action="store_true", help="verify instead of writing")
    args = parser.parse_args()
    tmp = _isolate()
    try:
        outputs = build()
    finally:
        tmp.cleanup()
    stale = []
    for relative, content in outputs.items():
        target = CONTRACT / relative
        if args.check:
            committed = target.read_text(encoding="utf-8") if target.exists() else ""
            if not _same(relative, committed, content):
                stale.append(relative)
        else:
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(content, encoding="utf-8", newline="\n")
            print(f"wrote contract/{relative}")
    if stale:
        print("The committed contract no longer matches the implementation:", file=sys.stderr)
        for relative in stale:
            print(f"  contract/{relative}", file=sys.stderr)
        print(
            "If the change is intended, run `python contract/dump.py`, commit the result, "
            "and update the Rust port to match (docs/rust-port/PLAN.md).",
            file=sys.stderr,
        )
        return 1
    if args.check:
        print("contract is up to date")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
