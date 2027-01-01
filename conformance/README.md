# Conformance suite

Black-box tests that define what a TailCam server does. They start real server processes and talk
to them only through the CLI, `config.toml` and HTTP, so the same tests check the Python reference
and the Rust port. Nothing here imports `tailcam`.

Why it exists: the Python test suite (`tests/`) is almost entirely in-process, so it cannot tell
whether a second implementation behaves the same. See `docs/rust-port/PLAN.md`.

## Running it

```bash
python -m pip install -r conformance/requirements.txt
python -m pytest conformance
```

That runs against the Python reference, which needs the package installed
(`python -m pip install -e ".[dev]"`) and, for the recording and timelapse tests, `ffmpeg` on PATH
(tests marked `ffmpeg` are skipped without it).

Against another build:

```bash
TAILCAM_BIN=/path/to/tailcam python -m pytest conformance
```

`TAILCAM_BIN` is a command line that accepts the `tailcam` CLI arguments. The suite calls
`<TAILCAM_BIN> setup ...` and `<TAILCAM_BIN> run --host 127.0.0.1 --port N --no-tailscale` with
`TAILCAM_DATA_DIR`, `TAILCAM_CONFIG_DIR`, `TAILCAM_SYNTHETIC=1`, `TAILCAM_LOW_POWER=0`, `TAILCAM_HOST`
and `TAILCAM_PEERS` set, and edits `config.toml` between runs.

Useful switches:

| Variable | Effect |
|---|---|
| `CONFORMANCE_SHOW_MISSING=1` | List the documented operations no test exercised |
| `CONFORMANCE_COVERAGE_OUT=file.json` | Write the route coverage as JSON |
| `CONFORMANCE_READY_TIMEOUT=90` | Seconds to wait for a node to answer `/api/system` (default 45) |

## What is checked

