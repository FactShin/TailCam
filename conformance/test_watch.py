"""Smart alerts: motion is looked at properly before it raises an alert.

New in 2.0 (``/api/v2/watch``), and off unless switched on; with it off a node
treats motion as 1.x does, which the rest of the suite holds it to.

With it on, a motion event is shown to the local model over several frames.
What the model confirms raises an alert carrying the picture; what it does not
is logged and, by default, raises none. The event keeps what was concluded,
and the fields 1.x reads are filled the way 1.x would fill them.

The node here has no detector, so the stand-in vision model is what looks.
"""

from __future__ import annotations

import base64
import json
import time
from collections.abc import Callable, Iterator
from typing import Any

import pytest
from harness import mjpeg
from harness.client import error_detail
from harness.node import Node, wait_for
from harness.standins import Model, Sink, picture_in

pytestmark = pytest.mark.v2

PERSON = json.dumps({"label": "person", "confidence": 0.92, "description": "someone at the door"})
NOTHING = json.dumps({"label": "nothing", "confidence": 0.9, "description": "an empty room"})


@pytest.fixture
def model() -> Iterator[Model]:
    model = Model()
    yield model
    model.close()


@pytest.fixture
def sink() -> Iterator[Sink]:
    sink = Sink()
    yield sink
    sink.close()


def watching(make_node: Callable[..., Node], model: Model, sink: Sink, **watch: Any) -> Node:
    return make_node(
        "watch",
        config={
            "ai": {"enabled": True, "base_url": model.url, "model": "watcher"},
            "motion": {"cooldown_seconds": 1.0, "record_tail_seconds": 0.2, "auto_record": False},
            "notifications": {
                "enabled": True,
                "discord_webhook": f"{sink.url}/discord",
                "webhook_url": f"{sink.url}/hook",
                "cooldown_seconds": 0,
            },
            "watch": {"enabled": True, **watch},
        },
    )


def events(node: Node) -> list[dict[str, Any]]:
    return node.client.get("/api/v2/events", expect=200).json()


def one_motion_event(node: Node, camera: str) -> dict[str, Any]:
    """Switch motion on until a new event has been settled, and return it."""
    before = {event["id"] for event in events(node)}
    node.client.patch(f"/api/cameras/{camera}", json={"motion_enabled": True}, expect=200)
    try:
        return wait_for(
            lambda: next(
                (e for e in events(node) if e["id"] not in before and e["insight"]),
                None,
            ),
            timeout=30,
            what="a motion event to be settled",
        )
    finally:
        node.client.patch(f"/api/cameras/{camera}", json={"motion_enabled": False}, expect=200)


