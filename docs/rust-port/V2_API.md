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
  "watch": {"enabled": false, "classes": ["person"]},
  "following_defaults": ["stream.fps", "stream.quality", "motion.min_area", "detection.confidence",
                         "watch.enabled", "watch.classes"]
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
| `watch` | Smart alerts for this camera (see below): whether its motion is confirmed before it alerts, and what counts as worth an alert. `classes` empty means anything the model can name. Everything else about smart alerts belongs to the node. |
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

## Smart alerts

`GET /api/v2/watch`, `PATCH /api/v2/watch`, `GET /api/v2/events`, `GET /api/v2/events/insights`,
`GET /api/v2/events/{id}/evidence`, `POST /api/v2/events/{id}/describe`.

1.x labels a motion event from its first frame, which is usually the worst one: whatever moved is
only half in view. With smart alerts on, the local model is shown up to eight frames, one after
another, and stops as soon as it has seen something worth an alert in enough of them. The best of
those frames becomes the event's picture and goes out with the alert. Off (the default), a node
treats motion exactly as 1.x does.

The switch and the list of what to watch for are the node's, and each camera follows them until
it is given its own in its settings document (`watch.enabled`, `watch.classes`; `null` hands
either back). A node with smart alerts off can have them on for one camera, and the other way
round; `status.note` says when cameras differ from the node.

```json
{
  "enabled": true,
  "classes": ["person"],
  "frames_required": 2,
  "window_seconds": 2.0,
  "min_confidence": 0.5,
  "only_confirmed": true,
  "recognize": false, "match_threshold": 0.363, "keep_unknown_days": 7,
  "describe": false, "follow_up": true,
  "push": {"server": "", "topic": "", "token_set": false, "link_base": ""},
  "status": {
    "looks_with": "builtin",
    "ready": true,
    "note": "Motion is looked at by the built-in detector for person before it raises an alert.",
    "next_step": ""
  }
}
```

| Setting | Meaning |
|---|---|
| `classes` | What is worth an alert, by the model's own labels. Empty means anything it names. |
| `frames_required`, `window_seconds` | How many frames must show it, and how long to keep looking. |
| `only_confirmed` | Send alerts only for confirmed events. Home Assistant, the event log and plugin hooks hear of every event either way. |
| `push` | The built-in phone push (an ntfy topic). `token` is write-only: the reply says only whether one is set. |

`status.looks_with` names what looks at frames: `builtin`, `model` (one you trained), `node` (the
detection node), or the labelling pipeline (`ollama`) on a node with no source of boxes. A vision
model answers in seconds, so one sighting from it is taken as enough. When nothing can look, events
are not judged and every one still raises an alert: switching this on never silences a node.

`PATCH` takes any subset of the settings; what is left out stays. The settings live in a `[watch]`
section of the settings file, written only once something in it has been changed.

`GET /api/v2/events` lists this node's motion events as `/api/events` does, each with an `insight`
(or `null` where smart alerts were off):

```json
{
  "id": 41, "camera_id": "/dev/video0", "label": "person", "description": "person (92%)",
  "confidence": 0.92, "...": "the other 1.x event fields",
  "insight": {
    "state": "confirmed",
    "source": "builtin",
    "objects": [{"label": "person", "confidence": 0.92, "cx": 0.41, "cy": 0.55, "w": 0.18, "h": 0.62}],
    "people": [],
    "activity": "",
    "has_evidence": true,
    "frames_seen": 3, "frames_with": 2, "confirm_ms": 410,
    "notified": true
  }
}
```

`state` is `confirmed`, `unconfirmed` (looked, and saw nothing worth an alert) or `unjudged`
(nothing could look). The 1.x fields are filled the way 1.x fills them, so a 1.10 hub, the MCP tools
and Home Assistant read the same event and simply get a better label.

### The picture

`GET /api/v2/events/{id}/evidence` is the event's best frame, whole (up to 1280 wide), the same
picture the alert carried. The event's thumbnail stays the small one 1.x serves. Where it is kept:

| This node | The evidence is |
|---|---|
| has a storage policy applied | an artifact (`analysis_evidence`, metadata `role: "evidence"`) placed by the policy, on this node or another, spooled while the owner is away. The URL relays it from wherever it is held. |
| keeps media itself (the storage role, no policy) | a file under `media/evidence/`, removed by retention at the same age as media |
| keeps nothing and has no policy | not kept. The alert still carries it. A node that hands its recordings to a storage node the 1.x way is in this case: apply a storage policy to have pictures follow the clips. |

### The phone push

`push` sets up alerts to a phone through ntfy: a free app for iOS and Android that shows whatever is
published to a topic, through the public server (`server` empty) or one of your own. Pick a topic
nobody could guess, subscribe to it in the app, and save it here. Each alert is published with the
picture attached, high priority for a warning, and a link that opens the events page: `link_base`
when set, else the address this node is reached at. It is a channel like the others (`push` in the
list `/api/notifications` gives, and reached by the test button), and obeys the same filters and
cooldown.

A dashboard showing a whole fleet lists events with `/api/events` as before and asks each node for
the insights of the events it owns: `GET /api/v2/events/insights?ids=41,42` answers
`{"41": {...}}`, leaving out events that have none.

## What is happening

