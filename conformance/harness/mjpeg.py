"""Strict parsers for the two binary formats the dashboard consumes.

The MJPEG parser accepts only the exact part framing the Python server emits.
Browsers are more forgiving, but TailCam's own storage node and HomeKit's
ffmpeg read this stream too, so the bytes are part of the contract.
"""

from __future__ import annotations

import struct
import time
from collections.abc import Iterator
from dataclasses import dataclass

BOUNDARY = b"--frame\r\n"
CONTENT_TYPE = "multipart/x-mixed-replace; boundary=frame"


@dataclass
class Part:
    jpeg: bytes
    received_at: float


def jpeg_size(data: bytes) -> tuple[int, int]:
    """(width, height) from a JPEG's start-of-frame marker."""
    assert data[:2] == b"\xff\xd8", "not a JPEG: missing SOI"
    assert data[-2:] == b"\xff\xd9", "not a JPEG: missing EOI"
    offset = 2
    while offset + 4 <= len(data):
        if data[offset] != 0xFF:
            offset += 1
            continue
        marker = data[offset + 1]
        if marker in (0xD8, 0x01) or 0xD0 <= marker <= 0xD7:
            offset += 2
            continue
        (length,) = struct.unpack(">H", data[offset + 2 : offset + 4])
        # SOF0..SOF15 except DHT (C4), JPG (C8) and DAC (CC).
        if 0xC0 <= marker <= 0xCF and marker not in (0xC4, 0xC8, 0xCC):
            height, width = struct.unpack(">HH", data[offset + 5 : offset + 9])
            return width, height
        offset += 2 + length
    raise AssertionError("JPEG has no start-of-frame marker")


def iter_parts(chunks: Iterator[bytes]) -> Iterator[Part]:
    """Parse ``--frame`` parts, asserting the exact header layout."""
    buffer = bytearray()
    source = iter(chunks)

    def fill(minimum: int) -> None:
        while len(buffer) < minimum:
            buffer.extend(next(source))

    def read_line() -> bytes:
        while True:
            index = buffer.find(b"\r\n")
            if index >= 0:
                line = bytes(buffer[:index])
                del buffer[: index + 2]
                return line
            buffer.extend(next(source))

    while True:
        try:
            first = read_line()
        except StopIteration:
            return
        assert first == b"--frame", f"expected boundary line, got {first[:60]!r}"
        assert read_line() == b"Content-Type: image/jpeg", "part Content-Type header changed"
        length_line = read_line()
        assert length_line.startswith(b"Content-Length: "), f"unexpected header {length_line!r}"
        length = int(length_line.split(b": ", 1)[1])
        assert read_line() == b"", "expected a blank line after the part headers"
        try:
            fill(length + 2)
        except StopIteration:
            return
        jpeg = bytes(buffer[:length])
        assert bytes(buffer[length : length + 2]) == b"\r\n", "part body must end with CRLF"
        del buffer[: length + 2]
        yield Part(jpeg=jpeg, received_at=time.monotonic())


def read_parts(
    client, path: str, count: int, *, timeout: float = 20.0, **kwargs
) -> tuple[dict, list[Part]]:
    """Open an MJPEG stream and return (response headers, first ``count`` parts)."""
    parts: list[Part] = []
    deadline = time.monotonic() + timeout
    with client.stream("GET", path, timeout=timeout, **kwargs) as response:
        assert response.status_code == 200, f"{path} -> {response.status_code}"
        headers = dict(response.headers)
        for part in iter_parts(response.iter_raw()):
            parts.append(part)
            if len(parts) >= count:
                break
            assert time.monotonic() < deadline, f"only {len(parts)} parts in {timeout}s"
    return headers, parts
