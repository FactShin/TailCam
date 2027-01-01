"""Frames arrive from the server as base64 JPEG; models and plugins want arrays."""

from __future__ import annotations

import base64
from typing import Any

from tailcam_addon.rpc import RpcError


def decode(image_b64: str, purpose: str = "this") -> Any:
    """The JPEG as a BGR array, which is what OpenCV-era code expects."""
    data = base64.b64decode(image_b64)
    try:
        import numpy
    except ImportError as error:
        raise RpcError(
            f"{purpose} needs numpy in the add-on's Python (run: tailcam addon install plugins)"
        ) from error
    try:
        import cv2

        image = cv2.imdecode(numpy.frombuffer(data, dtype=numpy.uint8), cv2.IMREAD_COLOR)
        if image is None:
            raise RpcError("the frame could not be decoded")
        return image
    except ImportError:
        pass
    try:
        import io

        from PIL import Image

        rgb = numpy.asarray(Image.open(io.BytesIO(data)).convert("RGB"))
        return rgb[:, :, ::-1].copy()
    except ImportError as error:
        raise RpcError(
            f"{purpose} needs opencv-python-headless (or Pillow) in the add-on's Python "
            "(run: tailcam addon install plugins)"
        ) from error
