"""The web log must not show the one-time code of a Home Assistant approval."""

from __future__ import annotations

import logging
import logging.config

import pytest
from uvicorn.config import LOGGING_CONFIG

from tailcam import logging_setup


@pytest.fixture
def access_log(monkeypatch: pytest.MonkeyPatch):
    log = logging.getLogger("uvicorn.access")
    before = (log.handlers[:], log.filters[:], log.level, log.propagate)
    monkeypatch.setattr(logging_setup, "_CONFIGURED", False)
    logging_setup.setup_logging()
    logging.config.dictConfig(LOGGING_CONFIG)  # what uvicorn does when it starts
    yield log
    log.handlers[:], log.filters[:], log.propagate = before[0], before[1], before[3]
    log.setLevel(before[2])


def _logged(log: logging.Logger, path: str) -> str:
    seen: list[str] = []

    class Keep(logging.Handler):
        def emit(self, record: logging.LogRecord) -> None:
            seen.append(record.getMessage())

    log.handlers[:] = [Keep()]
    log.info('%s - "%s %s HTTP/%s" %d', "127.0.0.1:5", "GET", path, "1.1", 303)
    return seen[0]


def test_the_approval_code_stays_out_of_the_web_log(access_log: logging.Logger) -> None:
    line = _logged(
        access_log, "/api/integrations/homeassistant/callback?state=sssecret&code=cccsecret"
    )
    assert line == (
        '127.0.0.1:5 - "GET /api/integrations/homeassistant/callback HTTP/1.1" 303'
    )


def test_other_addresses_are_logged_whole(access_log: logging.Logger) -> None:
    assert "/api/events?limit=5" in _logged(access_log, "/api/events?limit=5")
