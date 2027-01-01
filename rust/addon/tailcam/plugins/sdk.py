"""The TailCam plugin SDK: the one import a community plugin needs.

.. code-block:: python

    from tailcam.plugins.sdk import PluginInfo, hookimpl, plugin_settings

    class MyChannel:
        id = "mychannel"
        name = "My channel"

        def configured(self, config):
            return bool(plugin_settings("mychannel").get("url"))

        def send(self, event, config):
            ...  # POST event somewhere

    @hookimpl
    def tailcam_notification_channels():
        return [MyChannel()]

    @hookimpl
    def tailcam_plugin_info():
        return [PluginInfo(id="mychannel", name="My channel", kind="notification")]

Per-plugin settings live in the user's ``config.toml``::

    [plugins.settings.mychannel]
    url = "https://example.test/hook"

and are read with :func:`plugin_settings`.

**Security model**: a plugin is ordinary Python running as the user TailCam
runs as. There is no sandbox. Only install plugins you trust.
"""

from __future__ import annotations

from typing import Any

from tailcam.logging_setup import get_logger
from tailcam.plugins.hookspecs import (
    AnalyzerProvider,
    EventHook,
    MotionEventData,
    NotificationChannel,
    PluginInfo,
    hookimpl,
)

__all__ = [
    "AnalyzerProvider",
    "EventHook",
    "MotionEventData",
    "NotificationChannel",
    "PluginInfo",
    "get_logger",
    "hookimpl",
    "plugin_settings",
]

# ``[plugins.settings]`` as the server last sent it. The server sends it with
# every request, so an edit to the settings file is seen on the next call.
_settings: dict[str, Any] = {}


def _set_settings(settings: dict[str, Any]) -> None:
    global _settings
    _settings = settings


def plugin_settings(plugin_id: str) -> dict[str, Any]:
    """This plugin's settings table (``[plugins.settings.<plugin_id>]``).

    Returns ``{}`` when nothing is configured: treat every key as optional.
    """
    value = _settings.get(plugin_id)
    return dict(value) if isinstance(value, dict) else {}
