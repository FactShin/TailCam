"""A small stand-in for Home Assistant: just the calls TailCam makes.

It behaves like the real one where that matters: one-time codes with PKCE, 401
for accounts that are no administrator, an empty 200 from a webhook nobody
listens to, 410 for a deleted device, and forms that check the picture first.
"""

from __future__ import annotations

import base64
import hashlib
import json
import socket
import threading
import time
from collections.abc import Callable
from itertools import count
from typing import Any
from urllib.parse import parse_qsl

import uvicorn
from fastapi import FastAPI, Request, Response, WebSocket, WebSocketDisconnect
from fastapi.responses import JSONResponse

PICTURE = b"\xff\xd8" + b"0" * 5000


class FakeHA:
    def __init__(self) -> None:
        self.state, self.admin, self.onboarded, self.mobile_app = "RUNNING", True, True, True
        self.codes: dict[str, dict[str, str]] = {}  # code -> client_id, challenge
        self.tokens: dict[str, str] = {}  # refresh token -> client_id
        self.entries: dict[str, dict[str, Any]] = {
            "sun": {"entry_id": "sun", "domain": "sun", "title": "Sun", "state": "loaded",
                    "disabled_by": None},
        }
        self.entities: dict[str, dict[str, Any]] = {}
        self.options: dict[str, dict[str, Any]] = {}  # entry id -> what the form was given
        self.webhooks: dict[str, str] = {}  # webhook id -> entry id ("" once deleted)
        self.webhooks_called: set[str] = set()
        self.sensors: dict[str, dict[str, Any]] = {}  # unique id -> state
        self.persons = [{"id": "me", "name": "Me", "device_trackers": ["device_tracker.phone"]}]
        self.forms: dict[str, str] = {}  # open form -> entry id, "" for a new one
        self.offered: list[dict[str, Any]] = []
        # Says like the real form what is wrong with an address: {} or {field: error}.
        self.check: Callable[[dict[str, Any]], dict[str, str]] = lambda data: {}
        self.shows_pictures = True
        self._ids = count(1)

        sock = socket.create_server(("127.0.0.1", 0))
        self.port = sock.getsockname()[1]
        self.url = f"http://127.0.0.1:{self.port}"
        self._server = uvicorn.Server(uvicorn.Config(self._app(), log_config=None, lifespan="off"))
        self._thread = threading.Thread(target=self._server.run, kwargs={"sockets": [sock]})
        self._thread.start()
        while not self._server.started:
            time.sleep(0.01)

    def stop(self) -> None:
        self._server.should_exit = self._server.force_exit = True
        self._thread.join(5)

    # -- what a person does in Home Assistant ------------------------------
    def approve(self, query: dict[str, str]) -> str:
        code = f"code{next(self._ids)}"
        self.codes[code] = {"client_id": query["client_id"], "sha": query["code_challenge"]}
        return code

    def delete(self, entry_id: str) -> None:
        del self.entries[entry_id]
        self.options.pop(entry_id, None)
        for entity in [e for e, v in self.entities.items() if v["config_entry_id"] == entry_id]:
            del self.entities[entity]
        self.webhooks = {w: "" if e == entry_id else e for w, e in self.webhooks.items()}

    def of(self, domain: str) -> list[dict[str, Any]]:
        return [e for e in self.entries.values() if e["domain"] == domain]

    def titles(self) -> set[str]:
        return {e["title"] for e in self.of("mjpeg")}

    # -- the inside --------------------------------------------------------
    def _entry(self, domain: str, title: str) -> str:
        entry_id = f"entry{next(self._ids)}"
        self.entries[entry_id] = {"entry_id": entry_id, "domain": domain, "title": title,
                                  "state": "loaded", "disabled_by": None}
        return entry_id

    def _entity(self, entity_id: str, entry_id: str, platform: str, unique_id: str) -> None:
        self.entities[entity_id] = {"entity_id": entity_id, "config_entry_id": entry_id,
                                    "platform": platform, "unique_id": unique_id,
                                    "disabled_by": None}

    def _signed_in(self, header: str) -> bool:
        return header.removeprefix("Bearer access-") in self.tokens

    def _app(self) -> FastAPI:
        app = FastAPI()

        @app.middleware("http")
        async def gate(request: Request, call_next: Any) -> Response:
            path = request.url.path
            if path.startswith("/api/") and not path.startswith("/api/webhook/"):
                needs_admin = path.startswith("/api/config/config_entries")
                if not self._signed_in(request.headers.get("authorization", "")) or (
                    needs_admin and not self.admin
                ):
                    return Response(status_code=401)
            return await call_next(request)

        @app.get("/manifest.json")
        def manifest() -> dict:
            return {"name": "Home Assistant"}

        @app.get("/auth/providers")
        def providers() -> Response:
            if self.onboarded:
                return JSONResponse({"providers": []})
            return JSONResponse({"code": "onboarding_required"}, 400)

        @app.post("/auth/token")
        async def token(request: Request) -> Response:
            form = dict(parse_qsl((await request.body()).decode()))
            client_id, refresh_token = form["client_id"], form.get("refresh_token", "")
            if form["grant_type"] == "authorization_code":
                known = self.codes.pop(form["code"], None)
                verifier = form["code_verifier"].encode()
                sha = base64.urlsafe_b64encode(hashlib.sha256(verifier).digest())
                if known != {"client_id": client_id, "sha": sha.rstrip(b"=").decode()}:
                    return JSONResponse({"error": "invalid_request"}, 400)
                refresh_token = f"refresh{next(self._ids)}"
                self.tokens[refresh_token] = client_id
            elif self.tokens.get(refresh_token) != client_id:
                return JSONResponse({"error": "invalid_grant"}, 400)
            return JSONResponse({"access_token": f"access-{refresh_token}", "expires_in": 1800,
                                 "refresh_token": refresh_token})

        @app.post("/auth/revoke")
        async def revoke(request: Request) -> Response:
            self.tokens.pop(dict(parse_qsl((await request.body()).decode()))["token"], None)
            return Response()

        @app.get("/api/config")
        def config() -> dict:
            return {"state": self.state, "location_name": "My Home", "version": "2026.12.4"}

        @app.get("/api/config/config_entries/entry")
        def entries() -> list:
            return list(self.entries.values())

        @app.delete("/api/config/config_entries/entry/{entry_id}")
        def delete(entry_id: str) -> Response:
            if entry_id not in self.entries:
                return JSONResponse({}, 404)
            self.delete(entry_id)
            return JSONResponse({})

        @app.post("/api/config/config_entries/flow")
        @app.post("/api/config/config_entries/options/flow")
        def open_form(body: dict, request: Request) -> dict:
            flow_id = f"flow{next(self._ids)}"
            self.forms[flow_id] = entry_id = (
                body["handler"] if "options" in request.url.path else ""
            )
            now = self.options.get(entry_id, {})
            return {"flow_id": flow_id, "type": "form", "data_schema": [
                {"name": "mjpeg_url", "required": True, "type": "string",
                 "default": now.get("mjpeg_url")},
                {"name": "username", "optional": True, "type": "string",
                 "description": {"suggested_value": now.get("username")}},
            ]}

        @app.delete("/api/config/config_entries/flow/{flow_id}")
        @app.delete("/api/config/config_entries/options/flow/{flow_id}")
        def drop(flow_id: str) -> dict:
            self.forms.pop(flow_id)
            return {}

        @app.post("/api/config/config_entries/flow/{flow_id}")
        @app.post("/api/config/config_entries/options/flow/{flow_id}")
        def submit(flow_id: str, data: dict) -> dict:
            self.offered.append(data)
            entry_id = self.forms[flow_id]
            errors = self.check(data)
            if errors:
                return {"type": "form", "flow_id": flow_id, "errors": errors}
            del self.forms[flow_id]
            if not entry_id:
                if any(o["mjpeg_url"] == data["mjpeg_url"] for o in self.options.values()):
                    return {"type": "abort", "reason": "already_configured"}
                entry_id = self._entry("mjpeg", data["mjpeg_url"])
                self._entity(f"camera.{entry_id}", entry_id, "mjpeg", entry_id)
            self.options[entry_id] = data
            return {"type": "create_entry", "result": {"entry_id": entry_id}}

        @app.get("/api/camera_proxy/{entity_id}")
        def picture(entity_id: str) -> Response:
            if entity_id not in self.entities:
                return Response(status_code=404)
            return Response(PICTURE) if self.shows_pictures else Response(status_code=500)

        @app.post("/api/mobile_app/registrations")
        def register(body: dict) -> Response:
            if not self.mobile_app:
                return Response(status_code=404)
            entry_id = self._entry("mobile_app", body["device_name"])
            webhook_id = f"webhook-{next(self._ids)}"
            self.webhooks[webhook_id] = entry_id
            tracker = f"device_tracker.{entry_id}"
            self._entity(tracker, entry_id, "mobile_app", tracker)
            self.persons[0]["device_trackers"].append(tracker)
            return JSONResponse({"webhook_id": webhook_id}, 201)

        @app.post("/api/webhook/{webhook_id}")
        def webhook(webhook_id: str, body: dict) -> Response:
            self.webhooks_called.add(webhook_id)
            entry_id = self.webhooks.get(webhook_id)
            if not self.mobile_app or entry_id is None:
                return Response(status_code=200)
            if not entry_id:
                return Response(status_code=410)
            data = body["data"]
            if body["type"] == "get_config":
                return JSONResponse({"hass_device_id": f"dev-{entry_id}", "instance_id": "home-id"})
            if body["type"] == "register_sensor":
                self.sensors[data["unique_id"]] = data
                self._entity(f"binary_sensor.{data['unique_id']}", entry_id, "mobile_app",
                             f"{webhook_id}_{data['unique_id']}")
                return JSONResponse({"success": True}, 201)
            out = {}
            for state in data:
                known = state["unique_id"] in self.sensors
                if known:
                    self.sensors[state["unique_id"]] = {**self.sensors[state["unique_id"]], **state}
                out[state["unique_id"]] = {"success": known}
            return JSONResponse(out)

        @app.websocket("/api/websocket")
        async def ws(sock: WebSocket) -> None:
            await sock.accept()
            await sock.send_json({"type": "auth_required"})
            login = await sock.receive_json()
            if not self._signed_in(f"Bearer {login['access_token']}"):
                await sock.send_json({"type": "auth_invalid"})
                return
            await sock.send_json({"type": "auth_ok"})
            try:
                while True:
                    msg = await sock.receive_json()
                    result = self._command(msg)
                    # Through a copy: the real one never hands out its own lists.
                    await sock.send_text(json.dumps(
                        {"id": msg["id"], "type": "result", "success": True, "result": result}
                    ))
            except WebSocketDisconnect:
                pass

        return app

    def _command(self, msg: dict[str, Any]) -> Any:
        kind = msg["type"]
        if kind == "auth/current_user":
            return {"is_admin": self.admin}
        if kind == "config_entries/update":
            self.entries[msg["entry_id"]]["title"] = msg["title"]
        elif kind == "config/entity_registry/list":
            return list(self.entities.values())
        elif kind == "config/entity_registry/update":
            entity = self.entities.pop(msg["entity_id"])
            entity["entity_id"] = msg.get("new_entity_id", msg["entity_id"])
            entity["disabled_by"] = msg.get("disabled_by", entity["disabled_by"])
            self.entities[entity["entity_id"]] = entity
        elif kind == "config/entity_registry/remove":
            del self.entities[msg["entity_id"]]
        elif kind == "config/device_registry/list":
            return [{"id": f"dev-{e['entry_id']}", "config_entries": [e["entry_id"]]}
                    for e in self.of("mobile_app")]
        elif kind == "person/list":
            return {"storage": self.persons, "config": []}
        elif kind == "person/update":
            person = next(p for p in self.persons if p["id"] == msg["person_id"])
            person["device_trackers"] = msg["device_trackers"]
        else:
            raise AssertionError(f"the real one may not know {kind}")
        return None
