"""What the router does with paths no handler claims.

Source: src/tailcam/web/app.py:24-131. The dashboard is a single-page app, so
unknown GET paths fall back to it, except under API prefixes.
"""

from __future__ import annotations

import re

import pytest
from harness.node import Node


def index(node: Node) -> str:
    response = node.client.get("/", expect=200)
    assert response.headers["content-type"].startswith("text/html")
    return response.text


def test_dashboard_is_served_at_the_root(node: Node) -> None:
    body = index(node)
    assert body.lstrip().lower().startswith("<!doctype html>")
    assert "/assets/" in body


@pytest.mark.parametrize(
    "path", ["/camera/synthetic-0", "/events", "/settings/anything/deep", "/agents"]
)
def test_client_side_routes_fall_back_to_the_dashboard(node: Node, path: str) -> None:
    response = node.client.raw("GET", path)
    assert response.status_code == 200
    assert response.text == index(node)


def test_hashed_assets_and_root_files_are_served(node: Node) -> None:
    assets = re.findall(r'"(/assets/[^"]+\.(?:js|css))"', index(node))
    assert assets, "index.html references no hashed assets"
    for asset in assets:
        response = node.client.raw("GET", asset)
        assert response.status_code == 200, asset
        assert not response.headers["content-type"].startswith("text/html")
    for path, kind in (
        ("/manifest.webmanifest", "json"),
        ("/sw.js", "javascript"),
        ("/favicon.svg", "svg"),
    ):
        response = node.client.raw("GET", path)
        assert response.status_code == 200, path
        assert kind in response.headers["content-type"], (path, response.headers["content-type"])


@pytest.mark.parametrize(
    "path", ["/api/nope", "/api/v1/nope", "/stream/nope", "/media/nope", "/proxy/nope", "/mcp/nope"]
)
def test_unknown_paths_under_api_prefixes_are_json_404(node: Node, path: str) -> None:
    # Never the dashboard HTML: a client expecting JSON must get JSON.
    response = node.client.raw("GET", path)
    assert response.status_code == 404
    assert response.headers["content-type"].startswith("application/json")
    assert "detail" in response.json()


def test_unknown_api_get_has_the_exact_not_found_body(node: Node) -> None:
    assert node.client.raw("GET", "/api/nope").json() == {"detail": "not found"}


@pytest.mark.parametrize("method", ["POST", "PUT", "PATCH", "DELETE"])
@pytest.mark.parametrize("path", ["/api/nope", "/anything/else"])
def test_unknown_paths_reject_other_methods_with_405(node: Node, method: str, path: str) -> None:
    response = node.client.raw(method, path)
    assert response.status_code == 405
    assert response.json() == {"detail": "Method Not Allowed"}


def test_no_trailing_slash_redirects(node: Node) -> None:
    response = node.client.raw("GET", "/api/system/")
    assert response.status_code == 404
    assert "location" not in response.headers


@pytest.mark.parametrize(
    "path",
    [
        "/%2e%2e/%2e%2e/etc/passwd",
        "/..%2f..%2f..%2fetc%2fpasswd",
        "/assets/..%2f..%2f..%2f..%2fetc%2fpasswd",
        "/%2e%2e%2f%2e%2e%2fpyproject.toml",
    ],
)
def test_dashboard_fallback_never_leaves_its_directory(node: Node, path: str) -> None:
    response = node.client.raw("GET", path)
    assert "root:" not in response.text
    assert "[project]" not in response.text
    assert response.status_code in (200, 404)
    if response.status_code == 200:
        assert response.text == index(node)


def test_browser_visiting_the_mcp_endpoint_is_sent_to_its_page(node: Node) -> None:
    # /mcp is the protocol endpoint; the page that documents it lives at /agents.
    response = node.client.raw("GET", "/mcp", headers={"Accept": "text/html,application/xhtml+xml"})
    assert response.status_code == 302
    assert response.headers["location"] == "/agents"
