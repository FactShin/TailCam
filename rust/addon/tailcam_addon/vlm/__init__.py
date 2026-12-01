"""The vision-language models: Florence-2 and Qwen2.5-VL.

Moved here from ``src/tailcam/activelearning/`` of TailCam 1.x with their
behaviour unchanged: the same prompts, the same parsing, the same fine-tuning
loops. The server reaches them through ``vlm_service``.
"""

from __future__ import annotations

from dataclasses import dataclass


@dataclass
class BackendInfo:
    """What the dashboard needs to offer a model: can it run here, and if
    not, what would make it work."""

    id: str
    name: str
    kind: str  # "detector" | "vlm" | "classifier"
    available: bool
    detail: str = ""  # "ready", or what is missing
    boxes: bool = True  # draws boxes, rather than labelling the whole frame