With `describe` on, a confirmed event is also put into words. A label says a person is there; this
asks the vision model what they are doing. One frame cannot show movement, so four frames, taken
about a second apart, are tiled into one picture in reading order, which any vision model can be
shown, and the model is asked for one sentence: "walking down the hallway towards the door",
"looking through a drawer".

- The model is the one the node is already set up with (`/api/v2/ai`): Ollama, or the
  OpenAI-compatible endpoint when that is the provider. An analyzer from a Python plugin answers only
  its own question and cannot be asked this one.
- The alert does not wait for it. It goes out as soon as the event is confirmed; the sentence
  arrives when the model answers and, with `follow_up` on, is sent as a second message under the same
  heading, without the picture and not held back by the cooldown.
- The sentence is the event's `insight.activity`, and becomes the `description` 1.x reads, headed by
  whoever was recognised: `Ada — walking down the hallway towards the door`.
- The model is told not to say who anyone is. Names come only from faces enrolled on the node.

`POST /api/v2/events/{id}/describe` asks again, from the event's evidence picture: the way to try
a different model on something that really happened. 409 when the node holds no picture for the
event or has no vision model, 502 when the model gives no usable answer.

How good the sentence is depends on the model. Small ones say "a person is standing in a room";
larger ones are specific. It is a description, not a fact, and is shown as one.

## People

`/api/v2/people`, `/api/v2/faces`, `/api/v2/recognize`. Off unless `recognize` is switched on in
`/api/v2/watch`.

A person is a name and the faces enrolled for them. A face is found in a picture, turned upright
by its eyes, nose and mouth, and read into 128 numbers, a signature that is close for two pictures
of one person and far apart for two people. Recognising someone is comparing a face's signature
with the signatures enrolled; the line between "the same person" and "someone else" is
`match_threshold` (0.363, the value the model's authors give).

Two open models do it, on the same pure-Rust engine as the built-in detector: YuNet finds faces
(MIT, 0.2 MB) and SFace reads them (Apache-2.0, 37 MB), both from the OpenCV model zoo. They are
fetched the first time they are wanted and checked against a pinned SHA-256. On the same pixels
this build's boxes, points and signatures are OpenCV's own, number for number.

**Nothing leaves the node.** No picture and no signature is sent anywhere. A face's small picture
and its signature are in its database row, so forgetting a person removes everything about them.

| Route | Does |
|---|---|
| `GET /api/v2/people` | Everyone enrolled (`id`, `name`, `faces`, `last_face_ts`), how many faces wait to be named (`unknown`), and `status`: `off`, `idle`, `downloading`, `ready` or `error`, with a `note` and a `next_step`. |
| `POST /api/v2/people` `{"name"}` | Add a person. |
| `PATCH /api/v2/people/{id}` `{"name"}` | Rename. |
| `DELETE /api/v2/people/{id}` | Forget: the person and every face of theirs. |
| `POST /api/v2/people/{id}/faces` | Enrol a photo: the request body is a JPEG, and the largest face in it is taken. 422 when no face is found, 409 while the models are not ready. |
| `GET /api/v2/faces?person_id=` or `?unknown=true` | One person's faces, or the ones nobody has named, newest first. |
| `GET /api/v2/faces/{id}/image` | The face, upright, a 112-pixel JPEG. |
| `POST /api/v2/faces/{id}/assign` `{"person_id"}` | Say whose a face is; `null` makes it nobody's again. This is how a stranger the cameras saw becomes someone they recognise. |
| `DELETE /api/v2/faces/{id}` | Remove one face. |
| `POST /api/v2/recognize` | Whose faces are in a picture (the body, a JPEG): each with its box, and a `name` or `null`. Keeps nothing, unless asked to with `keep=true&camera_id=`, which is how a node that leaves the analysis to this one hands over its strangers. |

In a motion event (smart alerts on, and something watched was a person), the faces in the event's
best frame are looked for, in the whole frame first and then closer in on the person if none is
found. The event's insight lists them:

```json
"people": [
  {"person_id": 3, "name": "Ada", "similarity": 0.74, "face_id": null},
  {"person_id": null, "name": "", "similarity": 0.0, "face_id": 12}
]
```

The alert is headed by who it is: `Ada · Front door`, or `Unknown person · Front door` for a face
nobody is enrolled for. A stranger's face is kept once (one like it that is already waiting is not
kept again) and dropped after `keep_unknown_days` if nobody names it.

Recognition runs where the analysis role is. A camera node that sends its detection to another
node (`[detection] node`) sends its event frames to that node's `/api/v2/recognize` too, so one
node holds the people for the fleet.

Its limits are the usual ones: a face has to be reasonably towards the camera and a few dozen
pixels wide. A camera that looks down on the tops of heads will report people it cannot name.

## Compatibility

- Everything v2 stores for a camera is in that camera's existing settings row, under keys 1.x does
  not have (`controls`, `capture_format`, `motion`, `detection`). A camera nobody has tuned keeps
  the exact row 1.x wrote.
- A node downgraded to 1.x reads the row and ignores those keys.
- The 1.x camera routes show the same camera: a change made through either API is visible in both.
- Event insights, people and faces are kept in tables of their own (`event_insights`, `people`, `faces`). No table or column 1.x reads
  is changed, and a 1.x process opening the database never looks at it.
