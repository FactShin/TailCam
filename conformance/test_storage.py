"""Unified storage: locations, the transfer protocol, the artifact catalog.

Transfers are bounded, resumable and idempotent: a sender can lose its
connection or its process at any point, ask the receiver for the acknowledged
offset, and continue. Source: src/tailcam/storage/, web/routes_storage_v1.py,
docs/storage-protocol.md.

These routes declare no response model in OpenAPI, so bodies are checked
against contract/schemas/storage.json instead.
"""

from __future__ import annotations

import hashlib
import uuid
from collections.abc import Callable
from pathlib import Path

import pytest
from harness import openapi
from harness.client import identity
from harness.node import Node

MAX_CHUNK_BYTES = 4 * 1024 * 1024


def conforms(model: str, payload: dict) -> dict:
    errors = openapi.validate_storage(model, payload)
    assert not errors, f"{model} does not match contract/schemas/storage.json:\n  " + "\n  ".join(
        errors
    )
    return payload


def sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def register_location(node: Node, name: str = "artifacts") -> dict:
    root = node.root / name
    root.mkdir(parents=True, exist_ok=True)
    response = node.client.post("/api/v1/storage/locations", json={"path": str(root)}, expect=200)
    return conforms("StorageLocation", response.json())


def manifest(node: Node, location: dict, data: bytes, **artifact: object) -> dict:
    node_id = node.system()["node_id"]
    destination = {"node_id": node_id, "location_id": location["location_id"]}
    return {
        "artifact": {
            "artifact_id": str(uuid.uuid4()),
            "owner_node_id": node_id,
            "origin_node_id": str(uuid.uuid4()),
            "kind": "snapshot",
            "mime_type": "image/jpeg",
            "size_bytes": len(data),
            "sha256": sha(data),
            "created_at": 1,
            "updated_at": 1,
            "requested_destination": destination,
            "policy_revision": 1,
            **artifact,
        },
        "destination": destination,
        "idempotency_key": str(uuid.uuid4()),
    }


def put_chunk(node: Node, transfer_id: str, offset: int, chunk: bytes, **kwargs):
    return node.client.put(
        f"/api/v1/transfers/{transfer_id}/chunks",
        params={"offset": offset},
        content=chunk,
        headers={"X-Chunk-SHA256": sha(chunk)},
        **kwargs,
    )


def upload(node: Node, location: dict, data: bytes) -> dict:
    declared = manifest(node, location, data)
    transfer = node.client.post("/api/v1/transfers", json=declared, expect=200).json()
    put_chunk(node, transfer["transfer_id"], 0, data, expect=200)
    return node.client.post(
        f"/api/v1/transfers/{transfer['transfer_id']}/commit", expect=200
    ).json()


@pytest.fixture(scope="module")
def node(make_module_node: Callable[..., Node]) -> Node:
    return make_module_node("storage")


@pytest.fixture(scope="module")
def location(node: Node) -> dict:
    return register_location(node)


def test_a_fresh_node_has_no_policy_applied(make_node) -> None:
    node = make_node("storage-fresh", roles=["storage"])
    policy = node.client.get("/api/v1/storage/policy", expect=200).json()
    assert policy["enabled"] is False  # unified storage is opt-in
    assert policy["source_node_id"] == node.system()["node_id"]
    conforms("StoragePolicy", policy["policy"])
    assert node.client.get("/api/v1/storage/locations", expect=200).json() == {"items": []}
    assert node.client.get("/api/v1/artifacts", expect=200).json() == {
        "items": [],
        "next_cursor": None,
    }
    assert node.client.get("/api/v1/transfers", expect=200).json() == {
        "items": [],
        "next_cursor": None,
    }


def test_registering_a_location_writes_a_marker(node: Node, location: dict) -> None:
    assert location["state"] == "ready"
    assert location["is_default"] is True
    assert location["node_id"] == node.system()["node_id"]
    assert (Path(location["path"]) / ".tailcam-storage-location").is_file()
    listed = node.client.get("/api/v1/storage/locations", expect=200).json()["items"]
    assert [item["location_id"] for item in listed] == [location["location_id"]]


