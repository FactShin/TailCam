"""Label Studio, through its official Python SDK.

Ported from ``src/tailcam/activelearning/labelstudio.py`` of TailCam 1.x. The
server builds everything that does not need the SDK (the label config, each
task with its inline image, the settings checks) and turns the tasks it gets
back into annotations; this process only makes the SDK calls. A down server,
a bad token or a missing project comes back as a sentence a person can act
on. The API token is never logged.

It needs the ``activelearning`` part: ``tailcam addon install activelearning``.
"""

from __future__ import annotations

import logging
import threading
from typing import Any

from tailcam_addon.rpc import RpcError, Server

log = logging.getLogger("tailcam.labelstudio")

NOT_INSTALLED = "the Label Studio SDK is not installed — pip install 'tailcam[activelearning]'"


def friendly_error(error: Exception, url: str) -> str:
    """SDK and network failures as text to act on. Never includes the token."""
    text = str(error)
    status = getattr(error, "status_code", None)
    if status in (401, 403) or "401" in text or "Unauthorized" in text:
        return "API token rejected — copy a fresh token from Label Studio Account & Settings"
    if status == 404 or "404" in text:
        return "not found — check the project id and Label Studio version"
    if "Connect" in text or "connect" in text or "refused" in text or "timed out" in text:
        return (
            f"cannot reach Label Studio at {url} — is the server running? "
            "Start it with: label-studio start"
        )
    return f"Label Studio error: {text[:300]}"


def _attr(obj: Any, name: str) -> Any:
    """Field access that works for SDK models and plain dicts alike."""
    if isinstance(obj, dict):
        return obj.get(name)
    return getattr(obj, name, None)


class Client:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._client: Any = None
        self._key: tuple[str, str] | None = None

    def _get(self, params: dict[str, Any]) -> tuple[Any, str]:
        url = str(params.get("url") or "").strip()
        key = (url, str(params.get("token") or "").strip())
        with self._lock:
            if self._client is None or self._key != key:
                try:
                    from label_studio_sdk.client import LabelStudio
                except ImportError as error:
                    raise RpcError(NOT_INSTALLED) from error
                self._client = LabelStudio(base_url=key[0], api_key=key[1])
                self._key = key
            return self._client, url

    def check(self, params: dict[str, Any]) -> None:
        """Fails when the server is unreachable or refuses the token."""
        client, url = self._get(params)
        try:
            # One page is enough to prove the connection and the token.
            next(iter(client.projects.list(page_size=1)), None)
        except Exception as error:
            raise RpcError(friendly_error(error, url)) from error

    def projects(self, params: dict[str, Any]) -> list[dict[str, Any]]:
        client, url = self._get(params)
        try:
            projects = list(client.projects.list())
        except Exception as error:
            raise RpcError(friendly_error(error, url)) from error
        return [
            {
                "id": int(getattr(project, "id", 0) or 0),
                "title": str(getattr(project, "title", "") or ""),
                "task_count": int(getattr(project, "task_number", 0) or 0),
            }
            for project in projects
        ]

    def ensure_project(self, params: dict[str, Any]) -> int:
        """The id of the project to send frames to: the configured one once
        confirmed to exist, else the one with the configured name, else a new
        project with the label config the server built."""
        client, url = self._get(params)
        project_id = int(params.get("project_id") or 0)
        name = str(params.get("project_name") or "")
        if project_id:
            try:
                client.projects.get(id=project_id)
                return project_id
            except Exception as error:
                raise RpcError(
                    f"project #{project_id} not found in Label Studio "
                    "— pick another project or clear the project id"
                ) from error
        for project in self.projects(params):
            if project["title"] == name:
                return int(project["id"])
        try:
            project = client.projects.create(
                title=name,
                description="TailCam active learning — uncertain frames for human review",
                label_config=str(params.get("label_config") or ""),
            )
        except Exception as error:
            raise RpcError(friendly_error(error, url)) from error
        created = int(getattr(project, "id", 0) or 0)
        log.info("label studio: created project #%s (%s)", created, name)
        return created

    def submit(self, params: dict[str, Any]) -> int:
        """Import one task. The new task's id, or 0 when the server did not
        report one: sync matches by image path either way."""
        client, url = self._get(params)
        project_id = int(params.get("project_id") or 0)
        task = params.get("task")
        try:
            response = client.projects.import_tasks(
                id=project_id, request=[task], return_task_ids=True
            )
        except TypeError:
            # An SDK version without return_task_ids.
            try:
                response = client.projects.import_tasks(id=project_id, request=[task])
            except Exception as error:
                raise RpcError(friendly_error(error, url)) from error
        except Exception as error:
            raise RpcError(friendly_error(error, url)) from error
        task_ids = getattr(response, "task_ids", None) or (
            response.get("task_ids") if isinstance(response, dict) else None
        )
        return int(task_ids[0]) if task_ids else 0

    def tasks(self, params: dict[str, Any]) -> list[dict[str, Any]]:
        """Every task of the project, reduced to what the server reads: its
        id, its data and each annotation's result and whether it was skipped."""
        client, url = self._get(params)
        project_id = int(params.get("project_id") or 0)
        try:
            tasks = list(client.tasks.list(project=project_id, fields="all"))
        except Exception as error:
            raise RpcError(friendly_error(error, url)) from error
        plain = []
        for task in tasks:
            data = _attr(task, "data")
            annotations = []
            for annotation in _attr(task, "annotations") or []:
                annotations.append(
                    {
                        "was_cancelled": bool(_attr(annotation, "was_cancelled")),
                        "result": _attr(annotation, "result") or [],
                    }
                )
            plain.append(
                {
                    "id": int(_attr(task, "id") or 0),
                    "data": data if isinstance(data, dict) else {},
                    "annotations": annotations,
                }
            )
        return plain


def register(server: Server) -> None:
    # The SDK's HTTP library logs every request at INFO; with a session
    # running that is a line per frame in the server's log.
    logging.getLogger("httpx").setLevel(logging.WARNING)
    logging.getLogger("httpcore").setLevel(logging.WARNING)
    client = Client()
    server.method("ls.check")(client.check)
    server.method("ls.projects")(client.projects)
    server.method("ls.ensure_project")(client.ensure_project)
    server.method("ls.submit")(client.submit)
    server.method("ls.tasks")(client.tasks)