def test_confirmed_motion_raises_an_alert_with_the_picture(
    make_node: Callable[..., Node], model: Model, sink: Sink
) -> None:
    model.answer = PERSON
    node = watching(make_node, model, sink)
    camera = node.camera_id()
    event = one_motion_event(node, camera)

    insight = event["insight"]
    assert insight["state"] == "confirmed"
    assert insight["source"] == "ollama"
    assert insight["frames_with"] == 1 and insight["frames_seen"] == 1
    assert insight["objects"] == [
        {"label": "person", "confidence": 0.92, "cx": 0.5, "cy": 0.5, "w": 1.0, "h": 1.0}
    ]
    assert insight["people"] == [] and insight["activity"] == ""
    # The alert goes out a moment after the conclusion is recorded.
    insight = wait_for(
        lambda: next(
            (
                e["insight"]
                for e in events(node)
                if e["id"] == event["id"] and e["insight"]["notified"]
            ),
            None,
        ),
        timeout=10,
        what="the alert to be noted on the event",
    )

    # What 1.x reads is filled as 1.x fills it. The reply is checked against
    # the published schema on its way through the client, like every other.
    plain = node.client.get("/api/events", params={"scope": "local"}, expect=200).json()
    listed = next(item for item in plain if item["id"] == event["id"])
    assert (listed["label"], listed["description"]) == ("person", "person (92%)")
    assert listed["confidence"] == 0.92 and listed["has_thumb"] is True
    # The 2.0 list is the same event with its insight beside it.
    same = ("id", "camera_id", "start_ts", "label", "description", "confidence", "host")
    assert {key: event[key] for key in same} == {key: listed[key] for key in same}
    assert set(event) == set(listed) | {"insight"}

    # One alert to each channel. Discord's carries the picture: the frame
    # itself, not the small thumbnail kept with the event.
    discord = wait_for(lambda: sink.to("/discord"), timeout=20, what="the alert")
    assert len(discord) == 1
    assert discord[0]["headers"]["content-type"].startswith("multipart/form-data")
    # The text part is JSON with everything outside ASCII escaped.
    assert f"Person \\u00b7 {camera}".encode() in discord[0]["body"]
    assert mjpeg.jpeg_size(picture_in(discord[0]["body"])) == (1280, 720)
    hook = json.loads(wait_for(lambda: sink.to("/hook"), timeout=20, what="the webhook")[0]["body"])
    assert hook["kind"] == "motion" and hook["title"] == f"Person · {camera}"
    assert hook["label"] == "person" and hook["event_id"] == event["id"]

    # Insights can be asked for by id, as a dashboard showing a fleet does.
    asked = node.client.get(
        "/api/v2/events/insights", params={"ids": f"{event['id']},999999"}, expect=200
    ).json()
    assert asked == {str(event["id"]): insight}
    node.client.get("/api/v2/events/insights", params={"ids": "1;drop"}, expect=422)
    node.client.get("/api/v2/events/insights", expect=422)


def test_unconfirmed_motion_is_logged_and_raises_no_alert(
    make_node: Callable[..., Node], model: Model, sink: Sink
) -> None:
    model.answer = NOTHING
    node = watching(make_node, model, sink)
    camera = node.camera_id()
    event = one_motion_event(node, camera)

    assert event["insight"]["state"] == "unconfirmed"
    assert event["insight"]["objects"] == [] and event["insight"]["notified"] is False
    # A slow looker is asked at most twice.
    assert 1 <= event["insight"]["frames_seen"] <= 2 and event["insight"]["frames_with"] == 0
    assert (event["label"], event["description"], event["confidence"]) == (
        "nothing",
        "no objects",
        0,
    )
    time.sleep(2)
    assert sink.requests == [], "nothing was confirmed, so nobody is interrupted"

    # The same motion alerts once "only confirmed" is switched off.
    saved = node.client.patch("/api/v2/watch", json={"only_confirmed": False}, expect=200).json()
    assert saved["only_confirmed"] is False
    again = one_motion_event(node, camera)
    assert again["insight"]["state"] == "unconfirmed"
    hook = json.loads(wait_for(lambda: sink.to("/hook"), timeout=20, what="the webhook")[0]["body"])
    assert hook["event_id"] == again["id"] and hook["label"] == "nothing"
    assert wait_for(lambda: events(node)[0]["insight"]["notified"], timeout=10, what="the note")


def test_a_class_that_is_not_watched_does_not_confirm(
    make_node: Callable[..., Node], model: Model, sink: Sink
) -> None:
    model.answer = json.dumps({"label": "animal", "confidence": 0.95, "description": "a cat"})
    node = watching(make_node, model, sink)
    camera = node.camera_id()
    assert one_motion_event(node, camera)["insight"]["state"] == "unconfirmed"
    assert sink.requests == []

    # Watch for animals too, and the same sight is worth an alert.
    node.client.patch("/api/v2/watch", json={"classes": ["Person", " animal "]}, expect=200)
    event = one_motion_event(node, camera)
    assert event["insight"]["state"] == "confirmed" and event["label"] == "animal"
    assert len(wait_for(lambda: sink.to("/hook"), timeout=20, what="the webhook")) == 1


