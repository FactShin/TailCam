# Port hazards

Behaviour of TailCam 1.10 that a translation to Rust is likely to lose, because it lives in ordering,
timing, error handling or a library default rather than in a line that says what it does. Every
module PR is reviewed against the items tagged for it.

How to read an entry: what the Python code does, where (`src/tailcam/...`), and, in brackets, the
conformance file that fails if the port gets it wrong. `[review]` means no black-box test can show
it and a reviewer has to check the code.

Paths are relative to `src/tailcam/` unless they start with another top-level directory.

## The rule for known weaknesses

Parity first. Where Python does something questionable, the port reproduces it and the item is
listed under "Decide after cutover" at the end. Otherwise a difference between the two servers
cannot be told apart from a bug.

## Known defects in the reference

Found while building the conformance suite. Not fixed, because Phase 0 changes no behaviour. The
port must not copy them.

1. **A settings change kills a synthetic camera.** `CameraManager.update_settings` re-applies every
   capture property as a float (`camera/manager.py:254-256`); `CameraWorker.set_property` stores it
   on the shared properties object (`camera/worker.py:106`); the synthetic source then calls
   `np.zeros((720.0, 1280.0, 3))`, which raises, and the capture thread exits. The camera keeps
   reporting `online` and never produces another frame. Real cameras are unaffected. The suite runs
   the reference with a three-line workaround (`conformance/pyref.py`). Fix in Python: coerce the
   sizes to `int` in `SyntheticCameraSource.read`. [`test_cameras.py`]
2. **An invalid rotation kills any camera.** `PATCH /api/cameras/{id}` accepts `rotation: 45` with
   a 200; `rotate()` raises `ValueError` on the capture thread (`camera/transforms.py:26`) and the
   thread exits, again with status `online`. The port validates rotation to a multiple of 90 and
   answers 422. Not in the suite, because the two servers are meant to differ here.

## Capture (`camera/`)

1. Frame buffer is latest-only: a slow consumer drops frames and never blocks the producer. `seq`
   restarts at 0 on a new buffer (`camera/frame.py:36-90`). [`test_stream.py`]
2. `last_wait_at` records when a consumer last waited. Two features read it: the worker stops
   decoding after 3 s with no consumer (`camera/worker.py:36`, `:170-183`) and a pulled remote feed
   closes after 30 s (`cluster/remote_feed.py:105-107`). A channel type with a receiver count is not
   equivalent: the motion worker sleeps between samples and still counts as watching. [review]
3. A camera restart replaces the buffer. Consumers re-acquire the new one and end when the camera is
   gone (`camera/frame.py:92-131`). Recorder, motion and timelapse all rely on it. [`test_cameras.py`
   restart, `test_settings.py` reload]
4. Device properties are written only on the capture thread, through a command queue
   (`camera/worker.py:105-122`). [review]
5. Ten consecutive read failures mark the camera degraded and reopen it; failed opens back off from
   0.5 s to 15 s (`camera/worker.py:27-32`, `:154-156`). [review]
6. A capture thread stuck in a driver read keeps ownership of the device; a replacement must not be
   started while it is alive (`camera/worker.py:86-98`). [review]
7. V4L2 open ladder: request MJPG and the size before streaming starts, then MJPG 640x480, then raw,
   then the driver default. This is the fix for two USB cameras on one Raspberry Pi bus
   (`camera/source.py:165-204`). `TAILCAM_RAW_V4L2=1` skips the MJPG attempts. [hardware]
8. An open counts only once a frame arrives (3 s; 2.5 s on V4L2), not when the device opens
   (`camera/source.py:91-104`). [hardware]
9. Windows tries DirectShow, Media Foundation, then any backend, and remembers which one delivered
   frames per device (`camera/source.py:106-134`). Enumeration tolerates index gaps when device names
   are known, because IR cameras sit between real ones (`camera/enumerate.py:111-139`). [hardware]
10. Linux enumeration keeps only nodes with the video-capture capability, using `device_caps` when
    the driver sets that bit; a busy node counts as a camera (`camera/enumerate.py:29-80`). [hardware]
