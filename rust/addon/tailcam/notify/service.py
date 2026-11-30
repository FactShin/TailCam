"""The alert a notification channel is asked to deliver."""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any


@dataclass
class NotificationEvent:
    kind: str  # motion | camera | node | training | test
    title: str
    body: str = ""
    severity: str = "info"  # info | warning | success
    image_path: str | None = None  # a JPEG to attach (the motion thumbnail)
    data: dict[str, Any] = field(default_factory=dict)
