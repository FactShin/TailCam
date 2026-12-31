# API reference

TailCam serves a REST API under `/api`, media/stream files under `/stream`,
`/media`, `/timelapse`, and `/events`, a versioned management API under
`/api/v1`, and (when enabled) the [MCP](mcp-overview) endpoint at `/mcp`. The same
dashboard you're reading this in is built entirely on these endpoints.

## System

| Method | Path | Returns |
| --- | --- | --- |
| GET | `/api/system` | Version, host, Tailscale state, URLs, media bytes, hidden count, host profile (`host_model`, `ram_gb`, `low_power`). |
| POST | `/api/system/reload` | Re-scan devices and restart local workers. |
| GET | `/api/update` | Update availability. |
| GET | `/api/hosts` | Local node + peers (with `node_key`). |

## Cameras

| Method | Path | Notes |
| --- | --- | --- |
| GET | `/api/cameras?scope=all\|local` | List cameras. |
| GET | `/api/cameras/{id}` | One camera. |
| PATCH | `/api/cameras/{id}` | Update name/properties/transform/motion/`stream` overrides/`detection_enabled`. |
| POST | `/api/cameras/{id}/restart` | Recover a stuck feed. |
| DELETE | `/api/cameras/{id}` | Hide from discovery. |
| POST | `/api/cameras/refresh` | Discover + restart all. |
| POST | `/api/cameras/restore-hidden` | Un-hide and re-scan. |
| POST | `/api/cameras/{id}/snapshot` | Capture a still. |
| POST | `/api/cameras/{id}/recording/start` | Start recording (here or on the storage node). |
| POST | `/api/cameras/{id}/recording/stop` | Stop recording. |
| POST | `/api/cameras/{id}/detect` | Boxes for the latest frame (cached ~1 s per camera; inactive when detection is off for the camera). |
| POST | `/api/detect-image?mode=detect\|analyze` | Detect/label one uploaded JPEG with this node's pipeline (what a detection node serves). |

## Streaming, storage & fleet capture

| Method | Path | Notes |
| --- | --- | --- |
| GET/POST | `/api/streaming` | Global stream defaults (`fps`, `quality`, `max_width`). |
| GET | `/api/storage?scope=all\|local` | Save location, disk usage, storage node (`node`, `node_online`) and, with `all`, every node's free disk (`nodes`). |
| POST | `/api/storage` | Set `media_dir`, `node` (storage node), auto-record, retention. |
| GET | `/api/fs/browse?path=&show_hidden=` | Sub-folders of a path on this node (folder picker); blank path lists drives/mounts. |
| POST | `/api/remote/{source_key}/cameras/{id}/recording/start\|stop` | Storage-node side: record a peer's camera by pulling its stream. |
| POST | `/api/remote/{source_key}/cameras/{id}/timelapse/start` | Storage-node side: timelapse a peer's camera. |

## Streams & files

| Path | Returns |
| --- | --- |
| `/stream/{id}.mjpg` | Live MJPEG stream. |
| `/stream/{id}/snapshot.jpg` | Latest frame as JPEG. |
| `/media/{id}/file` | Recording/snapshot file. |
| `/media/{id}/thumbnail` | Media thumbnail. |
| `/events/{id}/thumbnail` | Motion-event thumbnail. |
| `/timelapse/{id}/file` | Encoded timelapse video. |
| `/timelapse/{id}/smooth` | Smoothed variant. |

## Events & media

| Method | Path | Notes |
| --- | --- | --- |
| GET | `/api/events` | Motion events (`camera_id`, `limit`, `offset`, `scope`). |
| GET | `/api/media/{id}` | One media record on its owning node. |
| GET | `/api/media` | Media (`camera_id`, `media_type`, `limit`, `offset`, `scope`). |
| DELETE | `/api/media/{id}` | Delete media. |

## Timelapse

`GET/POST /api/timelapse...` — start, stop, encode, smooth, list, delete, and
read analysis events. `GET /api/timelapse` merges every node (`scope=local` for
one node); rows carry `host`, `proxy_prefix`, and `source_host`. See
[Timelapse](timelapse).

