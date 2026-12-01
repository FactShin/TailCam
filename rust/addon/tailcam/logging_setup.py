"""Logging, as plugins expect to find it."""

from __future__ import annotations

import logging


def setup_logging(level: str | None = None) -> None:
    """The add-on configures logging itself; kept so old code can call it."""


def get_logger(name: str) -> logging.Logger:
    return logging.getLogger(name)