def test_with_nothing_to_look_with_every_event_still_alerts(
    make_node: Callable[..., Node], sink: Sink
) -> None:
    """Smart alerts on a node with no model must not swallow alerts."""
    node = make_node(
        "blind",
        config={
            "motion": {"cooldown_seconds": 1.0, "auto_record": False},
            "notifications": {
                "enabled": True,
                "webhook_url": f"{sink.url}/hook",
                "cooldown_seconds": 0,
            },
            "watch": {"enabled": True},
        },
    )
    status = node.client.get("/api/v2/watch", expect=200).json()["status"]
    assert status["looks_with"] == "" and status["ready"] is False
    assert "detector" in status["next_step"]

    event = one_motion_event(node, node.camera_id())
    assert event["insight"]["state"] == "unjudged" and event["label"] is None
    hook = json.loads(wait_for(lambda: sink.to("/hook"), timeout=20, what="the webhook")[0]["body"])
    assert hook["title"].startswith("Motion · ") and hook["event_id"] == event["id"]


def test_settings_are_read_changed_and_checked(
    make_node: Callable[..., Node], model: Model
) -> None:
    node = make_node(
        "rules", config={"ai": {"enabled": True, "base_url": model.url, "model": "watcher"}}
    )
    # Never switched on: the settings file has no section for it.
    assert "watch" not in node.read_config()
    fresh = node.client.get("/api/v2/watch", expect=200).json()
    status = fresh.pop("status")
    assert fresh == {
        "enabled": False,
        "classes": ["person"],
        "frames_required": 2,
        "window_seconds": 2.0,
        "min_confidence": 0.5,
        "only_confirmed": True,
        "recognize": False,
        "match_threshold": 0.363,
        "keep_unknown_days": 7,
        "describe": False,
        "follow_up": True,
        "push": {"server": "", "topic": "", "token_set": False, "link_base": ""},
    }
    assert status["ready"] is False and "off" in status["note"]

    saved = node.client.patch(
        "/api/v2/watch",
        json={
            "enabled": True,
            "classes": ["Person", "dog", "person", " "],
            "frames_required": 3,
            "window_seconds": 4,
            "push": {
                "server": "https://push.example/",
                "topic": "house_alerts-1",
                "token": "tk_secret",
                "link_base": "https://cam.example.ts.net/",
            },
        },
        expect=200,
    ).json()
    assert saved["enabled"] is True and saved["classes"] == ["person", "dog"]
    assert (saved["frames_required"], saved["window_seconds"]) == (3, 4.0)
    # The token is kept and never shown.
    assert saved["push"] == {
        "server": "https://push.example",
        "topic": "house_alerts-1",
        "token_set": True,
        "link_base": "https://cam.example.ts.net",
    }
    assert "tk_secret" not in json.dumps(saved)
    assert saved["status"]["looks_with"] == "ollama" and saved["status"]["ready"] is True
    assert "vision model" in saved["status"]["note"] and saved["status"]["next_step"] == ""

    # It is in the settings file now, and survives a restart.
    written = node.read_config()["watch"]
    assert written["enabled"] is True and written["push"]["token"] == "tk_secret"
    node.restart()
    again = node.client.get("/api/v2/watch", expect=200).json()
    assert again["classes"] == ["person", "dog"] and again["push"]["token_set"] is True

    # What is left out stays; an empty token clears it.
    cleared = node.client.patch("/api/v2/watch", json={"push": {"token": ""}}, expect=200).json()
    assert cleared["push"]["token_set"] is False and cleared["push"]["topic"] == "house_alerts-1"

    for bad in (
        {"frames_required": 0},
        {"frames_required": 9},
        {"window_seconds": 0},
        {"min_confidence": 1.5},
        {"classes": "person"},
        {"push": {"topic": "has spaces"}},
        {"push": {"server": "ftp://push.example"}},
        {"speed": "fast"},
    ):
        refused = node.client.patch("/api/v2/watch", json=bad, expect=422)
        assert error_detail(refused), bad
    assert node.client.get("/api/v2/watch", expect=200).json()["frames_required"] == 3


