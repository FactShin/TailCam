"""Talks to TailCam, the owner's camera system, over its own web API.

Cameras on other computers are reached through the one TailCam we talk to: it
gives each camera a proxy_prefix and passes the request on.
"""

from __future__ import annotations

import asyncio
import difflib
import re
import time
import unicodedata
from collections.abc import AsyncGenerator, Awaitable
from dataclasses import dataclass
from datetime import datetime
from typing import Any, TypeVar
from urllib.parse import quote

import httpx2

T = TypeVar("T")


class TailCamError(Exception):
    """Something the owner or the model should be told, in plain words."""


class TailCamRefused(TailCamError):
    """TailCam answered, and the answer was no. Nothing was done."""


@dataclass(frozen=True)
class Camera:
    id: str
    name: str
    host: str
    prefix: str
    status: str
    recording: bool
    problem: str

    @property
    def online(self) -> bool:
        return self.status == "online"

    def path(self, before: str, after: str) -> str:
        """Camera ids can hold slashes (/dev/video0); TailCam's routes expect them bare."""
        return f"{self.prefix}{before}{quote(self.id, safe='/')}{after}"


@dataclass(frozen=True)
class Event:
    camera: str
    start: datetime
    seconds: float | None
    label: str
    description: str


@dataclass(frozen=True)
class Picture:
    camera: Camera
    jpeg: bytes
    taken: datetime


_COUNT = "one two three four five six seven eight nine ten".split()
_ORDER = "first second third fourth fifth sixth seventh eighth ninth tenth".split()
_DIGITS = {word: str(number) for words in (_COUNT, _ORDER) for number, word in enumerate(words, 1)}


def _said(name: str) -> str:
    """A name the way it sounds, so that "C920 number one", "the first C920" and "c 920 1" are alike."""
    text = re.sub(r"(\d)(st|nd|rd|th)\b", r"\1", unicodedata.normalize("NFKC", name).lower())
    # Marks are the vowels in Hindi, for example. Those of an emoji say nothing.
    text = "".join(c if c.isalnum() or unicodedata.category(c) in ("Mn", "Mc") else " " for c in text)
    text = re.sub(r"[\ufe00-\ufe0f]", "", text)
    words = []
    for word in re.findall(r"\d+|[^\d\s]+", text):
        if word.isdecimal():
            word = "".join(str(unicodedata.decimal(digit)) for digit in word).lstrip("0") or "0"
        if word not in ("the", "number", "no", "nr"):
            words.append(_DIGITS.get(word, word))
    return " ".join(words)


def _bare(said: str) -> str:
    """Without the word "camera", which says nothing: "the garage camera" is not at all like "Camera 1"."""
    words = [word for word in said.split() if word not in ("camera", "cam", "webcam", "kamera")]
    return said if all(word.isdecimal() for word in words) else " ".join(words)


def _numbers(said: str) -> set[str]:
    return {word for word in said.split() if word.isdecimal()}


def _nearest(key: str, cameras: list[Camera]) -> list[Camera]:
    """The cameras whose names come closest to what was said: several if it fits them equally well.
    A number has to be right, because "number 1" is no slip of the tongue for "number 2"."""
    matcher = difflib.SequenceMatcher()
    matcher.set_seq2(" ".join(word for word in key.split() if not word.isdecimal()))
    scores = []
    for camera in cameras:
        name = _bare(_said(camera.name))
        matcher.set_seq1(" ".join(word for word in name.split() if not word.isdecimal()))
        scores.append(matcher.ratio() if _numbers(key) <= _numbers(name) else 0)
    best = max(scores)
    return [camera for camera, score in zip(cameras, scores, strict=True) if score == best >= 0.6]


def _inside(key: str, said: list[tuple[Camera, str]]) -> list[Camera]:
    """The camera whose whole name is part of what was said, and the longest such name."""
    found = [(camera, name) for camera, name in said if name and f" {name} " in f" {key} "]
    found = [(camera, name) for camera, name in found if _numbers(name) == _numbers(key) and _bare(name) != "camera"]
    longest = max((len(name) for _, name in found), default=0)
    return [camera for camera, name in found if len(name) == longest]


