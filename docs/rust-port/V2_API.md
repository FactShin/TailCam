# The v2 API: one settings document per camera

New in TailCam 2.0. The 1.x API (`/api/...`, `/api/v1/...`) keeps working unchanged; this is added
beside it. It exists for two things the 1.x API could not do:

- say everything one camera does in one place, and change it from any node in the fleet;
- say plainly what is analyzing the cameras, and what to do when nothing is.

## Why

In 1.x a camera's behaviour came from three places: its own row (name, size, rotation, a few stream
overrides), the node-wide `[stream]`, `[motion]` and `[detection]` settings, and whatever the device
was physically set to. Motion sensitivity could not differ between two cameras on one node. Exposure,
focus and white balance could not be reached at all.

In v2 each camera has **one document**. Every value in it is concrete: it is what that camera does
right now. Nothing has to be looked up elsewhere to read it.

## Addressing

A camera is addressed by the node that owns it and its id:

```
/api/v2/nodes/{node}/cameras/{camera_id}
```

`{node}` is `local` for the node you are talking to, or a peer's key (the `node_key` in
`/api/hosts`). `{camera_id}` may contain slashes (`/dev/video0`), exactly as in 1.x.

**Any node answers for any camera.** A request for another node's camera is passed on to that node,
so a client never needs the `/proxy/{key}/...` prefix for settings. A camera on a node still running
1.x answers `501` with `"code": "peer_v1"`.

## Routes

| Method | Path | What it does |
|---|---|---|
| GET | `/api/v2/cameras` | Every camera in the fleet with its document. `?scope=local` for this node only. Cameras on 1.x nodes appear with `"api": 1` and the fields 1.x has. |
| GET | `/api/v2/nodes/{node}/cameras/{id}` | One document. |
| PATCH | `/api/v2/nodes/{node}/cameras/{id}` | Change part of it. Answers with the new document. |
| GET | `/api/v2/nodes/{node}/cameras/{id}/capabilities` | What the device offers: formats, sizes, controls. |
| GET | `/api/v2/defaults` | What a camera does until it has a value of its own. |
| PATCH | `/api/v2/defaults` | Change those defaults (admin). |
| GET | `/api/v2/ai` | What analyzes this node's cameras, and the next step for anything that does not. |
| POST | `/api/v2/ai/check` | Run the analysis on one live frame and report each stage. |

Reading needs no role beyond reaching the node, like the 1.x camera routes. Changing a camera needs
the `operator` role; changing the defaults needs `admin`. On a tailnet with no grants set up, and
from the machine itself, you have every role.

## The document

```json
{
  "api": 2,
  "id": "/dev/video0",
  "href": "/api/v2/nodes/local/cameras//dev/video0",
  "node": {"key": "local", "host": "porch-pi", "name": "Porch"},
  "name": "Front door",
  "backend": "v4l2",
  "status": {"state": "online", "fps": 29.8, "error": null, "recording": false},
  "capture": {
    "width": 1920, "height": 1080, "fps": 30, "format": "auto",
    "delivering": {"format": "MJPG", "width": 1920, "height": 1080}
  },
  "orientation": {"rotation": 0, "flip_h": false, "flip_v": false},
  "controls": {"exposure_auto": 1, "exposure_absolute": 156},
  "stream": {"fps": 15, "quality": 80, "max_width": 1280},
  "motion": {
    "enabled": true, "sensitivity": 70, "min_area": 800, "sample_fps": 5,
    "cooldown_seconds": 8.0, "auto_record": true, "record_tail_seconds": 5.0
  },
  "detection": {"enabled": true, "confidence": 0.45, "classes": []},
  "following_defaults": ["stream.fps", "stream.quality", "motion.min_area", "detection.confidence"]
}
```

