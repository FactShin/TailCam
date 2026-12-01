"""An existing install must keep working: its config file and its database.

A Rust build is a drop-in upgrade only if it can start on the files a Python
1.x node left behind, and leave files a Python node could still read.
Source: src/tailcam/config.py, persistence/store.py:249-343, contract/dump.py.
"""

from __future__ import annotations

import os
import sqlite3
import stat
import sys

import pytest
from harness import openapi
from harness.node import Node, wait_for

try:
    import tomllib
except ModuleNotFoundError:  # pragma: no cover - 3.10
    import tomli as tomllib  # type: ignore[no-redef]

FIXTURES = openapi.CONTRACT_DIR / "fixtures"
FIXTURE_NODE_ID = "0f7c1b9e-52a4-4d1b-9c3e-7a6f2e8d4b10"
PLACEHOLDER = "{MEDIA}/"
JPEG_BYTES = b"\xff\xd8 conformance placeholder image \xff\xd9"
MP4_BYTES = b"\x00\x00\x00\x18ftypisom" + bytes(range(256)) * 8


def load_database(node: Node, fixture: str) -> None:
    """Install a fixture database and the media files its rows point at."""
    media = node.data_dir / "media"
    (media / "thumbnails").mkdir(parents=True)
    sql = (FIXTURES / fixture).read_text(encoding="utf-8")
    assert PLACEHOLDER in sql
    # Rows store absolute paths, exactly as a real install does.
    sql = sql.replace(PLACEHOLDER, str(media) + os.sep)
    connection = sqlite3.connect(str(node.data_dir / "tailcam.db"))
    try:
        connection.executescript(sql)
        paths = [row[0] for row in connection.execute("SELECT path FROM media")]
        paths += [row[0] for row in connection.execute("SELECT thumbnail FROM media")]
    finally:
        connection.close()
    for path in paths:
        with open(path, "wb") as handle:
            handle.write(MP4_BYTES if path.endswith(".mp4") else JPEG_BYTES)


def table_columns(node: Node, table: str) -> set[str]:
    connection = sqlite3.connect(str(node.data_dir / "tailcam.db"))
    try:
        return {row[1] for row in connection.execute(f"PRAGMA table_info({table})")}
    finally:
        connection.close()


@pytest.mark.parametrize("fixture", ["tailcam-1.10.sql", "tailcam-legacy.sql"])
def test_existing_database_is_opened_in_place(make_node, fixture: str) -> None:
    node = make_node("upgrade", start=False)
    node.configure()
    load_database(node, fixture)
    node.start()

    # The node keeps its identity: peers and stored artifacts are tied to it.
    assert node.system()["node_id"] == FIXTURE_NODE_ID

    # Camera settings saved by the old version are restored.
    (camera,) = wait_for(
        lambda: node.client.get("/api/cameras", params={"scope": "local"}).json(),
        timeout=30,
        what="camera from the fixture",
    )
    assert camera["id"] == "synthetic-0"
    assert camera["name"] == "Workshop"
    assert camera["transform"] == {"rotation": 180, "flip_h": False, "flip_v": False}
    assert camera["stream_overrides"] == {"fps": 12, "quality": None, "max_width": None}

    # The gallery lists the old rows and serves the files they point at.
    media = node.client.get("/api/media", params={"scope": "local"}, expect=200).json()
    assert [(m["id"], m["media_type"], m["trigger"]) for m in media] == [
        (2, "recording", "motion"),
        (1, "snapshot", "manual"),
    ]
    assert all(m["source_host"] == "" and m["has_thumbnail"] for m in media)
    assert node.client.get("/media/1/file", expect=200).content == JPEG_BYTES
    clip = node.client.get("/media/2/file", expect=200)
    assert clip.content == MP4_BYTES and clip.headers["content-type"] == "video/mp4"
    assert node.client.get("/media/2/thumbnail", expect=200).content == JPEG_BYTES

    events = {e["id"]: e for e in node.client.get("/api/events", params={"scope": "local"}).json()}
    assert set(events) == {1, 2}
    if fixture == "tailcam-legacy.sql":
        # The label columns did not exist yet; migration adds them empty.
        assert (events[1]["label"], events[1]["description"], events[1]["confidence"]) == (
            None,
            None,
            None,
        )
        assert events[1]["has_thumb"] is False
    else:
        assert events[1]["label"] == "person"
        assert events[1]["description"] == "a person at the workbench"
        assert events[1]["confidence"] == pytest.approx(0.91)
    assert events[1]["recording_id"] == 2
    assert events[1]["recording_host"] == node.name  # filled in for rows that predate the column
    assert events[1]["end_ts"] == pytest.approx(1790000082.0)
    # Event 2 was left open by a crash; startup closes it.
    assert events[2]["end_ts"] is not None

    (dataset,) = node.client.get("/api/datasets", expect=200).json()
    assert (dataset["name"], dataset["task"]) == ("Workshop set", "detection")
    audit = node.client.get("/api/v1/node/audit", expect=200).json()
    assert [(a["action"], a["detail"]) for a in audit] == [("node.config", "roles updated")]

    node.stop()
    # Columns that later releases added are present afterwards, whatever the
    # starting point, and the file is still a database another version can open.
    assert "source_host" in table_columns(node, "media")
    assert {"recording_host", "label", "thumb_path"} <= table_columns(node, "motion_events")
    assert {"smooth_state", "analysis_enabled", "source_host"} <= table_columns(node, "timelapses")
    assert "version" in table_columns(node, "datasets")
    connection = sqlite3.connect(str(node.data_dir / "tailcam.db"))
    try:
        assert connection.execute("SELECT version FROM schema_version").fetchone() == (13,)
        assert connection.execute("SELECT node_id FROM node_identity").fetchone() == (
            FIXTURE_NODE_ID,
        )
    finally:
        connection.close()