def test_with_smart_alerts_off_events_have_no_insight(
    make_node: Callable[..., Node], model: Model, sink: Sink
) -> None:
    model.answer = PERSON
    node = make_node(
        "plain",
        config={
            "ai": {"enabled": True, "base_url": model.url, "model": "watcher"},
            "motion": {"cooldown_seconds": 1.0, "auto_record": False},
            "notifications": {
                "enabled": True,
                "webhook_url": f"{sink.url}/hook",
                "cooldown_seconds": 0,
            },
        },
    )
    camera = node.camera_id()
    node.client.patch(f"/api/cameras/{camera}", json={"motion_enabled": True}, expect=200)
    labelled = wait_for(
        lambda: next((e for e in events(node) if e["label"]), None), timeout=30, what="a label"
    )
    node.client.patch(f"/api/cameras/{camera}", json={"motion_enabled": False}, expect=200)
    # 1.x's own behaviour: the first frame is labelled, and the alert goes out.
    assert labelled["insight"] is None
    assert (labelled["label"], labelled["description"]) == ("person", "someone at the door")
    assert len(wait_for(lambda: sink.to("/hook"), timeout=20, what="the webhook")) == 1


def test_the_phone_push_carries_the_picture_and_a_link(
    make_node: Callable[..., Node], model: Model, sink: Sink
) -> None:
    """The built-in push publishes to an ntfy topic: here, to a stand-in server."""
    model.answer = PERSON
    node = make_node(
        "push",
        config={
            "ai": {"enabled": True, "base_url": model.url, "model": "watcher"},
            "motion": {"cooldown_seconds": 1.0, "auto_record": False},
            "notifications": {"enabled": True, "cooldown_seconds": 0},
            "watch": {"enabled": True},
        },
    )
    # No channel is set up yet.
    assert node.client.get("/api/notifications", expect=200).json()["channels"] == []
    node.client.patch(
        "/api/v2/watch",
        json={
            "push": {
                "server": sink.url,
                "topic": "house-alerts",
                "token": "tk_secret",
                "link_base": "https://cam.example.ts.net",
            }
        },
        expect=200,
    )
    assert node.client.get("/api/notifications", expect=200).json()["channels"] == ["push"]

    camera = node.camera_id()
    event = one_motion_event(node, camera)
    (push,) = wait_for(lambda: sink.to("/house-alerts"), timeout=20, what="the push")
    # The picture is the body, which is how ntfy takes an attachment.
    assert push["method"] == "PUT"
    assert mjpeg.jpeg_size(push["body"]) == (1280, 720)
    headers = push["headers"]
    assert headers["filename"] == "alert.jpg"
    assert headers["title"] == f"Person · {camera}"
    assert headers["message"] == "person (92%)"
    assert headers["priority"] == "high"
    assert headers["click"] == "https://cam.example.ts.net/events"
    assert headers["authorization"] == "Bearer tk_secret"
    assert event["insight"]["state"] == "confirmed"

    # The test button reaches the phone too: words only, ordinary priority.
    tested = node.client.post("/api/notifications/test", expect=200).json()
    assert tested == {"ok": True, "detail": "Test sent to push"}
    test_push = sink.to("/house-alerts")[-1]
    assert test_push["method"] == "POST" and test_push["body"]
    assert test_push["headers"]["priority"] == "default"
    assert "click" not in test_push["headers"]