11. The failure messages shown on the camera page are per-OS and written for users
    (`camera/worker.py:137-152`, `camera/source.py:321-346`). Keep the wording. [review]
12. Camera ids on Linux are device paths. Every URL that carries one has a double slash
    (`/stream//dev/video0.mjpg`), and empty path segments must survive routing and the proxy.
    [`test_cameras.py`, `test_stream.py`, `test_fleet.py`]
13. `CameraInfo.width`/`height` report the configured capture size, not the rotated frame size.
    [`test_cameras.py`]

## Streaming (`streaming/`, `web/routes_stream.py`)

1. Part framing is exact: `--frame\r\nContent-Type: image/jpeg\r\nContent-Length: N\r\n\r\n<jpeg>\r\n`,
   no preamble, no closing boundary (`streaming/mjpeg.py:113-118`). [`test_stream.py`]
2. A viewer may only go lower than the camera's settings: `min(requested, camera)` for fps, quality
   and width (`web/routes_stream.py:46-58`). The snapshot route's fallback quality is 85, the
   stream's is 80. [`test_stream.py`]
3. The fps throttle drops frames; it does not delay them (`streaming/mjpeg.py:103-106`). [`test_stream.py`]
4. One JPEG encode per (frame, transform, quality) is shared by all viewers
   (`streaming/mjpeg.py:30-63`). Python keys it by object identity, which can be reused after
   collection; key it by a buffer generation id. [review]
5. Stream waits use a separate pool of 96 threads so a video wall cannot starve the API pool of 40,
   and the 1 s frame-wait timeout is what lets a disconnected viewer release its thread
   (`streaming/mjpeg.py:23-27`, `:96-100`). In Rust: never run a blocking wait on the async runtime,
   and keep the timeout. [review]
6. Query parameters outside their range are a 422 naming the field, not a clamp. [`test_stream.py`]

## Motion (`motion/`)

1. Detection runs on a 320-pixel-wide copy; `min_area` is scaled by the area ratio and boxes are
   scaled back (`motion/worker.py:44`, `:147-167`). [review]
2. Pipeline: grayscale, 21x21 Gaussian blur, absolute difference, threshold
   `int(60 - sensitivity/100*55)`, two 3x3 dilations, external contours, polygon area at least
   `min_area`, bounding box (`motion/detector.py:37-63`). `contourArea` is polygon area, not a pixel
   count. Results need to be equivalent to OpenCV, not bit-identical; unit tests use the Python
   detector's test frames. [review]
3. Thumbnail and AI labelling run off the detection loop, one thread per event
   (`motion/worker.py:195-199`). [`test_motion.py`]
4. When motion ends, the worker waits `record_tail_seconds` (interruptibly), stops the recording,
   then closes the event with the recording id and its host (`motion/worker.py:209-226`). The
   shutdown path does the same so nothing stays open (`:229-243`). [`test_motion.py`]
5. A refusal from the recorder (role disabled, routing or storage error) is logged and detection
   continues; no clip is invented (`motion/worker.py:205-208`). [review]
6. At startup, events left open by a crash are closed and motion is re-armed on the cameras it was
   enabled for (`web/context.py:301-323`). [`test_motion.py`]

## Media (`media/`)

1. Recording writes exactly `fps` frames per wall-clock second: repeat the last frame when the
   source is slower, drop when faster, at most 5 catch-up frames per pass, resync after falling 2 s
   behind (`media/recorder.py:72-121`). Otherwise slow sources play back fast. [review]
2. ffmpeg command: raw BGR on stdin, libx264, `-preset` veryfast (ultrafast on low-power hosts),
   `-crf 23`, yuv420p, even dimensions, **no `+faststart`** (`media/video_sink.py:52-66`).
   [`test_media.py` checks H.264 in an mp4]
3. Closing: end stdin, drain stderr while waiting up to 120 s, kill on timeout, delete the file if
   ffmpeg failed or wrote nothing (`media/video_sink.py:99-145`). [review]
4. Refuse to start a recording with less than 200 MB free (`media/video_sink.py:197-225`). [review]
5. All sessions are stopped in parallel at shutdown, because a serial stop outlived systemd's stop
   timeout (`media/recorder.py:327-339`). [review]