| File | Area |
|---|---|
| `test_boot.py` | Identity, first-run config, `setup` |
| `test_security.py` | Security headers, Host allowlist, Origin check, no CORS |
| `test_identity.py` | Tailscale identity headers, roles on the versioned API |
| `test_router.py` | Dashboard fallback, JSON 404s, 405s, path traversal |
| `test_cameras.py` | Camera list and settings, with a `/dev/video0`-style id |
| `test_stream.py` | MJPEG framing, snapshot, view parameters and their limits; one picture of a camera nobody is watching is taken after it is asked for |
| `test_homeassistant.py` | The Home Assistant link of 1.11, against a stand-in Home Assistant (`harness/homeassistant.py`): found at an address, approved once, every camera added with a motion and an online sensor, renames and removals followed, the password-protected feed, disconnecting, and the secrets kept out of replies and logs. The stand-in's camera forms and its sensor names behave as a real Home Assistant 2026.2.3 was seen to: it says which fields a form has, refuses a form with a field missing or one too many, and goes on showing a sensor's first name. 1.11.0 was written before that was known and fails two of the ten tests, which are marked as known for exactly that version. Skipped on a reference older than 1.11 |
| `test_home_cli.py` | The commands 1.11 adds: `homeassistant` (status, `find`, `connect`, `disconnect`), `homekit on` and `off`, `network-setup` (`--check`, `--summary`, `--remove`) and the two new `setup` switches, word for word. No test lets `network-setup` change a firewall. Skipped on a reference older than 1.11 |
| `test_homekit.py` | HomeKit as 1.11 has it, with a real bridge: the first start needs no settings (a setup code, a name from the computer's, a free port, all saved), a port taken later is explained and tried again, switching on and off and forgetting the pairing over the API, cameras keeping their numbers in `homekit-cameras.json`, `TAILCAM_HOMEKIT=0`, and what a hub says. Nothing is paired: that needs an iPhone. Needs HAP-python 5.2 or newer in the interpreter running the suite (or the one named in `CONFORMANCE_HOMEKIT_PYTHON`) and skips without it, unless `CONFORMANCE_REQUIRE_HOMEKIT=1`, which CI sets. Skipped on a reference older than 1.11. |
| `test_media.py` | Snapshots, recordings, gallery, range requests |
| `test_motion.py` | Motion events, clips, crash recovery, dataset samples |
| `test_roles.py` | Hub, capture-only and storage-only nodes; node config; invalid config |
| `test_settings.py` | Every settings endpoint against its schema; request-body rules |
| `test_training.py` | Datasets, samples, boxes, the model registry, training runs and active learning, as a node without torch or the Label Studio SDK does them |
| `test_mcp.py` | MCP over HTTP and stdio, against the golden tool list |
| `test_storage.py` | Locations, the resumable transfer protocol, catalog, policy |
| `test_producers.py` | With a storage policy applied: snapshots, recordings, motion clips and timelapses as artifacts; what the older media URLs serve; deleting, retention, a full or missing destination, the local spool; capture for a peer; and one node handed between the two implementations (that last one needs both) |
| `test_fleet.py` | Three nodes: hub, capture-only, storage-only; proxy; delegated capture |
| `test_timelapse.py` | Capture, encode, smooth, serve |
| `test_compat.py` | Databases and config files from Python 1.10 and earlier |
| `test_cli.py` | Every command and option in the golden CLI tree |
| `test_upgrade.py` | Live: the reference makes real data, the build under test takes over the same folders, then the reference comes back (needs both; skipped for the reference alone) |
| `test_plugins.py` | The four published plugins, end to end: listing, ntfy on the wire, the event log, labels from an OpenAI-compatible endpoint, toggling without a restart |
| `test_v2.py` | `/api/v2`: one settings document per camera, device controls, the AI setup view (skipped for the reference) |
| `test_watch.py` | Smart alerts (`/api/v2/watch`, `/api/v2/events`): motion confirmed by the local model before it raises an alert, the alert's picture, the built-in phone push, the evidence picture and where a storage policy places it, the sentence about what is happening and its follow-up alert, what an unconfirmed event does, and that a node with nothing to look with still alerts (skipped for the reference) |
| `test_people.py` | People (`/api/v2/people`, `/api/v2/faces`, `/api/v2/recognize`): enrolling, renaming and forgetting; and, where the face models and photographs are provided (`TAILCAM_FACE_MODELS`, `TAILCAM_FACE_PICTURES`; `.github/scripts/face_fixtures.sh` fetches them), a person enrolled from one photo recognised in another, a stranger kept once and named, and a motion event whose alert says who is there (skipped for the reference) |

Every JSON response that goes through `harness/client.py` is also validated against
`contract/openapi.json`, with one rule stricter than the published schema: every declared property
must be present, because the Python server always emits every key and its clients rely on that.

## Mixed fleets

`TAILCAM_BIN_<NAME>` overrides the implementation for the node with that name, so one fleet can mix
them. The fleet test names its nodes `hub`, `cam` and `store`:

```bash
TAILCAM_BIN_CAM=/path/to/rust/tailcam python -m pytest conformance/test_fleet.py
```

runs a Rust camera node between a Python hub and a Python storage node, which is the gate for the
first milestone of the port.

## The reference launcher

`pyref.py` is the default `TAILCAM_BIN`. It is the `tailcam` command plus three test-only things
that deliberately live outside the shipping package:

- `TAILCAM_SYNTHETIC_ID` renames the synthetic camera, so tests can use a device-style id.
- A workaround for a 1.10 bug where a settings change stops a synthetic camera (described in the
  file and in `docs/rust-port/HAZARDS.md`).
- `CONFORMANCE_MUTANT` installs a deliberately broken variant; see below.

## Does the suite notice breakage?

```bash
python conformance/check_sensitivity.py
```

runs the relevant test files against each variant in `mutants.py` (a missing JSON field, a changed
error string, a trusted-any-Host server, an off-by-one transfer offset, and so on) and fails if any
variant passes. Add a mutant whenever you add a behaviour that matters and is easy to get subtly
wrong.

## Not covered

Stated so nobody assumes otherwise:

- Real cameras, Tailscale itself (identity headers are simulated from loopback), HomeKit, MQTT
  against a broker, the desktop app, the installers.
- A caller on a non-loopback address. The suite can only connect from loopback.
- Routes that need the network or optional Python packages: plugin marketplace, update check,
  training runs, VLM labelers, Label Studio.
- Storage migration jobs and node-to-node artifact handoff.
- Windows and macOS. The suite is written to be portable but has only been run on Linux.
