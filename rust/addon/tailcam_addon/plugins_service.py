"""The plugin host: loads Python plugins and runs what they contribute.

Ported from ``src/tailcam/plugins/registry.py`` of TailCam 1.x. The server
keeps doing everything it can itself (the built-in channels, and the published
marketplace plugins it has its own code for). What reaches this process is
only what is somebody's Python: drop-in files in the plugins folder, and
packages that expose the ``tailcam`` entry-point group.

A plugin runs with the full rights of the user TailCam runs as. There is no
sandbox; that has not changed from 1.x.
"""

from __future__ import annotations

import base64
import dataclasses
import importlib.util
import logging
import threading
from pathlib import Path
from types import SimpleNamespace
from typing import Any

from tailcam.ai.analyzer import Analysis
from tailcam.notify.service import NotificationEvent
from tailcam.plugins import sdk
from tailcam.plugins.hookspecs import HOOKS, IMPL_ATTRIBUTE, PROJECT, MotionEventData

from tailcam_addon.rpc import RpcError, Server

log = logging.getLogger("tailcam.plugins")


class Registry:
    """Plugins in the order they were registered, and their hook functions."""

    def __init__(self) -> None:
        self.plugins: list[tuple[str, Any]] = []
        self.errors: list[str] = []
        self.loaded: list[str] = []  # drop-in file stems that loaded
        self.skipped: list[str] = []  # present on disk, disabled by the user

    def register(self, plugin: Any, name: str) -> None:
        self.plugins.append((name, plugin))

    @staticmethod
    def _implementations(plugin: Any, hook: str) -> list[tuple[dict[str, Any], Any]]:
        found = []
        for attribute in dir(plugin):
            try:
                function = getattr(plugin, attribute)
            except Exception:
                continue
            options = getattr(function, IMPL_ATTRIBUTE, None)
            if not isinstance(options, dict) or not callable(function):
                continue
            if (options.get("specname") or attribute) == hook:
                found.append((options, function))
        return found

    def call(self, hook: str) -> list[Any]:
        """Everything the plugins return for ``hook``, flattened.

        The order is the one 1.x called them in: the plugin registered last
        goes first, with ``tryfirst`` ones ahead of everything and ``trylast``
        ones behind. A plugin that raises is reported and skipped; it does not
        take the others down with it.
        """
        ordered: list[tuple[int, int, str, Any]] = []
        for position, (name, plugin) in enumerate(self.plugins):
            for options, function in self._implementations(plugin, hook):
                rank = 0 if options.get("tryfirst") else 2 if options.get("trylast") else 1
                ordered.append((rank, -position, name, function))
        ordered.sort(key=lambda item: (item[0], item[1]))
        results: list[Any] = []
        for _rank, _position, name, function in ordered:
            try:
                chunk = function()
            except Exception as error:
                log.warning("plugin %s failed in %s: %s", name, hook, error)
                self.errors.append(f"{name}: {hook} failed: {error}")
                continue
            if chunk:
                results.extend(chunk)
        return results

    def load_entrypoints(self, disabled: set[str]) -> None:
        try:
            from importlib import metadata

            found = metadata.entry_points()
            # Python 3.10 and later select by group; 3.9 returns a mapping.
            if hasattr(found, "select"):
                entries = list(found.select(group=PROJECT))
            else:
                entries = list(found.get(PROJECT, []))
        except Exception as error:
            self.errors.append(f"entry points: {error}")
            return
        for entry in entries:
            # A disabled plugin's code is not even imported.
            if entry.name in disabled:
                continue
            try:
                self.register(entry.load(), entry.name)
                log.info("Loaded plugin %s from its entry point", entry.name)
            except Exception as error:
                log.warning("Plugin entry point %s failed: %s", entry.name, error)
                self.errors.append(f"{entry.name}: {error}")

    def load_dropins(self, directory: Path, disabled: set[str], native: set[str]) -> None:
        try:
            if not directory.is_dir():
                return
            files = sorted(directory.glob("*.py"))
        except OSError as error:
            self.errors.append(f"plugins dir: {error}")
            return
        for file in files:
            if file.name.startswith("_") or file.stem in native:
                # `native` are the published plugins the server runs itself.
                continue
            if file.stem in disabled:
                self.skipped.append(file.stem)
                log.info("Drop-in plugin %s is disabled; not loaded", file.name)
                continue
            try:
                spec = importlib.util.spec_from_file_location(f"tailcam_dropin_{file.stem}", file)
                if spec is None or spec.loader is None:
                    continue
                module = importlib.util.module_from_spec(spec)
                spec.loader.exec_module(module)
                self.register(module, f"dropin.{file.stem}")
                self.loaded.append(file.stem)
                log.info("Loaded drop-in plugin %s", file.name)
            except BaseException as error:  # a plugin may even call sys.exit
                if isinstance(error, KeyboardInterrupt):
                    raise
                log.warning("Drop-in plugin %s failed: %s", file.name, error)
                self.errors.append(f"{file.name}: {error}")