def test_the_best_frame_is_kept_whole_as_evidence(
    make_node: Callable[..., Node], model: Model, sink: Sink
) -> None:
    model.answer = PERSON
    node = watching(make_node, model, sink)
    camera = node.camera_id()
    event = one_motion_event(node, camera)
    assert event["insight"]["has_evidence"] is True

    evidence = node.client.get(f"/api/v2/events/{event['id']}/evidence", expect=200)
    assert evidence.headers["content-type"] == "image/jpeg"
    assert mjpeg.jpeg_size(evidence.content) == (1280, 720)
    # The picture the alert carried is the one that was kept.
    discord = wait_for(lambda: sink.to("/discord"), timeout=20, what="the alert")
    assert picture_in(discord[0]["body"]) == evidence.content
    # The thumbnail 1.x serves is still the small one.
    thumbnail = node.client.get(f"/events/{event['id']}/thumbnail", expect=200)
    assert mjpeg.jpeg_size(thumbnail.content) == (320, 180)
    # A plain file of this node's, beside its media.
    kept = [p.name for p in (node.data_dir / "media" / "evidence").iterdir()]
    assert len(kept) == 1 and kept[0].endswith(f"_{event['id']}.jpg")

    node.client.get("/api/v2/events/999999/evidence", expect=404)
    # Motion nothing was seen in still has its best guess of a frame kept.
    model.answer = NOTHING
    quiet = one_motion_event(node, camera)
    assert quiet["insight"]["state"] == "unconfirmed" and quiet["insight"]["has_evidence"] is True


def test_evidence_lands_on_the_node_the_storage_policy_names(
    make_node: Callable[..., Node], model: Model, sink: Sink
) -> None:
    """A camera node that thinks for itself and stores nothing: the picture
    and its thumbnail are placed on the storage node by the policy."""
    model.answer = PERSON
    lens = make_node(
        "lens",
        roles=["capture", "analysis"],
        start=False,
        config={
            "ai": {"enabled": True, "base_url": model.url, "model": "watcher"},
            "motion": {"cooldown_seconds": 1.0, "auto_record": False},
            "notifications": {
                "enabled": True,
                "webhook_url": f"{sink.url}/hook",
                "cooldown_seconds": 0,
            },
            "watch": {"enabled": True},
        },
    )
    store = make_node("store", roles=["storage"], start=False)
    lens.peers, store.peers = [store.url], [lens.url]
    store.start()
    lens.start()
    camera = lens.camera_id()
    root = store.root / "artifacts"
    root.mkdir(parents=True, exist_ok=True)
    store.client.post("/api/v1/storage/locations", json={"path": str(root)}, expect=200)
    store_id = store.system()["node_id"]
    wait_for(
        lambda: [
            item
            for item in lens.client.get("/api/v1/storage/destinations").json()["items"]
            if item["node_id"] == store_id and item["online"] and item["supported"]
        ],
        timeout=45,
        what="the camera node to see the storage node as a destination",
    )
    current = lens.client.get("/api/v1/storage/policy", expect=200).json()["policy"]
    policy = {**current, "default_destination": {"node_id": store_id, "location_id": None}}
    lens.client.patch(
        "/api/v1/storage/policy",
        json={"policy": policy, "expected_revision": current["revision"]},
        expect=200,
    )

    event = one_motion_event(lens, camera)
    assert event["insight"]["state"] == "confirmed" and event["insight"]["has_evidence"] is True
    # Nothing is kept on the camera node.
    media = lens.data_dir / "media"
    assert not [p for p in media.rglob("*") if p.is_file()] if media.exists() else True

    held = wait_for(
        lambda: (lambda items: items if len(items) == 2 else None)(
            store.client.get(
                "/api/v1/artifacts", params={"kind": "analysis_evidence"}, expect=200
            ).json()["items"]
        ),
        timeout=30,
        what="the evidence to reach the storage node",
    )
    whole = next(item for item in held if item["metadata"].get("role") == "evidence")
    assert whole["metadata"]["event_id"] == event["id"]
    assert whole["owner_node_id"] == store_id
    assert whole["origin_node_id"] == lens.system()["node_id"]
    # The camera node's own address relays the picture from where it is held.
    relayed = lens.client.get(f"/api/v2/events/{event['id']}/evidence", expect=200)
    assert mjpeg.jpeg_size(relayed.content) == (1280, 720)
    assert len(relayed.content) == whole["size_bytes"]
    assert len(wait_for(lambda: sink.to("/hook"), timeout=20, what="the webhook")) == 1


