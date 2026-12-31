"""The link to Home Assistant: find it, get approved once, keep it up to date.

After the approval TailCam adds each camera as an "MJPEG IP Camera" entry and
registers one device that carries a motion and an online sensor per camera.
Everything TailCam added is remembered in ``homeassistant.json`` (mode 0600, it
holds the approval), and nothing else in Home Assistant is ever changed.
"""

from __future__ import annotations

import base64
import hashlib
import ipaddress
import json
import os
import platform
import secrets
import socket
import tempfile
import threading
import time
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import TYPE_CHECKING, Any
from urllib.parse import urlencode, urlsplit

import httpx

from tailcam import __version__, paths
from tailcam.camera.source import use_synthetic
from tailcam.integrations.base import (
    CameraRef,
    isolated_container,
    lan_ip,
    local_base_url,
    mjpeg_url,
    public_base_url,
    selected_cameras,
    slugify,
    snapshot_url,
)
from tailcam.integrations.ha_client import (
    CommandError,
    HomeAssistant,
    LinkError,
    NeedsApproval,
    Unreachable,
    exchange_code,
    new_client,
    send_webhook,
)
from tailcam.integrations.ha_discovery import (
    FoundHome,
    find_homes,
    find_typed,
    identify,
    resolve,
    same_place,
)
from tailcam.integrations.ha_feed import CameraFeed, nearby
from tailcam.integrations.ha_sensors import SensorSender, sensor_id
from tailcam.logging_setup import get_logger

if TYPE_CHECKING:
    from tailcam.web.context import AppContext

log = get_logger(__name__)

_TICK = 5.0
_SYNC_EVERY = 600.0
_ALIVE_EVERY = 60.0
_RETRY = 20.0
_SEARCH_AGAIN = (60.0, 300.0, 900.0)  # after the 1st, 2nd and every later search
_APPROVAL_SECONDS = 600.0
_CALLBACK = "/api/integrations/homeassistant/callback"
_ENTRIES = "/api/config/config_entries/entry"


@dataclass(frozen=True)
class Route:
    """One way for Home Assistant to fetch this node's pictures."""

    name: str  # this_computer | tailscale | local_network
    base: str


@dataclass
class _Pending:
    """An approval that was started and has not come back yet."""

    url: str
    client_id: str
    verifier: str
    expires: float


def _file() -> Path:
    return paths.config_dir() / "homeassistant.json"


def _own_address(ip: str) -> bool:
    """Whether ``ip`` belongs to this computer: only then can it be bound."""
    try:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
            sock.bind((ip, 0))
        return True
    except OSError:
        return False


def _address_facing(ip: str) -> str:
    """This computer's address on the network that leads to ``ip`` (sends nothing)."""
    try:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
            sock.connect((ip, 9))
            return str(sock.getsockname()[0])
    except OSError:
        return ""


def _plain_local(url: str) -> bool:
    """An unencrypted address made of a private number, such as http://192.168.1.20:8123."""
    parts = urlsplit(url)
    try:
        return parts.scheme == "http" and ipaddress.ip_address(parts.hostname or "").is_private
    except ValueError:
        return False


def _check_origin(origin: str, host_header: str) -> str:
    """The dashboard's own address, as the browser sees it. Home Assistant sends
    the browser back there, so it must be the address this request came to."""
    parts = urlsplit(origin)
    if (
        parts.scheme not in ("http", "https") or not parts.hostname
        or parts.username is not None or parts.path not in ("", "/") or parts.query
        or parts.fragment or parts.netloc.lower() != host_header.strip().lower()
    ):
        raise LinkError("Open the TailCam dashboard in a browser and press Connect there.")
    try:
        ip = ipaddress.ip_address(parts.hostname)
    except ValueError:
        return f"{parts.scheme}://{parts.netloc}"
    if not (ip.is_loopback or ip.is_private or ip.is_link_local):
        # Home Assistant refuses numbers like Tailscale's 100.x.y.z here.
        raise LinkError(
            "Home Assistant cannot send you back to this address. Open TailCam by its name "
            "(the one ending in .ts.net) and press Connect there."
        )
    return f"{parts.scheme}://{parts.netloc}"


