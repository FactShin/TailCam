"""Where TailCam keeps things.

The server knows the real locations (they depend on the platform, on
environment overrides and on the configured media folder) and hands them over
in ``TAILCAM_ADDON_PATHS``; nothing is worked out a second time here.
"""

from __future__ import annotations

import json
import os
from pathlib import Path


def _known() -> dict[str, str]:
    try:
        value = json.loads(os.environ.get("TAILCAM_ADDON_PATHS") or "{}")
    except ValueError:
        return {}
    return value if isinstance(value, dict) else {}


def _path(name: str) -> Path:
    known = _known()
    if name not in known:
        raise RuntimeError(f"the TailCam server did not say where its {name} is")
    return Path(known[name])


def config_dir() -> Path:
    return _path("config_dir")


def config_file() -> Path:
    return _path("config_file")


def data_dir() -> Path:
    return _path("data_dir")


def media_dir() -> Path:
    return _path("media_dir")


def thumbnails_dir() -> Path:
    return _path("thumbnails_dir")


def timelapse_dir() -> Path:
    return _path("timelapse_dir")


def training_dir() -> Path:
    return _path("training_dir")


def datasets_dir() -> Path:
    return _path("datasets_dir")


def models_dir() -> Path:
    return _path("models_dir")


def database_file() -> Path:
    return _path("database_file")