ACTIVITY = json.dumps({"activity": "Walking down the hallway towards the door.", "confidence": 0.8})


def person_then_story(body: dict[str, Any]) -> str:
    """The stand-in model: a label when asked for one, a sentence when asked for that."""
    return ACTIVITY if '"activity"' in body["prompt"] else PERSON


def test_the_vision_model_says_what_is_happening(
    make_node: Callable[..., Node], model: Model, sink: Sink
) -> None:
    model.answers = person_then_story
    node = watching(make_node, model, sink, describe=True)
    camera = node.camera_id()
    event = one_motion_event(node, camera)
    told = wait_for(
        lambda: next(
            (e for e in events(node) if e["id"] == event["id"] and e["insight"]["activity"]), None
        ),
        timeout=30,
        what="the sentence",
    )
    # Tidied: one line, no full stop. It becomes the description 1.x reads.
    assert told["insight"]["activity"] == "Walking down the hallway towards the door"
    assert told["description"] == "Walking down the hallway towards the door"
    assert told["label"] == "person" and told["confidence"] == 0.92

    # The alert went out before the model was asked; the sentence follows it.
    hooks = wait_for(
        lambda: (lambda sent: sent if len(sent) == 2 else None)(sink.to("/hook")),
        timeout=20,
        what="the alert and its follow-up",
    )
    first, second = (json.loads(hook["body"]) for hook in hooks)
    assert first["body"] == "person (92%)" and "follow_up" not in first
    assert second["title"] == first["title"] == f"Person · {camera}"
    assert second["body"] == second["activity"] == "Walking down the hallway towards the door"
    assert second["follow_up"] is True and second["event_id"] == event["id"]
    # The picture went with the first alert only.
    assert len(sink.to("/discord")) == 2
    assert b"\xff\xd8" in sink.to("/discord")[0]["body"]
    assert b"\xff\xd8" not in sink.to("/discord")[1]["body"]

    # What the model was shown: four frames as one picture, and a question
    # that forbids saying who anyone is.
    asked = next(body for body in model.asked if '"activity"' in body["prompt"])
    assert "4 frames" in asked["prompt"] and "Do not say who the person is" in asked["prompt"]
    (sheet,) = asked["images"]
    assert mjpeg.jpeg_size(base64.b64decode(sheet)) == (2 * 640 + 6, 2 * 360 + 6)

    # Asked again, from the event's picture, with whatever the model says now.
    model.answers = lambda body: json.dumps({"activity": "looking through a drawer"})
    again = node.client.post(f"/api/v2/events/{event['id']}/describe", expect=200).json()
    assert again == {
        "activity": "looking through a drawer",
        "description": "looking through a drawer",
    }
    assert events(node)[0]["insight"]["activity"] == "looking through a drawer"
    single = model.asked[-1]
    assert single["prompt"].startswith("This picture is a frame from a security camera.")
    # A model that does not answer the question is said to have failed.
    model.answers = lambda body: "the weather is nice"
    node.client.post(f"/api/v2/events/{event['id']}/describe", expect=502)
    node.client.post("/api/v2/events/999999/describe", expect=404)


def test_the_sentence_is_kept_without_a_second_alert_when_follow_up_is_off(
    make_node: Callable[..., Node], model: Model, sink: Sink
) -> None:
    model.answers = person_then_story
    node = watching(make_node, model, sink, describe=True, follow_up=False)
    event = one_motion_event(node, node.camera_id())
    wait_for(
        lambda: next(
            (e for e in events(node) if e["id"] == event["id"] and e["insight"]["activity"]), None
        ),
        timeout=30,
        what="the sentence",
    )
    time.sleep(1)
    assert len(sink.to("/hook")) == 1


