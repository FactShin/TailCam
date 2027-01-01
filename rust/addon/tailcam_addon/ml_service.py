"""Training and running your own models, on Ultralytics and PyTorch.

Ported from ``src/tailcam/training/engine.py``, ``runner.py`` and the model
classes in ``inference.py`` of TailCam 1.x. The server keeps everything that
is bookkeeping (datasets, samples, run records, which model is active, the
exported dataset on disk); this process does only what needs the libraries:
say whether they are here, fine-tune a model, and run one on a frame.

It needs the ``training`` part: ``tailcam addon install training``.
"""

from __future__ import annotations

import dataclasses
import itertools
import logging
import os
import threading
from pathlib import Path
from typing import Any

from tailcam.ai.analyzer import Analysis, Detection
from tailcam_addon.frames import decode
from tailcam_addon.rpc import RpcError, Server

log = logging.getLogger("tailcam.ml")

NOT_INSTALLED = "Training engine not installed. Run: tailcam addon install training"


def torch_device() -> str:
    """Best available device: 'cuda' | 'mps' | 'cpu' (or 'none' with no torch)."""
    try:
        import torch
    except Exception:
        return "none"
    try:
        if torch.cuda.is_available():
            return "cuda"
        mps = getattr(torch.backends, "mps", None)
        if mps is not None and mps.is_available():
            return "mps"
    except Exception:
        pass
    return "cpu"


def engine_info(_params: dict[str, Any]) -> dict[str, Any]:
    try:
        import torch  # noqa: F401
        import ultralytics

        available, version = True, getattr(ultralytics, "__version__", None)
    except Exception:
        available, version = False, None
    return {
        "available": available,
        "framework": "ultralytics",
        "version": version,
        "device": torch_device() if available else "none",
    }


def _metrics(model: Any, task: str) -> dict[str, float]:
    """The headline accuracy of a finished run: top-1 for classification,
    mAP50 for detection."""
    metrics: dict[str, float] = {}
    results = getattr(model, "metrics", None)
    try:
        if task == "detection":
            map50 = getattr(getattr(results, "box", None), "map50", None)
            if map50 is not None:
                metrics["map50"] = round(float(map50), 4)
        else:
            top1 = getattr(results, "top1", None)
            if top1 is not None:
                metrics["top1"] = round(float(getattr(top1, "item", lambda: top1)()), 4)
    except Exception:
        pass
    return metrics


def _boxes(result: Any) -> list[Detection]:
    """An Ultralytics result as normalized centre-and-size boxes."""
    boxes = getattr(result, "boxes", None)
    if boxes is None:
        return []
    names = getattr(result, "names", {}) or {}
    try:
        places = boxes.xywhn.tolist()
        confidences = boxes.conf.tolist()
        classes = boxes.cls.tolist()
    except Exception:
        return []
    found = []
    # By index, stopping at the shortest: `zip(strict=...)` needs Python 3.10.
    for row in range(min(len(places), len(confidences), len(classes))):
        cx, cy, w, h = places[row]
        index = int(classes[row])
        found.append(
            Detection(
                label=str(names.get(index, index)),
                confidence=float(confidences[row]),
                cx=float(cx),
                cy=float(cy),
                w=float(w),
                h=float(h),
            )
        )
    return found


