"""The 2.0 additions: one settings document per camera, real device
controls, and the AI setup view.

None of this exists in 1.10, so these tests run only against a build that
has ``/api/v2`` and are skipped for the Python reference. The contract here
is the one written down in docs/rust-port/V2_API.md.
"""

from __future__ import annotations

import importlib.util
import shlex
import sys
from collections.abc import Callable
from dataclasses import dataclass
from typing import Any

import pytest
from harness import mjpeg
from harness.client import error_detail, identity
from harness.node import REPO, Node, wait_for

pytestmark = pytest.mark.v2


def url(camera: str, suffix: str = "") -> str:
    return f"/api/v2/nodes/local/cameras/{camera}{suffix}"


def settled(document: dict[str, Any]) -> dict[str, Any]:
    """A document without the parts that change from one moment to the next."""
    return {key: value for key, value in document.items() if key != "status"}


def patch(node: Node, camera: str, body: dict[str, Any], expect: int = 200) -> Any:
    return node.client.patch(url(camera), json=body, expect=expect)


def test_every_camera_has_one_document(node: Node, camera: str) -> None:
    listed = node.client.get("/api/v2/cameras", expect=200).json()
    assert [document["id"] for document in listed] == [camera]
    document = node.client.get(url(camera), expect=200).json()
    assert settled(document) == settled(listed[0])
    assert document["api"] == 2
    assert document["node"]["key"] == "local" and document["node"]["host"] == node.name
    assert document["status"]["state"] == "online"
    assert document["capture"]["format"] == "auto"
    assert document["controls"] == {}

    # Every value is concrete, and the ones nobody set say so.
    following = set(document["following_defaults"])
    assert {"stream.fps", "motion.sensitivity", "detection.enabled"} <= following
    assert isinstance(document["motion"]["sensitivity"], int)
    assert isinstance(document["detection"]["confidence"], float)

    # It is the same camera the 1.x routes describe.
    legacy = node.client.get(f"/api/cameras/{camera}").json()
    assert document["name"] == legacy["name"]
    assert document["stream"] == legacy["stream"]
    assert document["orientation"] == legacy["transform"]
    assert (document["capture"]["width"], document["capture"]["height"]) == (
        legacy["width"],
        legacy["height"],
    )


def test_a_patch_changes_only_what_it_names_and_null_resets(node: Node, camera: str) -> None:
    before = node.client.get(url(camera)).json()
    try:
        changed = patch(
            node,
            camera,
            {
                "stream": {"fps": 7},
                "motion": {"sensitivity": 80, "auto_record": False},
                "detection": {"confidence": 0.6, "classes": ["Person", " dog ", ""]},
            },
        ).json()
        assert changed["stream"] == {**before["stream"], "fps": 7}
        assert changed["motion"]["sensitivity"] == 80
        assert changed["motion"]["auto_record"] is False
        assert changed["motion"]["min_area"] == before["motion"]["min_area"]
        assert changed["detection"]["confidence"] == 0.6
        assert changed["detection"]["classes"] == ["person", "dog"]
        assert changed["detection"]["enabled"] == before["detection"]["enabled"]
        for path in ("stream.fps", "motion.sensitivity", "detection.classes"):
            assert path not in changed["following_defaults"]
        assert "stream.quality" in changed["following_defaults"]
        # The 1.x view of the same camera agrees.
        assert node.client.get(f"/api/cameras/{camera}").json()["stream"]["fps"] == 7
    finally:
        restored = patch(
            node,
            camera,
            {
                "stream": {"fps": None},
                "motion": {"sensitivity": None, "auto_record": None},
                "detection": {"confidence": None, "classes": None},
            },
        ).json()
    assert settled(restored) == settled(before)


