"""Datasets, samples, the model registry, training runs and active learning.

None of the optional packages (torch, ultralytics, transformers,
label_studio_sdk) is installed in the reference environment, so everything
here is what a node does *without* them: all the bookkeeping works, and each
thing that needs a package says which one.
Source: src/tailcam/training/, src/tailcam/activelearning/,
web/routes_api.py:818-1144, web/routes_active.py.
"""

from __future__ import annotations

from collections.abc import Callable

import pytest
from harness import mjpeg
from harness.client import error_detail
from harness.node import Node, wait_for

NO_ENGINE = "Training engine not installed (pip install 'tailcam[training]')."
NO_SDK = "the Label Studio SDK is not installed — pip install 'tailcam[activelearning]'"
BAD_LABEL = "Value error, Class labels must be safe names of at most 64 characters"
BOX = {"label": "person", "cx": 0.5, "cy": 0.5, "w": 0.25, "h": 0.5}


@pytest.fixture(scope="module")
def node(make_module_node: Callable[..., Node]) -> Node:
    return make_module_node("training")


def dataset(node: Node, name: str, task: str = "detection") -> int:
    return node.client.post("/api/datasets", json={"name": name, "task": task}, expect=200).json()[
        "id"
    ]


def collect_one(node: Node, into: int) -> dict:
    """Run continuous collection until `into` has a sample, then switch it off."""
    client = node.client
    body = {"active_dataset_id": into, "enabled": True, "auto_label": False}
    started = client.post("/api/training/collection", json=body, expect=200).json()
    assert started["collecting"] is True and started["collect_enabled"] is True
    samples = wait_for(
        lambda: client.get(f"/api/datasets/{into}/samples", expect=200).json(),
        timeout=30,
        what="a collected sample",
    )
    stopped = client.post("/api/training/collection", json={"enabled": False}, expect=200).json()
    assert stopped["collecting"] is False and stopped["collected_session"] >= 1
    return samples[-1]


def test_collection_adds_camera_frames_to_the_active_dataset(node: Node, camera: str) -> None:
    client = node.client
    target = dataset(node, "  Collected  ", "classification")
    assert client.get(f"/api/datasets/{target}", expect=200).json()["name"] == "Collected"
    # The interval has a floor: a camera is never sampled faster than this.
    floor = client.post("/api/training/collection", json={"interval_seconds": 0.1}, expect=200)
    assert floor.json()["collect_interval_seconds"] == 2.0

    sample = collect_one(node, target)
    assert (sample["source"], sample["camera_id"], sample["host"]) == ("collect", camera, node.name)
    assert (sample["label"], sample["has_thumb"], sample["annotation_count"]) == (None, True, 0)
    image = client.get(f"/datasets/sample/{sample['id']}/image", expect=200)
    assert image.headers["content-type"] == "image/jpeg"
    assert mjpeg.jpeg_size(image.content)
    thumb = client.get(f"/datasets/sample/{sample['id']}/thumbnail", expect=200).content
    assert mjpeg.jpeg_size(thumb)[0] == 240

    # On disk: frames and thumbnails side by side, named after the camera.
    frames = sorted((node.data_dir / "training" / "datasets" / str(target) / "frames").iterdir())
    thumbs = node.data_dir / "training" / "datasets" / str(target) / "thumbs"
    assert frames and all((thumbs / frame.name).is_file() for frame in frames)

    assert client.delete(f"/api/datasets/{target}", expect=200).json() == {
        "ok": True,
        "detail": "deleted",
    }
    assert not (node.data_dir / "training" / "datasets" / str(target)).exists()
    assert error_detail(client.get(f"/datasets/sample/{sample['id']}/image", expect=404)) == (
        "sample not found"
    )


