"""Settings endpoints and how request bodies are read.

Every GET here is also checked against the OpenAPI response schema by the
client, with every declared key required.
Source: src/tailcam/web/routes_api.py, routes_active.py, web/schemas.py.
"""

from __future__ import annotations

import pytest
from harness import mjpeg
from harness.client import error_detail
from harness.node import Node

READ_ONLY = [
    "/api/system",
    "/api/hosts",
    "/api/streaming",
    "/api/detection",
    "/api/notifications",
    "/api/storage",
    "/api/ai",
    "/api/ai/models",
    "/api/ai/pull",
    "/api/mcp",
    "/api/plugins",
    "/api/integrations",
    "/api/postprocess",
    "/api/timelapse-presets",
    "/api/timelapse-capabilities",
    "/api/timelapse",
    "/api/training",
    "/api/training/runs",
    "/api/datasets",
    "/api/models",
    "/api/active-learning",
    "/api/active-learning/backends",
    "/api/active-learning/finetune-backends",
    "/api/v1/node/capabilities",
    "/api/v1/node/config",
    "/api/v1/node/health",
    "/api/v1/node/audit",
    "/api/v1/fleet/nodes/local/capabilities",
    "/api/v1/fleet/nodes/local/health",
]


@pytest.mark.parametrize("path", READ_ONLY)
def test_read_endpoints_match_their_schema(node: Node, path: str) -> None:
    node.client.get(path, expect=200)


def test_health_carries_the_fields_python_peers_require(node: Node) -> None:
    # A Python hub validates a peer's health strictly; one missing field turns
    # its fleet view into a 500. `python_version` is required by that model
    # even though the peer may not be Python.
    health = node.client.get("/api/v1/node/health", expect=200).json()
    assert isinstance(health["python_version"], str)
    assert isinstance(health["platform"], str)
    assert health["host"] == node.name
    assert health["camera_total"] == 1


def test_streaming_defaults_apply_to_cameras_without_overrides(node: Node, camera: str) -> None:
    try:
        saved = node.client.post(
            "/api/streaming", json={"fps": 12, "quality": 70}, expect=200
        ).json()
        assert saved == {"fps": 12, "quality": 70, "max_width": 1280}
        assert node.client.get(f"/api/cameras/{camera}").json()["stream"] == saved
        assert node.read_config()["stream"]["default_fps"] == 12
    finally:
        node.client.post("/api/streaming", json={"fps": 15, "quality": 80}, expect=200)


def test_numbers_are_coerced_the_way_pydantic_does(node: Node) -> None:
    # Lenient by contract: "9" for an integer and 70.0 for an integer are fine.
    try:
        saved = node.client.post(
            "/api/streaming", json={"fps": "9", "quality": 70.0}, expect=200
        ).json()
        assert (saved["fps"], saved["quality"]) == (9, 70)
    finally:
        node.client.post("/api/streaming", json={"fps": 15, "quality": 80}, expect=200)


def test_unknown_body_fields_are_ignored(node: Node) -> None:
    before = node.client.get("/api/streaming").json()
    assert node.client.post("/api/streaming", json={"bogus": 1}, expect=200).json() == before


@pytest.mark.parametrize(
    ("body", "kind"),
    [
        ({"fps": 500}, "less_than_equal"),
        ({"fps": "abc"}, "int_parsing"),
        ({"fps": 0}, "greater_than_equal"),
    ],
)
def test_validation_errors_name_the_field(node: Node, body: dict, kind: str) -> None:
    response = node.client.post("/api/streaming", json=body, expect=422)
    (problem,) = error_detail(response)
    assert problem["loc"] == ["body", "fps"]
    assert problem["type"] == kind
    assert isinstance(problem["msg"], str)


def test_malformed_and_missing_bodies_are_422(node: Node, camera: str) -> None:
    broken = node.client.request(
        "POST",
        "/api/streaming",
        content=b"{not json",
        headers={"content-type": "application/json"},
        expect=422,
    )
    assert error_detail(broken)[0]["type"] == "json_invalid"
    missing = node.client.request("PATCH", f"/api/cameras/{camera}", expect=422)
    assert error_detail(missing)[0]["loc"] == ["body"]


def test_bodiless_posts_need_no_content_type(node: Node) -> None:
    # The browser extension posts with no body and no Content-Type header.
    assert node.client.post("/api/cameras/refresh", expect=200).json()


def test_detection_confidence_is_clamped(node: Node) -> None:
    high = node.client.post("/api/detection", json={"confidence": 0.99}, expect=200).json()
    assert high["confidence"] == 0.95
    low = node.client.post("/api/detection", json={"confidence": 0.0}, expect=200).json()
    assert low["confidence"] == 0.05
    node.client.post("/api/detection", json={"confidence": 0.45}, expect=200)


def test_notification_updates_only_touch_what_was_sent(node: Node) -> None:
    before = node.client.get("/api/notifications").json()
    after = node.client.post(
        "/api/notifications", json={"cooldown_seconds": 5, "labels": ["person"]}, expect=200
    ).json()
    assert after == {**before, "cooldown_seconds": 5.0, "labels": ["person"]}
    untested = node.client.post("/api/notifications/test", expect=400)
    assert "No channels configured" in error_detail(untested)
    node.client.post("/api/notifications", json={"cooldown_seconds": 60, "labels": []}, expect=200)


