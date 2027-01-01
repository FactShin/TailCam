"""Defence-in-depth around the "the tailnet is the boundary" trust model.

Source: src/tailcam/web/security.py. The exact strings matter: the browser
extension classifies a 403 by matching ``cross-origin`` in ``detail``.
"""

from __future__ import annotations

import pytest
from harness.node import Node

CSP = (
    "default-src 'self'; img-src 'self' data: blob:; media-src 'self' blob:; "
    "style-src 'self' 'unsafe-inline'; script-src 'self'; connect-src 'self'; "
    "worker-src 'self'; manifest-src 'self'; base-uri 'self'; frame-ancestors 'self'; "
    "object-src 'none'"
)
HEADERS = {
    "x-content-type-options": "nosniff",
    "x-frame-options": "SAMEORIGIN",
    "referrer-policy": "same-origin",
    "permissions-policy": "geolocation=(), microphone=(), payment=(), usb=()",
    "content-security-policy": CSP,
}

MUTATING = "/api/cameras/refresh"  # a POST with no body and no side effects that matter


@pytest.mark.parametrize(
    "path",
    ["/api/system", "/", "/camera/deep/link", "/manifest.webmanifest", "/api/does-not-exist"],
)
def test_security_headers_on_every_kind_of_response(node: Node, path: str) -> None:
    response = node.client.raw("GET", path)
    for name, value in HEADERS.items():
        assert response.headers.get(name) == value, f"{name} on {path}"


# Not asserted: the middleware's own 403 responses. The Python server returns
# them before adding the headers above; an implementation that adds them there
# too is equally acceptable.


@pytest.mark.parametrize(
    "host",
    [
        "localhost:8088",
        "127.0.0.1:8088",
        "[::1]:8088",
        "camera.tailnet.ts.net:8443",
        "192.168.1.10:8088",  # any IP literal: it cannot be a DNS-rebinding target
        "LOCALHOST",
    ],
)
def test_supported_hosts_can_read(node: Node, host: str) -> None:
    response = node.client.raw("GET", "/api/cameras?scope=local", headers={"Host": host})
    assert response.status_code == 200


@pytest.mark.parametrize(
    "host", ["evil.example", "localhost.evil.example", "ts.net.evil.example", "foo.ts.net.evil"]
)
@pytest.mark.parametrize("method", ["GET", "POST"])
def test_untrusted_host_is_rejected_for_reads_and_writes(
    node: Node, host: str, method: str
) -> None:
    # A rebound hostname must not read camera footage as same-origin either.
    path = "/api/system" if method == "GET" else MUTATING
    response = node.client.raw(method, path, headers={"Host": host})
    assert response.status_code == 403
    assert response.json() == {"detail": "untrusted host blocked"}


@pytest.mark.parametrize(
    "origin",
    ["http://localhost:3000", "https://cam.tail1234.ts.net", "https://cam.tail1234.ts.net:8443"],
)
def test_trusted_origins_may_mutate(node: Node, origin: str) -> None:
    assert node.client.raw("POST", MUTATING, headers={"Origin": origin}).status_code == 200


def test_ip_origin_is_trusted_only_when_it_is_the_host(node: Node) -> None:
    same = f"http://127.0.0.1:{node.port}"
    assert node.client.raw("POST", MUTATING, headers={"Origin": same}).status_code == 200
    other = node.client.raw("POST", MUTATING, headers={"Origin": "http://10.0.0.9:8088"})
    assert other.status_code == 403
    assert other.json() == {"detail": "cross-origin request blocked"}


@pytest.mark.parametrize("origin", ["https://evil.example", "null", "chrome-extension://abcdefgh"])
@pytest.mark.parametrize("method", ["POST", "PATCH", "PUT", "DELETE"])
def test_foreign_origin_cannot_mutate(node: Node, origin: str, method: str) -> None:
    response = node.client.raw(method, "/api/cameras/any", headers={"Origin": origin})
    assert response.status_code == 403
    assert response.json() == {"detail": "cross-origin request blocked"}


def test_foreign_origin_can_still_read(node: Node) -> None:
    # Only state-changing methods carry the Origin check.
    response = node.client.raw("GET", "/api/system", headers={"Origin": "https://evil.example"})
    assert response.status_code == 200


def test_requests_without_an_origin_may_mutate(node: Node) -> None:
    # curl and the CLI send no Origin.
    assert node.client.raw("POST", MUTATING).status_code == 200


def test_no_cors_headers_are_ever_sent(node: Node) -> None:
    response = node.client.raw("GET", "/api/system", headers={"Origin": "http://localhost:3000"})
    assert not [name for name in response.headers if name.lower().startswith("access-control-")]
    preflight = node.client.raw(
        "OPTIONS",
        "/api/system",
        headers={"Origin": "http://localhost:3000", "Access-Control-Request-Method": "GET"},
    )
    assert not [name for name in preflight.headers if name.lower().startswith("access-control-")]
