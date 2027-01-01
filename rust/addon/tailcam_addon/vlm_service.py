"""The vision-language models as a service: label a frame, fine-tune.

Florence-2 and Qwen2.5-VL are large models on PyTorch and transformers. The
server opens one (the stock model, or a fine-tuned checkpoint of it), sends
it frames, and closes it; or hands over image-and-answer pairs to fine-tune
on. The models themselves are in ``tailcam_addon.vlm``, as 1.x had them.

They need the ``florence2`` or ``qwen-vl`` part: ``tailcam addon install``.
"""

from __future__ import annotations

import dataclasses
import itertools
import logging
import threading
from pathlib import Path
from typing import Any

from tailcam_addon.frames import decode
from tailcam_addon.rpc import RpcError, Server

log = logging.getLogger("tailcam.vlm")

MODELS = ("florence2", "qwen2.5-vl")


def _backend(model: str, checkpoint: dict[str, Any] | None) -> Any:
    options: dict[str, Any] = {}
    if checkpoint:
        options["model_path"] = str(checkpoint.get("path") or "")
        if checkpoint.get("local_files_only"):
            options["cache_dir"] = str(checkpoint.get("cache_dir") or "") or None
            options["local_files_only"] = True
    if model == "florence2":
        from tailcam_addon.vlm.florence import Florence2Backend

        return Florence2Backend(**options)
    if model == "qwen2.5-vl":
        from tailcam_addon.vlm.qwen import QwenVLBackend

        return QwenVLBackend(**options)
    raise RpcError(f"unknown vision model: {model}")


class Models:
    def __init__(self, server: Server) -> None:
        self._server = server
        self._lock = threading.Lock()
        self._open: dict[int, dict[str, Any]] = {}
        self._handles = itertools.count(1)
        self._stops: dict[Any, threading.Event] = {}

    # -- labelling -------------------------------------------------------------
    def open(self, params: dict[str, Any]) -> dict[str, Any]:
        """A new instance of the model. Nothing is loaded until its first
        frame, as in 1.x."""
        backend = _backend(str(params.get("model")), params.get("checkpoint"))
        handle = next(self._handles)
        with self._lock:
            self._open[handle] = {"backend": backend, "lock": threading.Lock()}
        return {"handle": handle}

    def _entry(self, params: dict[str, Any]) -> dict[str, Any]:
        with self._lock:
            entry = self._open.get(int(params.get("handle") or 0))
        if entry is None:
            raise RpcError("that model is not open")
        return entry

    def info(self, params: dict[str, Any]) -> dict[str, Any]:
        """How an open model describes itself: ready, loading on first frame,
        or why it failed to load."""
        return dataclasses.asdict(self._entry(params)["backend"].info())

    def predict(self, params: dict[str, Any]) -> list[dict[str, Any]] | None:
        entry = self._entry(params)
        image = decode(str(params.get("image") or ""), "a vision model")
        # One frame at a time per model: generation is not thread-safe.
        with entry["lock"]:
            found = entry["backend"].predict(image)
        if found is None:
            return None
        return [dataclasses.asdict(box) for box in found]

    def close(self, params: dict[str, Any]) -> bool:
        with self._lock:
            return self._open.pop(int(params.get("handle") or 0), None) is not None

    # -- fine-tuning -----------------------------------------------------------
    def finetune_info(self, params: dict[str, Any]) -> dict[str, Any]:
        model = str(params.get("model"))
        if model == "florence2":
            from tailcam_addon.vlm.florence import florence_finetune_support

            available, detail = florence_finetune_support()
            return {"id": model, "name": "Florence-2", "available": available, "detail": detail}
        if model == "qwen2.5-vl":
            from tailcam_addon.vlm.qwen import qwen_finetune_support

            available, detail = qwen_finetune_support()
            name = "Qwen2.5-VL (Unsloth)"
            return {"id": model, "name": name, "available": available, "detail": detail}
        raise RpcError(f"unknown vision model: {model}")

    def finetune(self, params: dict[str, Any]) -> dict[str, Any]:
        """Fine-tune on ``[image path, answer]`` pairs and save a checkpoint.
        Each finished epoch is announced as a ``vlm.epoch`` notification."""
        model = str(params.get("model"))
        run = params.get("run")
        samples = [(str(path), str(answer)) for path, answer in params.get("samples") or []]
        out_dir = Path(str(params["out_dir"]))
        epochs = int(params["epochs"])
        stop = threading.Event()
        with self._lock:
            self._stops[run] = stop

        def on_epoch(epoch: int) -> None:
            self._server.notify("vlm.epoch", {"run": run, "epoch": int(epoch)})

        try:
            if model == "florence2":
                from tailcam_addon.vlm.florence import finetune_florence as train
            elif model == "qwen2.5-vl":
                from tailcam_addon.vlm.qwen import finetune_qwen as train
            else:
                raise RpcError(f"unknown vision model: {model}")
            return train(
                samples, out_dir, epochs=epochs, on_epoch=on_epoch, should_stop=stop.is_set
            )
        except RpcError:
            raise
        except Exception as error:
            # 1.x raised RuntimeError with a message a person can act on.
            raise RpcError(str(error)[:500] or type(error).__name__) from error
        finally:
            with self._lock:
                self._stops.pop(run, None)

    def stop(self, params: dict[str, Any]) -> bool:
        with self._lock:
            stop = self._stops.get(params.get("run"))
        if stop is None:
            return False
        stop.set()
        return True


def register(server: Server) -> None:
    models = Models(server)
    server.method("vlm.open")(models.open)
    server.method("vlm.info")(models.info)
    server.method("vlm.predict")(models.predict)
    server.method("vlm.close")(models.close)
    server.method("vlm.finetune_info")(models.finetune_info)
    server.method("vlm.finetune")(models.finetune)
    server.method("vlm.stop")(models.stop)
