"""Jarvis's tools for a brain that is a program of its own on this computer.

It speaks the Model Context Protocol, which is JSON-RPC over plain requests. The door only
opens from this computer, with a password made for one session and forgotten with it. The
pairing token doesn't open it, and this password opens nothing else.
"""

from __future__ import annotations

import hmac
import json
import secrets
from typing import Any

from starlette.requests import Request
from starlette.responses import JSONResponse, Response

from tailcam.jarvis import __version__
from tailcam.jarvis.brains import Host
from tailcam.jarvis.errors import ApiError
from tailcam.jarvis.tools import Output, ToolBox

PATH = "/api/tools"


class ToolDoor:
    def __init__(self, tools: ToolBox) -> None:
        self._tools = tools
        self._hosts: dict[str, Host] = {}

    def open(self, host: Host) -> str:
        password = secrets.token_urlsafe(32)
        self._hosts[password] = host
        return password

    def shut(self, password: str) -> None:
        self._hosts.pop(password, None)

    async def __call__(self, request: Request) -> Response:
        host = self._host(request.headers.get("authorization", ""))
        try:
            message = json.loads(await request.body())
        except ValueError:
            message = None
        if not isinstance(message, dict):
            raise ApiError("bad_request", "The request should be one JSON object.")
        if "id" not in message:  # a notification, which wants no answer
            return Response(status_code=202)
        answer = await self._answer(host, str(message.get("method")), message.get("params") or {})
        return JSONResponse({"jsonrpc": "2.0", "id": message["id"], **answer})

    def _host(self, header: str) -> Host:
        given = header.removeprefix("Bearer ").encode()
        for password, host in self._hosts.items():
            if hmac.compare_digest(given, password.encode()):
                return host
        raise ApiError("unauthorized", "This is only for the brain of a session that is running.")

    async def _answer(self, host: Host, method: str, params: dict[str, Any]) -> dict[str, Any]:
        if method == "initialize":
            return {
                "result": {
                    "protocolVersion": params.get("protocolVersion"),
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "jarvis", "version": __version__},
                }
            }
        if method == "ping":
            return {"result": {}}
        if method == "tools/list":
            return {"result": {"tools": [_tool(definition) for definition in self._tools.definitions]}}
        if method == "tools/call":
            arguments = json.dumps(params.get("arguments") or {})
            output, worked = await host.use_tool(str(params.get("name")), arguments)
            return {"result": {"content": _content(output), "isError": not worked}}
        return {"error": {"code": -32601, "message": "There is no such method."}}


def _tool(definition: Any) -> dict[str, Any]:
    return {
        "name": definition["name"],
        "description": definition["description"],
        "inputSchema": definition["parameters"],
    }


def _content(output: Output) -> list[dict[str, Any]]:
    if isinstance(output, str):
        return [{"type": "text", "text": output}]
    parts: list[dict[str, Any]] = []
    for part in output:
        if part["type"] == "input_image":
            kind, _, data = str(part["image_url"]).removeprefix("data:").partition(";base64,")
            parts.append({"type": "image", "data": data, "mimeType": kind})
        elif part["type"] == "input_text":
            parts.append({"type": "text", "text": part["text"]})
    return parts