def test_a_cameras_own_values_outlive_a_change_of_defaults(node: Node, camera: str) -> None:
    defaults = node.client.get("/api/v2/defaults", expect=200).json()
    try:
        patch(node, camera, {"stream": {"quality": 55}})
        node.client.patch("/api/v2/defaults", json={"stream": {"fps": 11, "quality": 90}})
        document = node.client.get(url(camera)).json()
        # fps follows the node; quality was set for this camera.
        assert (document["stream"]["fps"], document["stream"]["quality"]) == (11, 55)
    finally:
        node.client.patch("/api/v2/defaults", json={"stream": defaults["stream"]}, expect=200)
        patch(node, camera, {"stream": {"quality": None}})
    assert node.client.get("/api/v2/defaults").json() == defaults


def test_the_device_says_what_it_offers(node: Node, camera: str) -> None:
    offered = node.client.get(url(camera, "/capabilities"), expect=200).json()
    assert offered["available"] is True and offered["reason"] is None
    sizes = offered["formats"][0]["sizes"]
    assert {"width": 1280, "height": 720, "fps": [30.0, 15.0, 5.0]} in sizes
    controls = {control["name"]: control for control in offered["controls"]}
    brightness = controls["brightness"]
    assert (brightness["type"], brightness["min"], brightness["max"]) == ("integer", -100, 100)
    assert brightness["value"] == brightness["default"] == 0
    assert controls["moving_square"]["type"] == "boolean"


def test_device_controls_are_set_checked_and_reset(node: Node, camera: str) -> None:
    def brightness() -> int:
        offered = node.client.get(url(camera, "/capabilities")).json()
        return next(c["value"] for c in offered["controls"] if c["name"] == "brightness")

    try:
        document = patch(node, camera, {"controls": {"brightness": 40, "moving_square": False}})
        assert document.json()["controls"] == {"brightness": 40, "moving_square": 0}
        assert brightness() == 40

        too_bright = patch(node, camera, {"controls": {"brightness": 500}}, expect=422)
        problem = error_detail(too_bright)[0]
        assert problem["loc"] == ["body", "controls", "brightness"]
        assert "between -100 and 100" in problem["msg"]
        unknown = patch(node, camera, {"controls": {"focus": 1}}, expect=422)
        assert error_detail(unknown)[0]["loc"] == ["body", "controls", "focus"]
        # A refused request changes nothing.
        assert brightness() == 40
    finally:
        cleared = patch(node, camera, {"controls": {"brightness": None, "moving_square": None}})
    assert cleared.json()["controls"] == {}
    assert brightness() == 0


def test_a_new_capture_size_takes_effect(node: Node, camera: str) -> None:
    def delivering(width: int) -> bool:
        capture = node.client.get(url(camera)).json()["capture"]
        return capture["delivering"] is not None and capture["delivering"]["width"] == width

    try:
        document = patch(node, camera, {"capture": {"width": 640, "height": 480}}).json()
        assert (document["capture"]["width"], document["capture"]["height"]) == (640, 480)
        wait_for(lambda: delivering(640), timeout=10, what="the camera to deliver 640x480")
        frame = node.client.get(f"/stream/{camera}/snapshot.jpg").content
        assert mjpeg.jpeg_size(frame) == (640, 480)
    finally:
        patch(node, camera, {"capture": {"width": None, "height": None}})
    capture = node.client.get(url(camera)).json()["capture"]
    assert (capture["width"], capture["height"]) == (1280, 720)
    # Leave the camera as the other tests expect to find it.
    wait_for(lambda: delivering(1280), timeout=10, what="the camera to return to 1280x720")


