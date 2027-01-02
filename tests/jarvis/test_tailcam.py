"""The TailCam client, against a stand-in and, when there is one, a real TailCam."""

from __future__ import annotations

import asyncio
import io
import os
import time
from collections.abc import AsyncIterator

import numpy as np
import pytest
from PIL import Image

from tailcam.jarvis.memory import Memory, open_db
from tailcam.jarvis.recorder import Recorder
from tailcam.jarvis.tailcam import TailCam, TailCamError
from tailcam.jarvis.tools import ToolBox, ToolError

from .conftest import FakeTailCam, until
from .fake_openai import serving

pytestmark = pytest.mark.anyio

REAL = os.environ.get("JARVIS_TEST_TAILCAM", "")


@pytest.fixture
async def fake() -> AsyncIterator[tuple[FakeTailCam, TailCam]]:
    server = FakeTailCam()
    async with serving(server.app, timeout_graceful_shutdown=1) as url:
        client = TailCam(url, timeout=1)
        yield server, client
        await client.close()


async def test_finding_a_camera_by_its_spoken_name(fake: tuple[FakeTailCam, TailCam]) -> None:
    server, client = fake
    assert (await client.find("front door")).id == "/dev/video0"
    assert (await client.find("the garage".removeprefix("the "))).prefix == "/proxy/shed"
    assert (await client.find("front")).name == "Front Door"
    assert (await client.find("Frunt Door")).name == "Front Door"
    with pytest.raises(TailCamError, match="no camera called 'cellar'. The cameras are: Front Door, Garage, Attic"):
        await client.find("cellar")
    server.cameras.append(server._camera("9", "Garage", "office", ""))
    with pytest.raises(TailCamError, match="More than one camera fits 'garage': Garage on shed, Garage on office"):
        await client.find("garage")
    assert (await client.find("garage on office")).id == "9"


async def test_two_webcams_of_the_same_model(fake: tuple[FakeTailCam, TailCam]) -> None:
    """TailCam names them after the model. Every name that is offered has to pick exactly one."""
    server, client = fake
    server.cameras = [
        server._camera("/dev/video2", "C920", "office", ""),
        server._camera("/dev/video0", "C920", "office", ""),
        server._camera("0", "C920", "shed", "/proxy/shed"),
    ]
    names = {camera.name: camera.id for camera in await client.cameras()}
    assert names == {
        "C920 number 1 on office": "/dev/video0",
        "C920 number 2 on office": "/dev/video2",
        "C920 on shed": "0",
    }
    assert [(await client.find(name)).id for name in names] == list(names.values())


@pytest.mark.parametrize(
    "said, camera",
    [
        ("C920 number one", "a"),
        ("C920 number two", "b"),
        ("the third C920", "c"),
        ("c 920 number 2", "b"),
        ("C920 no. 3", "c"),
        ("C920 #1", "a"),
        ("C920 1", "a"),
        ("my webcam C920 two", "b"),
        ("C920 number 4", ""),
        ("C920", ""),
        ("C290", ""),
        ("second floor", "d"),
        ("floor two", "d"),
        ("2nd flor", "d"),
        ("3rd floor", ""),
        ("Back-Door", "e"),
    ],
)
async def test_a_number_said_out_loud(fake: tuple[FakeTailCam, TailCam], said: str, camera: str) -> None:
    """The wrong one of two alike would be recorded without anybody noticing, so it asks when in doubt."""
    server, client = fake
    server.cameras = [server._camera(name, "C920", "office", "") for name in "cab"]
    server.cameras += [server._camera("d", "Floor 2", "office", ""), server._camera("e", "back door", "office", "")]
    if camera:
        assert (await client.find(said)).id == camera
    else:
        with pytest.raises(TailCamError, match="Which one|no camera called"):
            await client.find(said)