6. The stop response carries the id of a finished, listed clip. [`test_media.py`]
7. File responses support `Range` (single range, suffix range, 416 with `bytes */size`), with
   `Accept-Ranges`, `ETag` and `Last-Modified`. [`test_media.py`]
8. File names: `<safe id>_<YYYYmmdd-HHMMSS[-mmm]>.<ext>` in local time; unsafe characters become `_`
   (`media/storage.py:19`, `media/recorder.py:151-162`). Rows store absolute paths. [`test_compat.py`]
9. Python falls back to OpenCV's video writer when ffmpeg will not start
   (`media/video_sink.py:148-248`). The port has no such fallback: if ffmpeg is missing, recording
   fails with a clear message. [review]
10. ffmpeg is found on PATH, then at known per-OS paths; Python's last resort is the binary bundled
    by the `imageio-ffmpeg` package (`timelapse/ffmpeg.py:22-25`, `:69-98`). The Rust build needs its
    own last resort, decided in Phase 6. [review]

## Fleet (`cluster/`, `tailscale/`, proxy and remote routes)

1. Discovery probes `GET {base}/api/system` and accepts only a dict with a string `version`; it
   skips itself by comparing `host` (`cluster/service.py:152-183`). No version comparison exists
   anywhere, so mixed versions and mixed implementations interoperate. [`test_fleet.py`]
2. Peer key: first DNS label, lowercased, anything outside `[a-z0-9-]` replaced by `-`
   (`cluster/service.py:84-86`). Duplicate keys: the last one wins. [`test_fleet.py`]
3. A failed list fetch marks the peer offline, which fires a node-offline notification
   (`cluster/service.py:246`, `web/context.py:408-414`). A partial-role node must answer every list
   endpoint. [`test_fleet.py`, `test_roles.py`]
4. A peer item that fails schema validation makes the hub's whole response a 500
   (`web/routes_api.py:128`, `:500`, `:553`; `web/routes_fleet_v1.py:68`). Invalid timelapses are
   skipped instead. Emit every field. [`test_fleet.py`]
5. Aggregation tags each item with `host` and `proxy_prefix`; for events it rebases the recording
   owner, which may be a third node (`cluster/service.py:214-262`). [`test_fleet.py`]
6. The proxy decodes the path a second time, then rejects dot segments, `\`, `%`, `?`, `#` and
   control characters (400), `api/v1` (403), and a first segment of `mcp` or `proxy` (403)
   (`web/routes_proxy.py:57-76`). A decoding difference reopens the bypass. [`test_fleet.py`]
7. The proxy strips `Tailscale-*`, hop-by-hop headers, `Origin` and `Referer`; the fleet relay
   strips `Tailscale-*` and hop-by-hop headers but forwards `Origin` and `Referer`
   (`web/routes_proxy.py:24-48`, `web/routes_fleet_v1.py:166-173`). A peer only ever sees the calling
   node's identity. [`test_fleet.py`]
8. The proxy forwards without redirects, without proxy environment variables, with no read timeout
   (streams are open-ended), buffers the request body and streams the response raw
   (`cluster/service.py:117-124`, `web/routes_proxy.py:79-141`). [review]
9. The proxy rewrites one response: `POST .../timelapse/start` is re-validated and its `host` and
   `proxy_prefix` rebased for the dashboard that asked (`web/routes_proxy.py:106-132`). [`test_fleet.py`]
10. Capture routing: unreachable storage node means "down for 20 s"; 409 on start means adopt the
    existing session; a `role_disabled` body is never retried locally; unacknowledged stops are
    retried from the monitor loop (`media/capture_router.py:84-99`, `:171-184`, `:240-247`, `:286`).
    [`test_fleet.py`]
11. A unified-storage node answers 409 when it cannot read the source's node id, and the source
    adopts any 409 as "already recording" (`web/routes_remote.py:52-56`). A capture node must answer
    `/api/v1/node/config`. [`test_fleet.py`]