def test_location_requests_reject_unknown_fields(node: Node) -> None:
    response = node.client.post(
        "/api/v1/storage/locations", json={"path": str(node.root / "x"), "create": True}, expect=422
    )
    # A fixed message: validation details never echo the request back here.
    assert response.json() == {
        "detail": "Invalid storage request; check the documented fields and limits"
    }


def test_transfer_resumes_and_commits(node: Node, location: dict) -> None:
    data = bytes(range(256)) * 40
    declared = manifest(node, location, data)
    opened = conforms(
        "Transfer", node.client.post("/api/v1/transfers", json=declared, expect=200).json()
    )
    transfer_id = opened["transfer_id"]
    assert (opened["offset"], opened["size_bytes"], opened["state"]) == (0, len(data), "receiving")

    # Declaring the same transfer again returns the same transfer.
    again = node.client.post("/api/v1/transfers", json=declared, expect=200).json()
    assert again["transfer_id"] == transfer_id

    first, rest = data[:3000], data[3000:]
    assert put_chunk(node, transfer_id, 0, first, expect=200).json()["offset"] == 3000
    # A retry of acknowledged bytes is accepted and changes nothing.
    assert put_chunk(node, transfer_id, 0, first, expect=200).json()["offset"] == 3000
    # The receiver's durable offset is the source of truth after a lost connection.
    status = node.client.get(f"/api/v1/transfers/{transfer_id}", expect=200).json()
    assert conforms("Transfer", status)["offset"] == 3000

    early = node.client.post(f"/api/v1/transfers/{transfer_id}/commit", expect=409).json()
    assert early["code"] == "transfer_incomplete"

    assert put_chunk(node, transfer_id, 3000, rest, expect=200).json()["offset"] == len(data)
    artifact = conforms(
        "Artifact", node.client.post(f"/api/v1/transfers/{transfer_id}/commit", expect=200).json()
    )
    assert artifact["state"] == "committed"
    assert artifact["sha256"] == sha(data)
    assert artifact["owner_node_id"] == node.system()["node_id"]
    assert artifact["location_id"] == location["location_id"]
    # Commit is idempotent too.
    repeat = node.client.post(f"/api/v1/transfers/{transfer_id}/commit", expect=200).json()
    assert repeat["artifact_id"] == artifact["artifact_id"]

    content = node.client.get(f"/api/v1/artifacts/{artifact['artifact_id']}/content", expect=200)
    assert content.content == data
    assert content.headers["content-type"] == "image/jpeg"
    assert content.headers["x-content-type-options"] == "nosniff"
    partial = node.client.get(
        f"/api/v1/artifacts/{artifact['artifact_id']}/content",
        headers={"Range": "bytes=1-3"},
        expect=206,
    )
    assert partial.content == data[1:4]
    assert partial.headers["content-range"] == f"bytes 1-3/{len(data)}"
    # The file is stored under an opaque name, not one chosen by the sender.
    stored = [p.name for p in Path(location["path"]).iterdir() if artifact["artifact_id"] in p.name]
    assert stored == [f".tailcam-object-{artifact['artifact_id']}.jpg"]


def test_chunks_are_checked_before_they_are_kept(node: Node, location: dict) -> None:
    data = b"abcdef" * 500
    transfer = node.client.post(
        "/api/v1/transfers", json=manifest(node, location, data), expect=200
    ).json()
    url = f"/api/v1/transfers/{transfer['transfer_id']}/chunks"

    missing = node.client.put(url, params={"offset": 0}, content=data[:10], expect=422).json()
    assert missing == {"detail": "Chunk checksum does not match.", "code": "checksum_mismatch"}
    wrong = node.client.put(
        url,
        params={"offset": 0},
        content=data[:10],
        headers={"X-Chunk-SHA256": "0" * 64},
        expect=422,
    ).json()
    assert wrong["code"] == "checksum_mismatch"

    gap = put_chunk(node, transfer["transfer_id"], 100, data[100:200], expect=409).json()
    assert gap == {
        "detail": "Resume from the acknowledged transfer offset.",
        "code": "offset_mismatch",
    }

    put_chunk(node, transfer["transfer_id"], 0, data[:100], expect=200)
    conflict = put_chunk(node, transfer["transfer_id"], 0, b"X" * 100, expect=409).json()
    assert conflict["code"] == "chunk_conflict"  # a retry must carry the same bytes

    too_big = node.client.put(
        url, params={"offset": 100}, content=b"x" * (MAX_CHUNK_BYTES + 1), expect=413
    )
    assert too_big.status_code == 413

    overflow = put_chunk(node, transfer["transfer_id"], 100, b"y" * len(data), expect=409).json()
    assert overflow["code"] == "offset_mismatch"
    assert node.client.get(f"/api/v1/transfers/{transfer['transfer_id']}").json()["offset"] == 100


