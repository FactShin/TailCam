"""Who the caller is, and what the versioned management API lets them do.

Source: src/tailcam/security/principal.py and the ``require_*`` dependencies in
web/routes_node_v1.py and web/routes_storage_v1.py.

Tailscale Serve terminates TLS and forwards to loopback with identity headers,
so identity is only ever trusted from a loopback socket peer. This suite
connects from loopback, which is why it can present any identity. The opposite
case (a non-loopback peer is always unverified) cannot be produced on one
machine and is covered by review instead: see HAZARDS.md, "principal".
"""

from __future__ import annotations

import pytest
from harness.client import CAPABILITY, identity
from harness.node import Node

CAPABILITIES = "/api/v1/node/capabilities"


def principal(node: Node, headers: dict[str, str] | None = None) -> dict:
    return node.client.get(CAPABILITIES, headers=headers or {}).json()["principal"]


def test_loopback_without_identity_is_the_local_admin(node: Node) -> None:
    assert principal(node) == {
        "actor": "local",
        "display_name": "Local TailCam",
        "source": "local",
        "verified": True,
        "roles": ["admin", "operator", "viewer"],
    }


def test_forwarded_for_never_changes_the_caller(node: Node) -> None:
    # The server runs without proxy-header trust; honouring X-Forwarded-For
    # would let a caller choose the address identity trust is anchored to.
    assert principal(node, {"X-Forwarded-For": "8.8.8.8"})["actor"] == "local"


def test_tailnet_user_without_a_grant_is_admin(node: Node) -> None:
    # "Personal mode": one person, no grants configured, it just works.
    who = principal(node, identity("wayne@example.com", name="=?utf-8?q?Wayne_S?="))
    assert who == {
        "actor": "wayne@example.com",
        "display_name": "Wayne S",  # RFC 2047 header decoding
        "source": "tailscale-user",
        "verified": True,
        "roles": ["admin", "operator", "viewer"],
    }


@pytest.mark.parametrize("roles", [["viewer"], ["viewer", "operator"], ["admin"], []])
def test_an_explicit_grant_is_never_widened(node: Node, roles: list[str]) -> None:
    # A restricted grant used to be silently upgraded to admin (privilege
    # escalation). Present-but-empty must stay empty.
    who = principal(node, identity("someone@example.com", roles=roles))
    assert who["verified"] is True
    assert who["roles"] == sorted(roles)


def test_grant_may_be_a_single_object_and_unknown_roles_are_ignored(node: Node) -> None:
    import json

    headers = {
        "Tailscale-User-Login": "someone@example.com",
        "Tailscale-App-Capabilities": json.dumps({CAPABILITY: {"roles": ["viewer", "root"]}}),
    }
    assert principal(node, headers)["roles"] == ["viewer"]


def test_a_tagged_node_is_identified_by_its_grant(node: Node) -> None:
    who = principal(node, identity(roles=["operator", "viewer"]))
    assert who["actor"] == "tailscale-node"
    assert who["source"] == "tailscale-node"
    assert who["roles"] == ["operator", "viewer"]


def test_tailnet_host_without_identity_is_unverified(node: Node) -> None:
    # Reached through a tailnet name but with no Serve identity headers.
    who = principal(node, {"Host": "cam.tail1234.ts.net"})
    assert who == {
        "actor": "unverified",
        "display_name": None,
        "source": "unverified",
        "verified": False,
        "roles": [],
    }


ADMIN_ROUTES = [
    ("GET", "/api/v1/node/audit"),
    ("PATCH", "/api/v1/node/config"),
    ("POST", "/api/v1/node/actions/reload"),
]


@pytest.mark.parametrize(("method", "path"), ADMIN_ROUTES)
@pytest.mark.parametrize("roles", [["viewer"], ["viewer", "operator"], []])
def test_admin_routes_refuse_lesser_roles(
    node: Node, method: str, path: str, roles: list[str]
) -> None:
    response = node.client.request(
        method, path, headers=identity("someone@example.com", roles=roles), json={}, validate=False
    )
    assert response.status_code == 403
    assert response.json() == {"detail": "admin role required"}


@pytest.mark.parametrize(("method", "path"), ADMIN_ROUTES)
def test_admin_routes_refuse_unverified_callers(node: Node, method: str, path: str) -> None:
    response = node.client.request(
        method, path, headers={"Host": "cam.tail1234.ts.net"}, json={}, validate=False
    )
    assert response.status_code == 403


def test_viewer_can_read_storage_but_not_change_it(node: Node) -> None:
    viewer = identity("viewer@example.com", roles=["viewer"])
    assert node.client.get("/api/v1/storage/policy", headers=viewer).status_code == 200
    denied = node.client.patch("/api/v1/storage/policy", headers=viewer, json={}, validate=False)
    assert denied.status_code == 403
    assert denied.json() == {"detail": "admin role required"}
    upload = node.client.post("/api/v1/transfers", headers=viewer, json={}, validate=False)
    assert upload.status_code == 403
    assert upload.json() == {"detail": "operator role required"}


@pytest.mark.parametrize("roles", [["admin"], ["operator"], ["admin", "operator"]])
def test_http_role_checks_are_set_membership_not_a_hierarchy(node: Node, roles: list[str]) -> None:
    # Known quirk, preserved on purpose (HAZARDS.md, "roles"): the HTTP routes
    # test for the exact role, so an admin-only grant cannot use a viewer
    # route. The MCP layer ranks roles instead. Grants in practice list every
    # role they include.
    response = node.client.get(
        "/api/v1/storage/policy",
        headers=identity("someone@example.com", roles=roles),
        validate=False,
    )
    assert response.status_code == 403
    assert response.json() == {"detail": "viewer role required"}


def test_legacy_routes_have_no_per_caller_authorization(node: Node) -> None:
    # Known weakness, preserved on purpose (HAZARDS.md, "legacy surface"): the
    # older /api routes rely on the network boundary alone, so a caller with an
    # empty grant can still use them.
    nobody = identity("nobody@example.com", roles=[])
    assert node.client.get("/api/cameras", headers=nobody).status_code == 200
    assert node.client.post("/api/cameras/refresh", headers=nobody).status_code == 200