12. Remote feed: scan the byte stream for JPEG start and end markers and ignore multipart headers;
    drop parts over 16 MB; reconnect backoff 1 s to 30 s; 15 s read timeout
    (`cluster/remote_feed.py:38-66`, `:119-157`). [`test_fleet.py`]
13. `/api/remote` validates camera ids against `^[A-Za-z0-9_./:-]{1,200}$` and rejects `..`
    (`web/routes_remote.py:60-69`). [review]
14. Tailscale is driven through its CLI with a 5 s timeout: `status --json`, `serve --help` (to
    detect `--accept-app-caps`), `serve --bg [--accept-app-caps=...] --https=PORT localhost:PORT`
    (`tailscale/client.py:79-190`). The binary is also looked for at seven absolute paths, because
    services run with a minimal PATH. Child processes must not open a console window on Windows
    (`proc.py`). [review]
15. Blocking work that Python does on its event loop today (the Tailscale subprocess inside
    discovery, local health, disk checks) must go to blocking threads in Rust. [review]

## Storage (`storage/`, `web/routes_storage_v1.py`)

1. Transfers: refuse symlinks and hard-linked targets (`O_NOFOLLOW`, regular file, one link); a
   retried chunk must byte-match what was acknowledged; bytes beyond the acknowledged offset are
   truncated; every chunk is fsynced (`storage/transfers.py:25-37`, `:227-269`). [`test_storage.py`]
2. Commit: re-hash the whole file, fsync, rename to `.tailcam-object-<id><ext>`, fsync the
   directory. If the incoming file is gone, recover from the final name
   (`storage/transfers.py:271-349`). Windows has no directory handles and needs a writable handle to
   flush. [`test_storage.py`; Windows by review]
3. Idempotency: `begin` matches on (origin, idempotency key) or (artifact, location) and compares a
   content identity that excludes delivery fields (`storage/transfers.py:79-92`, `:138-158`). At
   most 128 active transfers. [`test_storage.py`]
4. Storage writes use `BEGIN IMMEDIATE` and hold the write lock across the chunk write, fsync and
   whole-file hash (`storage/catalog.py:63-72`, `storage/transfers.py:233-349`). A connection pool
   must not change who waits on whom. [review]
5. The JSON columns are pydantic output and SQL filters them with `json_extract`
   (`storage/service.py:1094-1099`, `:1139-1150`, `:1233-1265`; `storage/transfers.py:167-170`).
   Same field names, same value types, booleans as JSON true and false. [`test_storage.py`]
6. Location identity: a marker file plus the root's device and inode numbers, checked before every
   operation (`storage/locations.py:107-164`). On Windows Python reports the volume serial and file
   index. Different values make every location read as `mount_changed`. [`test_storage.py` restart;
   Windows by review]
7. Legacy files are adopted under ids from two different `uuid5` schemes
   (`storage/service.py:890`, `storage/migration.py:387-392`). Reproduce both exactly. [review]
8. Request bodies are bounded and validated by hand; a bad body is a fixed 422 message that never
   echoes the input (`web/routes_storage_v1.py:50-75`). [`test_storage.py`]
9. A refused admission is a 200 with `allowed: false`. A protected artifact refuses deletion with
   409 `artifact_protected`. A stale policy update is 409 `policy_changed`. [`test_storage.py`]
10. A fresh node has no policy applied; unified storage is opt-in and enabling it changes how every
    producer writes (`storage/service.py:129-156`). [`test_storage.py`]
11. Artifact content relayed from another node: single range only, identity encoding only, a hop
    marker header to prevent loops (`web/routes_storage_v1.py:301-400`). [review]
12. Migration jobs become `paused` on restart and resume only when asked; exception text is never
    stored (`storage/migration.py:51-57`, `:685-697`). [review]

## Persistence and config (`persistence/`, `config.py`, `paths.py`)

1. Migration is additive: replay `CREATE TABLE IF NOT EXISTS`, add missing columns with
   `ALTER TABLE`, set `schema_version` to 13 (`persistence/store.py:249-343`). [`test_compat.py`]