@pytest.mark.parametrize(
    ("body", "loc", "kind"),
    [
        ({"strem": {"fps": 5}}, ["body", "strem"], "extra_forbidden"),
        ({"stream": {"fps": 500}}, ["body", "stream", "fps"], "less_than_equal"),
        ({"stream": {"speed": 5}}, ["body", "stream", "speed"], "extra_forbidden"),
        ({"orientation": {"rotation": 45}}, ["body", "orientation", "rotation"], "value_error"),
        ({"motion": {"sensitivity": 0}}, ["body", "motion", "sensitivity"], "greater_than_equal"),
        ({"detection": {"confidence": 2}}, ["body", "detection", "confidence"], "less_than_equal"),
        ({"capture": {"format": "h264"}}, ["body", "capture", "format"], "literal_error"),
        ({"name": ""}, ["body", "name"], "string_too_short"),
    ],
)
def test_a_mistyped_patch_is_refused_whole(
    node: Node, camera: str, body: dict, loc: list, kind: str
) -> None:
    before = node.client.get(url(camera)).json()
    problem = error_detail(patch(node, camera, body, expect=422))[0]
    assert (problem["loc"], problem["type"]) == (loc, kind)
    assert settled(node.client.get(url(camera)).json()) == settled(before)


def test_unknown_cameras_and_nodes_are_404(node: Node, camera: str) -> None:
    assert error_detail(node.client.get(url("nope"), expect=404)) == "camera not found"
    assert error_detail(patch(node, "nope", {"name": "x"}, expect=404)) == "camera not found"
    elsewhere = node.client.get(f"/api/v2/nodes/ghost/cameras/{camera}", expect=404)
    assert error_detail(elsewhere) == "unknown node"


def test_reading_is_open_and_changing_needs_the_operator_role(node: Node, camera: str) -> None:
    viewer = identity("someone@example.com", roles=["viewer"])
    assert node.client.get(url(camera), headers=viewer).status_code == 200
    denied = node.client.patch(url(camera), headers=viewer, json={"name": "x"})
    assert denied.status_code == 403 and error_detail(denied) == "operator role required"
    operator = identity("someone@example.com", roles=["operator"])
    name = node.client.get(url(camera)).json()["name"]
    allowed = node.client.patch(url(camera), headers=operator, json={"name": name})
    assert allowed.status_code == 200
    # Node-wide defaults are the admin's.
    refused = node.client.patch("/api/v2/defaults", headers=operator, json={})
    assert refused.status_code == 403


def test_the_ai_view_says_what_runs_and_what_to_do(node: Node, camera: str) -> None:
    view = node.client.get("/api/v2/ai", expect=200).json()
    # The suite runs with detection and Ollama switched off.
    assert view["summary"] == "Nothing is analyzing this node's cameras."
    assert (view["boxes"]["source"], view["labels"]["source"]) == ("none", "none")
    builtin = view["sources"]["builtin"]
    assert builtin["state"] == "off" and "Turn on object detection" in builtin["next_step"]
    ollama = view["sources"]["ollama"]
    assert ollama["state"] == "off" and "ollama.com" in ollama["next_step"]
    assert ollama["provider"] == "ollama"
    assert view["sources"]["model"]["state"] == "none"
    assert view["sources"]["node"]["state"] == "off"
    listed = view["cameras"]
    assert [entry["id"] for entry in listed] == [camera]
    assert listed[0]["boxes"] is False and listed[0]["labels"] is False


def test_the_ai_check_reports_each_stage(node: Node, camera: str) -> None:
    result = node.client.post("/api/v2/ai/check", json={"camera_id": camera}, expect=200).json()
    assert result["ok"] is True and result["frame"]["width"] >= 768
    assert result["boxes"]["ran"] is False and result["boxes"]["found"] == []
    assert result["label"]["ran"] is False and result["label"]["label"] is None
    missing = node.client.post("/api/v2/ai/check", json={"camera_id": "nope"}, expect=404)
    assert error_detail(missing) == "camera not found"
    assert node.client.post("/api/v2/ai/check", json={}, expect=422)


# -- across the fleet ---------------------------------------------------------

DEVICE = "/dev/video0"


@dataclass
class Pair:
    hub: Node
    cam: Node