def test_labels_must_be_safe_folder_names(node: Node) -> None:
    client = node.client
    target = dataset(node, "Labels", "classification")
    sample = collect_one(node, target)["id"]
    for label in ("person", "ok name", "x" * 64, "com0", "é"):
        relabelled = client.patch(f"/api/samples/{sample}", json={"label": label}, expect=200)
        assert relabelled.json()["label"] == label, label
    for label in (
        "../etc",
        "a/b",
        "CON",
        "con.txt",
        " lead",
        "dot.",
        "..",
        "x" * 65,
        "a\tb",
        "a:b",
    ):
        refused = client.patch(f"/api/samples/{sample}", json={"label": label}, expect=422)
        (problem,) = error_detail(refused)
        assert (problem["loc"], problem["msg"]) == (["body", "label"], BAD_LABEL), label
    counted = client.get(f"/api/datasets/{target}", expect=200).json()
    assert counted["label_counts"]["é"] == 1
    assert counted["sample_count"] == sum(counted["label_counts"].values())

    def labelled(label: str) -> list[int]:
        url = f"/api/datasets/{target}/samples"
        return [s["id"] for s in client.get(url, params={"label": label}, expect=200).json()]

    assert labelled("é") == [sample]
    assert sample not in labelled("__unlabeled__")
    # No label clears it; a missing sample is a 404, after the label is checked.
    assert client.patch(f"/api/samples/{sample}", json={}, expect=200).json()["label"] is None
    assert error_detail(client.patch("/api/samples/99999", json={"label": "x"}, expect=404)) == (
        "sample not found"
    )
    assert client.patch("/api/samples/99999", json={"label": "../x"}, expect=422)
    assert client.delete(f"/api/datasets/{target}", expect=200)


def test_boxes_are_validated_and_replaced_as_a_set(node: Node) -> None:
    client = node.client
    target = dataset(node, "Boxes")
    sample = collect_one(node, target)["id"]
    url = f"/api/samples/{sample}/annotations"
    saved = client.put(
        url, json={"boxes": [BOX, {**BOX, "label": "  dog  "}, {**BOX, "label": "   "}]}, expect=200
    ).json()
    # Labels are trimmed, and a box with a blank one is dropped.
    assert [box["label"] for box in saved["boxes"]] == ["person", "dog"]
    counted = client.get(f"/api/datasets/{target}", expect=200).json()
    assert counted["annotated_count"] == 1
    assert counted["box_label_counts"] == {"dog": 1, "person": 1}
    listed = client.get(f"/api/datasets/{target}/samples", expect=200).json()
    assert [s["annotation_count"] for s in listed if s["id"] == sample] == [2]

    def problem(boxes: object) -> dict:
        return error_detail(client.put(url, json={"boxes": boxes}, expect=422))[0]

    assert problem([{**BOX, "w": 0}])["loc"] == ["body", "boxes", 0, "w"]
    assert problem([{**BOX, "label": ""}])["type"] == "string_too_short"
    assert problem([{**BOX, "label": "y" * 65}])["type"] == "string_too_long"
    assert problem([BOX] * 201)["type"] == "too_long"
    assert problem("no")["type"] == "list_type"
    assert problem([5])["loc"] == ["body", "boxes", 0]
    assert len(client.put(url, json={"boxes": [BOX] * 200}, expect=200).json()["boxes"]) == 200
    # Sending no boxes clears them.
    assert client.put(url, json={}, expect=200).json() == {"sample_id": sample, "boxes": []}
    assert error_detail(client.put("/api/samples/99999/annotations", json={}, expect=404)) == (
        "sample not found"
    )
    assert client.delete(f"/api/samples/{sample}", expect=200).json()["ok"] is True
    assert error_detail(client.delete(f"/api/samples/{sample}", expect=404)) == "sample not found"
    assert client.delete(f"/api/datasets/{target}", expect=200)