class Engine:
    def __init__(self, server: Server) -> None:
        self._server = server
        self._lock = threading.Lock()
        self._stops: dict[Any, threading.Event] = {}
        self._models: dict[int, dict[str, Any]] = {}
        self._handles = itertools.count(1)

    # -- training --------------------------------------------------------------
    def train(self, params: dict[str, Any]) -> dict[str, Any]:
        """Fine-tune a YOLO model. Returns when the run ends, with the path of
        the best weights and the headline metric. Each finished epoch is
        announced as a ``train.epoch`` notification."""
        try:
            from ultralytics import YOLO
        except ImportError as error:
            raise RpcError(NOT_INSTALLED) from error
        run = params.get("run")
        task = str(params.get("task") or "classification")
        data_dir = Path(str(params["data_dir"]))
        project_dir = Path(str(params["project_dir"]))
        epochs = int(params["epochs"])
        stop = threading.Event()
        with self._lock:
            self._stops[run] = stop
        try:
            model = YOLO(str(params["base_model"]))

            def epoch_end(trainer: Any) -> None:
                try:
                    epoch = int(getattr(trainer, "epoch", 0)) + 1
                    self._server.notify("train.epoch", {"run": run, "epoch": epoch})
                    if stop.is_set():
                        trainer.stop = True
                except Exception:
                    pass

            model.add_callback("on_train_epoch_end", epoch_end)
            device = torch_device()
            # A run that must not reach the network cannot download the AMP
            # reference model or plot fonts, or keep an unaccounted cache.
            offline = (
                {"amp": False, "plots": False, "cache": False} if params.get("offline") else {}
            )
            model.train(
                data=str(data_dir / "data.yaml") if task == "detection" else str(data_dir),
                epochs=epochs,
                imgsz=int(params["image_size"]),
                device=None if device in ("cpu", "none") else device,
                project=str(project_dir),
                name="train",
                exist_ok=True,
                verbose=False,
                **offline,
            )
            best = project_dir / "train" / "weights" / "best.pt"
            return {
                "model_path": str(best),
                "metrics": _metrics(model, task),
                "stopped": stop.is_set(),
            }
        except RpcError:
            raise
        except Exception as error:
            raise RpcError(str(error)[:500] or type(error).__name__) from error
        finally:
            with self._lock:
                self._stops.pop(run, None)

    def stop(self, params: dict[str, Any]) -> bool:
        """Ask a run to end after the epoch it is on."""
        with self._lock:
            stop = self._stops.get(params.get("run"))
        if stop is None:
            return False
        stop.set()
        return True

    # -- running a model ---------------------------------------------------------
    def load(self, params: dict[str, Any]) -> dict[str, Any]:
        try:
            from ultralytics import YOLO
        except ImportError as error:
            raise RpcError(NOT_INSTALLED) from error
        path = str(params["path"])
        try:
            model = YOLO(path)
        except Exception as error:
            raise RpcError(f"could not load model {path}: {error}") from error
        handle = next(self._handles)
        with self._lock:
            self._models[handle] = {
                "model": model,
                "classes": [str(name) for name in params.get("classes") or []],
                "conf": float(params.get("conf") or 0.35),
                # One prediction at a time per model: they are not thread-safe.
                "lock": threading.Lock(),
            }
        return {"handle": handle}

    def unload(self, params: dict[str, Any]) -> bool:
        with self._lock:
            return self._models.pop(int(params.get("handle") or 0), None) is not None

    def _model(self, params: dict[str, Any]) -> dict[str, Any]:
        with self._lock:
            entry = self._models.get(int(params.get("handle") or 0))
        if entry is None:
            raise RpcError("that model is not loaded")
        return entry

    def analyze(self, params: dict[str, Any]) -> dict[str, Any] | None:
        """One label for the whole frame, from a classification model."""
        entry = self._model(params)
        image = decode(str(params.get("image") or ""), "running a model")
        try:
            with entry["lock"]:
                result = entry["model"].predict(image, verbose=False)[0]
            probs = result.probs
            index = int(probs.top1)
            confidence = float(probs.top1conf)
            names = getattr(result, "names", {}) or {}
            classes = entry["classes"]
            label = names.get(index) or (classes[index] if index < len(classes) else str(index))
        except Exception as error:
            log.warning("local model inference failed: %s", error)
            return None
        return dataclasses.asdict(
            Analysis(
                label=str(label), description=f"{label} ({confidence:.0%})", confidence=confidence
            )
        )

    def detect(self, params: dict[str, Any]) -> list[dict[str, Any]] | None:
        """Boxes, from a detection model."""
        entry = self._model(params)
        image = decode(str(params.get("image") or ""), "running a model")
        confidence = float(params.get("conf") or entry["conf"])
        try:
            with entry["lock"]:
                result = entry["model"].predict(image, verbose=False, conf=confidence)[0]
        except Exception as error:
            log.warning("detection inference failed: %s", error)
            return None
        return [dataclasses.asdict(box) for box in _boxes(result)]


def register(server: Server) -> None:
    # Ultralytics reads this once, when it is first imported. Without it every
    # batch redraws a progress bar, and each redraw is a line in the server's
    # log. Epochs are reported through `train.epoch` instead.
    os.environ.setdefault("YOLO_VERBOSE", "false")
    engine = Engine(server)
    server.method("engine.info")(engine_info)
    server.method("train")(engine.train)
    server.method("train.stop")(engine.stop)
    server.method("model.load")(engine.load)
    server.method("model.unload")(engine.unload)
    server.method("model.analyze")(engine.analyze)
    server.method("model.detect")(engine.detect)
