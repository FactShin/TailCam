"""A stand-in for Home Assistant: just the calls a TailCam node makes to it.

It behaves like the real one where that matters to a node: one-time codes with
PKCE, 401 for accounts that are no administrator, an empty 200 from a webhook
nobody listens to, 410 for a deleted device, and a camera form that fetches the
picture itself before it accepts an address.

Only the standard library is used, so the suite's requirements stay what they
were. That includes the websocket, which is a few dozen lines of RFC 6455.
"""

from __future__ import annotations

import base64
import hashlib
import json
import re
import struct
import threading
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from itertools import count
from typing import Any
from urllib.parse import parse_qsl, unquote, urlsplit

_WEBSOCKET_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


def fetch(url: str, username: str = "", password: str = "", timeout: float = 5.0) -> bytes | None:
    """The start of what ``url`` gives, or None: how Home Assistant tries an address."""
    request = urllib.request.Request(url)
    if username or password:
        login = base64.b64encode(f"{username}:{password}".encode()).decode()
        request.add_header("Authorization", f"Basic {login}")
    # Never through a proxy: these are addresses on this computer.
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(request, timeout=timeout) as response:
            return response.read(4096)
    except (urllib.error.URLError, OSError, ValueError):
        return None


class HomeAssistant:
    """One Home Assistant, at ``url``. The attributes are what a test reads and sets."""

    def __init__(self) -> None:
        self.state, self.admin, self.onboarded, self.mobile_app = "RUNNING", True, True, True
        self.codes: dict[str, dict[str, str]] = {}  # code -> client_id, challenge
        self.tokens: dict[str, str] = {}  # refresh token -> client_id
        self.entries: dict[str, dict[str, Any]] = {
            "sun": {
                "entry_id": "sun",
                "domain": "sun",
                "title": "Sun",
                "state": "loaded",
                "disabled_by": None,
            },
        }
        self.entities: dict[str, dict[str, Any]] = {}
        self.options: dict[str, dict[str, Any]] = {}  # entry id -> what its form was given
        self.webhooks: dict[str, str] = {}  # webhook id -> entry id ("" once deleted)
        self.sensors: dict[str, dict[str, Any]] = {}  # unique id -> state
        self.sensor_registrations: list[dict[str, Any]] = []  # as sent, in order
        self.persons = [{"id": "me", "name": "Me", "device_trackers": ["device_tracker.phone"]}]
        self.forms: dict[str, str] = {}  # open form -> entry id, "" for a new one
        # The form that adds a camera asks for its name and is refused without
        # one (a real Home Assistant 2026.2.3 answers 400 "expected str"). False
        # lets a form without a name through, titled with its address.
        self.asks_for_name = True
        self.offered: list[dict[str, Any]] = []  # every camera form a node sent
        self.registrations: list[dict[str, Any]] = []
        self.commands: list[dict[str, Any]] = []  # websocket commands, in order
        self.requests: list[tuple[str, str]] = []  # (method, path) of every HTTP request
        # Addresses this Home Assistant cannot reach, by their start: a test's
        # way of putting it on another computer.
        self.unreachable: tuple[str, ...] = ()
        self._ids = count(1)
        self._lock = threading.RLock()
        home = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args: Any) -> None:
                pass

            def _send(self, status: int, body: Any = None) -> None:
                raw = b"" if body is None else json.dumps(body).encode()
                self.send_response(status)
                if body is not None:
                    self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def _handle(self) -> None:
                body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                path = unquote(urlsplit(self.path).path)
                home.requests.append((self.command, path))
                if path == "/api/websocket" and self.command == "GET":
                    home._websocket(self)
                    return
                with home._lock:
                    status, answer = home._http(
                        self.command, path, body, self.headers.get("Authorization", "")
                    )
                if isinstance(answer, bytes):
                    self.send_response(status)
                    self.send_header("Content-Type", "image/jpeg")
                    self.send_header("Content-Length", str(len(answer)))
                    self.end_headers()
                    self.wfile.write(answer)
                else:
                    self._send(status, answer)

            do_GET = do_POST = do_DELETE = _handle

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.port = self.server.server_port
        self.url = f"http://127.0.0.1:{self.port}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()

    # -- what a person does in Home Assistant ----------------------------------
    def approve(self, authorize_url: str) -> str:
        """Press "approve" on the page at ``authorize_url``. Returns the address
        Home Assistant then sends the browser to."""
        parts = urlsplit(authorize_url)
        assert f"{parts.scheme}://{parts.netloc}" == self.url and parts.path == "/auth/authorize"
        query = dict(parse_qsl(parts.query))
        assert query["response_type"] == "code" and query["code_challenge_method"] == "S256"
        # Home Assistant only sends a browser back to the site that asked.
        assert query["redirect_uri"].startswith(query["client_id"]), query
        code = f"code{next(self._ids)}"
        self.codes[code] = {"client_id": query["client_id"], "sha": query["code_challenge"]}
        return f"{query['redirect_uri']}?code={code}&state={query['state']}"

    def delete(self, entry_id: str) -> None:
        """Delete an entry, as its owner would under Devices & services."""
        with self._lock:
            del self.entries[entry_id]
            self.options.pop(entry_id, None)
            for entity in [e for e, v in self.entities.items() if v["config_entry_id"] == entry_id]:
                del self.entities[entity]
            self.webhooks = {w: "" if e == entry_id else e for w, e in self.webhooks.items()}

    def of(self, domain: str) -> list[dict[str, Any]]:
        return [entry for entry in self.entries.values() if entry["domain"] == domain]

    def cameras(self) -> dict[str, dict[str, Any]]:
        """The cameras that were added, by title, each with what its form was given."""
        return {entry["title"]: self.options[entry["entry_id"]] for entry in self.of("mjpeg")}

    def entity_of(self, entry_id: str) -> str:
        return next(e for e, v in self.entities.items() if v["config_entry_id"] == entry_id)

    # -- the inside -------------------------------------------------------------
    def _entry(self, domain: str, title: str) -> str:
        entry_id = f"entry{next(self._ids)}"
        self.entries[entry_id] = {
            "entry_id": entry_id,
            "domain": domain,
            "title": title,
            "state": "loaded",
            "disabled_by": None,
        }
        return entry_id

    def _entity(
        self, entity_id: str, entry_id: str, platform: str, unique_id: str, named: str | None = None
    ) -> None:
        self.entities[entity_id] = {
            "entity_id": entity_id,
            "config_entry_id": entry_id,
            "platform": platform,
            "unique_id": unique_id,
            "disabled_by": None,
            # What its owner called it, and what it called itself.
            "name": None,
            "original_name": named,
        }

    def shown(self, sensor: str) -> str | None:
        """The name Home Assistant shows for one of the app's sensors."""
        entity = next(e for e in self.entities.values() if e["unique_id"].endswith("_" + sensor))
        return entity["name"] or entity["original_name"]

    def _signed_in(self, header: str) -> bool:
        return header.removeprefix("Bearer access-") in self.tokens

    def _reaches(self, url: str) -> bool:
        return not url.startswith(self.unreachable) if self.unreachable else True

    def _check(self, data: dict[str, Any]) -> dict[str, str]:
        """What the real camera form says about an address: it tries both."""
        login = (data.get("username") or "", data.get("password") or "")
        video = fetch(data["mjpeg_url"], *login) if self._reaches(data["mjpeg_url"]) else None
        if video is None:
            return {"mjpeg_url": "cannot_connect"}
        still = fetch(data["still_image_url"], *login)
        if still is None or not still.startswith(b"\xff\xd8"):
            return {"still_image_url": "cannot_connect"}
        return {}

    def _http(self, method: str, path: str, body: bytes, authorization: str) -> tuple[int, Any]:
        if path.startswith("/api/") and not path.startswith("/api/webhook/"):
            needs_admin = path.startswith("/api/config/config_entries")
            if not self._signed_in(authorization) or (needs_admin and not self.admin):
                return 401, None
        route = (method, path)
        if route == ("GET", "/manifest.json"):
            return 200, {"name": "Home Assistant"}
        if route == ("GET", "/auth/providers"):
            if self.onboarded:
                return 200, {"providers": []}
            return 400, {"code": "onboarding_required"}
        if route == ("POST", "/auth/token"):
            form = dict(parse_qsl(body.decode()))
            client_id, refresh_token = form["client_id"], form.get("refresh_token", "")
            if form["grant_type"] == "authorization_code":
                known = self.codes.pop(form["code"], None)
                digest = hashlib.sha256(form["code_verifier"].encode()).digest()
                sha = base64.urlsafe_b64encode(digest).rstrip(b"=").decode()
                if known != {"client_id": client_id, "sha": sha}:
                    return 400, {"error": "invalid_request"}
                refresh_token = f"refresh{next(self._ids)}"
                self.tokens[refresh_token] = client_id
            elif self.tokens.get(refresh_token) != client_id:
                return 400, {"error": "invalid_grant"}
            return 200, {
                "access_token": f"access-{refresh_token}",
                "expires_in": 1800,
                "refresh_token": refresh_token,
            }
        if route == ("POST", "/auth/revoke"):
            self.tokens.pop(dict(parse_qsl(body.decode()))["token"], None)
            return 200, None
        if route == ("GET", "/api/config"):
            return 200, {"state": self.state, "location_name": "My Home", "version": "2026.12.4"}
        if route == ("GET", "/api/config/config_entries/entry"):
            return 200, list(self.entries.values())
        if method == "DELETE" and path.startswith("/api/config/config_entries/entry/"):
            entry_id = path.rsplit("/", 1)[1]
            if entry_id not in self.entries:
                return 404, {}
            self.delete(entry_id)
            return 200, {}
        for base in ("/api/config/config_entries/flow", "/api/config/config_entries/options/flow"):
            if route == ("POST", base):
                flow_id = f"flow{next(self._ids)}"
                handler = json.loads(body)["handler"]
                self.forms[flow_id] = entry_id = handler if "options" in base else ""
                return 200, {
                    "flow_id": flow_id,
                    "type": "form",
                    "step_id": "init" if entry_id else "user",
                    "data_schema": self._fields(entry_id),
                }
            if path.startswith(base + "/"):
                flow_id = path.rsplit("/", 1)[1]
                if method == "DELETE":
                    self.forms.pop(flow_id)
                    return 200, {}
                if method == "POST":
                    return self._submit(flow_id, json.loads(body))
        if method == "GET" and path.startswith("/api/camera_proxy/"):
            entity = self.entities.get(path.rsplit("/", 1)[1])
            if entity is None:
                return 404, None
            has = self.options[entity["config_entry_id"]]
            login = (has.get("username") or "", has.get("password") or "")
            still = (
                fetch(has["still_image_url"], *login) if self._reaches(has["mjpeg_url"]) else None
            )
            return (200, still) if still else (500, None)
        if route == ("POST", "/api/mobile_app/registrations"):
            if not self.mobile_app:
                return 404, None
            registration = json.loads(body)
            self.registrations.append(registration)
            entry_id = self._entry("mobile_app", registration["device_name"])
            webhook_id = f"webhook-{next(self._ids)}"
            self.webhooks[webhook_id] = entry_id
            tracker = f"device_tracker.{entry_id}"
            self._entity(tracker, entry_id, "mobile_app", tracker)
            self.persons[0]["device_trackers"].append(tracker)
            return 201, {"webhook_id": webhook_id}
        if method == "POST" and path.startswith("/api/webhook/"):
            return self._webhook(path.rsplit("/", 1)[1], json.loads(body))
        return 404, None

    def _fields(self, entry_id: str) -> list[dict[str, Any]]:
        """A camera form as the real one describes itself: adding a camera
        (no entry yet) asks for a name, changing one does not."""
        now = self.options.get(entry_id, {})

        def optional(name: str) -> dict[str, Any]:
            return {
                "type": "string",
                "name": name,
                "description": {"suggested_value": now.get(name)},
                "required": False,
                "optional": True,
            }

        fields: list[dict[str, Any]] = [
            {
                "type": "string",
                "name": "mjpeg_url",
                "required": True,
                "default": now.get("mjpeg_url"),
            },
            optional("still_image_url"),
            optional("username"),
            {
                "type": "string",
                "name": "password",
                "required": False,
                "optional": True,
                "default": now.get("password", ""),
            },
            {
                "type": "boolean",
                "name": "verify_ssl",
                "required": False,
                "optional": True,
                "default": now.get("verify_ssl", True),
            },
        ]
        if not entry_id:
            name: dict[str, Any] = {"type": "string", "name": "name"}
            if self.asks_for_name:
                name.update(required=True, default=None)
            else:
                name.update(required=False, optional=True)
            fields.insert(0, name)
        return fields

    def _submit(self, flow_id: str, data: dict[str, Any]) -> tuple[int, dict[str, Any]]:
        self.offered.append(data)
        entry_id = self.forms[flow_id]
        # "User input malformed", in the real one's words.
        listed = [field["name"] for field in self._fields(entry_id)]
        extra = [f"extra keys not allowed @ data['{key}']" for key in data if key not in listed]
        if extra:
            return 400, {"errors": {"base": extra}}
        for field in self._fields(entry_id):
            if field["required"] and not isinstance(data.get(field["name"]), str):
                return 400, {"errors": {field["name"]: "expected str"}}
        errors = self._check(data)
        if errors:
            return 200, {
                "type": "form",
                "flow_id": flow_id,
                "data_schema": self._fields(entry_id),
                "errors": errors,
            }
        del self.forms[flow_id]
        has = {key: value for key, value in data.items() if key != "name"}
        if not entry_id:
            if any(other["mjpeg_url"] == has["mjpeg_url"] for other in self.options.values()):
                return 200, {"type": "abort", "reason": "already_configured"}
            # Titled with the name it was given, else with its address; the
            # entity is named after the title, with a number when that is taken.
            title = data.get("name") or has["mjpeg_url"]
            entry_id = self._entry("mjpeg", title)
            slug = re.sub(r"[^a-z0-9]+", "_", title.lower()).strip("_") or "unnamed"
            taken = set(self.entities)
            entity = f"camera.{slug}"
            number = 1
            while entity in taken:
                number += 1
                entity = f"camera.{slug}_{number}"
            self._entity(entity, entry_id, "mjpeg", entry_id)
        self.options[entry_id] = has
        return 200, {"type": "create_entry", "result": {"entry_id": entry_id}}

    def _webhook(self, webhook_id: str, body: dict[str, Any]) -> tuple[int, Any]:
        entry_id = self.webhooks.get(webhook_id)
        if not self.mobile_app or entry_id is None:
            return 200, None  # the real one answers an empty 200 to a webhook nobody knows
        if not entry_id:
            return 410, None
        data = body["data"]
        if body["type"] == "get_config":
            return 200, {"hass_device_id": f"dev-{entry_id}", "instance_id": "home-id"}
        if body["type"] == "register_sensor":
            self.sensor_registrations.append(data)
            self.sensors[data["unique_id"]] = data
            # A sensor that registers again keeps the name it is shown under:
            # the real one (2026.2.3) stores the new name and its running
            # entity puts the first one straight back.
            entity_id = f"binary_sensor.{data['unique_id']}"
            if entity_id not in self.entities:
                self._entity(
                    entity_id,
                    entry_id,
                    "mobile_app",
                    f"{webhook_id}_{data['unique_id']}",
                    named=f"{self.entries[entry_id]['title']} {data['name']}",
                )
            return 201, {"success": True}
        assert body["type"] == "update_sensor_states", body["type"]
        out = {}
        for state in data:
            known = state["unique_id"] in self.sensors
            if known:
                self.sensors[state["unique_id"]] = {**self.sensors[state["unique_id"]], **state}
            out[state["unique_id"]] = {"success": known}
        return 200, out

    def _command(self, message: dict[str, Any]) -> Any:
        kind = message["type"]
        self.commands.append(message)
        if kind == "auth/current_user":
            return {"is_admin": self.admin}
        if kind == "config_entries/update":
            self.entries[message["entry_id"]]["title"] = message["title"]
        elif kind == "config/entity_registry/list":
            return list(self.entities.values())
        elif kind == "config/entity_registry/update":
            entity = self.entities.pop(message["entity_id"])
            entity["entity_id"] = message.get("new_entity_id", message["entity_id"])
            entity["disabled_by"] = message.get("disabled_by", entity["disabled_by"])
            entity["name"] = message.get("name", entity["name"])
            self.entities[entity["entity_id"]] = entity
        elif kind == "config/entity_registry/remove":
            del self.entities[message["entity_id"]]
        elif kind == "config/device_registry/list":
            return [
                {"id": f"dev-{entry['entry_id']}", "config_entries": [entry["entry_id"]]}
                for entry in self.of("mobile_app")
            ]
        elif kind == "person/list":
            return {"storage": self.persons, "config": []}
        elif kind == "person/update":
            person = next(p for p in self.persons if p["id"] == message["person_id"])
            person["device_trackers"] = message["device_trackers"]
        else:
            raise AssertionError(f"the real one may not know {kind}")
        return None

    # -- the websocket ----------------------------------------------------------
    def _websocket(self, handler: BaseHTTPRequestHandler) -> None:
        key = handler.headers.get("Sec-WebSocket-Key", "")
        accept = base64.b64encode(hashlib.sha1((key + _WEBSOCKET_GUID).encode()).digest()).decode()
        handler.send_response(101, "Switching Protocols")
        handler.send_header("Upgrade", "websocket")
        handler.send_header("Connection", "Upgrade")
        handler.send_header("Sec-WebSocket-Accept", accept)
        handler.end_headers()
        handler.close_connection = True

        def send(message: Any) -> None:
            raw = json.dumps(message).encode()
            head = bytes([0x81])
            if len(raw) < 126:
                head += bytes([len(raw)])
            elif len(raw) < 65536:
                head += bytes([126]) + struct.pack(">H", len(raw))
            else:
                head += bytes([127]) + struct.pack(">Q", len(raw))
            handler.wfile.write(head + raw)
            handler.wfile.flush()

        def receive() -> Any:
            """The next text message, or None once the other end is gone."""
            while True:
                head = handler.rfile.read(2)
                if len(head) < 2:
                    return None
                opcode, length = head[0] & 0x0F, head[1] & 0x7F
                if length == 126:
                    (length,) = struct.unpack(">H", handler.rfile.read(2))
                elif length == 127:
                    (length,) = struct.unpack(">Q", handler.rfile.read(8))
                mask = handler.rfile.read(4) if head[1] & 0x80 else b""
                raw = handler.rfile.read(length)
                if mask:
                    raw = bytes(byte ^ mask[i % 4] for i, byte in enumerate(raw))
                if opcode == 0x8:  # close
                    return None
                if opcode == 0x9:  # ping: answer, and keep waiting
                    handler.wfile.write(bytes([0x8A, len(raw)]) + raw)
                    handler.wfile.flush()
                    continue
                if opcode == 0x1:
                    return json.loads(raw)

        try:
            send({"type": "auth_required"})
            login = receive()
            if login is None:
                return
            if not self._signed_in(f"Bearer {login.get('access_token', '')}"):
                send({"type": "auth_invalid"})
                return
            send({"type": "auth_ok"})
            while (message := receive()) is not None:
                with self._lock:
                    result = self._command(message)
                send({"id": message["id"], "type": "result", "success": True, "result": result})
        except OSError:
            pass