def _names(rows: list[dict[str, Any]]) -> list[str]:
    """A different name for each camera, so that saying one always picks one."""
    places = [(str(row.get("name") or row["id"]), str(row.get("host") or "")) for row in rows]
    names = []
    for (name, host), row in zip(places, rows, strict=True):
        # TailCam names a camera after its model, so two webcams of one kind start out with the same name.
        alike = sorted(str(r["id"]) for r, place in zip(rows, places, strict=True) if place == (name, host))
        number = f" number {alike.index(str(row['id'])) + 1}" if len(alike) > 1 else ""
        elsewhere = host and any(name == other and host != where for other, where in places)
        names.append(name + number + (f" on {host}" if elsewhere else ""))
    return names


class TailCam:
    def __init__(self, url: str, *, timeout: float = 6.0) -> None:
        self.url = url.rstrip("/")
        waits = httpx2.Timeout(timeout, connect=3.0)
        try:
            # trust_env off: a system proxy must never sit between us and the owner's own network.
            self._http = httpx2.AsyncClient(base_url=self.url, timeout=waits, trust_env=False, follow_redirects=False)
            at = self._http.base_url
            good = at.scheme in ("http", "https") and bool(at.host) and (at.port or 0) < 65536
        except (httpx2.InvalidURL, ValueError):
            good = False
        if not good:
            raise TailCamError(f"{url} isn't an address TailCam can have.")

    async def close(self) -> None:
        await self._http.aclose()

    async def cameras(self) -> list[Camera]:
        rows = await self._json("GET", "/api/cameras")
        if not isinstance(rows, list) or not all(isinstance(row, dict) and "id" in row for row in rows):
            raise TailCamError(f"Something answers at {self.url}, but it isn't TailCam.")
        names = _names(rows)
        return [
            Camera(
                id=str(row["id"]),
                name=name,
                host=str(row.get("host") or ""),
                prefix=str(row.get("proxy_prefix") or ""),
                status=str(row.get("status") or "offline"),
                recording=bool(row.get("recording")),
                problem=str(row.get("last_error") or ""),
            )
            for name, row in zip(names, rows, strict=True)
        ]

    async def find(self, wanted: str) -> Camera:
        """The camera the owner means, from a name said out loud."""
        cameras = await self.cameras()
        if not cameras:
            raise TailCamError("TailCam is running but has no cameras.")
        plain, key = wanted.strip().lower(), _said(wanted)
        names = ", ".join(camera.name for camera in cameras)
        near = [camera for camera in cameras if plain in (camera.name.lower(), camera.id.lower())]
        if not near and not key:  # nothing but signs, such as an emoji
            near = [camera for camera in cameras if plain and plain in camera.name.lower()]
        elif not near:
            said = [(camera, _said(camera.name)) for camera in cameras]
            bare = [(camera, _bare(name)) for camera, name in said]
            for looking_for, among in ((key, said), (_bare(key), bare)):
                near = near or [camera for camera, name in among if name == looking_for]
                near = near or [c for c, name in among if looking_for in name and _numbers(key) <= _numbers(name)]
            near = near or _inside(key, said) or _nearest(_bare(key), cameras)
        if len(near) == 1:
            return near[0]
        if len(near) > 1:
            raise TailCamError(f"More than one camera fits '{wanted}': {', '.join(c.name for c in near)}. Which one?")
        raise TailCamError(f"There is no camera called '{wanted}'. The cameras are: {names}.")

    async def look(self, camera: Camera, *, timeout: float = 9.0) -> Picture:
        """A picture taken now.

        TailCam stops decoding a camera nobody has watched for a few seconds. The
        first frame of its stream is then the last picture it had, however old,
        and before TailCam 1.10.1 its snapshots were too. The second frame of the
        stream is new with every version, so that is the one to use.
        """
        if not camera.online:
            raise TailCamError(f"{camera.name} is offline. {camera.problem}".strip())
        frames = self._frames(camera)

        async def second_frame() -> bytes:
            await frames.__anext__()
            return await frames.__anext__()

        try:
            jpeg = await _within(timeout, second_frame())
        except (asyncio.TimeoutError, StopAsyncIteration):
            raise TailCamError(f"{camera.name} is on but isn't sending new pictures right now.") from None
        finally:
            await frames.aclose()
        return Picture(camera, jpeg, datetime.now().astimezone())

    async def _frames(self, camera: Camera) -> AsyncGenerator[bytes, None]:
        path = camera.path("/stream/", ".mjpg")
        try:
            async with self._http.stream("GET", path, params={"fps": 10, "w": 1280, "q": 85}) as reply:
                if reply.status_code != 200:
                    await reply.aread()
                    raise TailCamError(f"TailCam could not open {camera.name}: {_detail(reply)}")
                buffer = b""
                async for chunk in reply.aiter_bytes():
                    buffer += chunk
                    while True:
                        head, gap, rest = buffer.partition(b"\r\n\r\n")
                        length = _content_length(head) if gap else None
                        if length is None or len(rest) < length:
                            if len(buffer) > 20_000_000:
                                raise TailCamError(f"{camera.name} sent something that isn't a picture.")
                            break
                        buffer = rest[length:]
                        yield rest[:length]
        except httpx2.HTTPError as exc:
            raise self._unreachable(exc) from exc

    async def events(self, *, hours: float, camera: Camera | None = None, limit: int = 15) -> list[Event]:
        params: dict[str, Any] = {"limit": 100}
        if camera is not None:
            params["camera_id"] = camera.id
        rows, cameras = await asyncio.gather(self._json("GET", "/api/events", params=params), self.cameras())
        names = {(item.host, item.id): item.name for item in cameras}
        since = time.time() - hours * 3600
        events = []
        for row in rows if isinstance(rows, list) else []:
            start = float(row.get("start_ts") or 0)
            end = row.get("end_ts")
            host = str(row.get("host") or "")
            if start < since or (camera is not None and host != camera.host):
                continue
            events.append(
                Event(
                    camera=names.get((host, str(row.get("camera_id"))), str(row.get("camera_id"))),
                    start=datetime.fromtimestamp(start).astimezone(),
                    seconds=round(end - start, 1) if end else None,
                    label=str(row.get("label") or "movement"),
                    description=str(row.get("description") or ""),
                )
            )
        return events[:limit]

    async def start_recording(self, camera: Camera) -> None:
        await self._json("POST", camera.path("/api/cameras/", "/recording/start"))

    async def stop_recording(self, camera: Camera) -> bool:
        """True if a recording was stopped, False if nothing was recording."""
        path = camera.path("/api/cameras/", "/recording/stop")
        try:
            reply = await self._http.post(path)
        except httpx2.HTTPError as exc:
            raise self._unreachable(exc) from exc
        if reply.status_code == 409:
            return False
        if reply.status_code != 200:
            raise TailCamError(f"TailCam would not stop {camera.name}: {_detail(reply)}")
        return True

    async def _json(self, method: str, path: str, **kwargs: Any) -> Any:
        try:
            reply = await self._http.request(method, path, **kwargs)
        except httpx2.HTTPError as exc:
            raise self._unreachable(exc) from exc
        if reply.status_code >= 300:
            kind = TailCamRefused if reply.status_code < 500 else TailCamError
            raise kind(f"TailCam said no: {_detail(reply)}.")
        try:
            return reply.json()
        except ValueError as exc:
            raise TailCamError(f"Something answers at {self.url}, but it isn't TailCam.") from exc

    def _unreachable(self, exc: httpx2.HTTPError) -> TailCamError:
        if isinstance(exc, httpx2.ConnectError | httpx2.ConnectTimeout):
            return TailCamError(f"TailCam isn't answering at {self.url}. Is it running?")
        return TailCamError(f"TailCam at {self.url} took too long or dropped the line.")


async def _within(seconds: float, work: Awaitable[T]) -> T:
    return await asyncio.wait_for(work, seconds)


def _content_length(head: bytes) -> int | None:
    for line in head.split(b"\r\n"):
        name, _, value = line.partition(b":")
        if name.strip().lower() == b"content-length" and value.strip().isdigit():
            return int(value)
    return None


def _detail(reply: httpx2.Response) -> str:
    try:
        detail = reply.json().get("detail")
    except (ValueError, AttributeError):
        detail = None
    return str(detail) if detail else f"error {reply.status_code}"