class HomeAssistantLink:
    def __init__(self, ctx: AppContext) -> None:
        self._ctx = ctx
        self._state = self._load()
        self._work = threading.RLock()  # one job with Home Assistant at a time
        self._find_lock = threading.Lock()
        self._save_lock = threading.Lock()
        self._saved = ""
        self._wake = threading.Event()
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None
        self._pending: dict[str, _Pending] = {}
        self._api: HomeAssistant | None = None
        self._webhook_client: httpx.Client | None = None
        self._feed: CameraFeed | None = None
        self._sender = SensorSender(
            self._sensor_sources, self._post_states,
            lambda: ctx.config.homeassistant.motion_reset_seconds,
        )
        self._found: list[FoundHome] = []
        self._searches = 0
        self._searching = False
        self._next_search = 0.0
        self._find_problem = ""
        self._next_sync = 0.0
        self._next_alive = 0.0
        self._failures = 0  # in a row, talking to Home Assistant
        self._moved = ""  # where it seems to be now, while it does not answer
        self._last_sync: str | None = None
        self._problem = ""
        self._feed_problem = ""
        self._sensors = False
        self._waits = 0  # syncs in a row that found the sensor part not loaded
        self._cameras_state: dict[str, tuple[str, str]] = {}  # id -> (state, problem)
        self._synced: dict[str, str] | None = None  # id -> name at the last sync

    # -- what is remembered ------------------------------------------------
    @staticmethod
    def _load() -> dict[str, Any]:
        try:
            state = json.loads(_file().read_text(encoding="utf-8"))
        except FileNotFoundError:
            state = None
        except (OSError, ValueError) as exc:
            log.warning("homeassistant.json is not readable (%s)", type(exc).__name__)
            state = None
        return {"cameras": {}, **(state if isinstance(state, dict) else {})}

    def _save(self) -> None:
        path = _file()
        with self._save_lock:
            text = json.dumps(self._state, indent=1)
            if text == self._saved:
                return  # spare the SD card
            path.parent.mkdir(parents=True, exist_ok=True)
            # mkstemp creates the file readable by this user only.
            fd, tmp = tempfile.mkstemp(dir=str(path.parent), prefix=f".{path.name}.")
            try:
                with os.fdopen(fd, "w", encoding="utf-8") as fh:
                    fh.write(text)
                os.replace(tmp, path)
                self._saved = text
            except BaseException:
                Path(tmp).unlink(missing_ok=True)
                raise

    @property
    def _linked(self) -> bool:
        return bool(self._state.get("refresh_token"))

    @property
    def _home(self) -> dict[str, str]:
        return self._state.get("home") or {}

    @property
    def _records(self) -> dict[str, dict[str, Any]]:
        """What TailCam added, per camera id."""
        return self._state["cameras"]

    def _cameras(self) -> list[CameraRef]:
        """This node's cameras. The made-up one that stands in when no camera is
        plugged in stays out of people's homes."""
        made_up = {
            c.descriptor.id for c in self._ctx.manager.list()
            if c.descriptor.backend == "synthetic" and not use_synthetic()
        }
        return [c for c in selected_cameras(self._ctx, []) if c.id not in made_up]

    def _online(self, camera_id: str) -> bool:
        return self._ctx.manager.status(camera_id).value == "online"

    # -- life --------------------------------------------------------------
    def _search_by_itself(self) -> bool:
        return (
            self._ctx.config.homeassistant.discover
            and os.environ.get("TAILCAM_HOMEASSISTANT", "").strip().lower()
            not in ("0", "false", "no", "off")
        )

    def start(self) -> None:
        if self._ctx.has_role("capture") and (
            self._search_by_itself() or self._linked or self._records
        ):
            self._ensure_thread()

    def _ensure_thread(self) -> None:
        if self._thread is None or not self._thread.is_alive():
            self._stop.clear()
            self._thread = threading.Thread(target=self._run, name="ha-link", daemon=True)
            self._thread.start()

    def stop(self) -> None:
        self._stop.set()
        self._wake.set()
        if self._thread is not None:
            self._thread.join(timeout=3.0)
            self._thread = None
        self._sender.stop()
        if self._feed is not None:
            self._feed.stop()
            self._feed = None
        self._drop_api()
        if self._webhook_client is not None:
            self._webhook_client.close()
            self._webhook_client = None

    def _run(self) -> None:
        while not self._stop.is_set():
            try:
                self._tick()
            except Exception:
                log.exception("Home Assistant link")
            self._wake.wait(_TICK)
            self._wake.clear()

    def _tick(self) -> None:
        now = time.monotonic()
        with self._work:
            moved = self._tend_feed()
        if self._linked:
            if self._failures == 0 and (moved or self._cameras_changed()):
                self._next_sync = 0.0
            if now >= self._next_sync:
                self._sync()
            elif self._failures == 0 and now >= self._next_alive:
                self._next_alive = now + _ALIVE_EVERY
                with new_client(5.0) as client:
                    if identify(self._home.get("url", ""), client) is None:
                        self._sync()
        elif self._search_by_itself() and now >= self._next_search:
            self.find()

    def _cameras_changed(self) -> bool:
        if self._synced is None:
            return False  # the first sync is due anyway
        if {c.id: c.name for c in self._cameras()} != self._synced:
            return True
        return any(
            state == "pending" and self._online(cid)
            for cid, (state, _) in self._cameras_state.items()
        )

    # -- finding -----------------------------------------------------------
    def find(self, *, deep: bool = False, url: str | None = None) -> None:
        with self._find_lock:
            self._searching = True
            try:
                if url and url.strip():
                    home = find_typed(url)
                    others = [f for f in self._found if not same_place(f.url, home.url)]
                    self._found = [home, *others]
                else:
                    found = find_homes(self._tailnet, deep=deep)
                    with new_client(3.0) as client:
                        # One search can miss a home. Keep it while it still answers.
                        found += [
                            old for old in self._found
                            if not any(f.id == old.id or same_place(f.url, old.url) for f in found)
                            and identify(old.url, client)
                        ]
                    self._found = found
                    after = _SEARCH_AGAIN[min(self._searches, len(_SEARCH_AGAIN) - 1)]
                    self._searches += 1
                    self._next_search = time.monotonic() + after
                self._find_problem = ""
            except LinkError as exc:
                self._find_problem = str(exc)
            finally:
                self._searching = False

    def _tailnet(self) -> list[str]:
        return [p.dns_name for p in self._ctx.tailscale.peers() if p.online]

    def _follow(self) -> None:
        """Home Assistant may have got another address from the router: offer it.

        Any device on the network can announce itself as this home, so the
        approval is never sent there. The person has to approve again.
        """
        home = self._home
        if not home.get("id") or not _plain_local(home["url"]):
            return
        self._moved = ""
        for found in find_homes():
            if found.id == home["id"] and found.url != home["url"] and _plain_local(found.url):
                self._found = [found, *(f for f in self._found if f.url != found.url)]
                self._moved = found.url

    # -- approval ----------------------------------------------------------
    def begin_connect(self, url: str, origin: str, host: str) -> str:
        """Returns the address of Home Assistant's own approval page."""
        origin = _check_origin(origin, host)
        with new_client(5.0) as client:
            found = identify(url.rstrip("/"), client) or find_typed(url).url
            try:
                resp = client.get(f"{found}/auth/providers")
            except httpx.HTTPError:
                raise LinkError("Home Assistant stopped answering. Try again.") from None
            if resp.status_code == 400 and "onboarding_required" in resp.text:
                raise LinkError(
                    f"Home Assistant is not set up yet. Open {found} and create your account "
                    "there, then press Connect again."
                )
        now = time.monotonic()
        self._pending = {k: p for k, p in self._pending.items() if p.expires > now}
        while len(self._pending) >= 10:
            self._pending.pop(next(iter(self._pending)))
        state, verifier = secrets.token_urlsafe(32), secrets.token_urlsafe(64)
        client_id = f"{origin}/"
        self._pending[state] = _Pending(found, client_id, verifier, now + _APPROVAL_SECONDS)
        digest = hashlib.sha256(verifier.encode()).digest()
        return f"{found}/auth/authorize?" + urlencode({
            "response_type": "code", "client_id": client_id,
            "redirect_uri": origin + _CALLBACK, "state": state,
            "code_challenge": base64.urlsafe_b64encode(digest).rstrip(b"=").decode(),
            "code_challenge_method": "S256",
        })

    def finish_connect(self, *, state: str, code: str, error: str) -> bool:
        """The browser came back from the approval page."""
        pending = self._pending.pop(state, None)
        if pending is None or pending.expires < time.monotonic():
            if not self._linked:
                self._find_problem = "That approval is too old. Press Connect again."
            return False
        if error or not code:
            self._find_problem = "Home Assistant was not approved. Press Connect to try again."
            return False
        try:
            with new_client() as client:
                tokens = exchange_code(
                    client, pending.url, pending.client_id, code, pending.verifier
                )
        except LinkError as exc:
            self._find_problem = str(exc)
            return False
        with self._work:
            if self._linked:
                self._revoke()
            self._drop_api()
            known = next((f for f in self._found if f.url == pending.url), None)
            same = self._home.get("url") == pending.url
            self._state.update(
                refresh_token=tokens["refresh_token"], client_id=pending.client_id,
                lost="", fresh=True, home={
                    "id": known.id if known else self._home.get("id", "") if same else "",
                    "name": known.name if known else self._home.get("name", "") if same
                    else "Home Assistant",
                    "url": pending.url, "version": known.version if known else "",
                },
            )
            self._save()
            self._find_problem = self._problem = ""
            self._last_sync, self._synced, self._cameras_state = None, None, {}
            self._failures, self._moved, self._next_sync = 0, "", 0.0
        log.info("Home Assistant approved TailCam")
        self._ensure_thread()
        self._wake.set()
        return True

    def disconnect(self, *, remove: bool = False) -> None:
        with self._work:
            note = ""
            if remove and self._linked:
                self._remove_everything()
            elif remove and self._state.get("lost"):
                raise LinkError(
                    "Home Assistant no longer accepts TailCam, so nothing can be removed there. "
                    "Press Connect to approve it again, then disconnect."
                )
            if self._linked:
                self._sender.stop()
                if not self._revoke():
                    note = (
                        "Home Assistant did not answer, so it still lists this approval. You can "
                        "delete it there, in your profile under Security."
                    )
            if remove:
                self._state = {"cameras": {}}
                _file().unlink(missing_ok=True)
                self._saved = ""
            else:
                # Keep the notes: the cameras stay in Home Assistant, still need
                # the feed, and are recognised if it is connected again.
                self._state.update(refresh_token="", lost="")
                self._save()
            self._drop_api()
            self._sensors, self._problem, self._find_problem = False, "", note
            self._last_sync, self._synced, self._cameras_state = None, None, {}
            self._next_search = 0.0
            self._tend_feed()
        self._wake.set()

    def _remove_everything(self) -> None:
        mine = [r["entry_id"] for r in self._records.values() if r.get("entry_id")]
        if app := (self._state.get("app") or {}).get("entry_id"):
            mine.append(app)
        try:
            with self._signed_in() as api:
                there = {e["entry_id"] for e in api.json("GET", _ENTRIES)}
                for entry_id in mine:
                    if entry_id in there:
                        api.delete_entry(entry_id)
        except Unreachable:
            raise LinkError(
                "Home Assistant is not answering, so TailCam cannot remove its cameras there. "
                "Try again when it is running."
            ) from None

    def _revoke(self) -> bool:
        try:
            self._signed_in().revoke()
            return True
        except LinkError:
            return False

    def _signed_in(self) -> HomeAssistant:
        if self._api is None:
            self._api = HomeAssistant(
                self._home["url"], self._state["client_id"], self._state["refresh_token"]
            )
        return self._api

    def _drop_api(self) -> None:
        api, self._api = self._api, None
        if api is not None:
            api.close()

    # -- keeping Home Assistant up to date ---------------------------------
    def sync_now(self, *, restore: bool = False) -> None:
        self._sync(restore=restore)

    def _sync(self, *, restore: bool = False) -> None:
        with self._work:
            if not self._linked:
                return
            wait = _SYNC_EVERY
            try:
                with self._signed_in() as api:
                    ready = self._sync_with(api, restore)
                self._failures, self._moved, self._problem = 0, "", ""
                self._waits = self._waits + 1 if ready is None else 0
                if 0 < self._waits <= 12:
                    wait = 10.0
                elif self._waits:
                    self._problem = (
                        "The cameras are in Home Assistant, but the motion sensors are not: its "
                        "mobile_app integration is off. It is part of default_config in "
                        "configuration.yaml."
                    )
                self._last_sync = datetime.now(timezone.utc).isoformat(timespec="seconds")
                self._next_alive = time.monotonic() + _ALIVE_EVERY
            except NeedsApproval as exc:
                log.warning("Home Assistant needs a new approval")
                self._sensors = False
                self._drop_api()
                self._state.update(refresh_token="", lost=str(exc))
                self._sender.stop()
            except LinkError as exc:
                self._failures += 1
                self._problem, wait = str(exc), _RETRY
                if self._failures == 1:
                    log.info("Home Assistant is not reachable; retrying quietly")
            self._next_sync = time.monotonic() + wait
            self._save()
            self._tend_feed()
            if self._failures and self._failures % 6 == 0:
                self._follow()

    def _sync_with(self, api: HomeAssistant, restore: bool) -> bool | None:
        """Returns None when something is not ready and should be tried again soon."""
        config = api.json("GET", "/api/config")
        if config.get("state", "RUNNING") != "RUNNING":
            raise Unreachable("Home Assistant is still starting. TailCam keeps trying.")
        self._state["home"] = {
            **self._home, "name": config.get("location_name") or "Home Assistant",
            "version": config.get("version", ""),
        }
        if not api.command("auth/current_user").get("is_admin"):
            self._revoke()
            raise NeedsApproval(
                "That Home Assistant account is not an administrator. Press Connect and sign in "
                "with an administrator account."
            )
        entries = {e["entry_id"]: e for e in api.json("GET", _ENTRIES)}
        app = self._state.setdefault("app", {})
        if self._state.get("fresh"):
            mine = [app.get("entry_id"), *(r.get("entry_id") for r in self._records.values())]
            if not any(entry_id in entries for entry_id in mine):
                # Another home, or everything was deleted there: start over.
                self._state["cameras"] = {}
                app.clear()
            self._state["fresh"] = False
        self._sync_cameras(api, entries, restore)
        ready = self._sync_sensors(api, entries, app, restore)
        self._sensors = bool(ready)
        self._synced = {c.id: c.name for c in self._cameras()}
        return ready

    def _sync_cameras(
        self, api: HomeAssistant, entries: dict[str, dict], restore: bool
    ) -> None:
        records = self._records
        for camera_id in [c for c in records if c in self._ctx.config.cameras.hidden]:
            # Deleted in TailCam: delete the entry TailCam made for it.
            entry_id = records[camera_id].get("entry_id")
            if entry_id in entries:
                api.delete_entry(entry_id)
            del records[camera_id]
        entities = {
            e["config_entry_id"]: e for e in api.command("config/entity_registry/list")
            if e.get("platform") == "mjpeg"
        }
        unreachable: set[str] = set()  # addresses Home Assistant could not open just now
        for cam in self._cameras():
            record = records.get(cam.id)
            if record is not None and (
                record.get("removed")
                or (record.get("entry_id") and record["entry_id"] not in entries)
            ):
                if not restore:
                    # Someone deleted it in Home Assistant. Leave it that way.
                    record["removed"] = True
                    self._cameras_state[cam.id] = ("removed", "")
                    continue
                record = None
            elif record is not None and restore and not record.get("entry_id"):
                record = None
            if record is None:
                records.pop(cam.id, None)  # so it is still added if it is off right now
            try:
                if record is None:
                    if not self._online(cam.id):
                        self._cameras_state[cam.id] = (
                            "pending", "This camera is off. It is added when it is back."
                        )
                        continue
                    record = records[cam.id] = self._add_camera(api, cam, unreachable)
                    self._save()
                elif (
                    record.get("entry_id") and self._online(cam.id)
                    and not entries[record["entry_id"]].get("disabled_by")
                    and not self._shows_picture(api, entities.get(record["entry_id"]))
                ):
                    self._repoint_camera(api, cam, record, unreachable)
                self._name_camera(api, cam, record)
                self._cameras_state[cam.id] = ("added", "")
            except (NeedsApproval, Unreachable):
                raise
            except LinkError as exc:
                self._cameras_state[cam.id] = ("failed", str(exc))

    @staticmethod
    def _shows_picture(api: HomeAssistant, entity: dict | None) -> bool:
        """Whether Home Assistant gets this camera's picture right now."""
        if entity is None or entity.get("disabled_by"):
            return True  # switched off in Home Assistant; not ours to judge
        resp = api.request("GET", f"/api/camera_proxy/{entity['entity_id']}", timeout=20.0)
        return resp.status_code == 404 or resp.content.startswith(b"\xff\xd8")

    def _add_camera(
        self, api: HomeAssistant, cam: CameraRef, unreachable: set[str]
    ) -> dict[str, Any]:
        form = api.open_form("mjpeg")
        done = False
        try:
            route, result = self._submit(api, form, cam, unreachable)
            done = True
        finally:
            if not done:
                api.drop_form(form)
        record: dict[str, Any] = {"entry_id": "", "route": route.name, "base": route.base}
        if result["type"] != "abort":
            record["entry_id"] = result["result"]["entry_id"]
            return record
        # Home Assistant already has an entry with this very address.
        record["name"] = cam.name
        if route.name == "local_network":
            # Only TailCam knows the feed's password, so an earlier install made that
            # entry, and it still has the password from back then.
            record["entry_id"] = self._entry_for(api, mjpeg_url(route.base, cam.id))
            record["entity_named"] = True
            self._repoint_camera(api, cam, record, unreachable)
        return record  # without an entry_id: the person added it by hand

    def _entry_for(self, api: HomeAssistant, url: str) -> str:
        # The router can give one TailCam computer's old address to another, and camera
        # ids are alike on both, so the entry also has to carry this computer's name.
        name = ""
        for entry in api.json("GET", _ENTRIES):
            if entry["domain"] == "mjpeg":
                has = api.options(entry["entry_id"])
                if has.get("mjpeg_url") == url:
                    if has.get("username") == self._feed_user():
                        return entry["entry_id"]
                    name = f', "{entry["title"]}"'
        raise LinkError(
            f"Home Assistant already has a camera with this computer's address{name}. If it is an "
            "old one, delete it there, under Settings, Devices & services, MJPEG IP Camera. "
            "Then try again."
        )

    def _repoint_camera(
        self, api: HomeAssistant, cam: CameraRef, record: dict[str, Any], unreachable: set[str]
    ) -> None:
        form = api.open_form(record["entry_id"], options=True)
        done = False
        try:
            route, _ = self._submit(api, form, cam, unreachable)
            done = True
        finally:
            if not done:
                api.drop_form(form)
        record.update(route=route.name, base=route.base)

    def _submit(
        self, api: HomeAssistant, form: str, cam: CameraRef, unreachable: set[str]
    ) -> tuple[Route, dict[str, Any]]:
        """Offer the camera's address over each route until Home Assistant, which
        fetches the picture before it accepts, says yes."""
        trouble = ""
        for route in self._routes():
            if route.base in unreachable:
                continue
            local = route.name == "local_network"
            if local:
                try:
                    self._start_feed()
                except LinkError as exc:
                    trouble = str(exc)
                    continue
            result = api.submit_form(form, {
                "mjpeg_url": mjpeg_url(route.base, cam.id),
                "still_image_url": snapshot_url(route.base, cam.id),
                "username": self._feed_user() if local else "",
                "password": self._feed_password() if local else "",
                "verify_ssl": True,
            })
            if result.get("type") in ("create_entry", "abort"):
                return route, result
            errors = result.get("errors") or {}
            if "already_configured" in errors.values():
                raise LinkError("Another entry in Home Assistant already shows this camera.")
            if "still_image_url" in errors:
                raise LinkError("This camera gives no picture right now. TailCam tries again.")
            unreachable.add(route.base)
        if trouble:
            raise LinkError(trouble)
        if isolated_container():
            raise LinkError(
                "Home Assistant cannot reach TailCam inside its container. Start the container "
                "with host networking, then try again."
            )
        raise LinkError(
            "Home Assistant cannot reach this computer to get the picture. Run "
            "`tailcam network-setup` on this computer, then try again."
        )

    def _name_camera(self, api: HomeAssistant, cam: CameraRef, record: dict[str, Any]) -> None:
        """Give the entry the camera's name, and the first time a short entity id.
        A name someone changes in Home Assistant is kept."""
        if not record.get("entry_id"):
            return
        if record.get("name") != cam.name:
            api.command("config_entries/update", entry_id=record["entry_id"], title=cam.name)
            record["name"] = cam.name
        if record.get("entity_named"):
            return
        entities = api.command("config/entity_registry/list")
        entity = next((e for e in entities if e["config_entry_id"] == record["entry_id"]), None)
        if entity is None:
            return
        taken = {e["entity_id"] for e in entities}
        base = f"camera.{slugify(cam.name)}"
        new_id = next(n for n in (base, *(f"{base}_{i}" for i in range(2, 200))) if n not in taken)
        try:
            api.command(
                "config/entity_registry/update", entity_id=entity["entity_id"],
                new_entity_id=new_id,
            )
        except CommandError as exc:
            log.debug("naming the entity in Home Assistant: %s", exc)
        record["entity_named"] = True

    # -- how Home Assistant reaches the pictures ---------------------------
    def _routes(self) -> list[Route]:
        """Best first; the one already in use comes before all others."""
        routes = []
        ip = resolve(urlsplit(self._home["url"]).hostname or "")
        if ip and _own_address(ip):
            routes.append(Route("this_computer", local_base_url(self._ctx)))
        if self._ctx.served and (base := public_base_url(self._ctx)).startswith("https://"):
            routes.append(Route("tailscale", base))
        if feed_ip := self._feed_ip():
            port = self._ctx.config.homeassistant.feed_port
            routes.append(Route("local_network", f"http://{feed_ip}:{port}"))
        in_use = self._route_in_use()
        return sorted(routes, key=lambda r: r.name != in_use)

    def _route_in_use(self) -> str:
        return next((
            r["route"] for r in list(self._records.values())
            if r.get("route") and not r.get("removed")
        ), "")

    def _feed_ip(self) -> str:
        ip = resolve(urlsplit(self._home.get("url", "")).hostname or "")
        facing = _address_facing(ip) if ip else ""
        if facing and nearby(facing) and not facing.startswith("127."):
            return facing
        return lan_ip()

    def _feed_user(self) -> str:
        return slugify(self._device_name())

    def _feed_password(self) -> str:
        if not self._state.get("feed_password"):
            self._state["feed_password"] = secrets.token_urlsafe(32)
            self._save()
        return self._state["feed_password"]

    def _start_feed(self) -> bool:
        """Have the feed listen on the right address. True when that changed."""
        ip = self._feed_ip()
        port = self._ctx.config.homeassistant.feed_port
        feed = self._feed
        if feed is not None and feed.running and (feed.ip, feed.port) == (ip, port):
            return False
        if feed is not None:
            self._feed = None
            feed.stop()
        self._feed = CameraFeed(self._ctx, ip, port, self._feed_password())
        return feed is not None and feed.ip != ip

    def _tend_feed(self) -> bool:
        """Run the feed exactly while cameras in Home Assistant use it, on this
        computer's current address. True when that address changed."""
        used = any(
            r.get("route") == "local_network" and not r.get("removed")
            for r in self._records.values()
        )
        moved, problem = False, ""
        if used:
            if not self._feed_ip():
                return False  # no network right now; look again on the next tick
            try:
                moved = self._start_feed()
            except LinkError as exc:
                problem = str(exc)
        elif self._feed is not None:
            self._feed.stop()
            self._feed = None
        if problem != self._feed_problem:
            self._feed_problem = problem
            if problem:
                log.warning("%s", problem)
            else:
                self._next_sync = 0.0  # it works again: check the cameras now
        return moved

    # -- sensors -----------------------------------------------------------
    def _sensor_sources(self) -> dict[str, tuple[bool, bool, bool]]:
        ctx = self._ctx
        return {
            c.id: (self._online(c.id), ctx.motion_enabled(c.id), ctx.motion_active(c.id))
            for c in self._cameras()
        }

    def motion(self, camera_id: str, label: str | None, confidence: float | None) -> None:
        if self._sensors:
            self._sender.motion(camera_id, label, confidence)

    def _webhook(self, kind: str, data: Any) -> Any:
        """The answer, or None when Home Assistant did not take it (it answers an
        empty 200 while the part that listens is still loading)."""
        url = self._home.get("url")
        webhook_id = (self._state.get("app") or {}).get("webhook_id")
        # Whoever knows the id can control the home it belongs to. After an approval it
        # waits until that home has shown to be the same one (_sync_with).
        if not webhook_id or not url or self._state.get("fresh"):
            return None
        if self._webhook_client is None:
            self._webhook_client = new_client(5.0)
        try:
            resp = send_webhook(self._webhook_client, url, webhook_id, kind, data)
            if resp.status_code == 410:  # the device was deleted in Home Assistant
                self._next_sync = 0.0
            return resp.json()
        except (httpx.HTTPError, ValueError):
            return None

    def _post_states(self, states: list[dict[str, Any]]) -> bool:
        if not self._linked or (self._stop.is_set() and self._failures):
            return True  # nobody to tell; do not hold up a restart
        if self._webhook("update_sensor_states", states):
            return True
        if self._failures == 0:
            self._next_alive = 0.0  # find out now whether Home Assistant is there
            self._wake.set()
        return False

    def _mqtt_covers(self, entries: dict[str, dict]) -> bool:
        """The MQTT publisher already puts the same sensors into Home Assistant."""
        mqtt = self._ctx.ha_mqtt
        return bool(mqtt is not None and mqtt.connected) and any(
            e.get("domain") == "mqtt" and e.get("state") == "loaded" for e in entries.values()
        )

    def _sync_sensors(
        self, api: HomeAssistant, entries: dict[str, dict], app: dict[str, Any], restore: bool
    ) -> bool | None:
        """True: the sensors are there. False: not wanted. None: try again soon."""
        if app.get("entry_id") and app["entry_id"] not in entries:
            app["removed"] = True
        if app.get("removed") and restore:
            app.clear()
        entry = entries.get(app.get("entry_id", ""), {})
        if app.get("removed") or entry.get("disabled_by") or (
            not app.get("webhook_id") and self._mqtt_covers(entries)
        ):
            self._sender.stop()
            return False
        if not app.get("webhook_id") and not self._register_device(api, app):
            return None
        if not app.get("entry_id") and not self._finish_device(api, app):
            return None
        registered: dict[str, str] = app.setdefault("sensors", {})
        cameras = self._cameras()
        for camera_id in [c for c in registered if c in self._ctx.config.cameras.hidden]:
            self._delete_sensors(api, app, camera_id)
            del registered[camera_id]
        self._sender.refresh()
        for cam in cameras:
            if registered.get(cam.id) == cam.name and not restore:
                continue
            for kind, device_class in (("motion", "motion"), ("online", "connectivity")):
                sensor = sensor_id(cam.id, kind)
                if not self._webhook("register_sensor", {
                    "name": f"{cam.name} {kind}", "type": "binary_sensor", "unique_id": sensor,
                    "device_class": device_class, "icon": None,
                    "state": self._sender.state(sensor), "attributes": {"camera_id": cam.id},
                }):
                    return None
            registered[cam.id] = cam.name
        self._sender.start()
        self._sender.resend()
        return True

    def _device_name(self) -> str:
        host = (self._ctx.config.node.name or self._ctx.local_host or platform.node()).split(".")[0]
        return f"TailCam {host}".strip()

    def _register_device(self, api: HomeAssistant, app: dict[str, Any]) -> bool:
        resp = api.request("POST", "/api/mobile_app/registrations", timeout=30.0, json={
            "app_id": "tailcam", "app_name": "TailCam", "app_version": __version__,
            "device_id": self._ctx.node_id, "device_name": self._device_name(),
            "manufacturer": "TailCam", "model": "TailCam",
            "os_name": platform.system() or "unknown",
            # Called optional by Home Assistant, but it fails without it.
            "os_version": platform.release() or "unknown", "supports_encryption": False,
        })
        if resp.status_code != 201:  # not loaded yet: up to a minute after a start
            return False
        app["webhook_id"] = resp.json()["webhook_id"]
        self._save()
        return True

    def _finish_device(self, api: HomeAssistant, app: dict[str, Any]) -> bool:
        """Learn which entry is TailCam's device, and switch off the phone part:
        Home Assistant gives every app a location tracker and hangs it on the
        person who approved. A camera computer has no use for either."""
        config = self._webhook("get_config", {})
        if not config:
            return False
        device = next((
            d for d in api.command("config/device_registry/list")
            if d["id"] == config.get("hass_device_id")
        ), None)
        if device is None:
            return False
        app["entry_id"] = device["config_entries"][0]
        self._state["home"] = {**self._home, "id": config.get("instance_id") or self._home["id"]}
        self._save()
        try:
            tracker = next((
                e["entity_id"] for e in api.command("config/entity_registry/list")
                if e["config_entry_id"] == app["entry_id"]
                and e["entity_id"].startswith("device_tracker.")
            ), None)
            if tracker:
                api.command(
                    "config/entity_registry/update", entity_id=tracker, disabled_by="user"
                )
                for person in api.command("person/list")["storage"]:
                    if tracker in person["device_trackers"]:
                        api.command(
                            "person/update", person_id=person["id"], device_trackers=[
                                t for t in person["device_trackers"] if t != tracker
                            ],
                        )
        except CommandError as exc:
            log.debug("switching off the location tracker: %s", exc)
        return True

    def _delete_sensors(self, api: HomeAssistant, app: dict[str, Any], camera_id: str) -> None:
        mine = {f"{app['webhook_id']}_{sensor_id(camera_id, k)}" for k in ("motion", "online")}
        for entity in api.command("config/entity_registry/list"):
            if entity["config_entry_id"] == app["entry_id"] and entity["unique_id"] in mine:
                api.command("config/entity_registry/remove", entity_id=entity["entity_id"])

    # -- status ------------------------------------------------------------
    def status(self) -> dict[str, Any]:
        problem = self._find_problem
        lost = self._state.get("lost") or ""
        if not self._ctx.has_role("capture"):
            state = "not_found"
            problem = (
                "This TailCam has no cameras of its own. Connect Home Assistant on the computer "
                "the cameras are plugged into."
            )
        elif self._linked:
            if self._failures:
                state, problem = "unreachable", self._problem
                if self._moved:
                    problem = (
                        f"Home Assistant seems to have a new address: {self._moved}. If that is "
                        "right, press Connect next to it and approve TailCam again."
                    )
            else:
                state = "connected" if self._last_sync else "connecting"
                problem = self._feed_problem or self._problem or problem
        elif lost:
            state, problem = "needs_approval", problem or lost
        elif self._found:
            state = "found"
        elif self._searching or (
            self._thread is not None and self._searches == 0 and self._search_by_itself()
        ):
            state = "searching"
        else:
            state = "not_found"
            if not problem and isolated_container():
                problem = (
                    "TailCam runs in a container that cannot see your home network. Type Home "
                    "Assistant's address."
                )
        shown = self._linked or bool(lost)
        home = self._home if shown else {}
        return {
            "state": state,
            "auto_search": self._search_by_itself(),
            "found": [f.__dict__ for f in self._found],
            "home": {k: home.get(k, "") for k in ("name", "url", "version")} if home else None,
            "problem": problem,
            "route": self._route_in_use() if shown else "",
            "feed_port": self._ctx.config.homeassistant.feed_port,
            "sensors": self._linked and self._sensors,
            "last_sync": self._last_sync,
            "cameras": [
                {"camera_id": c.id, "name": c.name, "state": s, "problem": p}
                for c in (self._cameras() if self._linked else [])
                for s, p in [self._cameras_state.get(c.id, ("pending", ""))]
            ],
        }
