"""People: enrolling faces and recognising them.

New in 2.0 (``/api/v2/people``, ``/api/v2/faces``, ``/api/v2/recognize``).
Everything about a person lives on the node: a face is a signature and a small
picture in its database, and forgetting a person removes both.

The tests that need the face models and photographs of faces run only where
both are provided, because neither belongs in this repository:

    TAILCAM_FACE_MODELS    a folder holding the two model files a node would
                           download (face_detection_yunet_2023mar.onnx and
                           face_recognition_sface_2021dec.onnx)
    TAILCAM_FACE_PICTURES  a folder holding same-1.jpg and same-2.jpg (one
                           person, two photographs) and other.jpg (someone else)

A node given the model files does not download them: they pass the checksum
it pins. The rest of this file needs neither.
"""

from __future__ import annotations

import io
import json
import os
import shutil
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any

import pytest
from harness import mjpeg
from harness.client import error_detail
from harness.node import Node, wait_for
from harness.standins import Model, Sink
from PIL import Image

pytestmark = pytest.mark.v2

MODELS = os.environ.get("TAILCAM_FACE_MODELS", "")
PICTURES = os.environ.get("TAILCAM_FACE_PICTURES", "")
needs_models = pytest.mark.skipif(
    not (MODELS and PICTURES), reason="TAILCAM_FACE_MODELS and TAILCAM_FACE_PICTURES are not set"
)
JPEG = {"Content-Type": "image/jpeg"}


def picture(name: str) -> bytes:
    return (Path(PICTURES) / name).read_bytes()


def blank() -> bytes:
    """A photograph of nothing: grey, with no face in it."""
    out = io.BytesIO()
    Image.new("RGB", (640, 480), (120, 124, 128)).save(out, format="JPEG")
    return out.getvalue()


def recognising(
    make_node: Callable[..., Node],
    name: str = "faces",
    env: dict[str, str] | None = None,
    **config: Any,
) -> Node:
    """A node with recognition on and the model files already in place."""
    settings = {"watch": {"recognize": True}, **config}
    node = make_node(name, start=False, env=env, config=settings)
    folder = node.data_dir / "models" / "faces"
    folder.mkdir(parents=True, exist_ok=True)
    for file in Path(MODELS).glob("*.onnx"):
        shutil.copy(file, folder / file.name)
    node.start()
    wait_for(
        lambda: node.client.get("/api/v2/people").json()["status"]["state"] == "ready",
        timeout=60,
        what="the face models to load",
    )
    return node


def test_people_are_kept_renamed_and_forgotten(make_node: Callable[..., Node]) -> None:
    node = make_node("names")
    fresh = node.client.get("/api/v2/people", expect=200).json()
    assert fresh["people"] == [] and fresh["unknown"] == 0
    # Off until switched on, and it says so.
    assert fresh["status"]["state"] == "off" and "Switch it on" in fresh["status"]["next_step"]

    ada = node.client.post("/api/v2/people", json={"name": "  Ada  "}, expect=200).json()
    assert ada["name"] == "Ada" and ada["faces"] == 0 and ada["last_face_ts"] is None
    grace = node.client.post("/api/v2/people", json={"name": "grace"}, expect=200).json()
    renamed = node.client.patch(
        f"/api/v2/people/{grace['id']}", json={"name": "Grace"}, expect=200
    ).json()
    assert renamed["name"] == "Grace" and renamed["id"] == grace["id"]
    listed = node.client.get("/api/v2/people", expect=200).json()["people"]
    assert [person["name"] for person in listed] == ["Ada", "Grace"]

    for bad in ({"name": ""}, {"name": "   "}, {"name": "x" * 81}, {}, {"name": "A", "age": 3}):
        assert error_detail(node.client.post("/api/v2/people", json=bad, expect=422)), bad
    node.client.patch("/api/v2/people/999", json={"name": "Nobody"}, expect=404)
    node.client.delete("/api/v2/people/999", expect=404)

    # Whose faces must be said; with nobody enrolled there are none.
    node.client.get("/api/v2/faces", expect=400)
    assert node.client.get("/api/v2/faces", params={"unknown": "true"}, expect=200).json() == []
    faces = node.client.get("/api/v2/faces", params={"person_id": ada["id"]}, expect=200)
    assert faces.json() == []
    node.client.get("/api/v2/faces/999/image", expect=404)
    node.client.post("/api/v2/faces/999/assign", json={"person_id": ada["id"]}, expect=404)
    node.client.delete("/api/v2/faces/999", expect=404)

    # With recognition off, a photo cannot be enrolled, and the reply says why.
    refused = node.client.post(
        f"/api/v2/people/{ada['id']}/faces", content=blank(), headers=JPEG, expect=409
    )
    assert "off" in error_detail(refused)
    asked = node.client.post("/api/v2/recognize", content=blank(), headers=JPEG, expect=200).json()
    assert asked["ready"] is False and asked["faces"] == []
    node.client.post("/api/v2/recognize", content=b"not a picture", headers=JPEG, expect=400)

    assert node.client.delete(f"/api/v2/people/{ada['id']}", expect=200).json()["ok"] is True
    listed = node.client.get("/api/v2/people", expect=200).json()["people"]
    assert [person["name"] for person in listed] == ["Grace"]


