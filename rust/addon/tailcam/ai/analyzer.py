"""The result types an analyzer plugin returns."""

from __future__ import annotations

from dataclasses import dataclass


@dataclass
class Analysis:
    label: str
    description: str
    confidence: float


@dataclass
class Detection:
    """One detected object, normalized 0..1, centre and size."""

    label: str
    confidence: float
    cx: float
    cy: float
    w: float
    h: float