def test_commit_rejects_content_that_does_not_match_the_declared_hash(
    node: Node, location: dict
) -> None:
    data = b"honest bytes" * 100
    declared = manifest(node, location, data, sha256=sha(b"something else entirely"))
    transfer = node.client.post("/api/v1/transfers", json=declared, expect=200).json()
    put_chunk(node, transfer["transfer_id"], 0, data, expect=200)
    refused = node.client.post(
        f"/api/v1/transfers/{transfer['transfer_id']}/commit", expect=422
    ).json()
    assert refused == {
        "detail": "Final artifact checksum does not match.",
        "code": "checksum_mismatch",
    }
    listed = node.client.get("/api/v1/artifacts").json()["items"]
    assert declared["artifact"]["artifact_id"] not in [item["artifact_id"] for item in listed]


def test_cancel_discards_the_partial_file(node: Node, location: dict) -> None:
    data = b"z" * 2000
    transfer = node.client.post(
        "/api/v1/transfers", json=manifest(node, location, data), expect=200
    ).json()
    put_chunk(node, transfer["transfer_id"], 0, data[:500], expect=200)
    incoming = Path(location["path"]) / f".tailcam-incoming-{transfer['transfer_id']}"
    assert incoming.is_file()
    node.client.post(f"/api/v1/transfers/{transfer['transfer_id']}/cancel", expect=200)
    assert not incoming.exists()
    assert (
        node.client.get(f"/api/v1/transfers/{transfer['transfer_id']}").json()["state"]
        == "cancelled"
    )
    closed = put_chunk(node, transfer["transfer_id"], 500, data[500:], expect=409).json()
    assert closed["code"] == "transfer_closed"


def test_transfer_requests_are_validated(node: Node, location: dict) -> None:
    unknown = node.client.get(f"/api/v1/transfers/{uuid.uuid4()}", expect=404).json()
    assert unknown == {"detail": "Transfer does not exist.", "code": "transfer_missing"}
    elsewhere = manifest(node, location, b"data")
    elsewhere["destination"] = {**elsewhere["destination"], "node_id": str(uuid.uuid4())}
    refused = node.client.post("/api/v1/transfers", json=elsewhere, validate=False)
    assert refused.status_code == 409 and refused.json()["code"] == "owner_mismatch"
    assert node.client.post("/api/v1/transfers", json={"nope": 1}, expect=422)


def test_catalog_lists_filters_and_reports_changes(node: Node, location: dict) -> None:
    artifact = upload(node, location, b"catalog entry " * 50)
    listing = node.client.get("/api/v1/artifacts", expect=200).json()
    assert artifact["artifact_id"] in [item["artifact_id"] for item in listing["items"]]
    for item in listing["items"]:
        conforms("Artifact", item)
    assert node.client.get("/api/v1/artifacts", params={"kind": "recording"}).json()["items"] == []
    one = node.client.get("/api/v1/artifacts", params={"limit": 1}, expect=200).json()
    assert len(one["items"]) == 1 and isinstance(one["next_cursor"], str)

    fetched = node.client.get(f"/api/v1/artifacts/{artifact['artifact_id']}", expect=200).json()
    assert conforms("Artifact", fetched)["artifact_id"] == artifact["artifact_id"]
    assert node.client.get(f"/api/v1/artifacts/{uuid.uuid4()}", validate=False).status_code == 404

    # Peers follow this feed to mirror the catalog.
    changes = node.client.get("/api/v1/artifacts/changes", expect=200).json()
    assert changes["cursor"] >= 1
    assert artifact["artifact_id"] in [item["artifact_id"] for item in changes["artifacts"]]
    later = node.client.get("/api/v1/artifacts/changes", params={"after": changes["cursor"]}).json()
    assert later["artifacts"] == []