@needs_models
def test_a_person_is_enrolled_from_a_photo_and_recognised_in_another(
    make_node: Callable[..., Node],
) -> None:
    node = recognising(make_node)
    status = node.client.get("/api/v2/people", expect=200).json()["status"]
    assert "nobody enrolled" in status["note"]

    person = node.client.post("/api/v2/people", json={"name": "Sam"}, expect=200).json()
    enrolled = node.client.post(
        f"/api/v2/people/{person['id']}/faces",
        content=picture("same-1.jpg"),
        headers=JPEG,
        expect=200,
    ).json()
    assert enrolled["person_id"] == person["id"] and enrolled["source"] == "upload"
    assert enrolled["score"] > 0.7 and enrolled["event_id"] is None
    # The face is kept upright, as a small picture.
    kept = node.client.get(f"/api/v2/faces/{enrolled['id']}/image", expect=200)
    assert kept.headers["content-type"] == "image/jpeg"
    assert mjpeg.jpeg_size(kept.content) == (112, 112)
    listed = node.client.get("/api/v2/people", expect=200).json()
    assert listed["people"][0]["faces"] == 1 and listed["people"][0]["last_face_ts"]
    assert "matched against the people enrolled" in listed["status"]["note"]

    # Another photograph of the same person is recognised as them...
    seen = node.client.post(
        "/api/v2/recognize", content=picture("same-2.jpg"), headers=JPEG, expect=200
    ).json()
    assert seen["ready"] is True and len(seen["faces"]) == 1
    face = seen["faces"][0]
    assert (face["person_id"], face["name"]) == (person["id"], "Sam")
    assert face["similarity"] > 0.5 and face["box"]["w"] > 28
    # ...someone else is not, and is not named after the nearest person.
    other = node.client.post(
        "/api/v2/recognize", content=picture("other.jpg"), headers=JPEG, expect=200
    ).json()
    assert len(other["faces"]) == 1
    assert other["faces"][0]["name"] is None and other["faces"][0]["person_id"] is None
    # A picture with no face in it has none, and cannot be enrolled.
    nobody = node.client.post("/api/v2/recognize", content=blank(), headers=JPEG, expect=200)
    assert nobody.json()["faces"] == []
    refused = node.client.post(
        f"/api/v2/people/{person['id']}/faces", content=blank(), headers=JPEG, expect=422
    )
    assert "No face was found" in error_detail(refused)
    # Trying a photo keeps nothing.
    assert node.client.get("/api/v2/people", expect=200).json()["unknown"] == 0

    # A node that leaves the analysis to this one asks it to keep strangers.
    node.client.post(
        "/api/v2/recognize",
        params={"keep": "true", "camera_id": "porch"},
        content=picture("other.jpg"),
        headers=JPEG,
        expect=200,
    )
    waiting = node.client.get("/api/v2/faces", params={"unknown": "true"}, expect=200).json()
    assert len(waiting) == 1
    assert (waiting[0]["camera_id"], waiting[0]["source"]) == ("porch", "event")
    # Seen again, the same stranger is not kept twice.
    node.client.post(
        "/api/v2/recognize",
        params={"keep": "true", "camera_id": "porch"},
        content=picture("other.jpg"),
        headers=JPEG,
        expect=200,
    )
    assert node.client.get("/api/v2/people", expect=200).json()["unknown"] == 1

    # Someone says who the stranger is: from then on they are recognised.
    alex = node.client.post("/api/v2/people", json={"name": "Alex"}, expect=200).json()
    node.client.post(
        f"/api/v2/faces/{waiting[0]['id']}/assign", json={"person_id": 999}, expect=404
    )
    node.client.post(f"/api/v2/faces/{waiting[0]['id']}/assign", json={}, expect=422)
    named = node.client.post(
        f"/api/v2/faces/{waiting[0]['id']}/assign", json={"person_id": alex["id"]}, expect=200
    ).json()
    assert named["person_id"] == alex["id"]
    again = node.client.post(
        "/api/v2/recognize", content=picture("other.jpg"), headers=JPEG, expect=200
    ).json()
    assert again["faces"][0]["name"] == "Alex" and again["faces"][0]["similarity"] > 0.9

    # It survives a restart, and forgetting a person forgets their faces.
    node.restart()
    wait_for(
        lambda: node.client.get("/api/v2/people").json()["status"]["state"] == "ready",
        timeout=60,
        what="the face models to load",
    )
    still = node.client.post(
        "/api/v2/recognize", content=picture("same-2.jpg"), headers=JPEG, expect=200
    ).json()
    assert still["faces"][0]["name"] == "Sam"
    node.client.delete(f"/api/v2/people/{person['id']}", expect=200)
    node.client.get(f"/api/v2/faces/{enrolled['id']}/image", expect=404)
    forgotten = node.client.post(
        "/api/v2/recognize", content=picture("same-2.jpg"), headers=JPEG, expect=200
    ).json()
    assert forgotten["faces"][0]["name"] is None