`GET /api/timelapse-capabilities` describes only the responding node's configured
printer analyzer and installed postprocessors; it does not probe or load a model.
`GET /api/cameras/{id}/timelapse/preflight` resolves that source camera's current
storage route and reads its execution node's capabilities in one hop. The route
status distinguishes `local`, `reachable`, `unreachable`, and `unknown`.

Event results add `recording_host` and `recording_proxy_prefix` for linked clips.
An empty prefix means this node; `null` with a known owner means unavailable.
Use the recording's prefix, not the event's prefix, when requesting clip media.

## AI

| Method | Path | Notes |
| --- | --- | --- |
| GET | `/api/ai` | Status (enabled, reachable, model, model_present). |
| POST | `/api/ai` | Set enabled/model/base_url. |
| GET | `/api/ai/models` | Installed Ollama models + reachability. |
| POST | `/api/ai/pull` | Download an Ollama model. |
| POST | `/api/ai/load` | Warm a model into memory. |

## Training, datasets & models

`GET/POST /api/training`, `/api/training/collection`, `/api/datasets...`,
`/api/samples...`, `/api/models...`, `/api/training/runs...`. See
[Training](training).

## Home Assistant & HomeKit

| Method | Path | Notes |
| --- | --- | --- |
| GET | `/api/integrations` | Both at once. `homeassistant.link` is the approved connection: state, found homes, cameras. |
| POST | `/api/integrations/homekit` | Set `enabled`, `bridge_name`, `port`, `cameras`, `regenerate_pin`. |
| POST | `/api/integrations/homekit/reset` | Forget the paired home. |
| POST | `/api/integrations/homeassistant` | MQTT settings. |
| POST | `/api/integrations/homeassistant/find` | Look now. `deep` tries the whole local network, `url` one address. |
| POST | `/api/integrations/homeassistant/connect` | `url` and the dashboard's `origin`. Returns `authorize_url`, the page to approve on. |
| POST | `/api/integrations/homeassistant/sync` | Bring Home Assistant up to date. `restore` adds deleted cameras again. |
| POST | `/api/integrations/homeassistant/disconnect` | End the connection. `remove` also deletes what TailCam added. |

See [Home automation](home-automation). Tokens and passwords are never in an answer.

## Versioned management (`/api/v1`)

Node and fleet management with [role](security) enforcement and audit:

| Method | Path | Notes |
| --- | --- | --- |
| GET | `/api/v1/node/health` | Health snapshot. |
| GET | `/api/v1/node/capabilities` | Capabilities + caller principal. |
| GET | `/api/v1/node/audit` | Audit log (admin). |
| POST | `/api/v1/node/actions/reload` | Reload node (admin). |
| * | `/api/v1/fleet/nodes/{node_key}/...` | Same, relayed to any node. |

See [Fleet](fleet) for the relay model.

## MCP

`POST /mcp` — Streamable HTTP MCP endpoint (when `mcp.http_enabled`). See
[MCP overview](mcp-overview).

## Interactive API explorer

TailCam serves the live OpenAPI schema at `/openapi.json`, with interactive
explorers at **`/api-docs`** (Swagger UI) and **`/api-redoc`** (ReDoc). (The
`/docs` path hosts this wiki, so the API docs live under `/api-docs`.)

> The dashboard talks to these endpoints over loopback/the tailnet. There's no
> separate API key — access is governed by Tailscale identity and the
> [role model](security).

## Task readiness

`GET /api/v1/node/capabilities` and
`GET /api/v1/fleet/nodes/{node_key}/capabilities` retain the existing capability
and principal fields. Updated nodes add optional `readiness`: `checked_at` (Unix
seconds), `capacity` (CPU count, total RAM, nullable media free/total bytes and write
access), `probe_supported`, and `tasks`. A task has `id`, `label`, `state`, `code`,
`detail`, and its own observation `checked_at`. States are `ready`, `unavailable`,
`disabled`, and `unchecked`. Missing or null readiness means unknown on older peers.

Ordinary GETs are passive. `?probe=true` requests a bounded, read-only Ollama model
inventory probe, with cached results for 30 seconds and a three-second minimum
probe interval. Cached task timestamps remain unchanged. No model is downloaded,
loaded, or run. A readiness result is not a work admission decision or a capacity
reservation. See [Runtime readiness](configuration).
