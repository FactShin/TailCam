"""The committed OpenAPI document as a response oracle.

``contract/openapi.json`` is dumped from the Python reference. Every response
that passes through :class:`harness.client.Client` is matched to an operation
here and, when the operation declares a JSON schema for that status, validated
against it.

Two things are stricter than the published schema on purpose:

* **Every declared property must be present.** FastAPI serializes response
  models with their defaults, so the Python server always emits every key
  (possibly ``null``). The dashboard and Python peers rely on that, but the
  published schema only marks fields without defaults as required.
* **Routes are matched in document order with Starlette's converter rules**, so
  a path such as ``/api/cameras//dev/video0/timelapse/preflight`` resolves to
  the same operation the Python router picks.
"""

from __future__ import annotations

import copy
import json
import re
from functools import lru_cache
from pathlib import Path
from typing import Any

from jsonschema import Draft202012Validator

CONTRACT_DIR = Path(__file__).resolve().parents[2] / "contract"

# Parameters declared with Starlette's ``:path`` converter (they match slashes).
# OpenAPI does not record the converter, so they are listed here.
_PATH_PARAMS = {"camera_id", "path", "full_path"}

_METHODS = ("get", "post", "put", "patch", "delete")


@lru_cache(maxsize=1)
def document() -> dict[str, Any]:
    return json.loads((CONTRACT_DIR / "openapi.json").read_text(encoding="utf-8"))


_SCHEMA_KEYS = ("items", "additionalProperties", "not", "contains")
_SCHEMA_LISTS = ("anyOf", "oneOf", "allOf", "prefixItems")
_SCHEMA_MAPS = ("$defs", "definitions")


def _strict(schema: Any) -> Any:
    """Require every declared property of every object schema.

    Walks schema keywords only: a model may itself have a field called
    ``properties`` or ``required``, so a blind recursive walk would mistake
    field names for keywords.
    """
    if not isinstance(schema, dict):
        return schema
    out = dict(schema)
    properties = out.get("properties")
    if isinstance(properties, dict) and properties:
        out["properties"] = {name: _strict(sub) for name, sub in properties.items()}
        out["required"] = sorted(properties)
    for key in _SCHEMA_KEYS:
        if isinstance(out.get(key), dict):
            out[key] = _strict(out[key])
    for key in _SCHEMA_LISTS:
        if isinstance(out.get(key), list):
            out[key] = [_strict(item) for item in out[key]]
    for key in _SCHEMA_MAPS:
        if isinstance(out.get(key), dict):
            out[key] = {name: _strict(sub) for name, sub in out[key].items()}
    return out


@lru_cache(maxsize=1)
def _strict_components() -> dict[str, Any]:
    components = copy.deepcopy(document().get("components", {}))
    schemas = components.get("schemas", {})
    components["schemas"] = {name: _strict(sub) for name, sub in schemas.items()}
    return components


def _param_types(operation: dict[str, Any], shared: list[dict[str, Any]]) -> dict[str, str]:
    types: dict[str, str] = {}
    for param in [*shared, *operation.get("parameters", [])]:
        if param.get("in") == "path":
            types[param["name"]] = (param.get("schema") or {}).get("type", "string")
    return types


def _compile(template: str, types: dict[str, str]) -> re.Pattern[str]:
    pattern = ""
    for part in re.split(r"(\{[^}]+\})", template):
        if part.startswith("{") and part.endswith("}"):
            name = part[1:-1]
            if name in _PATH_PARAMS:
                pattern += "(?:.*)"
            elif types.get(name) == "integer":
                pattern += "(?:-?[0-9]+)"
            else:
                pattern += "(?:[^/]+)"
        else:
            pattern += re.escape(part)
    return re.compile(f"^{pattern}$")


@lru_cache(maxsize=1)
def _routes() -> list[tuple[str, str, re.Pattern[str], dict[str, Any]]]:
    routes = []
    for template, item in document()["paths"].items():
        shared = item.get("parameters", [])
        for method in _METHODS:
            operation = item.get(method)
            if operation is None:
                continue
            regex = _compile(template, _param_types(operation, shared))
            routes.append((method.upper(), template, regex, operation))
    return routes


def operations() -> list[tuple[str, str]]:
    """Every documented (METHOD, path template)."""
    return [(method, template) for method, template, _, _ in _routes()]


def match(method: str, path: str) -> tuple[str, dict[str, Any]] | None:
    """The first documented operation matching ``method path`` (query removed)."""
    path = path.split("?", 1)[0]
    for candidate, template, regex, operation in _routes():
        if candidate == method.upper() and regex.match(path):
            return template, operation
    return None


def response_schema(operation: dict[str, Any], status: int) -> dict[str, Any] | None:
    responses = operation.get("responses", {})
    declared = responses.get(str(status))
    if declared is None:
        return None
    schema = (declared.get("content", {}).get("application/json", {}) or {}).get("schema")
    return schema or None


def validate(schema: dict[str, Any], payload: Any, *, strict: bool = True) -> list[str]:
    """Validation errors for ``payload`` (empty when it conforms)."""
    components = _strict_components() if strict else document().get("components", {})
    root = {
        **(_strict(copy.deepcopy(schema)) if strict else schema),
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "components": components,
    }
    validator = Draft202012Validator(root)
    errors = []
    for error in sorted(validator.iter_errors(payload), key=lambda e: list(e.absolute_path)):
        where = "/".join(str(part) for part in error.absolute_path) or "<root>"
        errors.append(f"{where}: {error.message}")
    return errors


@lru_cache(maxsize=1)
def _storage_models() -> dict[str, Any]:
    path = CONTRACT_DIR / "schemas" / "storage.json"
    return json.loads(path.read_text(encoding="utf-8"))["models"]


def validate_storage(model: str, payload: Any) -> list[str]:
    """Check a storage route's body against ``contract/schemas/storage.json``.

    The storage routes declare no response model, so OpenAPI is silent about
    them; these schemas come straight from the models the routes return.
    """
    schema = _strict(copy.deepcopy(_storage_models()[model]))
    validator = Draft202012Validator(
        {"$schema": "https://json-schema.org/draft/2020-12/schema", **schema}
    )
    return [
        f"{'/'.join(str(part) for part in error.absolute_path) or '<root>'}: {error.message}"
        for error in validator.iter_errors(payload)
    ]


def component(name: str) -> dict[str, Any]:
    """A ``$ref`` to a named component schema, for explicit assertions."""
    if name not in document().get("components", {}).get("schemas", {}):
        raise KeyError(f"no component schema named {name}")
    return {"$ref": f"#/components/schemas/{name}"}