2. WAL, foreign keys on, a 5 s busy timeout (Python's default), one connection per thread
   (`persistence/store.py:297-308`). [review]
3. The node id lives only in the database and must never change (`persistence/store.py:345-356`).
   [`test_boot.py`, `test_compat.py`]
4. Config sections drop unknown keys silently; `[node]` accepts only `name` and `roles`; a parse
   error or invalid `[node]` stops the node and preserves the file (`config.py:376-387`, `:433-467`).
   [`test_compat.py`, `test_roles.py`]
5. `config_version` migrations: below 2, `motion.auto_record` becomes true; below 3, low-power hosts
   get lighter defaults only where the user kept the old default (`config.py:489-508`). [`test_compat.py`]
6. Save is atomic and private: temp file in the same directory, fsync, rename, mode 0600, under a
   process-wide lock (`config.py:536-562`). [`test_compat.py`]
7. Handlers change the in-memory config and save it; only node config takes a lock. The CLI writes
   the file directly, and a running server overwrites that on its next save. [review; see "Decide
   after cutover"]
8. Paths per OS, the `TAILCAM_CONFIG_DIR` / `TAILCAM_CONFIG` / `TAILCAM_DATA_DIR` overrides, and
   refusing to recreate a configured media directory that has disappeared (`paths.py:33-164`).
   [every test uses the overrides]
9. `/api/system` lists roles alphabetically; `/api/v1/node/config` keeps the canonical order.
   [`test_boot.py`, `test_roles.py`]

## HTTP layer (`web/`, `security/`)

1. Security headers on every response, added only if the handler did not set them; exact CSP
   (`web/security.py:26-46`, `:124-125`). [`test_security.py`]
2. The Host allowlist applies to reads too: `localhost`, `*.ts.net`, or any IP literal
   (`web/security.py:67-84`). [`test_security.py`]
3. Origin check on POST, PUT, PATCH, DELETE: `localhost`, `*.ts.net`, or an IP literal equal to the
   Host. No Origin passes. Exact strings `untrusted host blocked` and `cross-origin request blocked`;
   the extension matches the second (`web/security.py:87-122`,
   `browser-extensions/shared/lib/api.js:110`). [`test_security.py`]
4. No CORS headers, ever. [`test_security.py`]
5. Identity headers are trusted only from a loopback socket peer; `X-Forwarded-For` is never
   honoured (`security/principal.py:39-41`, `cli.py:205-215`). In axum: `ConnectInfo`, not a
   forwarded header. [`test_identity.py`; the non-loopback case by review]
6. A user with a capability grant gets exactly the granted roles, even none; only a user with no
   grant at all is treated as admin (`security/principal.py:46-62`). [`test_identity.py`]
7. Loopback with a local Host and no identity is the local admin; a tailnet Host with no identity
   is unverified (`security/principal.py:73-83`). [`test_identity.py`]
8. Errors are `{"detail": ...}`, plus `code` and `role` for role and storage errors; a disabled role
   is 503, never 409 (`web/app.py:52-74`). [`test_roles.py`]
9. Routes with a camera id match greedily and depend on registration order:
   `.../timelapse/preflight` must win over `/api/cameras/{id}` (`web/routes_api.py:215`, `:226`).
   [`test_fleet.py` preflight, `test_cameras.py`]
10. Unknown GET under `/api`, `/stream`, `/media`, `/proxy`, `/static`, `/assets`, `/mcp` is a JSON
    404; any other unknown GET is the dashboard; any unknown non-GET path is 405; no trailing-slash
    redirects; the fallback cannot leave its directory (`web/app.py:24-131`). [`test_router.py`]
11. Request bodies: unknown fields ignored (except node config and storage, which forbid them);
    `"9"` accepted for an integer; `exclude_unset` on camera stream settings and notifications
    means omitted and null differ (`web/routes_api.py:250-252`, `:1393`). [`test_settings.py`,
    `test_cameras.py`]
12. 422 bodies for field validation are a list of `{type, loc, msg, input, ...}`. Clients only need
    `loc`, `type` and `msg`. [`test_settings.py`, `test_stream.py`]
13. Success bodies always carry every declared key, with nulls. [every test, through the client]
14. Timestamps are float epoch seconds. A NaN in a response is a 500 in Python and `null` in
    serde_json. [review]
15. `HEAD` on API and file routes is 405 in Python. Not asserted; answering HEAD is acceptable.
16. The middleware's own 403 responses carry no security headers in Python. Not asserted; adding
    them is acceptable.
17. JSON sent without a `Content-Type`: parsed by older FastAPI, rejected by 0.165. The dashboard
    always sends the header and the extension sends no bodies. The port accepts it. Not asserted.

## Roles and lifecycle (`node.py`, `web/context.py`)

1. Roles are fixed at boot; a change is saved and reported as `restart_required`
   (`web/routes_node_v1.py:70-106`). [`test_roles.py`]
2. A hub skips camera discovery and model loading; a node without the analysis role never opens an
   HTTP pool to Ollama (`web/context.py:55-89`, `:299-316`). [`test_roles.py`]
3. Startup order and recovery: close stale events, mark active timelapses and training runs
   interrupted, discover and start cameras, re-arm motion, prune, start storage, start the monitor
   (`web/context.py:275-339`). [`test_motion.py`, `test_compat.py`]
4. The monitor loop (every 8 s) seeds its baseline silently so nothing alerts for state that was
   already true, then drives pruning (5 min), stale remote sessions (180 s), stop retries and Linux
   re-discovery (30 s) (`web/context.py:384-464`). [review]
5. Shutdown order: monitor, migration, HomeKit, MQTT, motion, capture routing, timelapse, remote
   feeds, active learning, training, cameras, inference, storage (`web/context.py:341-365`). [review]
6. The low-power profile (under 2 GB RAM, or a Raspberry Pi under 4 GB, or `TAILCAM_LOW_POWER`)
   changes encoder preset, thread counts and defaults (`hostinfo.py`, `config.py:412-431`). [review]

## MCP (`mcp/`)

1. Stateless: no session id, protocol revision read from each request's header (default
   `2025-03-26`), unsupported revision is 400 (`mcp/transport_http.py:115-185`). [`test_mcp.py`]
2. Status codes: 404 when disabled, 401 unverified, 400 parse or shape errors, 202 for
   notifications, 405 with `Allow: POST` for GET and DELETE, 302 to `/agents` for a browser.
   [`test_mcp.py`, `test_router.py`]
3. A message without an `id` key is a notification; `"id": null` is a request
   (`mcp/protocol.py:103-106`). Batches are accepted over HTTP and rejected on stdio. [`test_mcp.py`]
4. SSE only when the client accepts `text/event-stream` and not `application/json`. [`test_mcp.py`]
5. Tool definitions are contract: names, order, descriptions, input schemas, minimum role, write
   flag (`contract/golden/mcp.json`). [`test_mcp.py`]
6. Tools call the node in-process as loopback admin, so the MCP layer is the only role gate. Keep
   the camera-id and proxy-prefix guards (`mcp/client.py:32-60`). In Rust, an in-process call must
   not skip them. [`test_mcp.py`]
7. Tool failures are results with `isError: true` and a `tailcam.*` code, not JSON-RPC errors.
   Write tools need `confirm=true`; fleet writes need the exact `confirm_scope` string.
   [`test_mcp.py`]
8. Write tools are audited as `mcp.<tool>` over HTTP; stdio is a fixed local admin with no audit
   (`mcp/toolctx.py:46-80`, `mcp/transport_stdio.py`). [`test_mcp.py`]

## Timelapse, AI, notifications, integrations

1. Timelapse frames are numbered stills `%06d.jpg`, kept for re-encoding and smoothing; encode goes
   to a `.pending.mp4` and is renamed (`timelapse/service.py:747-813`). [`test_timelapse.py`]
2. Smoothing arguments come from a fixed table; nothing a client sends reaches the ffmpeg command
   line (`timelapse/ffmpeg.py:26-38`). RIFE failures fall back to ffmpeg. [`test_timelapse.py`]
3. The built-in detector never blocks a request on a download: it provisions in the background,
   returns no boxes until ready, retries failures at most once a minute, and serializes inference
   (`ai/detector.py:184-229`). Model downloads have no checksums today; the port adds them. [review]
4. Detector output is normalized centre and size (`cx, cy, w, h` in 0..1). [review]
5. Ollama calls: `/api/generate` with `format: "json"` and temperature 0; labels are coerced into a
   fixed set (`ai/analyzer.py:102-128`). [review]
6. Notifications: per-camera cooldown, label allowlist, minimum confidence; the webhook payload is
   `{"source":"tailcam","kind","title","body","severity","ts", ...data}` (`notify/service.py`). [review]
7. Home Assistant discovery topics, `unique_id`, `object_id`, slugs and the MQTT `client_id` must be
   byte-identical, or Home Assistant creates duplicate entities
   (`integrations/homeassistant.py:83-143`, `:183`; `contract/golden/mqtt_discovery.json`). [review
   against the golden file]
8. The Ollama readiness probe runs in a child process to bound a blocking DNS lookup
   (`management/runtime_probe.py:113-155`). Port it as a hidden subcommand. [review]

## Sidecar boundary (training, VLM labelers, plugins, HomeKit)

1. `.pt` files are Python pickles and Florence-2 loads remote code
   (`training/service.py:506`, `activelearning/florence.py:99-107`). Both run only in the sidecar. [review]
2. Dataset splits use Python's seeded shuffle (`training/runner.py:60`, `:130`). Keep export in the
   sidecar, or accept different splits; decide once. [review]
3. Plugins receive live Python objects; analyzer plugins receive numpy frames and call OpenCV
   (`marketplace/plugins/openai_analyzer.py:67-81`). The plugin host needs numpy and OpenCV for
   that plugin kind only. [review]
4. Plugins import `tailcam.plugins.sdk`, `tailcam.plugins.hookspecs`, `tailcam.paths` and
   `tailcam.ai.analyzer`; the sidecar must provide that package. [review]
5. HomeKit pairing state (`<config>/homekit.state`) is HAP-python's own format. It stays valid
   because HomeKit stays on HAP-python. [review]
6. Plugin motion hooks see every event regardless of notification filters, and a failing hook never
   breaks detection (`web/context.py:110-126`). [review]

## Packaging and operations

1. Service labels must not change: `tailcam.service`, `com.tailcam`, Scheduled Task `TailCam`
   (`service/installer.py`). [review]
2. The installers' rollback gate requires `/api/system` to report the expected version, node id and
   roles (`service/readiness.py:62-93`). The binary needs the same check as a subcommand. [review]
3. On Linux and Windows the virtualenv lives inside the data directory
   (`install-linux.sh:25`, `install.ps1:37-38`). Removing it must not touch anything else. [review]
4. The version appears in about a dozen files and a test enforces they match
   (`tests/test_version.py`). [review]
5. `run` refuses a taken port with a message that names the likely cause, the background service
   (`cli.py:167-186`). [`test_cli.py`]
6. A windowless service on Windows has no stdout; logs go to `<data>/tailcam.log` (`cli.py:141-148`).
   [review]

## Decide after cutover

Reproduced during the port; each is a decision for a later release, not for the translator.

1. The older `/api/*`, `/stream`, `/media` and `/proxy` routes have no per-caller authorization.
   That includes `GET /api/fs/browse` (lists host directories) and `GET /api/notifications` (returns
   webhook URLs and tokens in clear). [`test_identity.py` asserts the current behaviour]
2. HTTP role checks are set membership, so an admin-only grant fails a viewer check; MCP ranks
   roles. [`test_identity.py`, `test_mcp.py`]
3. MCP resources and prompts have no role check, except the audit resource. [review]
4. CLI config writes race the server's in-memory copy.
5. Model downloads have no checksums.
6. The host check does not strip a trailing dot; the principal parser does
   (`web/security.py:49-56`, `security/principal.py:148`).
7. `uptime_seconds` in node health is always about zero, because the service object is built per
   request (`web/routes_node_v1.py:111`).
8. The remote-feed JPEG scanner would split a JPEG that embeds a thumbnail at the inner end marker.