def _joined(hub: Node, cam: Node) -> None:
    hub.peers, cam.peers = [cam.url], [hub.url]
    for node in (cam, hub):
        node.start()
    cam.camera_id()
    wait_for(
        lambda: any(
            host["host"] == cam.name and host["online"]
            for host in hub.client.get("/api/hosts").json()
        ),
        timeout=45,
        what=f"{hub.name} discovering {cam.name}",
    )


@pytest.fixture(scope="module")
def pair(make_module_node: Callable[..., Node]) -> Pair:
    hub = make_module_node("vhub", preset="hub", start=False)
    cam = make_module_node("vcam", roles=["capture"], synthetic_id=DEVICE, start=False)
    _joined(hub, cam)
    return Pair(hub=hub, cam=cam)


def test_any_node_answers_for_any_camera(pair: Pair) -> None:
    hub, cam = pair.hub.client, pair.cam.client
    (listed,) = hub.get("/api/v2/cameras", expect=200).json()
    assert listed["api"] == 2 and listed["id"] == DEVICE
    assert listed["node"]["key"] == "vcam" and listed["node"]["host"] == "vcam"
    assert listed["href"] == f"/api/v2/nodes/vcam/cameras/{DEVICE}"
    assert hub.get("/api/v2/cameras", params={"scope": "local"}).json() == []
    assert settled(hub.get(listed["href"], expect=200).json()) == settled(listed)

    try:
        changed = hub.patch(listed["href"], json={"motion": {"sensitivity": 33}}, expect=200)
        assert changed.json()["motion"]["sensitivity"] == 33
        assert changed.json()["node"]["key"] == "vcam"
        # It is stored on the node that owns the camera.
        own = cam.get(f"/api/v2/nodes/local/cameras/{DEVICE}").json()
        assert own["motion"]["sensitivity"] == 33 and own["node"]["key"] == "local"

        offered = hub.get(listed["href"] + "/capabilities", expect=200).json()
        assert offered["available"] is True and offered["controls"]
        # What the owner says about a bad value reaches the caller as it is.
        refused = hub.patch(listed["href"], json={"stream": {"fps": 500}}, expect=422)
        assert error_detail(refused)[0]["loc"] == ["body", "stream", "fps"]
        missing = hub.get("/api/v2/nodes/vcam/cameras/nope", expect=404)
        assert error_detail(missing) == "camera not found"
    finally:
        hub.patch(listed["href"], json={"motion": {"sensitivity": None}}, expect=200)
    assert (
        "motion.sensitivity"
        in cam.get(f"/api/v2/nodes/local/cameras/{DEVICE}").json()["following_defaults"]
    )


def test_a_1x_node_is_listed_and_says_why_it_cannot_be_changed(
    make_node: Callable[..., Node], monkeypatch: pytest.MonkeyPatch
) -> None:
    if any(importlib.util.find_spec(name) is None for name in ("fastapi", "cv2")):
        pytest.skip("the Python reference is not installed here")
    reference = [sys.executable, str(REPO / "conformance" / "pyref.py")]
    monkeypatch.setenv("TAILCAM_BIN_OLDCAM", shlex.join(reference))
    hub = make_node("mixhub", preset="hub", start=False)
    old = make_node("oldcam", roles=["capture"], synthetic_id=DEVICE, start=False)
    _joined(hub, old)

    (listed,) = hub.client.get("/api/v2/cameras", expect=200).json()
    assert listed["api"] == 1 and listed["id"] == DEVICE and "href" not in listed
    assert listed["node"]["key"] == "oldcam"
    assert (listed["capture"]["width"], listed["capture"]["height"]) == (1280, 720)
    assert listed["status"]["state"] in ("online", "offline", "degraded")

    refused = hub.client.patch(f"/api/v2/nodes/oldcam/cameras/{DEVICE}", json={"name": "x"})
    assert refused.status_code == 501 and refused.json()["code"] == "peer_v1"
    assert "1." in refused.json()["detail"]
