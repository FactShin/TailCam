"""Small HTTP servers that stand in for the services a node talks to.

A node is configured with their addresses, and the test reads back what the
node sent them. Nothing here knows anything about the implementation under
test.
"""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any


class _Server:
    def __init__(self, handler: type[BaseHTTPRequestHandler]) -> None:
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
        self.url = f"http://127.0.0.1:{self.server.server_port}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


def _reply(handler: BaseHTTPRequestHandler, body: bytes, content_type: str) -> None:
    handler.send_response(200)
    handler.send_header("Content-Type", content_type)
    handler.send_header("Content-Length", str(len(body)))
    handler.end_headers()
    handler.wfile.write(body)


class Model(_Server):
    """Stands in for Ollama: keeps what it is asked, and answers as it is told to.

    ``answer`` is the text of the model's reply to ``/api/generate``. Set
    ``answers`` to a function of the request body for a reply that depends on
    what was asked.
    """

    def __init__(self) -> None:
        self.asked: list[dict[str, Any]] = []
        self.answer = "{}"
        self.answers: Any = None
        model = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                _reply(
                    self, json.dumps({"models": [{"name": "watcher"}]}).encode(), "application/json"
                )

            def do_POST(self) -> None:
                body = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)))
                reply: dict[str, Any] = {}
                if self.path == "/api/generate":
                    model.asked.append(body)
                    text = model.answers(body) if model.answers else model.answer
                    reply = {"response": text}
                _reply(self, json.dumps(reply).encode(), "application/json")

            def log_message(self, *args: Any) -> None:
                pass

        super().__init__(Handler)


class Sink(_Server):
    """Stands in for anything a node posts or puts to, and keeps every request."""

    def __init__(self) -> None:
        self.requests: list[dict[str, Any]] = []
        sink = self

        class Handler(BaseHTTPRequestHandler):
            def take(self) -> None:
                body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                sink.requests.append(
                    {
                        "method": self.command,
                        "path": self.path,
                        # Header bytes arrive as Latin-1; UTF-8 text is put back together.
                        "headers": {
                            key.lower(): value.encode("latin-1").decode("utf-8", "replace")
                            for key, value in self.headers.items()
                        },
                        "body": body,
                    }
                )
                _reply(self, b'{"ok": true}', "application/json")

            do_POST = take
            do_PUT = take

            def log_message(self, *args: Any) -> None:
                pass

        super().__init__(Handler)

    def to(self, path: str) -> list[dict[str, Any]]:
        return [request for request in self.requests if request["path"] == path]


def picture_in(body: bytes) -> bytes:
    """The JPEG inside a request body (a multipart upload, or the body itself)."""
    start = body.find(b"\xff\xd8")
    end = body.rfind(b"\xff\xd9")
    assert 0 <= start < end, "no JPEG in the request"
    return body[start : end + 2]