def test_a_model_file_is_registered_chosen_and_removed(node: Node) -> None:
    client = node.client
    weights = node.root / "mine.pt"
    weights.write_bytes(b"not really weights")
    unnamed = client.post("/api/models", json={"name": "  ", "path": str(weights)}, expect=200)
    assert (unnamed.json()["name"], unnamed.json()["task"]) == ("mine", "classification")
    body = {"name": " Mine ", "path": str(weights), "task": "detection"}
    model = client.post("/api/models", json=body, expect=200).json()
    assert (model["name"], model["kind"], model["task"]) == ("Mine", "byo", "detection")
    assert (model["active"], model["has_artifact"], model["classes"]) == (False, True, [])
    bad = client.post("/api/models", json={**body, "task": "segmentation"}, expect=422)
    assert error_detail(bad)[0]["loc"] == ["body", "task"]

    # A detection model can label frames; the other kind is not offered.
    offered = {b["id"]: b for b in client.get("/api/active-learning/backends", expect=200).json()}
    assert offered[f"model:{model['id']}"]["detail"] == "ready"
    assert f"model:{unnamed.json()['id']}" not in offered

    chosen = client.post(f"/api/models/{model['id']}/activate", expect=200).json()
    assert chosen["active"] is True
    assert client.get("/api/training", expect=200).json()["active_model_id"] == model["id"]
    # Without the engine the weights cannot be loaded, and the pipeline says so.
    pipeline = client.get("/api/ai", expect=200).json()["pipeline"]
    assert pipeline["mode"] != "local"
    assert pipeline["error"] == "model failed to load (is the training engine installed?)"

    # Deleting the chosen model deselects it. The user's file is not touched.
    for registered in (model, unnamed.json()):
        assert client.delete(f"/api/models/{registered['id']}", expect=200).json()["ok"] is True
    assert client.get("/api/training", expect=200).json()["active_model_id"] == 0
    assert weights.is_file()
    assert [m["kind"] for m in client.get("/api/models", expect=200).json()] == ["base"]


def test_active_learning_settings_are_normalised(node: Node) -> None:
    client = node.client
    url = "/api/active-learning/settings"
    body = {
        "label_studio_url": " http://ls.example:8080// ",
        "label_studio_token": "  tok  ",
        "project_id": 7,
        "project_name": " Mine ",
        "interval_seconds": 0.2,
        "max_review_per_session": -4,
        "dataset_id": -2,
    }
    saved = client.post(url, json=body, expect=200).json()
    assert saved["label_studio_url"] == "http://ls.example:8080"
    assert (saved["token_set"], saved["project_id"], saved["project_name"]) == (True, 7, "Mine")
    assert (saved["interval_seconds"], saved["max_review_per_session"]) == (1.0, 0)
    assert saved["dataset_id"] == 0
    # Another server has other projects, and a blank name is no name.
    moved = client.post(
        url, json={"label_studio_url": "http://localhost:8080", "project_name": "  "}, expect=200
    ).json()
    assert (moved["project_id"], moved["project_name"]) == (0, "Mine")
    assert error_detail(client.post(url, json={"finetune_model": "bogus"}, expect=400)) == (
        "unknown fine-tune model"
    )
    out_of_range = client.post(url, json={"confidence_threshold": 1.5}, expect=422)
    assert error_detail(out_of_range)[0]["loc"] == ["body", "confidence_threshold"]

    tested = client.post("/api/active-learning/labelstudio/test", expect=200).json()
    assert (tested["sdk_installed"], tested["configured"], tested["connected"]) == (
        False,
        True,
        False,
    )
    assert tested["error"] == "SDK not installed — pip install 'tailcam[activelearning]'"
    projects = client.get("/api/active-learning/labelstudio/projects", expect=503)
    assert error_detail(projects) == NO_SDK


def test_a_session_says_what_is_in_its_way(node: Node) -> None:
    client = node.client
    url = "/api/active-learning/settings"
    client.post(url, json={"label_studio_token": "tok", "source": "cameras"}, expect=200)

    def refusal(expect: int, **settings: str) -> str:
        client.post(url, json=settings, expect=200)
        return error_detail(client.post("/api/active-learning/start", expect=expect))

    assert refusal(400, labeling_model="bogus") == "unknown labeling model 'bogus'"
    assert refusal(400, labeling_model="florence2") == (
        "labeling model Florence-2 is not available: install torch, transformers, timm, einops "
        "— pip install 'tailcam[florence2]'"
    )
    assert refusal(400, labeling_model="qwen2.5-vl").startswith(
        "labeling model Qwen2.5-VL is not available: install torch, transformers, qwen-vl-utils"
    )
    assert refusal(400, labeling_model="ollama").endswith(
        "is not available: enable AI analysis and start Ollama first"
    )
    assert refusal(400, labeling_model="model:99999") == (
        "labeling model model #99999 is not available: model no longer exists"
    )
    assert refusal(400, labeling_model="builtin", source="dataset:99999") == (
        "source dataset #99999 not found"
    )
    assert refusal(400, source="dataset:abc") == "bad dataset source 'dataset:abc'"
    # The built-in detector could label the cameras; Label Studio is what is missing.
    assert refusal(503, source="cameras") == NO_SDK
    stopped = client.post("/api/active-learning/stop", expect=200).json()
    assert (stopped["running"], stopped["frames_processed"]) == (False, 0)
    # Getting that far made the dataset the session would have written to.
    made = [
        d
        for d in client.get("/api/datasets", expect=200).json()
        if d["id"] == stopped["dataset_id"]
    ]
    assert [(d["name"], d["task"]) for d in made] == [("Active learning", "detection")]
    client.post(url, json={"label_studio_token": "", "dataset_id": 0}, expect=200)
    assert client.delete(f"/api/datasets/{made[0]['id']}", expect=200)