@pytest.mark.parametrize(
    "names, said, name",
    [
        (["Camera1", "Camera2"], "camera 1", "Camera1"),
        (["Camera1", "Camera2"], "camera two", "Camera2"),
        (["Cam 1", "Cam 2"], "cam1", "Cam 1"),
        (["Cam 01", "Cam 02"], "cam two", "Cam 02"),
        (["Cam 1", "Cam 10"], "camra", ""),
        (["Cam 1", "Cam 10"], "cam one", "Cam 1"),
        (["USB2.0 HD UVC WebCam", "Door"], "USB 2.0 HD UVC WebCam", "USB2.0 HD UVC WebCam"),
        (["Tapo C200", "Wyze v3"], "tapo c 200", "Tapo C200"),
        (["Tapo C200", "Wyze v3"], "wyze v three", "Wyze v3"),
        (["Number One", "The Yard"], "number one", "Number One"),
        (["Number One", "The Yard"], "the yard", "The Yard"),
        (["\U0001f436 cam", "\U0001f431 cam"], "\U0001f436", "\U0001f436 cam"),
        (["Küche", "Flur"], "kuche", "Küche"),
        # Grandmother's and grandfather's room in Hindi, where only the vowel signs differ.
        (["\u0926\u093e\u0926\u093e \u0915\u093e \u0915\u092e\u0930\u093e", "x"], "\u0926\u093e\u0926\u0940", ""),
        (
            ["\u0926\u093e\u0926\u093e", "\u0926\u093e\u0926\u0940"],
            "\u0926\u093e\u0926\u0940",
            "\u0926\u093e\u0926\u0940",
        ),
        (["كاميرا ٢", "x"], "كاميرا 2", "كاميرا ٢"),
    ],
)
async def test_all_kinds_of_names(fake: tuple[FakeTailCam, TailCam], names: list[str], said: str, name: str) -> None:
    server, client = fake
    server.cameras = [server._camera(str(number), each, "office", "") for number, each in enumerate(names)]
    if name:
        assert (await client.find(said)).name == name
    else:
        with pytest.raises(TailCamError, match="Which one|no camera called"):
            await client.find(said)


@pytest.mark.parametrize("default", ["Camera 1", "Camera1", "USB2.0 Camera", "Webcam", "Camera"])
async def test_the_word_camera_says_nothing(fake: tuple[FakeTailCam, TailCam], default: str) -> None:
    """Most people say it, and TailCam calls a camera "Camera 1" until its owner gives it a name."""
    server, client = fake
    own = ["Shed", "Hall 1", "Gate No 2", "Garage", "Front Door", "Front Door 2", "Side Camera", "Porch Cam"]
    server.cameras = [server._camera(name, name, "office", "") for name in [default, *own]]
    for name in own:
        place = name.lower().removesuffix(" camera").removesuffix(" cam")
        for said in (f"the {place} camera", f"{place} cam", f"camera {place}", f"{place} kamera"):
            assert (await client.find(said)).name == name, said
    assert (await client.find(default)).name == default


async def test_signs_of_an_emoji(fake: tuple[FakeTailCam, TailCam]) -> None:
    server, client = fake
    names = ["\u2764\ufe0f Baby", "\u2600\ufe0f Garden", "Hall"]
    server.cameras = [server._camera(name, name, "office", "") for name in names]
    assert (await client.find("\u2764\ufe0f")).name == names[0]
    with pytest.raises(TailCamError, match="no camera called"):
        await client.find("\u26c4\ufe0f")


async def test_the_other_of_two_is_unplugged(fake: tuple[FakeTailCam, TailCam]) -> None:
    server, client = fake
    server.cameras = [server._camera("a", "HD Pro Webcam C920", "office", "")]
    with pytest.raises(TailCamError, match="no camera called 'HD Pro Webcam C920 number 2'"):
        await client.find("HD Pro Webcam C920 number 2")


@pytest.mark.parametrize(
    "url", ["http://192.168.1.5:port", "http://192.168.1.5:80888", "http://[::1", "ftp://den:21", "http://", "den"]
)
def test_what_is_no_address(url: str) -> None:
    with pytest.raises(TailCamError, match="isn't an address"):
        TailCam(url)


async def test_the_old_first_frame_is_thrown_away(fake: tuple[FakeTailCam, TailCam]) -> None:
    server, client = fake
    for name in ("Front Door", "Garage"):
        assert (await client.look(await client.find(name))).jpeg == b"\xff\xd8new\xff\xd9"
    assert "GET /stream//dev/video0.mjpg" in server.requests
    assert "GET /proxy/shed/stream/0.mjpg" in server.requests