def test_first_run_config_matches_the_golden_default(make_node) -> None:
    node = make_node("fresh", setup=False)
    with (openapi.CONTRACT_DIR / "golden" / "config.default.toml").open("rb") as handle:
        golden = tomllib.load(handle)
    assert node.read_config() == golden


def test_unknown_config_keys_are_ignored_then_dropped_on_save(make_node) -> None:
    # A file written by a newer version, or hand-edited with a typo, must not
    # reset everything to defaults.
    node = make_node("unknown-keys", start=False)
    node.configure()
    with node.config_path.open("a", encoding="utf-8") as handle:
        handle.write("\n[from_the_future]\nflag = true\n")
    node.patch_config({"stream": {"default_fps": 11, "mystery": 1}})
    node.start()
    assert node.client.get("/api/streaming", expect=200).json()["fps"] == 11

    node.client.post("/api/streaming", json={"quality": 75}, expect=200)
    saved = node.read_config()
    assert "from_the_future" not in saved
    assert saved["stream"] == {"default_fps": 11, "jpeg_quality": 75, "max_width": 1280}
    assert saved["config_version"] == 3


def test_old_config_versions_are_migrated(make_node) -> None:
    # Files from before version 2 all carry auto_record = false because that
    # was the default then, not a choice; loading one turns motion clips on.
    node = make_node("old-config", start=False)
    node.configure()
    data = node.read_config()
    data.pop("config_version")
    data["motion"]["auto_record"] = False
    node.write_config(data)
    node.start()
    assert node.client.get("/api/storage", params={"scope": "local"}).json()["auto_record"] is True


def test_a_current_config_keeps_the_users_choice(make_node) -> None:
    node = make_node("kept-config", config={"motion": {"auto_record": False}})
    assert node.client.get("/api/storage", params={"scope": "local"}).json()["auto_record"] is False


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX file modes")
def test_config_is_private_and_replaced_atomically(make_node) -> None:
    # config.toml holds integration secrets in clear text.
    node = make_node("private")
    node.client.post("/api/streaming", json={"quality": 60}, expect=200)
    assert stat.S_IMODE(node.config_path.stat().st_mode) == 0o600
    leftovers = [p.name for p in node.config_dir.iterdir() if p.name.endswith(".tmp")]
    assert leftovers == []


def test_settings_survive_a_restart(make_node) -> None:
    node = make_node("settings-restart")
    node.client.post("/api/streaming", json={"fps": 8}, expect=200)
    node.client.post("/api/notifications", json={"labels": ["person", "dog"]}, expect=200)
    node.client.post("/api/mcp", json={"http_enabled": True}, expect=200)
    node.restart()
    assert node.client.get("/api/streaming").json()["fps"] == 8
    assert node.client.get("/api/notifications").json()["labels"] == ["person", "dog"]
    assert node.client.get("/api/mcp").json()["http_live"] is True