def test_policy_updates_use_optimistic_concurrency(make_node) -> None:
    node = make_node("policy", roles=["storage"])
    register_location(node)
    current = node.client.get("/api/v1/storage/policy").json()
    body = {"policy": current["policy"], "expected_revision": current["policy"]["revision"]}
    saved = node.client.patch("/api/v1/storage/policy", json=body, expect=200).json()
    assert saved["enabled"] is True
    assert saved["policy"]["revision"] == body["expected_revision"] + 1
    stale = node.client.patch("/api/v1/storage/policy", json=body, expect=409).json()
    assert stale == {
        "detail": "Storage settings changed; reload before applying.",
        "code": "policy_changed",
    }
    assert node.client.get("/api/v1/storage/policy").json() == saved
    actions = [entry["action"] for entry in node.client.get("/api/v1/node/audit").json()]
    assert "storage.policy" in actions


def test_storage_state_survives_a_restart(make_node) -> None:
    node = make_node("storage-restart", roles=["storage"])
    location = register_location(node)
    data = b"durable " * 400
    artifact = upload(node, location, data)

    # An interrupted transfer: bytes acknowledged, then the process dies.
    pending_data = b"interrupted " * 300
    declared = manifest(node, location, pending_data)
    pending = node.client.post("/api/v1/transfers", json=declared, expect=200).json()
    put_chunk(node, pending["transfer_id"], 0, pending_data[:1000], expect=200)

    node.stop(crash=True)
    node.start()

    (again,) = node.client.get("/api/v1/storage/locations").json()["items"]
    assert again["location_id"] == location["location_id"]
    assert again["state"] == "ready"  # same mount, recognised by its marker and identity
    content = node.client.get(f"/api/v1/artifacts/{artifact['artifact_id']}/content", expect=200)
    assert content.content == data

    resumed = node.client.get(f"/api/v1/transfers/{pending['transfer_id']}", expect=200).json()
    assert (resumed["state"], resumed["offset"]) == ("receiving", 1000)
    put_chunk(node, pending["transfer_id"], 1000, pending_data[1000:], expect=200)
    finished = node.client.post(
        f"/api/v1/transfers/{pending['transfer_id']}/commit", expect=200
    ).json()
    assert finished["sha256"] == sha(pending_data)


@pytest.mark.parametrize(
    ("method", "path", "roles", "needed"),
    [
        ("POST", "/api/v1/transfers", ["viewer"], "operator"),
        ("POST", "/api/v1/storage/locations", ["viewer", "operator"], "admin"),
        ("PATCH", "/api/v1/storage/policy", ["viewer", "operator"], "admin"),
        ("POST", "/api/v1/storage/migrations", ["viewer", "operator"], "admin"),
        ("GET", "/api/v1/artifacts", [], "viewer"),
        ("GET", "/api/v1/storage/locations", [], "viewer"),
    ],
)
def test_storage_routes_are_role_gated(
    node: Node, method: str, path: str, roles: list[str], needed: str
) -> None:
    response = node.client.request(
        method, path, json={}, headers=identity("someone@example.com", roles=roles), validate=False
    )
    assert response.status_code == 403
    assert response.json() == {"detail": f"{needed} role required"}


def test_uploads_need_the_storage_role(make_node) -> None:
    hub = make_node("storage-hub", preset="hub")
    # The body is validated first, so the refusal needs a well-formed manifest.
    declared = manifest(hub, {"location_id": str(uuid.uuid4())}, b"data")
    response = hub.client.post("/api/v1/transfers", json=declared, validate=False)
    assert response.status_code == 503
    assert response.json()["code"] == "role_disabled" and response.json()["role"] == "storage"