async def test_a_frozen_camera_is_not_passed_off_as_live(fake: tuple[FakeTailCam, TailCam]) -> None:
    server, client = fake
    server.frames = server.frames[:1]
    with pytest.raises(TailCamError, match="isn't sending new pictures"):
        await client.look(await client.find("Garage"), timeout=0.5)


async def test_answers_when_tailcam_is_off_or_stuck(fake: tuple[FakeTailCam, TailCam]) -> None:
    server, client = fake
    server.hang = True
    started = time.monotonic()
    with pytest.raises(TailCamError, match="took too long"):
        await client.cameras()
    server.hang = False
    off = TailCam("http://127.0.0.1:9")
    with pytest.raises(TailCamError, match="isn't answering at http://127.0.0.1:9. Is it running"):
        await off.cameras()
    assert time.monotonic() - started < 5
    await off.close()


async def test_events(fake: tuple[FakeTailCam, TailCam]) -> None:
    server, client = fake
    now = time.time()
    row = {"id": 1, "camera_id": "0", "host": "shed", "label": "person", "description": "At the door", "end_ts": now}
    server.events = [{**row, "start_ts": now - 30}, {**row, "id": 2, "start_ts": now - 9 * 3600, "end_ts": None}]
    (event,) = await client.events(hours=2)
    assert (event.camera, event.label, event.seconds) == ("Garage", "person", 30)
    assert len(await client.events(hours=24, camera=await client.find("garage"))) == 2
    assert await client.events(hours=24, camera=await client.find("front door")) == []


# Recordings


async def test_a_recording_stops_by_itself(fake: tuple[FakeTailCam, TailCam], tmp_path) -> None:
    server, client = fake
    db = open_db(tmp_path / "a.db")
    recorder = Recorder(db, lambda: client, retry_seconds=0.1)
    await recorder.start(await client.find("Garage"), 0.5 / 60)
    assert server.recording == {"Garage"}
    with pytest.raises(TailCamError, match="already recording"):
        await recorder.start(await client.find("Garage"), 5)
    server.hang = True  # TailCam is stuck when the time comes, and has to be asked again
    await asyncio.sleep(1)
    server.hang = False
    await until(lambda: not server.recording)
    await until(lambda: not recorder._booked())


async def test_a_recording_stops_after_a_mistake_in_the_settings(fake: tuple[FakeTailCam, TailCam], tmp_path) -> None:
    server, client = fake
    mistakes = [ValueError("port"), TypeError("host"), TailCamError("address")]

    def tailcam() -> TailCam:
        if looking and mistakes:
            raise mistakes.pop()
        return client

    looking = False
    recorder = Recorder(open_db(tmp_path / "a.db"), tailcam, look_seconds=0.1)
    await recorder.start(await client.find("Garage"), 0.8 / 60)
    looking = True
    await until(lambda: not server.recording)
    assert not mistakes


async def test_what_the_owner_records_next_is_left_alone(fake: tuple[FakeTailCam, TailCam], tmp_path) -> None:
    server, client = fake
    recorder = Recorder(open_db(tmp_path / "a.db"), lambda: client, look_seconds=0.1)
    await recorder.start(await client.find("Garage"), 1.5 / 60)
    await asyncio.sleep(0.4)
    server.recording.clear()  # stopped in TailCam
    await until(lambda: not recorder._booked())
    server.recording.add("Garage")
    await asyncio.sleep(1.5)
    assert server.recording == {"Garage"}


async def test_the_stop_survives_a_restart(fake: tuple[FakeTailCam, TailCam], tmp_path) -> None:
    server, client = fake
    first = Recorder(open_db(tmp_path / "a.db"), lambda: client)
    await first.start(await client.find("front door"), 0.6 / 60)
    first._timers.popitem()[1].cancel()  # the hub is gone without a goodbye
    second = Recorder(open_db(tmp_path / "a.db"), lambda: client)
    second.resume()
    assert server.recording == {"Front Door"}
    await until(lambda: not server.recording)