def test_a_camera_can_have_smart_alerts_of_its_own(
    make_node: Callable[..., Node], model: Model, sink: Sink
) -> None:
    """Each camera follows the node, or has a switch and a watch list of its own."""
    model.answer = PERSON
    node = watching(make_node, model, sink, enabled=False)
    camera = node.camera_id()
    url = f"/api/v2/nodes/local/cameras/{camera}"
    status = lambda: node.client.get("/api/v2/watch", expect=200).json()["status"]  # noqa: E731

    def unjudged_event() -> dict[str, Any]:
        """Motion until a new event has its label, the way 1.x gives one."""
        before = {event["id"] for event in events(node)}
        node.client.patch(f"/api/cameras/{camera}", json={"motion_enabled": True}, expect=200)
        try:
            labelled = wait_for(
                lambda: next(
                    (e for e in events(node) if e["id"] not in before and e["label"]), None
                ),
                timeout=30,
                what="a motion event to be labelled",
            )
        finally:
            node.client.patch(f"/api/cameras/{camera}", json={"motion_enabled": False}, expect=200)
        # Time for a conclusion to be recorded, were one being reached.
        time.sleep(1)
        return next(e for e in events(node) if e["id"] == labelled["id"])

    # Nothing of its own yet: it follows the node, and says so.
    document = node.client.get(url, expect=200).json()
    assert document["watch"] == {"enabled": False, "classes": ["person"]}
    assert {"watch.enabled", "watch.classes"} <= set(document["following_defaults"])

    # Off for the node, on for this camera: its motion is confirmed.
    changed = node.client.patch(url, json={"watch": {"enabled": True}}, expect=200).json()
    assert changed["watch"] == {"enabled": True, "classes": ["person"]}
    assert "watch.enabled" not in changed["following_defaults"]
    assert "watch.classes" in changed["following_defaults"]
    assert "on for 1 camera" in status()["note"]
    assert one_motion_event(node, camera)["insight"]["state"] == "confirmed"

    # Its own list of what is worth an alert, tidied. A person is not on it.
    changed = node.client.patch(
        url, json={"watch": {"classes": [" Dog ", "dog", ""]}}, expect=200
    ).json()
    assert changed["watch"]["classes"] == ["dog"]
    assert "watch.classes" not in changed["following_defaults"]
    assert one_motion_event(node, camera)["insight"]["state"] == "unconfirmed"
    # The node's own list is untouched.
    assert node.client.get("/api/v2/watch").json()["classes"] == ["person"]

    # Null hands a setting back to the node. It is off there, so the next
    # event is labelled from its first frame and nothing is concluded.
    reset = node.client.patch(
        url, json={"watch": {"enabled": None, "classes": None}}, expect=200
    ).json()
    assert reset["watch"] == {"enabled": False, "classes": ["person"]}
    assert {"watch.enabled", "watch.classes"} <= set(reset["following_defaults"])
    assert status()["note"].startswith("Smart alerts are off. ")
    assert unjudged_event()["insight"] is None

    # The other way round: on for the node, off for this camera.
    node.client.patch("/api/v2/watch", json={"enabled": True}, expect=200)
    node.client.patch(url, json={"watch": {"enabled": False}}, expect=200)
    assert "1 camera switched off individually" in status()["note"]
    assert unjudged_event()["insight"] is None
    node.client.patch(url, json={"watch": {"enabled": None}}, expect=200)
    assert one_motion_event(node, camera)["insight"]["state"] == "confirmed"

    # What is stored survives a restart, and nothing else is accepted.
    node.client.patch(url, json={"watch": {"enabled": False, "classes": ["car"]}}, expect=200)
    node.restart()
    assert node.client.get(url, expect=200).json()["watch"] == {
        "enabled": False,
        "classes": ["car"],
    }
    for bad in ({"enabled": "maybe"}, {"classes": "person"}, {"frames_required": 3}):
        assert error_detail(node.client.patch(url, json={"watch": bad}, expect=422)), bad