def test_storage_settings_round_trip(node: Node) -> None:
    saved = node.client.post(
        "/api/storage",
        json={"retention_enabled": True, "max_gb": 2.5, "max_age_days": 7},
        expect=200,
    ).json()
    assert (saved["retention_enabled"], saved["max_gb"], saved["max_age_days"]) == (True, 2.5, 7)
    assert node.read_config()["retention"] == {"enabled": True, "max_gb": 2.5, "max_age_days": 7}
    node.client.post("/api/storage", json={"retention_enabled": False}, expect=200)
    refused = node.client.post("/api/storage", json={"media_dir": "/proc/nope/x"}, expect=400)
    assert "Cannot create or write" in error_detail(refused)


def test_ai_settings_and_unreachable_ollama(node: Node, camera: str) -> None:
    assert (
        node.client.post("/api/ai", json={"model": "llava"}, expect=200).json()["model"] == "llava"
    )
    assert node.client.get("/api/ai/models").json()["reachable"] is False
    result = node.client.post("/api/ai/test", json={"camera_id": camera}, expect=200).json()
    assert result["ok"] is False and result["error"]
    assert error_detail(node.client.post("/api/ai/pull", json={"model": "moondream"}, expect=502))
    assert error_detail(node.client.post("/api/ai/load", json={"model": "moondream"}, expect=502))
    node.client.post("/api/ai", json={"model": "moondream"}, expect=200)


def test_detect_image_endpoint_for_peers(node: Node, camera: str) -> None:
    # A capture node posts downscaled frames here when detection is routed to
    # another node. With detection off the answer is still a well-formed 200.
    frame = node.client.get(f"/stream/{camera}/snapshot.jpg?w=320").content
    assert mjpeg.jpeg_size(frame) == (320, 180)
    headers = {"content-type": "image/jpeg"}
    for mode in ("detect", "analyze"):
        result = node.client.post(
            "/api/detect-image", params={"mode": mode}, content=frame, headers=headers, expect=200
        ).json()
        assert result["detector_active"] is False and result["boxes"] == []
    empty = node.client.post("/api/detect-image", content=b"", headers=headers, expect=400)
    assert error_detail(empty) == "image body required (max 12 MB)"
    garbage = node.client.post(
        "/api/detect-image", content=b"not an image", headers=headers, expect=400
    )
    assert error_detail(garbage) == "could not decode image"


def test_dataset_and_model_registry_without_a_training_engine(node: Node) -> None:
    created = node.client.post(
        "/api/datasets", json={"name": "Set A", "task": "detection"}, expect=200
    ).json()
    dataset = created["id"]
    assert created["task"] == "detection" and created["sample_count"] == 0
    assert node.client.get(f"/api/datasets/{dataset}", expect=200).json()["name"] == "Set A"
    assert node.client.get(f"/api/datasets/{dataset}/samples", expect=200).json() == []
    node.client.post(f"/api/datasets/{dataset}/import-events", expect=200)
    node.client.post("/api/training/collection", json={"active_dataset_id": dataset}, expect=200)
    bad_task = node.client.post("/api/datasets", json={"name": "B", "task": "nope"}, expect=422)
    assert error_detail(bad_task)[0]["loc"] == ["body", "task"]

    # torch is not part of a default install: training reports that plainly.
    refused = node.client.post("/api/training/runs", json={"dataset_id": dataset}, expect=503)
    assert error_detail(refused) == "training engine not installed"
    assert error_detail(node.client.get("/api/training/runs/999", expect=404)) == "run not found"

    models = node.client.get("/api/models", expect=200).json()
    assert [m["kind"] for m in models] == ["base"]  # the seeded base model
    missing = node.client.post(
        "/api/models", json={"name": "x", "path": "/nope/model.pt"}, expect=400
    )
    assert error_detail(missing) == "model file not found at that path"
    assert (
        error_detail(node.client.post("/api/models/999/activate", expect=404)) == "model not found"
    )
    assert node.client.post("/api/models/deactivate", expect=200).json()["ok"] is True
    assert node.client.delete(f"/api/models/{models[0]['id']}", expect=400)

    node.client.post("/api/training/collection", json={"active_dataset_id": 0}, expect=200)
    assert node.client.delete(f"/api/datasets/{dataset}", expect=200).json()["ok"] is True
    assert (
        error_detail(node.client.delete(f"/api/datasets/{dataset}", expect=404))
        == "dataset not found"
    )


def test_active_learning_reports_missing_prerequisites(node: Node) -> None:
    assert (
        node.client.post(
            "/api/active-learning/settings", json={"interval_seconds": 20}, expect=200
        ).json()["running"]
        is False
    )
    assert "Label Studio" in error_detail(
        node.client.post("/api/active-learning/start", expect=503)
    )
    assert node.client.post("/api/active-learning/stop", expect=200).json()["running"] is False
    status = node.client.post("/api/active-learning/labelstudio/test", expect=200).json()
    assert status["connected"] is False
    assert node.client.post("/api/active-learning/sync", expect=200).json()["completed"] == 0


def test_integration_settings(node: Node) -> None:
    homekit = node.client.post(
        "/api/integrations/homekit", json={"bridge_name": "Cams"}, expect=200
    ).json()
    assert homekit["bridge_name"] == "Cams" and homekit["enabled"] is False
    bad = node.client.post(
        "/api/integrations/homeassistant", json={"discovery_prefix": "bad prefix!"}, expect=422
    )
    assert error_detail(bad)[0]["loc"] == ["body", "discovery_prefix"]


def test_folder_browser_lists_a_directory(node: Node) -> None:
    listing = node.client.get("/api/fs/browse", params={"path": str(node.root)}, expect=200).json()
    assert listing["exists"] is True
    assert {"config", "data"} <= {entry["name"] for entry in listing["entries"]}


def test_system_reload_restarts_capture(node: Node, camera: str) -> None:
    cameras = node.client.post("/api/system/reload", expect=200).json()
    assert [item["id"] for item in cameras] == [camera]
    assert node.camera_id() == camera
