"""Plugin contracts, as in TailCam 1.x.

A plugin is a module (or object) with ``@hookimpl`` functions named after the
hooks below. In 1.x the marker came from the ``pluggy`` library. This one sets
the same attribute pluggy's did, so a function marked by either is found, and
the add-on needs no third-party package to host plugins.
"""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
from typing import Any, Protocol, runtime_checkable

PROJECT = "tailcam"
#: The attribute a marked function carries (pluggy's ``<project>_impl``).
IMPL_ATTRIBUTE = f"{PROJECT}_impl"

HOOKS = (
    "tailcam_analyzer_providers",
    "tailcam_notification_channels",
    "tailcam_event_hooks",
    "tailcam_plugin_info",
)


class _ImplMarker:
    """``@hookimpl`` or ``@hookimpl(tryfirst=True)``."""

    def __call__(
        self,
        function: Callable[..., Any] | None = None,
        hookwrapper: bool = False,
        optionalhook: bool = False,
        tryfirst: bool = False,
        trylast: bool = False,
        specname: str | None = None,
        wrapper: bool = False,
    ) -> Any:
        def mark(func: Callable[..., Any]) -> Callable[..., Any]:
            setattr(
                func,
                IMPL_ATTRIBUTE,
                {
                    "wrapper": wrapper,
                    "hookwrapper": hookwrapper,
                    "optionalhook": optionalhook,
                    "tryfirst": tryfirst,
                    "trylast": trylast,
                    "specname": specname,
                },
            )
            return func

        return mark if function is None else mark(function)


class _SpecMarker:
    def __call__(self, function: Callable[..., Any] | None = None, **_options: Any) -> Any:
        return (lambda func: func) if function is None else function


hookspec = _SpecMarker()
hookimpl = _ImplMarker()


@dataclass
class PluginInfo:
    """What the Plugins page / CLI shows for a plugin."""

    id: str
    name: str
    kind: str  # "ai" | "notification" | "other"
    description: str = ""
    version: str = ""
    builtin: bool = False


@runtime_checkable
class AnalyzerProvider(Protocol):
    """An AI analyzer backend. ``build`` returns something with an ``enabled``
    property and ``analyze(image)``."""

    id: str
    name: str
    description: str

    def build(self, config: Any) -> Any: ...


@runtime_checkable
class NotificationChannel(Protocol):
    """An alert destination."""

    id: str
    name: str

    def configured(self, config: Any) -> bool: ...

    def send(self, event: Any, config: Any) -> None: ...


@runtime_checkable
class EventHook(Protocol):
    """Reacts to every motion event, whatever the notification filters say."""

    id: str
    name: str

    def on_motion(self, event: MotionEventData) -> None: ...


@dataclass
class MotionEventData:
    """What an :class:`EventHook` receives for each motion event."""

    camera_id: str
    label: str | None = None
    confidence: float | None = None
    description: str | None = None
    event_id: int | None = None
    image_path: str | None = None


@hookspec
def tailcam_analyzer_providers() -> list[AnalyzerProvider]:  # type: ignore[empty-body]
    """Return the AI analyzer providers this plugin offers."""


@hookspec
def tailcam_notification_channels() -> list[NotificationChannel]:  # type: ignore[empty-body]
    """Return the notification channels this plugin offers."""


@hookspec
def tailcam_event_hooks() -> list[EventHook]:  # type: ignore[empty-body]
    """Return hooks to run on every motion event (automation)."""


@hookspec
def tailcam_plugin_info() -> list[PluginInfo]:  # type: ignore[empty-body]
    """Describe this plugin (one or more PluginInfo entries)."""
