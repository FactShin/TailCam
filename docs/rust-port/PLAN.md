# TailCam → Rust: conversion plan

## In short

- **Verdict:** do not convert the repository in one pass. Build the contract kit first, then build
  one module at a time against it, each phase gated by tests.
- **End state:** one native `tailcam` binary with the dashboard embedded, a drop-in upgrade for 1.10,
  plus an optional Python sidecar for model training, VLM labelers, Python plugins and HomeKit.
- **First shippable milestone:** a Rust camera-only node that today's Python hub and storage nodes
  already know how to use. About a quarter of the port.
- **Biggest traps:** almost no existing test can check a Rust server; `main` is the live update
  channel for every installed node; the database, config and fleet protocol must stay compatible.
- **Where it stands:** see Status below. Every role is ported and the Rust binary works as any node
  of a fleet next to Python nodes. On top of the port, 2.0 adds smart alerts: motion confirmed by
  the local model, alerts on a phone, who it is and what they are doing. What remains needs real
  hardware, accounts or signing keys, and is listed under Status.

## Status

Updated 2027-01-01. The gate for every row is `rust/conformance-gate.txt`: the conformance files
the Rust binary is held to in CI.

| Area | State |
|---|---|
| Contract kit | **Done.** `contract/` and `conformance/` are in this repository. The suite passes against Python 1.10.1, the release on `main`, and detects 23 of 23 deliberately broken variants. The kit follows `main`: when 1.10.1 fixed a snapshot of an unwatched camera returning an old picture (and this build got the same fix), the contract was regenerated and the suite gained a test that holds both builds to it, with a variant that puts the old behaviour back. |
| Spine: config, database, router, security, identity, node management, embedded dashboard, `setup` and `run` | **Done.** Boot, security, identity and router files pass. |
| Live video: capture pipeline, synthetic camera, V4L2, MJPEG stream, snapshots, camera settings | **Done** for the v1 API. Camera and stream files pass. V4L2 is written and unit-tested but has not run on a physical camera. |
| Fleet: peer discovery, aggregation, reverse proxy, management relay | **Done.** |
| Recording and snapshots, locally and delegated to a storage node | **Done.** Media file passes. |
| Motion detection, event log, motion clips | **Done.** Events get a thumbnail, a clip, a label and an alert. |
| Timelapse: capture, encode, smoothing, delegation, preflight | **Done.** Timelapse file passes. |
| Three-node fleet | Passes with the Rust binary as the camera node, the storage node, the hub, or all three, next to Python 1.10 nodes. |
| Unified storage (catalog, locations, policy, transfers, outbound queue, migration; 29 routes) | **Done** as a service: the storage file passes, and transfers were checked over real HTTP in every direction between Rust and Python 1.10 nodes. With a policy applied, everything a node produces is an artifact the policy places: snapshots, recordings (manual, motion, and made for a peer), timelapses with their frames and videos, and every thumbnail, with the same kinds, metadata, aliases and gallery rows as 1.10, and work that needs local files happens in a workspace with a byte budget. Driven side by side with Python in six scenarios (one node through every producer, a full, unplugged and absent destination, and restarts: 194 steps; delegation to a storage node: 25; three nodes with the owner down and back: 45; overrides by kind and camera: 64; mixed fleets in both directions; a node handed from one implementation to the other and back: 209 each way). What was left behind (rows, aliases, reservations, files) never differed. Nine replies did, and each is accounted for in DIFFERENCES.md. `conformance/test_producers.py` holds 18 tests of it. Python's own leaks on this path (workspaces an interrupted timelapse never gives back, old videos left in the catalog when a timelapse is encoded again) are reproduced, not fixed, so that the two can share a database. |
| Notifications (Discord, Telegram, webhook) and Home Assistant over MQTT | **Done.** Request bodies and the MQTT packet sequence were compared byte for byte with what Python sends. Not yet tried against a real broker or a real Discord or Telegram. |
| Settings pages | AI, detection, notifications and integrations **done**. Plugins **done**: the registry, checksum-verified install, enable, remove, and the four published plugins (ntfy, Slack, motion event log, OpenAI-compatible analyzer) built in natively. Any other Python plugin runs in the Python add-on's plugin host (a child process, started only when one is installed), with any Python 3.9+ on the machine; without one the responses say why it is not running. Agent access **done**. HomeKit **done**, through the Python add-on. |
| Analysis role (built-in detector, Ollama, detection node, inference routing) | **Done.** The built-in detector is YOLOv4-tiny from the official weights, checked against a pinned SHA-256 and run on a pure-Rust engine: no OpenCV. On sample photos it finds the same objects as OpenCV with boxes within about 1%, in about 120 ms a frame on one core where OpenCV takes about 100 ms on the same machine. Trained `.pt` models wait for the Python add-on. A timelapse started with analysis on has its frames looked at by the local model for a failed print, on its own thread, newest frame first; a test with a stand-in model passes on both implementations. |
| Smart alerts (new in 2.0, off until switched on) | **Done**, server and dashboard. Motion is confirmed before it alerts: up to eight frames in two seconds go through whatever the node detects with (a trained model, a detection node, the built-in detector, or the vision model), an event is confirmed when enough of them show something watched for, and the clearest frame is kept. The alert carries that frame, full size and from memory, so a camera-only node sends pictures too. Unconfirmed motion is logged without an alert. With nothing to look with, events are not judged and every one alerts. `conformance/test_watch.py` holds 12 tests of it, with stand-ins for the model and the receivers. Each camera follows the node's switch and watch list or has its own, in its settings document (`watch.enabled`, `watch.classes`) and on its page in the dashboard. |
| Phone alerts (new in 2.0) | **Done.** ntfy is a built-in channel: the picture attached, high priority for warnings, a link that opens the events page, an optional token and your own server. Checked against a stand-in receiver, byte for byte; **not yet against a real phone.** |
| People (new in 2.0, off until switched on) | **Done**, server and dashboard. Faces are found (YuNet) and read into a signature (SFace) on the pure-Rust engine already in the build; both models are downloaded on first use and pinned by SHA-256. Checked against OpenCV on the same pictures: boxes and landmarks to the pixel, signatures identical, the same person in two photographs 0.74 alike and different people under 0.17 (the line is 0.363). People are enrolled from photographs or by naming faces the cameras saw; a face nobody names is kept for a week. A node without the analysis role asks the one that has it. CI fetches the models and three photographs from OpenCV's own test data and runs an event end to end: enrolled person named, stranger kept once, named, then recognised. The same tests pass against the 32-bit ARM build under emulation when run by hand; they are not part of the release build, because an emulated face read takes tens of seconds. **Not yet tried on a real camera's view of a real person, and not timed on a real Raspberry Pi.** |
| What is happening (new in 2.0, off until switched on) | **Done.** Four frames across a few seconds of a confirmed event are tiled into one picture and the node's vision model (Ollama or an OpenAI-compatible endpoint) is asked for one sentence. It is told not to name anyone: names come only from enrolled faces. The sentence is stored with the event and can follow as a second alert. Checked with a stand-in model; **how good the sentence is depends on the model and has not been judged with a real one.** |
| Event evidence | **Done.** The clearest frame of every event the model judged, confirmed or not, is kept full size: under a storage policy as an artifact the policy places (on another computer if it says so, queued while that one is down); on a storage node without a policy as a file cleaned up by retention. A camera-only node with neither does not keep it (the alert still carries it). |
| Home Assistant link (1.11, ahead of `main`) | **Done**, natively, in `tailcam-homeassistant`: a node finds Home Assistant (mDNS, the usual addresses, or one typed by hand), is approved once on Home Assistant's own page, and adds every camera as one of its MJPEG cameras with a motion and an online sensor through its app API, then follows renames and removals. A Home Assistant that cannot reach the dashboard gets the pictures from a second, password-protected listener that only runs while it is needed. `homeassistant.json` is the file 1.11 writes, key for key, so a node moved from 1.11 keeps its approval. Written against #101's head before it merged. **Run against a real Home Assistant** (2026.2.3, the newest published, in a scratch environment on this machine): found by its announcement, approved on its own page in a real browser, then the camera with a picture through Home Assistant, both sensors, motion on and off, a rename, a camera its owner deleted and had added again, TailCam stopped and started, Home Assistant stopped and started, and a disconnect that leaves nothing behind. That run found three things the stand-in had let through, all of which 1.11.0 does too (see `DIFFERENCES.md`): a camera was never added, because the real form wants the camera's name; the sensors of a renamed camera kept their old name; and a camera could end up as `camera.porch_2`. The stand-in now behaves as the real one does. `conformance/test_homeassistant.py` holds 10 tests: 2.0 passes all, 1.11.0 passes 8 and the two it cannot are marked as known. 5 mutants wait for a 1.11 reference. **Not yet checked:** a Home Assistant on another computer (so the feed on port 8089 has only met the stand-in), mDNS across a real network, and Home Assistant over https. |
| `tailcam network-setup`, `homeassistant`, `homekit on/off` (1.11, ahead of `main`) | **Done.** `netsetup.rs` opens ufw, firewalld or Windows Firewall for the local network only and notes what it opened so it can take exactly that back. What it decides and the commands it runs are replayed against 21 scenarios recorded from 1.11's own module (`tests/fixtures/netsetup-1.11.json`), with its Windows scripts and sentences compared byte for byte. The commands print what 1.11 prints: `conformance/test_home_cli.py`, 6 tests on both builds. `doctor` and `update` use them. **Not yet checked:** a real ufw, firewalld or Windows Firewall, and the permission prompts. |
| HomeKit as 1.11 has it (ahead of `main`) | **Done.** The first start needs no settings (a setup code, a name taken from the computer's, a free port, all saved), cameras keep their numbers in `homekit-cameras.json` (the file 1.11 writes, byte for byte) so a paired home keeps its rooms and automations, a port taken by another program is explained and tried again, live video runs at real speed, and `TAILCAM_HOMEKIT=0` keeps it off. The server decides all of it; a small Python process in the add-on only runs HAP-python. `conformance/test_homekit.py` holds 7 tests with a real bridge, proven on Python 1.11 first and passing on both, with 4 mutants that wait for a 1.11 reference; the add-on's side has 19 tests of its own (`rust/addon/tests`), live video included. The installers, `tailcam update` and the Docker image put the library in place where a node shows cameras in Apple Home. Settings version 4 (HomeKit on unless switched off) is written and tested but not in force: this build is held to the release on `main`, which writes 3. **Not yet checked:** pairing with an iPhone, being found on a real home network, and the PowerShell installer's new steps outside CI. **Left for when 1.11 is on `main`:** `CONFIG_VERSION` 4, the new routes in the documented API, and the new commands in the golden CLI list. |
| Housekeeping loop: camera and node up/down alerts, retention cleanup, stale remote recordings, replug discovery | **Done.** |
| MCP server | **Done.** `/mcp` (stateless streamable HTTP), `tailcam mcp stdio`, the agent-access settings page, all 47 tools, resources and prompts. Held to the golden tool list entry by entry, and to 118 exchanges recorded from the Python server (same replies, same requests to the node, same audit records). |
| Python add-on | **Started.** The add-on is a small Python package carried inside the binary (`rust/addon/`), written to the data directory on first use and run as supervised child processes over JSON-RPC (`tailcam-addon`). Its plugin host is **done**: third-party 1.x plugins run unchanged. The HomeKit bridge is **done** and level with 1.11 (see its own row; pairing with a phone is on the hardware checklist). `tailcam addon status|install|remove` manages a private environment for the libraries. The training engine and `.pt` model runner are **done** and wired in (checked against real Ultralytics and PyTorch: a model trained through the server's own API, activated, and used to label motion). Label Studio is **done** and checked against a real Label Studio 1.23 server: frames sent for review, a box drawn there, synced back onto the sample. The vision-language models (Florence-2, Qwen2.5-VL) are **in**, with their 1.x code moved over unchanged, but have only been run here as far as "not installed": their weights could not be downloaded in the build environment, so the first real run is on the hardware checklist. |
| Datasets, models, training runs, active learning (routes and services) | **Done** (`tailcam-studio`). All 34 routes; 255 requests driven against a Python and a Rust node side by side with no differences, and a database passed between the two in both directions. Dataset export reproduces Python's seeded shuffle, so the train and validation splits are the same files. Training, trained models, the vision-language labelers and Label Studio all run through the Python add-on. |
| `/api/v2`: one settings document per camera, device controls, and the AI setup view | **Done**, server and dashboard. The camera page shows capture, the device's own controls, motion and detection per camera; AI Studio opens on the setup view. Any node answers for any camera in the fleet; a camera on a 1.x node is listed and says why it cannot be changed. Linux device controls have not run on a physical camera. See `V2_API.md`. |
| Windows and macOS capture | Written, on the `nokhwa` library (Media Foundation and AVFoundation) behind the same interface as the Linux source: the camera's own JPEG first, formats and controls reported to the v2 API. It compiles and passes its unit tests on both systems in CI; **it has not run on a physical camera.** |
| Command line: `cameras`, `config`, `status`, `doctor`, `tailscale`, service install and control (systemd, launchd, Scheduled Task, same names as 1.x), `migrate`, `plugins` | **Done.** The CLI file passes. Service installation is checked by the text it generates; it has not been run against a real service manager. |
| Updater and release pipeline | **Done.** `tailcam update` and the dashboard's update notice read the project's latest release; the update downloads the archive for its platform, checks it against the release's `SHA256SUMS`, swaps the executable so a failure at any step leaves a working one, and restarts the service. Pushing a `v2.*` tag builds every platform and attaches the archives to a draft release. No release exists yet, so the download path is proven by tests with a stand-in release, not against a real one. Releases are not signed. The builds: Linux for 64-bit Intel/AMD, 64-bit ARM and 32-bit ARM (ARMv7, the 32-bit Raspberry Pi OS), macOS for both processors, Windows. The Linux ones are made for glibc 2.28 and newer and the workflow fails if a program asks for more. The 32-bit ARM build is cross-compiled and proven under emulation in the same workflow: the whole conformance gate runs against it. The workflow has been run from this pull request (label `binaries`). |
| Install scripts for a native install | **Done**, in `rust/install/`: one script for Linux and macOS, one for Windows. Checksum-verified download, in-place upgrade from 1.x with rollback, service registration. CI runs both for real on all three systems against the build it just made. They become the top-level scripts at cutover. |
| Docker image | **Done**: `rust/Dockerfile` (dashboard, then server, then a slim runtime with ffmpeg and Tailscale; the only Python in it is what Apple Home runs on, left out with `--build-arg WITH_HOMEKIT=0`), started by the same entrypoint and keeping the same volumes as the 1.x image. CI builds it and holds it to the 1.x image's own check. It replaces the top-level `Dockerfile` at cutover. |
| In-place upgrade | **Tested live** (`conformance/test_upgrade.py`): Python 1.10 makes settings, a snapshot, a recording and a motion event; this build is started on the same folders and finds all of it, byte for byte, and adds its own; Python 1.10 is started again and sees both. |
| PyPI wheels | **Done**, not published. `rust/crates/tailcam/pyproject.toml` builds one wheel per platform with maturin: the program as the `tailcam` command, plus a few lines of Python so that `python -m tailcam` (how a service registered by 1.x starts) still works. The release workflow builds each wheel beside its archive, installs it into an empty environment and runs it both ways. Linux builds are made for glibc 2.28 and newer, and the workflow fails if the program asks for more. |
| Moving 1.x nodes over | **Done and tested**, in `rust/bridge/`. No last 1.x "bridge release" is needed: at cutover the main branch becomes a project that the updater every 1.x node already has installs as the native program (downloaded for the machine, checked against the release's checksums, run once before anything is replaced). `conformance/test_bridge.py` runs the real 1.x `update` command against it and starts the node again on the 1.x service command line; a second test proves a bad download leaves 1.x intact. Not yet run against a real registered service or on Windows. |

Measured on the same machine with the synthetic camera (Python 1.10 against a release build):
ready 0.9 s against 0.04 s after launch; 104 MB against 13 MB resident when idle; 16 viewers at
480 px cost 65% of a core and reach 12 fps each, against 9% and a steady 15 fps.

### What is left that only the owner can do

Everything above was built and checked without hardware, accounts or signing keys. These are the
things that need one of those.

| What | Why it cannot be done from here | What happens until it is |
|---|---|---|
| Walk through [HARDWARE_CHECKLIST.md](HARDWARE_CHECKLIST.md) | Real cameras, a real service manager, a Mac, a Windows PC, a phone for HomeKit. The 32-bit Raspberry Pi build in particular has only run under emulation. | Nothing ships. This is the gate for cutover. |
| Publish: push the tag `v2.0.0`, publish the draft release, upload the wheels to PyPI | The tag and the release are the owner's to cut; PyPI needs the project's publishing rights. | `tailcam update`, the install scripts and the way over for 1.x nodes all read the latest *published* release, so nothing moves before this. |
| Then replace the tree on `main` | It is the live update channel for every node. The exact steps are in [`rust/bridge/README.md`](../../rust/bridge/README.md). | 1.x nodes keep seeing 1.x as the latest version. |
| An Apple Developer ID to sign the macOS builds with | A certificate and a notarization login, as repository secrets. | The builds are signed ad hoc, which runs fine when installed by the script. But macOS ties the camera permission to the exact build, so **a Mac capture node will be asked for camera access again after each update**. A Developer ID signature makes the permission follow the program across updates. |
| A code-signing certificate for Windows (optional) | A purchased certificate. | Installing with the script is unaffected. Someone who downloads the archive in a browser and runs the program by hand sees the SmartScreen warning. |

Deliberate differences from 1.10 are listed in [DIFFERENCES.md](DIFFERENCES.md).

Read next: [HAZARDS.md](HAZARDS.md) (behaviour a port is likely to lose), [MODULE_MAP.md](MODULE_MAP.md)
(every Python file, where it goes, in which phase), [CRAFT_ANYTHING_BRIEF.md](CRAFT_ANYTHING_BRIEF.md)
(the brief for the tool writing the modules), and `conformance/README.md` (how to run the suite
against a binary).

### Product goals for 2.0 (added 2026-11-28)

The owner's reasons for moving to Rust are speed, lower resource use, higher picture fidelity, finer
per-camera control, one settings model, and a clear way to set up local AI. So 2.0 is not only a
like-for-like port. The existing API keeps working (the current dashboard, the browser extension
and Python nodes in the same fleet must not break), and the refinements are built in from the start
where they shape the design:

| Goal | What is built | Where |
|---|---|---|
| Speed, lower resource use | A camera that delivers JPEG frames is never decoded unless something needs pixels. The viewer gets the camera's own bytes; motion decodes a reduced-size image at its sample rate; one encode per (frame, view) is shared by all viewers; streams are async, not a thread per viewer | Phase 2 |
| Picture fidelity | No recompression on the direct path. Native resolution by default instead of a 1280 cap. Where a re-encode is needed (rotation, zoom, resize), high-quality resampling and a higher quality default. Recordings are encoded from the camera's original frames | Phases 2 and 6 |
| Individual camera control | Every control the device exposes (exposure, gain, white balance, focus, zoom, power-line frequency and so on) discovered from the driver with its range, plus capture format, resolution and frame rate chosen from what the device lists | Phase 2 |
| One settings model | Each camera has one settings document, stored on the node that owns the camera and edited from any dashboard. There is no separate device-level layer to reason about: node defaults are only the starting point for a newly found camera | Phase 2 (API), Phase 4 (dashboard) |
| Clear AI setup | One status view that says what is available (built-in detector, vision model), what state it is in, and the next step, with a test that returns boxes and labels from a live frame; per-camera switches for "spot things" and "describe events" | Phase 7 (API), dashboard with it |
| Alerts that mean something (added 2026-11-30) | Motion confirmed by the local model before it alerts; the alert on a phone at once with the picture; the evidence kept on the storage computer; who it is, from faces the owner enrolled; what they are doing, in a sentence from the vision model. Off by default, everything on the owner's machines | After the port: `V2_API.md`, "Smart alerts" onwards |

These live under `/api/v2`. The v1 routes described by `contract/openapi.json` stay as they are, so
the conformance suite remains the gate for compatibility, and each v2 route gets its own tests.

### What changed after the plan was approved

An independent review of the plan and the work of Phase 0 itself changed these things:

1. **Order of roles after the camera node is hub, then storage** (it was storage, then hub). The hub
   holds no irreplaceable state and already has a black-box gate; storage is the only role where a
   bug loses recordings, and its remote-capture routes need the hub's peer registry anyway.
2. **OpenAPI alone is not enough of an oracle.** 48 of 156 operations declare no response schema,
   including all 29 storage routes, every file and stream route and `/mcp`. The kit adds schemas
   derived from the storage models, golden MCP and CLI definitions, and a mutant check.
3. **The synthetic camera gets a device-style id in tests** (`TAILCAM_SYNTHETIC_ID=/dev/video0`).
   The built-in id `synthetic-0` has no slashes, so every gate could pass with real Linux ids broken.
4. **Phases 6, 7 and 8 are not independent.** Every producer (recorder, timelapse, training) is
   written against the unified storage service. See the note under Phase 6.
5. **Windows and macOS capture are numbered phases** (2b, 2c), and macOS camera permission is a
   cutover item: the grant belongs to the Python executable today.
6. **The sidecar owns the importable `tailcam` Python package**, because existing plugins import
   `tailcam.plugins.sdk` and `tailcam.paths` and the PyPI `tailcam` becomes a binary.
7. **Two more live channels ride on `main`:** the plugin marketplace index and Docker `:latest`.
8. **The reference is "the 1.10 release on `main` with the dependency versions in
   `contract/versions.json`".** That is 1.10.1 since 2026-12-31 (1.10.0 before), and the contract is
   regenerated whenever `main` releases: `contract/dump.py --check` fails until it is. The
   package pins `fastapi~=0.115`, which admits every later 0.x, and behaviour differs between them
   (FastAPI 0.165 no longer parses a JSON body sent without a `Content-Type`).
9. **Two bugs were found in Python 1.10 and left unfixed** (Phase 0 changes no behaviour). They are
   listed in HAZARDS.md under "Known defects in the reference".

## Context

TailCam is a 30.7k-line Python server (FastAPI + OpenCV + SQLite) with 15.7k lines of tests and a
10.8k-line React dashboard. The goal is to stop shipping it as a Python project: no interpreter, no
virtualenv, no OpenCV/numpy wheels. Craft Anything will do a first pass; Claude reviews afterwards.

The weight users feel today is the runtime, not the line count: a Python install, a venv, OpenCV and
numpy wheels (which is why Windows-on-ARM currently needs x64 Python under emulation), and a bundled
ffmpeg pip package. A Rust build replaces all of that with one binary that embeds the dashboard.

**Intended outcome:** `tailcam` 2.0 is a single native binary that is a drop-in upgrade for a 1.10
install (same data directory, database, `config.toml`, URLs, JSON API, CLI verbs), with an optional
Python sidecar only for the features that cannot leave Python (model training and the VLM labelers).

## What the code review found

How it was read. All 30.7k lines of Python source were read in full: about 7k by me directly (app
assembly and context, config, capture/worker/frame buffer, MJPEG, motion, recorder, video sink,
security middleware, principal parsing, MCP core and HTTP transport, storage transfers, plugin
registry and SDK, HomeKit, Tailscale client, remote feed, built-in detector, paths, host profile,
updater), the rest by three review agents that reported with line references; I spot-checked the
references this plan relies on. Also read: installers, Dockerfile, CI workflows, the dashboard's API
client and types. Sampled, not read in full: the test suite (fixtures, helpers, 17 of 72 files, and
counts over all of them). Not read: the compiled dashboard bundle and the React component sources,
which the port does not change.

The facts that decide the plan:

| Finding | Consequence |
|---|---|
| The React dashboard is prebuilt static files (`src/tailcam/web/spa/`), and the browser extension and MCP clients only speak HTTP/JSON. | The dashboard is reused as-is; the Rust server only has to honour the same HTTP contract. The exceptions are text: 4 components, 8 of the 28 in-app docs pages and 21 server messages tell users to `pip install` something, and are reworded at cutover. |
| FastAPI already publishes that contract at `/openapi.json` (app.py:40-48): 153 routes across 9 routers, no WebSockets, one MJPEG stream type, one single-frame SSE reply on `/mcp`. The hand-written `web-ui/src/types.ts` has drifted from the server schemas in several places. | The spec for the port is dumped from the running app. OpenAPI, not `types.ts`, is the source of truth. |
| Parts of the contract are FastAPI behaviour nobody wrote down: 422 error bodies, lenient type coercion, "field omitted" versus "field set to null" on PATCH, 405 for unknown non-GET paths, exact error strings the extension pattern-matches. Some of it even depends on which FastAPI release pip resolved. | An axum server does none of this by default. Each one is a conformance case and a hazard item. |
| The older `/api/*`, `/stream`, `/media` and `/proxy` routes have no per-caller authorization; only the newer `/api/v1/*` routes and `/mcp` check Tailscale identity and roles. That is the documented trust model, but it includes a host directory browser and notification secrets returned in clear. | Reproduced as-is during the port and recorded as known weaknesses to fix after cutover, not silently changed mid-port. |
| About 780 tests, over 80% white-box (direct class access, monkeypatching). Only 65 tests are HTTP-only in shape, and even those use the in-process `fastapi.testclient` fixture (`tests/conftest.py`). Three files already drive real server processes: `test_storage_processes.py`, `test_capture_processes.py`, `.github/scripts/check_hub.py`. | **Almost nothing today can check a Rust server.** A first pass cannot be verified until a black-box suite exists. This is the gap to close first; those three files are the seed. |
| **`main` is a live update channel.** Every installed node updates by `pip install`-ing the `main` branch zip and reading `main/src/tailcam/__init__.py` (`update.py:27-28`); Windows runs `main/install.ps1` (`update.py:31-34`); the install one-liners in the README fetch `main`; a merge to `main` with a new version auto-publishes to PyPI (`pypi-publish.yml`). | Rust work must not land on `main` piecemeal, and cutover needs a bridge release. See "Branching and cutover". |
| The database is the only copy of the node UUID, media index (absolute paths), artifact catalog and in-flight transfers. Storage rows are pydantic JSON queried with `json_extract`; location identity stores `st_dev`/`st_ino`; legacy files get ids from two different `uuid5` schemes (`storage/service.py:890`, `storage/migration.py:387-392`). | The Rust build must open the file in place and reproduce those encodings exactly, or existing media and locations disappear. |
| `TAILCAM_SYNTHETIC=1` gives a deterministic camera (`camera/source.py:264`). | Both servers can run side by side in CI and in a cloud container with no hardware, and be diffed. |
| The design already has the right seams: `CameraSource` ABC, `StreamBackend` ABC, `VideoSink` and `FrameAnalyzer` protocols, role gates. | These map 1:1 onto Rust traits. The architecture carries over; it does not need redesign. |
| OpenCV is used for four separable things: camera I/O, JPEG + resize/rotate, the motion pipeline, and `cv2.dnn` YOLOv4-tiny. | Each has a pure-Rust replacement. No OpenCV in the Rust build. |
| torch/ultralytics/transformers are confined to ~1.5k lines in 6 files, all lazily imported (`training/engine.py`, `runner.py`, `inference.py`, `activelearning/florence.py`, `qwen.py`, `ai/detector.py`'s optional path). Training runs in-process on a thread today. | Rust has no substitute for these libraries. They become an out-of-process Python sidecar. That boundary is new work. |
| Plugins are arbitrary Python files executed in-process via pluggy (`plugins/registry.py:77-104`), installed from a sha256-pinned marketplace. | A Rust host cannot load them. Existing plugins keep working only through a Python plugin host process. |
| HomeKit uses HAP-python; the Rust `hap` crate still lists camera streams as unfinished. The bridge already consumes TailCam's own MJPEG and snapshot URLs (`integrations/homekit.py:282-287`). | HomeKit stays Python, as a sidecar. It is already shaped like an external client. |
| The comments carry field-debugged behaviour: the V4L2 open ladder for Raspberry Pi USB bandwidth, Windows "opened but no frames" handling, ffmpeg pipe shutdown, the principal privilege-escalation fix, path-traversal guards in the MCP client, `O_NOFOLLOW` and fsync ordering in transfers. | A mechanical translation keeps the syntax and can lose the behaviour. These go in an explicit hazard checklist that every module is reviewed against. |

Scale: about 25k lines of Python move to Rust (my estimate is 30-35k lines of Rust once types and
error handling are explicit), about 2k stay Python in the sidecar, and about 1.1k (desktop tray app)
are rewritten last as a separate binary. Roughly a third of the total is the HTTP layer.

## Recommendation: who writes what

> Superseded on 2026-11-28: the owner asked Claude to build every phase. The split below and
> [CRAFT_ANYTHING_BRIEF.md](CRAFT_ANYTHING_BRIEF.md) are kept because the rules in them still
> describe how each module is written and checked, whoever writes it.

Do not hand the whole repository to any tool and ask for "the Rust version". With no black-box tests,
the result would be tens of thousands of lines that nobody can verify except by reading both
codebases side by side, which costs more than writing it against tests.

Split the work by what each step needs:

| Step | Who | Why |
|---|---|---|
| Phase 0: contract kit (spec dump, black-box suite, golden fixtures, hazard checklist) | Claude | Needs whole-codebase understanding; small; makes everything after it checkable. |
| Phase 1: spine (workspace, shared types, traits, error model, app state, security, embedded dashboard) | Claude (recommended) | Every later module inherits these decisions. |
| Phases 2-9: module-by-module port against the spine and the suite | Craft Anything, one module per task | This is the volume. It is bounded, well-specified work with a pass/fail gate. |
| Review of each phase PR | Claude | Run the suite, run a mixed Python/Rust fleet, walk the hazard checklist. |
| Hardware validation (real webcams on Windows/macOS/Pi, HomeKit pairing, Tailscale Serve, tray app) | The owner | Cannot be done from a cloud container by anyone. |

I have not used Craft Anything and cannot vouch for its limits, so this plan does not depend on them:
any agent's output is checked the same way.

Claude could also write the whole port phase by phase in this environment (Rust 1.97, Python, ffmpeg
and Node are all present, so both servers run here). Whether that is cheaper than the split depends
on what Craft Anything costs, which I cannot see. Either way the same hardware validation is needed.

### Rules for the first pass (these go in the Craft Anything brief)

1. One module per task, in the order of the phases below. Never the whole repository.
2. Each task receives: the Python files for that module verbatim, the Rust types and traits it must
   implement from the spine, the tests it must pass, and the hazard items tagged for that module.
3. The Python comments are part of the specification. Every comment that explains why something is
   done survives as a Rust comment next to the equivalent code.
4. Port the module's pure-logic Python unit tests as Rust unit tests in the same change.
5. No new endpoints, renamed JSON fields, changed defaults or "improvements". Differences from
   Python are listed in the PR description or they are bugs.
6. Must pass `cargo clippy --all-targets -- -D warnings`, `cargo test`, and the conformance cases for
   that module on Linux and Windows before review.
7. No `opencv` crate, no blocking calls on the async runtime, no `unwrap()` on request paths, no
   `unsafe` outside capture FFI.

## Target architecture

Rust lives in the same repository under `rust/` as a Cargo workspace. The Python package stays
untouched and shippable until cutover, and serves as the reference implementation the suite is
validated against.

| Python source | Lines | Rust crate | Main dependencies | Risk |
|---|---|---|---|---|
| `config.py`, `paths.py`, `node.py`, `hostinfo.py`, `migrate.py`, `setup.py`, `logging_setup.py` | 1.1k | `tailcam-core` | serde, toml, tracing | Low |
| `persistence/` | 1.5k | `tailcam-store` | rusqlite (bundled SQLite) | Medium: must open existing databases in place |
| `camera/frame.py`, `camera/transforms.py`, `streaming/`, `motion/detector.py` | 0.5k | `tailcam-imaging` | zune-jpeg, jpeg-encoder, fast_image_resize, imageproc | Medium: OpenCV-equivalent results |
| `camera/` (source, enumerate, worker, manager, properties) | 0.9k | `tailcam-capture` | `v4l` on Linux; nokhwa or native AVFoundation / Media Foundation behind the trait | High: hardware |
| `media/`, `motion/worker.py`, `timelapse/` | 3.2k | `tailcam-media` | std::process (ffmpeg) | Medium |
| `storage/` (unified storage, 1.10.0) | 3.3k | `tailcam-storage` | rusqlite, sha2, rustix | High: crash safety, Windows file semantics |
| `cluster/`, `tailscale/`, proxy and remote routes | 1.2k | `tailcam-fleet` | reqwest | Medium: must interoperate with Python nodes |
| `ai/`, the routing half of `training/inference.py` | 1.4k | `tailcam-ai` | tract-onnx (pure Rust) with `ort` as an optional feature, reqwest | Medium |
| `notify/`, `integrations/homeassistant.py`, built-in plugins | 0.9k | `tailcam-notify` | reqwest, rumqttc | Low |
| `mcp/` | 2.7k | `tailcam-mcp` | serde_json | Low-medium |
| `web/`, `security/`, `management/` | 7.2k | `tailcam-server` | axum, tokio, tower, rust-embed | Medium: 153 routes |
| `cli.py`, `service/`, `update.py` | 1.6k | `tailcam` (binary) | clap | Medium: per-OS service code |
| orchestration in `training/` and `activelearning/` | 2.9k | `tailcam-studio` | reqwest | Medium |
| torch / transformers bodies, pluggy plugin host, HomeKit | ~2k | stays Python: `tailcam-sidecar` | existing code, JSON over stdio | New boundary |
| `desktop/` | 1.1k | `tailcam-desktop` (separate binary) | tao, wry, tray-icon | Medium; last |

Crate choices are recommendations to confirm when Phase 1 starts. All of them resolve on crates.io
today (axum 0.8.9, tokio 1.54, rusqlite 0.43, reqwest 0.13, tract-onnx 0.23, v4l 0.14, rumqttc 0.25).
Four were checked further: nokhwa (0.10.11) shows no clear maintenance signal, so it stays replaceable
behind the capture trait; `hap` is still a pre-release (0.1.0-pre.15) with camera streams listed as
unfinished, which is why HomeKit stays Python; `ort` is still a release candidate (2.0.0-rc.15), so
the pure-Rust `tract` runs the detector first; maturin's `bin` bindings do package a plain binary as
a wheel.

Design rules for the spine:

- **Concurrency.** tokio for HTTP and network I/O. One dedicated OS thread per camera for blocking
  driver reads, as today. CPU work (JPEG encode, motion, detection) on blocking threads, never on the
  async runtime.
- **Frame buffer.** Port `FrameBuffer` semantics exactly (latest-only slot, `seq`, `closed`,
  `last_wait_at`, timed wait) with an async wait layered on top. Do not substitute a channel type:
  idle-grab mode and remote-feed shutdown both depend on "when did a consumer last wait".
- **Frames** are reference-counted and immutable, so viewers, recorder and motion share one copy.
- **Errors.** One error enum that renders `{"detail": ..., "code": ..., "role": ...}` with the status
  codes the Python handlers use (app.py:52-74). The dashboard reads `detail` (web-ui/src/api/client.ts:38-45).
- **Routing.** Camera ids contain slashes (`/dev/video0`), and routes put a suffix after them
  (`/stream/{camera_id:path}.mjpg`, `/api/cameras/{id:path}/recording/start`). axum's router only
  accepts a catch-all as the last segment, so these become wildcard routes with an explicit suffix
  parser, and the Python route order is ported as tests (`web/routes_api.py:215` must win over `:226`).
- **No OpenCV, and `unsafe` only inside capture FFI.**

The sidecar boundary:

- As built, it is called the Python add-on and is not a separate pip package: its source
  (`rust/addon/`) is embedded in the `tailcam` binary and written to `<data-dir>/addon/pkg-<digest>/`
  the first time it is needed, so the Python always matches the binary that starts it. It holds
  what has to stay Python: the plugin host today; the training runner, the `.pt` model classes, the
  Florence-2 and Qwen labelers, the Label Studio client and the HomeKit bridge as they land.
- One child process per service, so a torch crash cannot take plugins or HomeKit down: `plugins`,
  then `ml` and `homekit`.
- Newline-delimited JSON-RPC over stdio. Frames cross as base64 JPEG; progress events are
  notifications. The server starts a service on first use, restarts it after a crash with a growing
  pause, and the child exits when the server's end of the pipe closes.
- It runs on the add-on's own environment (`tailcam addon install <part>`, parts named after the
  1.x extras: `plugins`, `training`, `activelearning`, `florence2`, `qwen-vl`, `homekit`), on the
  Python named in `TAILCAM_PYTHON`, or, for plugins only, on any Python 3.9+ on the machine. `mqtt`
  and `desktop` became native; `webrtc` and `turbojpeg` were declared but unused and are dropped.
- The add-on carries a stand-in `tailcam` Python package with only the modules plugins import
  (`tailcam.plugins.sdk`, `tailcam.plugins.hookspecs`, `tailcam.paths`, `tailcam.ai.analyzer`,
  `tailcam.notify.service`, `tailcam.logging_setup`). It is on the module path of the add-on's
  processes only, so it never collides with anything installed.

Deliberately not built during the port, but the types leave room for them: passing camera MJPEG
through without re-encoding, a WebRTC backend, a language-neutral plugin protocol. Parity first;
otherwise a behaviour difference cannot be told apart from a bug. The same rule covers known
weaknesses in the Python code (for example, CLI config writes racing the server's in-memory copy):
reproduce, list in `HAZARDS.md`, fix after cutover.

## Branching and cutover

- Phase 0 merges to `main` with no version bump, so nothing is published and no node sees an update.
  It only adds tests, fixtures and docs, and its CI check then flags any later API change on `main`
  that the port has not absorbed. The new directories are excluded from the sdist.
- All Rust work goes to a long-lived integration branch, `rust-port`. Craft Anything's phase branches
  and PRs target that branch, not `main`. `main` is merged into `rust-port` regularly.
- Python feature work pauses during the port; bug fixes continue. Anything that changes the API
  changes `contract/openapi.json`, which is the signal to update the port.
- Cutover is two steps, in order. The plan used to start with a last 1.x "bridge release" that would
  teach nodes to fetch a binary. That is not needed, and would not have reached nodes that skipped
  it: instead the main branch itself is made into something the updater every 1.x node already has
  turns into TailCam 2. How, and what is tested, is in [`rust/bridge/README.md`](../../rust/bridge/README.md).
  1. Publish 2.0.0 binaries and wheels.
  2. Only then replace the tree on `main`, in one commit: the bridge's `pyproject.toml` at the top,
     one version file left under `src/tailcam/`, the native installers and Dockerfile in place of the
     1.x ones. A 1.x node that then updates gets the released program for its machine, installed by
     its own `pip install`, its service re-registered under the same label (`tailcam.service`,
     `com.tailcam`, Scheduled Task `TailCam`), its data and its Python environment untouched. A node
     that cannot run the program (ARMv6, 32-bit Intel, a C library older than glibc 2.28) is told so and stays on
     1.x, intact.
  On macOS the camera permission was granted to the Python executable, so the first start of the new
  program asks again; the release notes should say so.

Other things that are read from `main` by installed nodes, and so must keep working through cutover:
the plugin marketplace index (`plugins.registry_url` defaults to `main/marketplace/index.json`,
`config.py:276-278`) and the Docker image tag `latest`, rebuilt on every push to `main`
(`.github/workflows/docker-publish.yml`).

## Phases

Each phase ends in a PR to `rust-port` with a gate. The gate always includes: the conformance files
listed for the phase pass with `TAILCAM_BIN` pointing at the Rust binary, on Linux and Windows.

**Phase 0 - Contract kit. Done.** Additive only; no change to `src/tailcam` behaviour.
- `contract/openapi.json` and the other files written by `contract/dump.py`, with a CI check
  (`python contract/dump.py --check`) that fails when the Python API changes without the contract.
- `conformance/`: a pytest + httpx suite that talks only HTTP and the CLI to servers it starts as
  subprocesses from `TAILCAM_BIN`. Nodes are set up only through `config.toml`, the CLI and the API.
- `conformance/check_sensitivity.py`: runs the suite against deliberately broken servers.
- This directory.

**Phase 1 - Spine.** Workspace and crates with types and traits; config load/save that round-trips
the golden config; paths; store opens the fixture databases and migrates idempotently; axum app
with security middleware, principal parsing, error model, embedded dashboard with the same fallback
rules; `/api/system`, node config and capabilities; `tailcam run | version | config | setup`. Also
decided here, because everything inherits them: the sidecar protocol, the macOS binary identity
(bundle id and signing, which camera permission attaches to), and how unimplemented routes answer.
- Conformance: `test_boot.py`, `test_security.py`, `test_identity.py`, `test_router.py`,
  `test_compat.py`, the `setup`/`version` parts of `test_cli.py`.

From here the order follows the workload roles the product already has (`node.py:5-12`), so Rust
ships in stages inside a working Python fleet instead of only at the end. Python 1.10 already tests
this topology with real processes: a capture-only source and a storage-only owner, nothing written
on the source (`tests/test_node_workloads.py:42-96`). `conformance/test_fleet.py` is the same idea
with the implementation behind `TAILCAM_BIN`.

Rules for a partial-role Rust node. These held while the port was under way; every role is ported
now, the program starts whatever roles a node is configured with, and the switch that let a
partial build run anyway (`TAILCAM_UNFINISHED`) is gone:

- It refuses to start with a role it does not yet implement, the same way an invalid `[node]` table
  stops Python. It never runs fewer workloads than the config asks for without saying so.
- It refuses to start when the config or database asks for a feature it has not ported and that a
  capture node would otherwise run silently without: an applied unified storage policy
  (`storage_settings.policy_enabled` in the database, `storage/service.py:129-132`), `homekit.enabled`,
  `homeassistant.enabled` with an MQTT host, or drop-in plugins that are not disabled.
- Read endpoints answer 200 with empty lists. Only work entry points answer 503 `role_disabled`,
  and only for a role that is switched off in config. A route that is simply not written yet answers
  501 with a `detail` message.

### Milestone A - Rust camera node (first build anyone can run)

Useful for fleets of two or more nodes. A single all-in-one install gains nothing until Milestone C.

**Phase 2 - Live video.** Frame buffer, synthetic source (same pattern as Python, plus
`TAILCAM_SYNTHETIC_ID`), camera worker (command queue, reconnect backoff, idle grab), camera manager,
MJPEG and snapshot endpoints with the shared encode cache, transforms, camera settings routes. Then
V4L2: capability-filtered enumeration, the MJPG-first open ladder, the diagnosis messages.
- Conformance: `test_cameras.py`, `test_stream.py`. Hardware: a USB camera on a Linux box and a Pi.

**Phase 2b - Windows capture. Phase 2c - macOS capture.** Depend only on Phase 2 and on hardware.
They can run in parallel with everything after it. macOS includes the camera-permission prompt for
the new binary.

**Phase 3 - Fleet membership for a capture node.** Tailscale client and `tailscale serve`; peer
discovery; the peer surface in the table below; capture routing that delegates recording and
timelapse to a storage node; the remote-detection client; motion detection and the event log;
built-in notifications (Discord, Telegram, webhook), because motion alerts are a camera node's job;
`setup` and `install-service` on Linux.
- Conformance: `test_fleet.py` with the Rust binary as the `cam` node and Python as `hub` and `store`,
  `test_motion.py`, `test_roles.py`.

What a Python 1.10 hub and storage node call on a capture node (traced from the callers):

| Endpoint on the Rust node | Python caller | What the caller reads |
|---|---|---|
| `GET /api/system` | `cluster/service.py:154-183` | `version` (string, at most 64 chars, required), `host`, `node_id`, `node_name`, `node_roles` |
| `GET /api/cameras?scope=local` | `cluster/service.py:240-271`, `web/routes_api.py:128` | A list of complete `CameraInfo` objects |
| `GET /api/media`, `/api/events`, `/api/timelapse` with `scope=local` | `cluster/service.py:273-280` | 200 and a list; `[]` is fine. A failure marks the peer offline and fires a node-offline alert |
| `GET /stream/{id}.mjpg`, `/stream/{id}/snapshot.jpg` | Browser through `web/routes_proxy.py`; puller `cluster/remote_feed.py:126-181` | 200, the multipart content type, a JPEG within 15 s |
| `GET` and `PATCH /api/cameras/{id}` | Dashboard through the proxy | `CameraSettingsUpdate` in, `CameraInfo` out |
| `POST /api/cameras/{id}/recording/start` and `/stop` | Dashboard through the proxy | `{ok}`, `{ok, media_id}`, 409, 503 `role_disabled` |
| `GET .../timelapse/preflight`, `POST .../timelapse/start` | Dashboard; `web/routes_proxy.py:106-132` | A complete `TimelapseInfo` with `id >= 1` and `host` set to the storage node |
| `GET /api/v1/node/config` | `web/storage_peers.py:89-102` | `node_id` (UUID), `name`. Mandatory when the storage node runs unified storage |
| `GET /api/v1/storage/locations` | `web/storage_peers.py:104-117` | `{"items": []}` |
| `POST /api/cameras/{id}/detect` | Dashboard | `{camera_id, detector_active: false}` is enough |
| `GET /api/v1/node/capabilities`, `/health` | `web/routes_fleet_v1.py:49-68` | The complete model, including `python_version` in health |
| `GET` and `POST /api/storage` | `cluster/service.py:282-302`; dashboard | `media_dir`, `disk_total`, `disk_free`, `storage_enabled`, `node` |

What the capture node itself initiates: `tailscale serve`; peer probes; `POST
/api/remote/{key}/cameras/{id}/recording/start|stop` and `.../timelapse/start` on the storage node,
with retries of unacknowledged stops; `GET /api/timelapse-capabilities`; `POST /api/detect-image`;
motion notifications. Its peer key is the first DNS label of the host name it advertises
(`cluster/service.py:84-86`); the key it uses for itself must match.

### Milestone B - Hub

**Phase 4 - Fleet view and management.** Aggregation, `/api/hosts`, reverse proxy, fleet and node v1
routes, health, readiness and runtime probe, audit log, capabilities. From here the embedded
dashboard is complete on a Rust node.
- Conformance: `test_fleet.py` with Rust as `hub`, `test_settings.py`.

**Phase 5 - Agents.** MCP core, the 47 tools, resources, prompts, stdio and HTTP transports.
- Conformance: `test_mcp.py`.

### Milestone C - Camera preset (capture + storage)

**Phase 6 - Storage.** In this order, because every producer is written against the storage service
and media URLs resolve artifact aliases before legacy paths (`web/routes_stream.py:19-29`):
1. Catalog, locations, admission, aliases, policy.
2. Capture products: snapshots, recorder (wall-clock pacing, ffmpeg pipe, partial-file discard),
   gallery, retention, thumbnails, media serving with range requests, timelapse capture, encode,
   smoothing and RIFE, and the `/api/remote` ingress that lets this node be the storage node.
3. Transfers, outbound queue, migration service, the remaining storage routes.
- Conformance: `test_media.py`, `test_timelapse.py`, `test_storage.py`, `test_fleet.py` with Rust
  as `store`. Extra gate: transfers interoperate with a Python node both directions, and
  kill-and-restart during append and commit resumes correctly on Linux and Windows.

Roles ported after this phase (analysis, training) integrate with the storage service as they land.

### Remaining roles and shipping

**Phase 7 - Analysis role.** ONNX built-in detector with the same provisioning state machine, Ollama
analyzer, `/api/detect-image`, inference router, timelapse print analysis, MQTT discovery.

**Phase 8 - Training role and the Python sidecar.** Package the code that stays Python as an
optional `tailcam-sidecar` speaking JSON over stdio (see "The sidecar boundary"). Rust supervises it
and owns datasets, samples, annotations and the active-learning loop; Label Studio calls go through
the sidecar's SDK. The plugin host part of the sidecar may be pulled forward to Phase 3 if camera
nodes with Python plugins need to move early.

**Phase 9 - Ship.** Remaining CLI commands, service installers for macOS and Windows, self-update from
release binaries, the four install scripts, Docker image, CI and release matrix, PyPI wheels built
with maturin (`bindings = "bin"`) so `pipx install tailcam` keeps working, the desktop tray app,
README and in-app docs rewritten for a binary install (with a dashboard rebuild), the way over for 1.x nodes (`rust/bridge/`),
and an in-place upgrade test from a real 1.10 install.

Approximate Python lines each phase ports, for sizing sessions (estimates from the per-file counts in
MODULE_MAP.md): Phase 1 3.7k, Phase 2 1.9k, Phase 3 1.9k, Phase 4 2.3k, Phase 5 2.7k, Phase 6 7.2k,
Phase 7 2.2k, Phase 8 3.3k plus sidecar packaging, Phase 9 2.2k plus about 1.9k of install scripts.
Milestone A is about a quarter of the port.

Repository tooling that is Python today and only runs at development time stays Python:
`browser-extensions/build.py`, `marketplace/build_index.py`, `.github/scripts/`, `contract/dump.py`
(until cutover) and the conformance suite itself. The version-sync check (`tests/test_version.py`,
about a dozen files carry the version) is re-pointed at `Cargo.toml`. The dashboard build writes
into the Python tree (`web-ui/vite.config.ts`) and CI checks the committed bundle matches
(`.github/workflows/tests.yml`); both move with the embed path.

## Decisions made on your behalf (say so if any is wrong)

1. **Drop-in compatibility** with 1.10 installs and mixed Python/Rust fleets is a requirement.
2. **Training, VLM labelers, Python plugins and HomeKit stay Python** in an optional sidecar. Users
   who never train a model run zero Python.
3. **Existing Python plugins keep working** through the sidecar. The four marketplace plugins (Slack,
   ntfy, OpenAI-compatible analyzer, event logger) are also reimplemented natively.
4. **Platform order:** synthetic, Linux x86_64 and aarch64 (CI, Docker, Raspberry Pi), Windows, macOS.
5. **Built-in detector:** the same YOLOv4-tiny model converted to ONNX (open-source Darknet-to-ONNX
   converters exist) and hosted as a release asset with a checksum. Licensing of any alternative
   model is checked before it is adopted.
6. **Rust ships as 2.0.0**, with pre-release builds for camera nodes from Milestone A. Python 1.x
   stays the released product until the Phase 9 upgrade test passes.
7. **Self-update moves** from "pip install GitHub main" to "latest release binary".

## Verification

- Phase 0: `pytest conformance` passes against the Python server (320 tests, 2 minutes, 138 of 156
  documented operations exercised) and `conformance/check_sensitivity.py` catches 22 of 22 broken
  variants. CI runs both on Linux (`.github/workflows/conformance.yml`). Windows and macOS runs of the suite are added with the first Rust
  phase that needs them; they were not verified in Phase 0.
- Every later phase: the same suite pointed at the Rust binary for that phase's routes;
  `cargo clippy --all-targets -- -D warnings`; `cargo test --workspace`.
- Mixed fleet: one Python node and one Rust node in synthetic mode, each listing, viewing, recording
  and transferring through the other.
- Upgrade: copy a real 1.10 data and config directory, start the Rust binary on it, confirm cameras,
  media, events, timelapses and settings are intact; start Python 1.10 on the result to confirm
  nothing was rewritten incompatibly.
- Hardware checklist (the owner): USB camera on Pi (two cameras on one bus), laptop camera on Windows and
  macOS, replug recovery, Tailscale Serve identity and roles, HomeKit pairing, tray app.

