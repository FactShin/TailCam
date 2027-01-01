"""HTTP client that checks every response against the committed contract.

Each request is matched to an OpenAPI operation. If the operation declares a
JSON schema for the returned status, the body must satisfy it (see
:mod:`harness.openapi` for what "satisfy" means here). Which operations a run
exercised is recorded so the suite can report its own route coverage.
"""

from __future__ import annotations

import json
from typing import Any

import httpx

from harness import openapi

# (METHOD, path template) -> set of statuses seen, across the whole session.
COVERAGE: dict[tuple[str, str], set[int]] = {}

# Tailscale Serve injects these on the tailnet-facing hop. The server trusts
# them only from a loopback peer, which is where the suite connects from.
CAPABILITY = "factshin.github.io/cap/tailcam"


def identity(
    login: str | None = None, *, roles: list[str] | None = None, name: str | None = None
) -> dict[str, str]:
    """Headers for a Tailscale identity. ``roles=None`` means no capability
    grant at all (personal mode); a list, even empty, is an explicit grant."""
    headers: dict[str, str] = {}
    if login:
        headers["Tailscale-User-Login"] = login
    if name:
        headers["Tailscale-User-Name"] = name
    if roles is not None:
        headers["Tailscale-App-Capabilities"] = json.dumps({CAPABILITY: [{"roles": roles}]})
    return headers


class Client:
    def __init__(self, base_url: str, *, timeout: float = 20.0) -> None:
        self.base_url = base_url
        # trust_env=False: never route loopback calls through a configured proxy.
        self._http = httpx.Client(
            base_url=base_url, timeout=timeout, trust_env=False, follow_redirects=False
        )

    def close(self) -> None:
        self._http.close()

    # -- unchecked ----------------------------------------------------------
    def raw(self, method: str, path: str, **kwargs: Any) -> httpx.Response:
        """A request with no contract checks and no coverage record."""
        return self._http.request(method, path, **kwargs)

    def stream(self, method: str, path: str, **kwargs: Any):
        self._record(method, path, 200)
        return self._http.stream(method, path, **kwargs)

    # -- checked ------------------------------------------------------------
    def request(
        self,
        method: str,
        path: str,
        *,
        expect: int | tuple[int, ...] | None = None,
        validate: bool = True,
        **kwargs: Any,
    ) -> httpx.Response:
        response = self._http.request(method, path, **kwargs)
        self._record(method, path, response.status_code)
        if expect is not None:
            allowed = (expect,) if isinstance(expect, int) else expect
            assert response.status_code in allowed, (
                f"{method} {path} -> {response.status_code}, expected {allowed}: "
                f"{response.text[:600]}"
            )
        if validate:
            self._check(method, path, response)
        return response

    def get(self, path: str, **kwargs: Any) -> httpx.Response:
        return self.request("GET", path, **kwargs)

    def post(self, path: str, **kwargs: Any) -> httpx.Response:
        return self.request("POST", path, **kwargs)

    def patch(self, path: str, **kwargs: Any) -> httpx.Response:
        return self.request("PATCH", path, **kwargs)

    def put(self, path: str, **kwargs: Any) -> httpx.Response:
        return self.request("PUT", path, **kwargs)

    def delete(self, path: str, **kwargs: Any) -> httpx.Response:
        return self.request("DELETE", path, **kwargs)

    # -- internals ----------------------------------------------------------
    @staticmethod
    def _record(method: str, path: str, status: int) -> None:
        matched = openapi.match(method, path)
        if matched is not None:
            COVERAGE.setdefault((method.upper(), matched[0]), set()).add(status)

    @staticmethod
    def _check(method: str, path: str, response: httpx.Response) -> None:
        matched = openapi.match(method, path)
        if matched is None:
            return
        template, operation = matched
        schema = openapi.response_schema(operation, response.status_code)
        if schema is None:
            return
        content_type = response.headers.get("content-type", "")
        if response.status_code == 422 and content_type.startswith("application/json"):
            # OpenAPI documents 422 as a list of field problems. Handlers also
            # raise 422 themselves with a plain message; that form is asserted
            # by the tests that expect it.
            if not isinstance(response.json().get("detail"), list):
                return
        assert content_type.startswith("application/json"), (
            f"{method} {template} -> {response.status_code} declares JSON but sent {content_type!r}"
        )
        # "Every declared key is present" holds for success bodies, which are
        # serialized models. Validation-error entries carry optional members.
        errors = openapi.validate(schema, response.json(), strict=response.is_success)
        assert not errors, (
            f"{method} {template} -> {response.status_code} does not match the contract:\n  "
            + "\n  ".join(errors[:12])
        )


def error_detail(response: httpx.Response) -> Any:
    """The ``detail`` of an error body; the dashboard shows it verbatim."""
    body = response.json()
    assert isinstance(body, dict) and "detail" in body, f"error body has no detail: {body!r}"
    return body["detail"]