def test_admission_preview_reports_where_content_would_go(node: Node, location: dict) -> None:
    preview = node.client.post(
        "/api/v1/storage/admission", json={"kind": "snapshot", "size_bytes": 1024}, expect=200
    ).json()
    assert preview["allowed"] is True and preview["code"] == "available"
    assert preview["destination"]["location_id"] == location["location_id"]
    admission = {k: v for k, v in preview.items() if k not in ("code", "detail")}
    conforms("Admission", admission)
    # A refusal is a 200 with allowed=false, so the dashboard can show why.
    refused = node.client.post(
        "/api/v1/storage/admission", json={"kind": "recording", "size_bytes": 2**62}, expect=200
    ).json()
    assert refused["allowed"] is False and refused["code"] and refused["detail"]
    assert node.client.post("/api/v1/storage/admission", json={"kind": "nonsense"}, expect=422)


def test_location_settings_can_be_updated(node: Node, location: dict) -> None:
    url = f"/api/v1/storage/locations/{location['location_id']}"
    updated = node.client.patch(
        url, json={"label": "Fast disk", "reserve_bytes": 1024}, expect=200
    ).json()
    assert conforms("StorageLocation", updated)["label"] == "Fast disk"
    assert updated["reserve_bytes"] == 1024
    assert updated["quota_bytes"] == location["quota_bytes"]  # not sent, so unchanged
    node.client.patch(url, json={"label": "", "reserve_bytes": 0}, expect=200)
    destinations = node.client.get("/api/v1/storage/destinations", expect=200).json()["items"]
    assert location["location_id"] in str(destinations)


def test_retention_and_deletion_of_an_artifact(node: Node, location: dict) -> None:
    artifact = upload(node, location, b"short lived " * 64)
    url = f"/api/v1/artifacts/{artifact['artifact_id']}"
    protected = node.client.patch(
        f"{url}/retention",
        json={"enabled": True, "max_age_seconds": 3600, "min_replicas": 1, "protect": True},
        expect=200,
    ).json()
    assert conforms("Artifact", protected)["retention"] == {
        "enabled": True,
        "max_age_seconds": 3600,
        "min_replicas": 1,
        "protect": True,
    }
    actions = [entry["action"] for entry in node.client.get("/api/v1/node/audit").json()]
    assert "storage.retention" in actions

    stored = Path(location["path"]) / f".tailcam-object-{artifact['artifact_id']}.jpg"
    assert stored.is_file()
    # "Protect" means what it says, even for an admin.
    refused = node.client.delete(url, expect=409).json()
    assert refused == {
        "detail": "Artifact is protected from deletion.",
        "code": "artifact_protected",
    }
    assert stored.is_file()
    node.client.patch(
        f"{url}/retention",
        json={"enabled": False, "max_age_seconds": 0, "min_replicas": 1, "protect": False},
        expect=200,
    )
    assert node.client.delete(url, expect=200).json() == {"deleted": True}
    assert not stored.exists()
    assert node.client.get(f"{url}/content", validate=False).status_code in (404, 410)
    # Deleting is reported in the change feed so mirrors drop it too.
    changes = node.client.get("/api/v1/artifacts/changes").json()["artifacts"]
    assert [c["state"] for c in changes if c["artifact_id"] == artifact["artifact_id"]][
        -1
    ] == "deleted"


def test_fleet_catalog_and_migration_listing(node: Node, location: dict) -> None:
    fleet = node.client.get("/api/v1/fleet/artifacts", expect=200).json()
    assert set(fleet) == {"items", "next_cursor"}
    assert node.client.get("/api/v1/storage/migrations", expect=200).json() == {"items": []}
    missing = node.client.get(f"/api/v1/storage/migrations/{uuid.uuid4()}", validate=False)
    assert missing.status_code == 404
    # A transfer handoff can only be requested from the node that holds the bytes.
    refused = node.client.post(
        f"/api/v1/artifacts/{uuid.uuid4()}/transfer",
        json={"destination": {"node_id": str(uuid.uuid4()), "location_id": None}},
        validate=False,
    )
    assert refused.status_code == 409