| Section | Meaning |
|---|---|
| `status` | Read-only. `state` is `online`, `degraded` or `offline`. |
| `capture` | What the device is asked for. `format` is `auto` (the camera's own JPEG first, which fits several cameras on one USB bus and reaches viewers untouched) or `raw` (uncompressed first: no compression artefacts, more USB bandwidth). `delivering` is read-only: what the device actually gives, which can be smaller than asked when a USB bus is full. |
| `orientation` | `rotation` is 0, 90, 180 or 270. |
| `controls` | The device controls set for this camera, by key. Only the ones you have set; see `capabilities` for all of them. They are applied again every time the camera reconnects. |
| `stream` | What every viewer of this camera gets by default. `max_width` 0 means no limit. |
| `motion` | Motion detection for this camera. In 1.x only the on/off switch was per camera. |
| `detection` | Object boxes for this camera. `classes` empty means every class. In 1.x only the on/off switch was per camera. |
| `following_defaults` | The values nobody has set for this camera. They show the node's default and move with it. |

## Changing it

A PATCH changes only what it names.

```bash
curl -X PATCH http://localhost:8088/api/v2/nodes/local/cameras//dev/video0 \
  -H 'Content-Type: application/json' \
  -d '{"motion": {"sensitivity": 80}, "detection": {"classes": ["person", "dog"]}}'
```

- A value sets it for this camera.
- **`null` puts it back**: to following the node's default, or for a device control, to the value the
  device reports as its own default.
- A field that is not there is left alone.
- A name the document does not have is a `422`, not ignored. A typo never looks like success.
- A refused request changes nothing.

`status`, `delivering`, `following_defaults`, `id`, `node` and `href` cannot be changed.

Changing `capture` reopens the device. Changing `motion` restarts that camera's motion detection.

## Device controls

`GET .../capabilities` asks the device itself:

```json
{
  "available": true,
  "reason": null,
  "formats": [
    {"format": "MJPG", "description": "Motion-JPEG", "compressed": true,
     "sizes": [{"width": 1920, "height": 1080, "fps": [30.0, 15.0]}]}
  ],
  "controls": [
    {"name": "brightness", "label": "Brightness", "type": "integer",
     "min": 0, "max": 255, "step": 1, "default": 128, "value": 128,
     "active": true, "read_only": false, "options": []},
    {"name": "exposure_auto", "label": "Exposure, Auto", "type": "menu",
     "min": 0, "max": 3, "step": 1, "default": 3, "value": 3,
     "active": true, "read_only": false,
     "options": [{"value": 1, "label": "Manual Mode"}, {"value": 3, "label": "Aperture Priority Mode"}]}
  ]
}
```

- `name` is the key used in the document's `controls`: the device's label in lower case with
  everything else turned into underscores, the convention of `v4l2-ctl`.
- `type` is `integer`, `boolean` or `menu`. A menu takes one of its `options`.
- `active` is false while another control holds this one: a manual exposure value is inactive while
  exposure is on automatic. Switch the mode first.
- A value outside `min`..`max`, off the `step`, or not among the `options` is a `422` naming the
  control.
- `available` is false, with a `reason`, when the device cannot be asked (unplugged, or a platform
  whose controls are not read yet).

On Linux these are the camera's real V4L2 controls. The built-in test camera has two that change its
picture (`brightness`, `moving_square`), so the whole path can be tried with no hardware.

## Defaults

`GET /api/v2/defaults` returns the `stream`, `motion` and `detection` values a camera uses until it
has its own. They are this node's `[stream]`, `[motion]` and `[detection]` settings, the same ones the
1.x settings pages change. Changing a default moves every camera that follows it, and none that has
its own value.

## The AI view

`GET /api/v2/ai` answers "what is looking at my cameras?":

```json
{
  "summary": "Object boxes and event labels come from the built-in detector.",
  "analysis_role": true,
  "boxes": {"source": "builtin", "note": ""},
  "labels": {"source": "builtin"},
  "sources": {
    "builtin": {"state": "ready", "enabled": true, "engine": "tract", "model": "yolov4-tiny",
                "progress": 100.0, "detail": "", "error": "", "confidence": 0.45, "classes": [],
                "next_step": null},
    "node":    {"state": "off", "configured": "", "base_url": "", "error": "", "next_step": null},
    "ollama":  {"state": "off", "provider": "ollama", "enabled": false,
                "base_url": "http://localhost:11434",
                "model": "moondream", "model_present": false, "installed": [],
                "next_step": "Optional. For event descriptions in plain words, install Ollama ..."},
    "model":   {"state": "none", "selected_id": null, "name": "", "task": "", "next_step": null}
  },
  "cameras": [
    {"id": "/dev/video0", "name": "Front door", "boxes": true, "labels": true, "motion": true,
     "confidence": 0.45, "classes": [], "note": null}
  ]
}
```

There are four things that can analyze a frame, and the view shows each one's state:

| Source | What it is | States |
|---|---|---|
| `builtin` | The detector that ships with TailCam: boxes and labels for 80 everyday classes, no setup. It downloads its model the first time it is needed. | `ready`, `downloading`, `idle`, `off`, `error`, `routed`, `unavailable` |
| `node` | Another TailCam node doing the detection for this one (`[detection] node`), so a small device can stream while a bigger one thinks. | `reachable`, `unreachable`, `off` |
| `ollama` | A vision model, for event descriptions in plain words. Optional. Normally Ollama (`provider` is `ollama`). With the OpenAI-compatible analyzer plugin installed and `[ai] provider = "openai"`, it is that endpoint instead (`provider` is `openai`), and only `ready` and `off` apply: the endpoint may be a paid one, so it is not called just to see whether it answers. An analyzer from a Python plugin works the same way, with the plugin's provider id in `provider`. | `ready`, `model_missing`, `unreachable`, `off`, `unavailable` |
| `model` | A model you trained or imported and made active. | `loaded`, `error`, `none` |

`boxes.source` and `labels.source` say which of them is used right now. Every source that is not
working carries a `next_step`: one sentence saying what to do. `cameras` says, camera by camera,
whether it gets boxes and labels, with a `note` when it does not.

`POST /api/v2/ai/check` with `{"camera_id": "..."}` takes one live frame and runs it through the same
path the overlay and motion events use. It reports what the box stage found and what the label stage
said, with the time each took, so a setup can be proven without waiting for something to walk past.

## Compatibility

- Everything v2 stores for a camera is in that camera's existing settings row, under keys 1.x does
  not have (`controls`, `capture_format`, `motion`, `detection`). A camera nobody has tuned keeps
  the exact row 1.x wrote.
- A node downgraded to 1.x reads the row and ignores those keys.
- The 1.x camera routes show the same camera: a change made through either API is visible in both.
