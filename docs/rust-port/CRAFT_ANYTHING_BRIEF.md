# Brief for the tool writing the Rust modules

Paste the "Standing brief" once at the start of a session, then one "Task card" per module. The
brief is written for Craft Anything but assumes nothing about it; any code-writing agent can use it.

---

## Standing brief

You are porting TailCam from Python to Rust, one module at a time. TailCam is a webcam server:
it captures from cameras, streams MJPEG over HTTP, records, detects motion, and joins other TailCam
nodes into one dashboard over Tailscale. The Python version (1.10.0) is in `src/tailcam/` and is the
reference. It keeps shipping while the port is in progress.

**The goal is an identical server, not a better one.** Same URLs, same JSON, same status codes,
same error strings, same files on disk, same CLI. A user upgrades by replacing the program; their
database, `config.toml`, dashboard, browser extension and the other nodes in their fleet must not
notice. Other nodes may still be running Python.

### Where things are

| Path | What it is |
|---|---|
| `docs/rust-port/PLAN.md` | Architecture, crate list, phases and their gates |
| `docs/rust-port/MODULE_MAP.md` | Every Python file, its destination crate and phase |
| `docs/rust-port/HAZARDS.md` | Behaviour that is easy to lose in translation, by module |
| `contract/openapi.json` | Every HTTP route and response schema, in route order |
| `contract/schemas/storage.json` | Bodies of the storage routes, which OpenAPI does not describe |
| `contract/golden/` | MCP tool definitions, CLI command tree, default config, MQTT payloads |
| `contract/fixtures/` | Databases written by Python that the Rust store must open |
| `conformance/` | Black-box tests. They start whatever `TAILCAM_BIN` points at |
| `rust/` | The Cargo workspace you write into |

### Rules

1. **One module per task.** Never translate more than the task card names.
2. **Read the Python first, including every comment.** The comments record why the code is the way
   it is: a Raspberry Pi USB limit, a Windows driver that opens and never delivers a frame, an
   ffmpeg pipe that deadlocks. Carry each such comment into the Rust next to the equivalent code.
3. **Read the HAZARDS.md section for your module** before writing, and again before you finish.
4. **Implement the traits and types the spine defines.** Do not change a trait to make your module
   easier; say what you need in the PR description instead.
5. **No improvements.** No new endpoints, no renamed fields, no changed defaults, no extra
   validation, no "more idiomatic" response shape. If Python does something that looks wrong, copy
   it and add a line to the PR description. Exception: the two defects listed at the top of
   HAZARDS.md are not copied.
6. **Port the unit tests.** Find the Python tests for your module in `tests/` and port the ones that
   test pure logic (no monkeypatching of internals) as Rust unit tests in the same PR.
7. **Dependencies.** No `opencv` crate. Use the crates named for your crate in PLAN.md; adding
   another needs a reason in the PR description.
8. **Concurrency.** HTTP and network I/O on tokio. Camera reads on a dedicated OS thread. JPEG
   encode, motion, detection, hashing and anything that touches the filesystem in bulk go to
   blocking threads. Never block the async runtime. Never hold a lock across an `.await`.
9. **Errors.** No `unwrap()`, `expect()` or `panic!` on a request path or a worker loop. A camera
   that fails must go offline and retry, not take the process down.
10. **`unsafe`** only inside camera FFI, each block with a comment saying why it is sound.
11. **Platforms.** Code must build on Linux, macOS and Windows even when a feature is Linux-only;
    gate with `cfg`, never with a runtime panic.
12. **Child processes** (ffmpeg, tailscale) never open a console window on Windows.

### Test-only environment variables the binary must honour

| Variable | Meaning |
|---|---|
| `TAILCAM_SYNTHETIC=1` | Use the built-in synthetic camera instead of hardware. Same pattern as Python (`camera/source.py:264-304`): 1280x720, a gradient that shifts 4 pixels per frame and a white square moving on sine and cosine paths. |
| `TAILCAM_SYNTHETIC_ID` | The id of the synthetic camera. Default `synthetic-0`. The suite sets `/dev/video0` so URLs carry slashes like a real Linux install. |
| `TAILCAM_DATA_DIR`, `TAILCAM_CONFIG_DIR`, `TAILCAM_CONFIG` | Override where data and config live |
| `TAILCAM_HOST` | This node's name, as peers see it |
| `TAILCAM_PEERS` | Comma-separated peer base URLs, in addition to config and discovery |
| `TAILCAM_LOW_POWER=0\|1` | Force the host profile |
| `TAILCAM_URL` | The node `tailcam mcp stdio` talks to |

### How your work is checked

```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
TAILCAM_BIN="$PWD/rust/target/debug/tailcam" python -m pytest conformance/<files for your phase>
```

The conformance files for each phase are listed in PLAN.md. The suite starts your binary with
`<TAILCAM_BIN> setup ...` and `<TAILCAM_BIN> run --host 127.0.0.1 --port N --no-tailscale`, edits
`config.toml` between runs, and talks HTTP. Every JSON response is checked against
`contract/openapi.json` with every declared key required. For fleet tests, the other nodes can be
Python: see `conformance/README.md`.

A route that your phase has not reached answers `501 {"detail": "..."}`. It never answers
`role_disabled`; that code means the role is switched off in this node's config.

### What a pull request contains

- The module, its unit tests, and nothing else.
- A description with: the Python files ported; every deliberate difference from Python and why;
  every HAZARDS.md item for the module with one line on how the code satisfies it; the conformance
  files that now pass; anything you could not verify (hardware, another OS).

---

## Task card template

```
MODULE: <crate>::<module>            PHASE: <n>
PYTHON SOURCES (read all of these, top to bottom):
  src/tailcam/<...>.py
  tests/<...>.py                      (unit tests to port)
SPINE ITEMS TO IMPLEMENT:
  trait <Name> in rust/crates/<crate>/src/<file>.rs
  types <...>
HAZARDS: docs/rust-port/HAZARDS.md, section "<section>", items <n, n, n>
CONTRACT: contract/<file>, operations <METHOD path, ...>
DONE WHEN:
  cargo clippy and cargo test pass
  conformance/<file>.py passes with TAILCAM_BIN set     (or: lists the tests still expected to fail and why)
OUT OF SCOPE: <what the next card covers>
```

## Example card: the frame buffer and MJPEG stream

```
MODULE: tailcam-imaging::{frame, mjpeg}          PHASE: 2
PYTHON SOURCES:
  src/tailcam/camera/frame.py
  src/tailcam/streaming/backend.py
  src/tailcam/streaming/encoder.py
  src/tailcam/streaming/mjpeg.py
  src/tailcam/camera/transforms.py
  tests/test_frame_buffer.py, tests/test_frame_consumer.py, tests/test_mjpeg.py, tests/test_transforms.py
SPINE ITEMS TO IMPLEMENT:
  struct FrameBuffer, struct FrameConsumer, trait StreamBackend, struct StreamTransform
HAZARDS: "Capture" items 1-3; "Streaming" items 1-6
CONTRACT: GET /stream/{camera_id}.mjpg, GET /stream/{camera_id}/snapshot.jpg
DONE WHEN:
  ported unit tests pass
  conformance/test_stream.py passes with the synthetic source from the previous card
OUT OF SCOPE: camera worker and manager (next card); V4L2 (card after that)
```

## Order of cards

Follow the phases in PLAN.md. Within a phase, go bottom-up: types and pure logic first, then the
service that uses them, then the routes. MODULE_MAP.md lists every file with its phase.
