"""Fixtures for the black-box conformance suite.

Run from the repository root:

    pytest conformance                       # against the Python reference
    TAILCAM_BIN=/path/to/tailcam pytest conformance   # against another build

Nothing in this directory imports the implementation under test.
"""

from __future__ import annotations

import importlib.util
import json
import os
import shutil
import sys
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

import pytest

# `harness` is a plain package next to this file.
sys.path.insert(0, str(Path(__file__).resolve().parent))

from harness import openapi  # noqa: E402
from harness.client import COVERAGE  # noqa: E402
from harness.node import Node, is_reference  # noqa: E402

_ACTIVE: list[Node] = []

HAS_FFMPEG = shutil.which("ffmpeg") is not None
# A build that is not Python is normally tested with no Python TailCam
# installed at all. The few tests that pit the two against each other need
# the reference too. TAILCAM_REQUIRE_REFERENCE=1 turns "not installed" from a
# skip into a failure, for the CI step whose whole point is to run them.
HAS_REFERENCE = importlib.util.find_spec("tailcam") is not None
REQUIRE_REFERENCE = os.environ.get("TAILCAM_REQUIRE_REFERENCE") == "1"


def pytest_collection_modifyitems(config: pytest.Config, items: list[pytest.Item]) -> None:
    for item in items:
        if "ffmpeg" in item.keywords and not HAS_FFMPEG:
            item.add_marker(pytest.mark.skip(reason="ffmpeg is not installed"))
        if "reference_only" in item.keywords and not is_reference():
            item.add_marker(pytest.mark.skip(reason="only meaningful for the Python reference"))
        if "v2" in item.keywords and is_reference():
            item.add_marker(pytest.mark.skip(reason="new in 2.0: not in the Python reference"))
        if "both" in item.keywords and not (HAS_REFERENCE or REQUIRE_REFERENCE):
            item.add_marker(pytest.mark.skip(reason="the Python reference is not installed here"))


class _Factory:
    def __init__(self, base: Path) -> None:
        self._base = base
        self._nodes: list[Node] = []
        self._count = 0

    def __call__(self, name: str = "node", *, start: bool = True, **kwargs: Any) -> Node:
        self._count += 1
        node = Node(self._base / f"{self._count:02d}-{name}", name, **kwargs)
        self._nodes.append(node)
        _ACTIVE.append(node)
        if start:
            node.start()
        return node

    def close(self) -> None:
        for node in reversed(self._nodes):
            node.close()
            if node in _ACTIVE:
                _ACTIVE.remove(node)


@pytest.fixture
def make_node(tmp_path_factory: pytest.TempPathFactory) -> Iterator[Callable[..., Node]]:
    """Start nodes that live for one test."""
    factory = _Factory(tmp_path_factory.mktemp("nodes"))
    yield factory
    factory.close()


@pytest.fixture(scope="module")
def make_module_node(tmp_path_factory: pytest.TempPathFactory) -> Iterator[Callable[..., Node]]:
    """Start nodes shared by every test in a module."""
    factory = _Factory(tmp_path_factory.mktemp("nodes"))
    yield factory
    factory.close()


@pytest.fixture(scope="module")
def node(make_module_node: Callable[..., Node]) -> Node:
    """An all-in-one node with one synthetic camera, shared within a module.

    Tests using it must leave it as they found it; anything that restarts the
    process or changes roles takes ``make_node`` instead.
    """
    return make_module_node("solo")


@pytest.fixture(scope="module")
def camera(node: Node) -> str:
    return node.camera_id()


# -- failure diagnostics -----------------------------------------------------
@pytest.hookimpl(hookwrapper=True)
def pytest_runtest_makereport(item: pytest.Item, call: pytest.CallInfo):
    outcome = yield
    report = outcome.get_result()
    if report.when == "call" and report.failed:
        for active in _ACTIVE:
            report.sections.append((f"server log: {active.name}", active.log_tail(60)))


# -- route coverage ------------------------------------------------------------
def pytest_terminal_summary(terminalreporter: Any, exitstatus: int, config: pytest.Config) -> None:
    documented = openapi.operations()
    seen = [op for op in documented if op in COVERAGE]
    missing = [op for op in documented if op not in COVERAGE]
    terminalreporter.section("contract route coverage")
    terminalreporter.write_line(f"{len(seen)} of {len(documented)} documented operations exercised")
    if os.environ.get("CONFORMANCE_SHOW_MISSING"):
        for method, template in missing:
            terminalreporter.write_line(f"  not exercised: {method} {template}")
    out = os.environ.get("CONFORMANCE_COVERAGE_OUT")
    if out:
        Path(out).write_text(
            json.dumps(
                {
                    "exercised": [
                        {"method": m, "path": t, "statuses": sorted(COVERAGE[(m, t)])}
                        for m, t in seen
                    ],
                    "missing": [{"method": m, "path": t} for m, t in missing],
                },
                indent=2,
            ),
            encoding="utf-8",
        )