@needs_models
def test_a_motion_event_says_who_is_there(make_node: Callable[..., Node], tmp_path: Path) -> None:
    """The test camera is shown photographs; the alert names who is in them."""
    model, sink = Model(), Sink()
    model.answer = '{"label": "person", "confidence": 0.92, "description": "someone"}'
    scene = tmp_path / "scene.jpg"
    shutil.copy(Path(PICTURES) / "same-2.jpg", scene)
    try:
        node = recognising(
            make_node,
            "door",
            env={"TAILCAM_SYNTHETIC_IMAGE": str(scene)},
            ai={"enabled": True, "base_url": model.url, "model": "watcher"},
            motion={"cooldown_seconds": 1.0, "auto_record": False},
            notifications={
                "enabled": True,
                "webhook_url": f"{sink.url}/hook",
                "cooldown_seconds": 0,
            },
            watch={"enabled": True, "recognize": True},
        )
        camera = node.camera_id()
        sam = node.client.post("/api/v2/people", json={"name": "Sam"}, expect=200).json()
        node.client.post(
            f"/api/v2/people/{sam['id']}/faces",
            content=picture("same-1.jpg"),
            headers=JPEG,
            expect=200,
        )

        def one_event() -> dict[str, Any]:
            before = {e["id"] for e in node.client.get("/api/v2/events").json()}
            node.client.patch(f"/api/cameras/{camera}", json={"motion_enabled": True}, expect=200)
            try:
                return wait_for(
                    lambda: next(
                        (
                            e
                            for e in node.client.get("/api/v2/events").json()
                            if e["id"] not in before and e["insight"] and e["insight"]["notified"]
                        ),
                        None,
                    ),
                    timeout=40,
                    what="a motion event to be settled and alerted",
                )
            finally:
                node.client.patch(
                    f"/api/cameras/{camera}", json={"motion_enabled": False}, expect=200
                )

        # Someone enrolled walks in: the event and the alert say who.
        event = one_event()
        (who,) = event["insight"]["people"]
        assert (who["person_id"], who["name"]) == (sam["id"], "Sam")
        assert who["similarity"] > 0.5
        assert (event["label"], event["description"]) == ("person", "Sam — person (92%)")
        hook = json.loads(sink.to("/hook")[-1]["body"])
        assert hook["title"] == f"Sam · {camera}" and hook["event_id"] == event["id"]
        assert node.client.get("/api/v2/people", expect=200).json()["unknown"] == 0

        # Someone nobody knows: an unknown person, whose face waits to be named.
        shutil.copy(Path(PICTURES) / "other.jpg", scene)
        os.utime(scene)
        # The camera looks at its picture again within a second or so.
        time.sleep(2.5)
        event = one_event()
        (who,) = event["insight"]["people"]
        assert who["person_id"] is None and who["face_id"]
        assert event["description"] == "person (92%)"
        hook = json.loads(sink.to("/hook")[-1]["body"])
        assert hook["title"] == f"Unknown person · {camera}"
        (waiting,) = node.client.get("/api/v2/faces", params={"unknown": "true"}).json()
        assert waiting["id"] == who["face_id"] and waiting["event_id"] == event["id"]
        assert waiting["camera_id"] == camera

        # Named, they are recognised the next time.
        alex = node.client.post("/api/v2/people", json={"name": "Alex"}, expect=200).json()
        node.client.post(
            f"/api/v2/faces/{waiting['id']}/assign", json={"person_id": alex["id"]}, expect=200
        )
        event = one_event()
        assert [p["name"] for p in event["insight"]["people"]] == ["Alex"]
        assert json.loads(sink.to("/hook")[-1]["body"])["title"] == f"Alex · {camera}"
    finally:
        model.close()
        sink.close()