def _namespace(value: Any) -> SimpleNamespace:
    """A settings table as an object with attributes, which is how plugins
    read ``config.enabled`` and the like."""
    return SimpleNamespace(**value) if isinstance(value, dict) else SimpleNamespace()


def _decode(image_b64: str) -> Any:
    """The JPEG as the BGR array 1.x handed to analyzers."""
    data = base64.b64decode(image_b64)
    try:
        import numpy
    except ImportError as error:
        raise RpcError(
            "this analyzer plugin needs numpy in the add-on's Python "
            "(run: tailcam addon install plugins)"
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
            "this analyzer plugin needs opencv-python-headless (or Pillow) in the add-on's "
            "Python (run: tailcam addon install plugins)"
        ) from error


class Host:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._registry = Registry()
        self._channels: dict[str, Any] = {}
        self._providers: dict[str, Any] = {}
        self._hooks: list[Any] = []
        self._infos: list[Any] = []
        # One built analyzer per provider, with the settings object it was
        # built around, which is updated in place so `enabled` stays live.
        self._analyzers: dict[str, tuple[Any, SimpleNamespace]] = {}

    # -- loading -------------------------------------------------------------
    def load(self, params: dict[str, Any]) -> dict[str, Any]:
        """(Re)load every plugin. Called at start and on a Plugins-page reload."""
        sdk._set_settings(params.get("settings") or {})
        disabled = {str(name) for name in params.get("disabled") or []}
        native = {str(name) for name in params.get("native") or []}
        registry = Registry()
        registry.load_entrypoints(disabled)
        if params.get("load_dropins", True) and params.get("dropin_dir"):
            registry.load_dropins(Path(params["dropin_dir"]), disabled, native)
        channels = self._by_id(registry, "tailcam_notification_channels")
        providers = self._by_id(registry, "tailcam_analyzer_providers")
        hooks = registry.call("tailcam_event_hooks")
        infos = registry.call("tailcam_plugin_info")
        with self._lock:
            self._registry = registry
            self._channels = channels
            self._providers = providers
            self._hooks = hooks
            self._infos = infos
            self._analyzers = {}
        return self.describe({})

    @staticmethod
    def _by_id(registry: Registry, hook: str) -> dict[str, Any]:
        """What a hook returned, by id, in call order. The first one to claim
        an id keeps it, as the first match did in 1.x."""
        found: dict[str, Any] = {}
        for item in registry.call(hook):
            identifier = str(getattr(item, "id", "") or "")
            if identifier and identifier not in found:
                found[identifier] = item
        return found

    def describe(self, _params: dict[str, Any]) -> dict[str, Any]:
        def text(item: Any, name: str) -> str:
            return str(getattr(item, name, "") or "")

        with self._lock:
            infos = []
            for info in self._infos:
                if dataclasses.is_dataclass(info) and not isinstance(info, type):
                    entry = dataclasses.asdict(info)
                else:
                    entry = {
                        key: getattr(info, key, "")
                        for key in ("id", "name", "kind", "description", "version")
                    }
                entry["builtin"] = False
                infos.append({key: entry.get(key, "") for key in entry})
            return {
                "plugins": infos,
                "channels": [
                    {"id": key, "name": text(item, "name") or key}
                    for key, item in self._channels.items()
                ],
                "providers": [
                    {
                        "id": key,
                        "name": text(item, "name") or key,
                        "description": text(item, "description"),
                    }
                    for key, item in self._providers.items()
                ],
                "hooks": [
                    {"id": text(hook, "id") or type(hook).__name__, "name": text(hook, "name")}
                    for hook in self._hooks
                ],
                "errors": list(self._registry.errors),
                "loaded": list(self._registry.loaded),
                "skipped": list(self._registry.skipped),
            }

    # -- channels ------------------------------------------------------------
    def _channel(self, params: dict[str, Any]) -> Any:
        sdk._set_settings(params.get("settings") or {})
        with self._lock:
            channel = self._channels.get(str(params.get("id")))
        if channel is None:
            raise RpcError(f"no such notification channel: {params.get('id')}")
        return channel

    def channel_configured(self, params: dict[str, Any]) -> bool:
        channel = self._channel(params)
        return bool(channel.configured(_namespace(params.get("notifications"))))

    def channel_send(self, params: dict[str, Any]) -> None:
        channel = self._channel(params)
        raw = params.get("event") or {}
        event = NotificationEvent(
            kind=str(raw.get("kind") or ""),
            title=str(raw.get("title") or ""),
            body=str(raw.get("body") or ""),
            severity=str(raw.get("severity") or "info"),
            image_path=raw.get("image_path"),
            data=raw.get("data") or {},
        )
        try:
            channel.send(event, _namespace(params.get("notifications")))
        except Exception as error:
            raise RpcError(f"{type(error).__name__}: {error}") from error

    # -- event hooks ---------------------------------------------------------
    def hook_motion(self, params: dict[str, Any]) -> dict[str, Any]:
        sdk._set_settings(params.get("settings") or {})
        raw = params.get("event") or {}
        event = MotionEventData(
            camera_id=str(raw.get("camera_id") or ""),
            label=raw.get("label"),
            confidence=raw.get("confidence"),
            description=raw.get("description"),
            event_id=raw.get("event_id"),
            image_path=raw.get("image_path"),
        )
        with self._lock:
            hooks = list(self._hooks)
        failed = []
        for hook in hooks:
            try:
                hook.on_motion(event)
            except Exception as error:  # a broken hook never breaks the rest
                name = getattr(hook, "id", "?")
                log.warning("plugin event hook %s failed: %s", name, error)
                failed.append(f"{name}: {error}")
        return {"ran": len(hooks), "failed": failed}

    # -- analyzer providers --------------------------------------------------
    def provider_analyze(self, params: dict[str, Any]) -> dict[str, Any] | None:
        sdk._set_settings(params.get("settings") or {})
        identifier = str(params.get("id"))
        settings = params.get("ai") if isinstance(params.get("ai"), dict) else {}
        with self._lock:
            provider = self._providers.get(identifier)
            built = self._analyzers.get(identifier)
        if provider is None:
            raise RpcError(f"no such analyzer provider: {identifier}")
        if built is None:
            config = SimpleNamespace(**settings)
            built = (provider.build(config), config)
            with self._lock:
                self._analyzers[identifier] = built
        analyzer, config = built
        # The analyzer holds on to this object; refresh it rather than swap it.
        config.__dict__.update(settings)
        if not getattr(analyzer, "enabled", True):
            return None
        result = analyzer.analyze(_decode(str(params.get("image") or "")))
        if result is None:
            return None
        if not isinstance(result, Analysis):
            result = Analysis(
                label=str(getattr(result, "label", "")),
                description=str(getattr(result, "description", "")),
                confidence=float(getattr(result, "confidence", 0.0) or 0.0),
            )
        return dataclasses.asdict(result)


def register(server: Server) -> None:
    host = Host()
    server.method("plugins.load")(host.load)
    server.method("plugins.describe")(host.describe)
    server.method("channel.configured")(host.channel_configured)
    server.method("channel.send")(host.channel_send)
    server.method("hook.motion")(host.hook_motion)
    server.method("provider.analyze")(host.provider_analyze)
    # Hook names are part of the contract with plugin authors; a typo here
    # would silently find nothing.
    assert len(HOOKS) == 4
