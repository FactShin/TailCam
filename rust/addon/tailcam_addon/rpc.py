"""JSON-RPC 2.0, one message per line, over standard input and output.

The server process writes requests to our stdin and reads replies from our
stdout. We may also send notifications (progress, for example), which carry
no id and get no answer. Requests are handled on worker threads, so a long
one (a training run) does not hold up a short one (asking it to stop).
"""

from __future__ import annotations

import json
import os
import sys
import threading
import traceback
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from typing import Any

from tailcam_addon import PROTOCOL

PARSE_ERROR = -32700
INVALID_REQUEST = -32600
METHOD_NOT_FOUND = -32601
INTERNAL_ERROR = -32603
#: The request was understood and refused, with a reason a person can read.
REFUSED = -32000


class RpcError(Exception):
    """A failure the caller should see as it is."""

    def __init__(self, message: str, code: int = REFUSED, data: Any = None) -> None:
        super().__init__(message)
        self.code = code
        self.message = message
        self.data = data


class Server:
    def __init__(self, name: str) -> None:
        self.name = name
        self._methods: dict[str, Callable[[dict[str, Any]], Any]] = {}
        self._write_lock = threading.Lock()
        # Keep the real stdout for the protocol, then point file descriptor 1
        # at stderr: a stray print from a plugin or a library lands in the
        # log instead of in the middle of a message.
        self._out = os.fdopen(os.dup(sys.stdout.fileno()), "wb", buffering=0)
        os.dup2(sys.stderr.fileno(), sys.stdout.fileno())
        sys.stdout = sys.stderr
        self._in = sys.stdin.buffer
        self.method("ping")(self._ping)

    def _ping(self, params: dict[str, Any]) -> dict[str, Any]:
        return {
            "service": self.name,
            "protocol": PROTOCOL,
            "pid": os.getpid(),
            "python": ".".join(str(part) for part in sys.version_info[:3]),
            "executable": sys.executable,
        }

    def method(self, name: str) -> Callable[[Callable[..., Any]], Callable[..., Any]]:
        def register(function: Callable[..., Any]) -> Callable[..., Any]:
            self._methods[name] = function
            return function

        return register

    def notify(self, method: str, params: dict[str, Any]) -> None:
        self._send({"jsonrpc": "2.0", "method": method, "params": params})

    def _send(self, message: dict[str, Any]) -> None:
        # ASCII only, so a line can never be split inside a character, and
        # one write per message, so two threads cannot interleave.
        data = json.dumps(message, separators=(",", ":"), ensure_ascii=True).encode() + b"\n"
        with self._write_lock:
            try:
                self._out.write(data)
            except (BrokenPipeError, OSError):
                # Nobody is listening any more.
                os._exit(0)

    def _error(self, request_id: Any, code: int, message: str, data: Any = None) -> None:
        error: dict[str, Any] = {"code": code, "message": message}
        if data is not None:
            error["data"] = data
        self._send({"jsonrpc": "2.0", "id": request_id, "error": error})

    def _handle(self, message: dict[str, Any]) -> None:
        request_id = message.get("id")
        function = self._methods.get(str(message.get("method")))
        if function is None:
            if request_id is not None:
                self._error(
                    request_id, METHOD_NOT_FOUND, f"unknown method: {message.get('method')}"
                )
            return
        params = message.get("params")
        try:
            result = function(params if isinstance(params, dict) else {})
        except RpcError as error:
            if request_id is not None:
                self._error(request_id, error.code, error.message, error.data)
            return
        except Exception as error:  # a bug here, or in a plugin
            traceback.print_exc(file=sys.stderr)
            if request_id is not None:
                self._error(request_id, INTERNAL_ERROR, f"{type(error).__name__}: {error}")
            return
        if request_id is not None:
            self._send({"jsonrpc": "2.0", "id": request_id, "result": result})

    def serve(self) -> None:
        pool = ThreadPoolExecutor(max_workers=8, thread_name_prefix=self.name)
        for raw in self._in:
            line = raw.strip()
            if not line:
                continue
            try:
                message = json.loads(line)
            except ValueError:
                self._error(None, PARSE_ERROR, "parse error")
                continue
            if not isinstance(message, dict) or "method" not in message:
                self._error(None, INVALID_REQUEST, "not a request")
                continue
            if message["method"] == "shutdown":
                if message.get("id") is not None:
                    self._send({"jsonrpc": "2.0", "id": message["id"], "result": None})
                break
            pool.submit(self._handle, message)
        # Standard input closed (the server is gone or done with us), or we
        # were asked to stop. Do not wait for work in flight: nobody will
        # read its answer.
        sys.stderr.flush()
        os._exit(0)