def test_a_fine_tune_without_an_engine_is_a_run_that_says_so(node: Node) -> None:
    client = node.client
    url = "/api/active-learning/settings"
    train = "/api/active-learning/train"
    target = dataset(node, "To train")

    def refusal(expect: int, **settings: str) -> str:
        client.post(url, json=settings, expect=200)
        return error_detail(client.post(train, json={}, expect=expect))

    client.post(url, json={"dataset_id": 0}, expect=200)
    nothing_yet = "no active-learning dataset yet — run a session first"
    assert refusal(400, source="cameras", finetune_model="yolo") == nothing_yet
    assert refusal(400, source="dataset:99999") == nothing_yet
    assert refusal(409, source=f"dataset:{target}", finetune_model="florence2") == (
        "Florence-2 fine-tuning unavailable: install torch, transformers, timm, einops "
        "— pip install 'tailcam[florence2]'"
    )
    assert refusal(409, finetune_model="qwen2.5-vl").startswith(
        "Qwen2.5-VL (Unsloth) fine-tuning unavailable: "
    )
    assert error_detail(client.post(train, json={"epochs": 0}, expect=422))[0]["loc"] == [
        "body",
        "epochs",
    ]

    # YOLO has no engine either, but that is found out by the run itself.
    client.post(url, json={"finetune_model": "yolo"}, expect=200)
    queued = client.post(train, json={"epochs": 4}, expect=200).json()
    assert (queued["status"], queued["dataset_id"], queued["epochs"]) == ("queued", target, 4)
    assert queued["base_model"] == "yolo11n.pt"  # the detection base, for a detection dataset
    run = wait_for(
        lambda: [
            r
            for r in client.get("/api/training/runs", expect=200).json()
            if r["id"] == queued["id"] and r["status"] == "error"
        ],
        timeout=20,
        what="the run to fail",
    )[0]
    assert (run["log"], run["epoch"], run["model_id"]) == (NO_ENGINE, 0, None)
    assert run["started_ts"] is None and run["ended_ts"] is not None
    assert client.get(f"/api/training/runs/{run['id']}", expect=200).json() == run
    # A finished run cannot be stopped, by either door.
    assert client.post(f"/api/training/runs/{run['id']}/stop", expect=200).json() == run
    gone = client.post(f"/api/active-learning/runs/{run['id']}/stop", expect=404)
    assert error_detail(gone) == "run not found or already finished"
    assert error_detail(client.post("/api/training/runs/99999/stop", expect=404)) == (
        "run not found"
    )
    # No model came of it.
    assert [m["kind"] for m in client.get("/api/models", expect=200).json()] == ["base"]
    client.post(url, json={"source": "cameras"}, expect=200)
    assert client.delete(f"/api/datasets/{target}", expect=200)


def assert_role_disabled(response, role: str) -> None:
    assert response.status_code == 503, response.text
    assert (response.json()["code"], response.json()["role"]) == ("role_disabled", role)