async def test_closing_the_hub_stops_its_recordings(fake: tuple[FakeTailCam, TailCam], tmp_path) -> None:
    server, client = fake
    recorder = Recorder(open_db(tmp_path / "a.db"), lambda: client)
    server.recording.add("Garage")  # someone else's, not to be touched
    await recorder.start(await client.find("front door"), 5)
    await recorder.stop_all()
    assert server.recording == {"Garage"}


# Tools


async def test_the_tools(fake: tuple[FakeTailCam, TailCam], tmp_path) -> None:
    server, client = fake
    db = open_db(tmp_path / "a.db")
    recorder = Recorder(db, lambda: client)
    tools = ToolBox(lambda: client, recorder, Memory(db))
    assert [tool["name"] for tool in tools.definitions] == [
        "list_cameras",
        "look_at_camera",
        "recent_events",
        "start_recording",
        "stop_recording",
        "remember",
        "recall",
        "forget",
    ]
    assert "No movement" in str(await tools.run("recent_events", '{"camera": null, "hours": 24}'))
    said = await tools.run("start_recording", '{"camera": "garage", "minutes": 500}')
    assert said == "Garage is recording now and will stop by itself in 30 minutes."
    assert "has stopped" in str(await tools.run("stop_recording", '{"camera": "garage"}'))
    assert await tools.run("stop_recording", '{"camera": "garage"}') == "Garage was not recording."

    assert "no saved notes" in str(await tools.run("recall", '{"query": "keys"}'))
    await tools.run("remember", '{"text": "The spare key is under the blue pot"}')
    await tools.run("remember", '{"text": "Parked on level 3, bay 41"}')
    found = str(await tools.run("recall", '{"query": "where are my spare keys"}'))
    assert "blue pot" in found and "level 3" not in found
    assert "level 3" in str(await tools.run("recall", '{"query": "parking"}'))
    assert "The newest notes are" in str(await tools.run("recall", '{"query": "umbrella"}'))
    assert await tools.run("forget", '{"id": 1}') == "Deleted the note: The spare key is under the blue pot"
    with pytest.raises(ToolError, match="no note with that id"):
        await tools.run("forget", '{"id": 1}')
    for bad in ("", "[1]", "{", '{"camera": 7}'):
        with pytest.raises(ToolError):
            await tools.run("look_at_camera", bad)


# The real thing


def _phase(jpeg: bytes) -> float:
    """Where TailCam's test pattern is in its cycle, in frames. The blue ramp slides
    4 pixels a frame, so the darkest-to-brightest jump gives the frame number mod 320."""
    image = np.asarray(Image.open(io.BytesIO(jpeg)).convert("RGB")).astype(int)
    blue = np.median(image[:, :, 2], axis=0)
    width = len(blue)
    jump = int(np.argmin(np.diff(blue)))  # the ramp falls from 255 to 0 here
    return ((width - 1 - jump) % width) * 320 / width


@pytest.mark.skipif(not REAL, reason="set JARVIS_TEST_TAILCAM to a TailCam running its synthetic camera")
async def test_a_real_picture_is_fresh_after_the_camera_was_idle() -> None:
    client = TailCam(REAL)
    camera = (await client.cameras())[0]
    await client.look(camera)
    await asyncio.sleep(20)  # nobody watches, so TailCam stops decoding

    looked = await client.look(camera)
    live = await client.look(camera)  # the camera is awake now, so this one is certainly live
    fresh = _apart(_phase(looked.jpeg), _phase(live.jpeg))
    await client.close()
    print(f"\nafter 20 s idle: look() was {fresh:.0f} frames from live (of at most 160)")
    assert fresh < 30  # under a second at 30 frames a second, including the time to fetch both


def _apart(one: float, other: float) -> float:
    gap = abs(one - other) % 320
    return min(gap, 320 - gap)


@pytest.mark.skipif(not REAL, reason="set JARVIS_TEST_TAILCAM to a TailCam running its synthetic camera")
async def test_a_real_recording(tmp_path) -> None:
    client = TailCam(REAL)
    recorder = Recorder(open_db(tmp_path / "a.db"), lambda: client)
    camera = (await client.cameras())[0]
    await recorder.start(camera, 2 / 60)
    assert (await client.cameras())[0].recording
    await until(lambda: not recorder._booked(), 10)
    assert not (await client.cameras())[0].recording
    await client.close()
