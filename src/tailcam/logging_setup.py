"""Logging configuration for TailCam."""

from __future__ import annotations

import logging
import os

_CONFIGURED = False


class _HideApprovalCode(logging.Filter):
    """Keep the one-time code Home Assistant sends back out of the web log."""

    def filter(self, record: logging.LogRecord) -> bool:
        if isinstance(record.args, tuple):
            record.args = tuple(
                arg.partition("?")[0] if isinstance(arg, str) and "/callback?" in arg else arg
                for arg in record.args
            )
        return True


def setup_logging(level: str | None = None) -> None:
    """Configure root logging once. Level may come from ``TAILCAM_LOG_LEVEL``."""
    global _CONFIGURED
    if _CONFIGURED:
        return
    resolved = (level or os.environ.get("TAILCAM_LOG_LEVEL") or "INFO").upper()
    logging.basicConfig(
        level=getattr(logging, resolved, logging.INFO),
        format="%(asctime)s %(levelname)-7s %(name)s: %(message)s",
        datefmt="%Y-%m-%d %H:%M:%S",
    )
    logging.getLogger("uvicorn.access").addFilter(_HideApprovalCode())
    _CONFIGURED = True


def get_logger(name: str) -> logging.Logger:
    return logging.getLogger(name)