def test_reads_answer_everywhere_and_work_needs_its_role(make_node) -> None:
    # Analysis without training: models can be registered and chosen, and
    # nothing else here can be done.
    node = make_node("analysis-only", roles=["analysis"])
    client = node.client
    summary = client.get("/api/training", expect=200).json()
    assert (summary["engine_available"], summary["device"]) == (False, "disabled")
    assert client.get("/api/models", expect=200).json() == []  # no base model is seeded
    assert client.get("/api/datasets", expect=200).json() == []
    assert client.get("/api/active-learning", expect=200).json()["platform"] == {
        "device": "disabled",
        "cuda": False,
        "mps": False,
    }
    assert client.get("/api/active-learning/backends", expect=200).json() == []
    assert client.get("/api/active-learning/finetune-backends", expect=200).json() == []
    assert client.get("/api/datasets/1/samples", expect=200).json() == []

    def refused(method: str, path: str, **kwargs: object):
        return client.request(method, path, validate=False, **kwargs)

    for method, path, body in (
        ("POST", "/api/datasets", {"name": "x"}),
        ("DELETE", "/api/datasets/1", None),
        ("POST", "/api/datasets/1/import-events", None),
        ("PATCH", "/api/samples/1", {"label": "a"}),
        ("DELETE", "/api/samples/1", None),
        ("PUT", "/api/samples/1/annotations", {"boxes": []}),
        ("POST", "/api/training/collection", {}),
        ("DELETE", "/api/models/1", None),
        ("POST", "/api/training/runs", {"dataset_id": 1}),
        ("POST", "/api/active-learning/start", None),
        ("POST", "/api/active-learning/labelstudio/test", None),
        ("GET", "/api/active-learning/labelstudio/projects", None),
        ("POST", "/api/active-learning/sync", None),
        ("POST", "/api/active-learning/train", {}),
    ):
        kwargs = {} if body is None else {"json": body}
        assert_role_disabled(refused(method, path, **kwargs), "training")
    # The request is checked before the role is.
    assert client.post("/api/datasets", json={}, expect=422)
    assert client.patch("/api/samples/1", json={"label": "../a"}, expect=422)
    # What analysis may do.
    missing = client.post("/api/models", json={"name": "x", "path": "/nope/model.pt"}, expect=400)
    assert error_detail(missing) == "model file not found at that path"
    assert client.post("/api/models/deactivate", expect=200).json() == {
        "ok": True,
        "detail": "using default analyzer",
    }
    # Settings, stopping and reading are never refused.
    assert client.post("/api/active-learning/settings", json={}, expect=200)
    assert client.post("/api/active-learning/stop", expect=200).json()["running"] is False
    assert error_detail(client.get("/api/samples/1/annotations", expect=404)) == "sample not found"


def test_training_alone_cannot_register_or_choose_models(make_node) -> None:
    node = make_node("training-only", roles=["training"])
    client = node.client
    assert [m["kind"] for m in client.get("/api/models", expect=200).json()] == ["base"]
    assert client.get("/api/training", expect=200).json()["device"] == "none"
    targets = client.get("/api/active-learning/finetune-backends", expect=200).json()
    assert [(t["id"], t["available"]) for t in targets] == [
        ("yolo", False),
        ("florence2", False),
        ("qwen2.5-vl", False),
    ]
    assert targets[0]["detail"] == "install the training engine: pip install 'tailcam[training]'"
    # Labelling frames takes analysis as well.
    assert client.get("/api/active-learning/backends", expect=200).json() == []
    for path, body in (
        ("/api/models", {"name": "x", "path": "/nope"}),
        ("/api/models/1/activate", None),
        ("/api/models/deactivate", None),
        ("/api/active-learning/start", None),
    ):
        kwargs = {} if body is None else {"json": body}
        assert_role_disabled(client.post(path, validate=False, **kwargs), "analysis")
    refused = client.post("/api/training/runs", json={"dataset_id": 1}, expect=503)
    assert error_detail(refused) == "training engine not installed"
    # No camera, no storage: datasets are still this node's to keep.
    made = dataset(node, "Kept here")
    assert client.delete(f"/api/datasets/{made}", expect=200).json()["ok"] is True
    assert error_detail(client.delete("/api/models/1", expect=400)) == (
        "cannot delete (not found or base model)"
    )
