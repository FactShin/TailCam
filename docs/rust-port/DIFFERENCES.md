# Deliberate differences from 1.10

The Rust build is checked against the Python server's behaviour, and where it differs on purpose
the difference is listed here. Anything not listed is meant to be identical; if it is not, that is
a bug.

## Picture and performance

| What | 1.10 | 2.0 | Why |
|---|---|---|---|
| A camera that delivers JPEG | Every frame decoded, every viewer's frame re-encoded | A viewer whose view does not change the picture gets the camera's own bytes | No decode, no generation loss |
| When that direct path is used | Never | Unless the viewer asks for a lower quality (`q`), or a quality is set on the camera | A quality somebody chose is honoured; the node-wide default is not a reason to recompress |
| Recording a JPEG camera | Decoded, sent to ffmpeg as raw frames | The camera's JPEGs are piped to ffmpeg | A tenth of the bytes cross the pipe, and TailCam decodes nothing |
| Snapshots and timelapse stills from a JPEG camera | Re-encoded at quality 92 or the configured quality | Saved as the camera sent them | Better than any re-encode |
| Motion analysis of a JPEG camera | Full decode, then shrink to 320 px | Decoded directly at reduced size | Several times cheaper |
| Stream throttle (`fps`) | A frame arriving a moment early is dropped, so 30 fps viewed at 15 often gave 10 | Small tolerance, schedule kept | The viewer gets the rate asked for |
| Hashed dashboard assets | No cache headers | `Cache-Control: immutable`; `index.html` and the service worker `no-cache` | Faster reloads over the tailnet, and an upgrade shows up at once |

## Safer behaviour

| What | 1.10 | 2.0 |
|---|---|---|
| Camera rotation that is not a multiple of 90 | Accepted, then the capture thread died | 422 |
| A settings change on the synthetic camera | Capture thread died | Keeps running |
| Request body size | Unlimited | 64 MiB |
| A camera read that stalls | Could hold a stop for as long as the driver blocked | Reads wait at most one second at a time |
| One picture from a camera nobody is watching (snapshot, `snapshot.jpg`, on-demand detection, a training sample) | 1.10.0 only: the last frame anyone had watched, however old; a snapshot or sample was dated as if just taken. 1.10.1 behaves as 2.0 does, and `conformance/test_stream.py` holds both to it | Captured after the request and dated by its capture. An error, or no sample, if the camera delivers nothing within 3 seconds |
| A peer list item that does not fit its schema | The whole list answered 500 | That item is dropped |
| `DELETE /api/cameras/{id}` for an unknown id | 404, and the id was added to the hidden list anyway | 404, nothing hidden |
| Security headers on a 403 from the host or origin check | Absent | Present |
| JSON body with no `Content-Type` | Depends on the FastAPI version | Accepted |

## Home Assistant, Apple Home and the firewall (1.11)

| What | 1.11 | 2.0 | Why |
|---|---|---|---|
| `tailcam homekit` | Asks the running service | The same, and the same words. The settings table 1.10 printed is gone in both | |
| Setup code in the terminal | Drawn by a Python library | Drawn by the program itself; same size and border | |
| `firewall.json`, the note of what `network-setup` opened | Believed as written | Only `tcp/` and `udp/` ports and plain zone names are believed, and the file is made private even if it already existed with another mode | What it says ends up in commands run as root |
| Taking rules back when `--remove` may not | The uninstaller asked the Python module | `tailcam network-setup --hand-over` prints the commands and forgets them. It is left out of `--help` | There is no Python module to ask |
| Whether Windows runs it as administrator | Asked Windows through `ctypes` | Asked through PowerShell | No Windows-only code to maintain for one question |
| Windows: the programs checked for a blocking rule | `python.exe`, `pythonw.exe` | `tailcam.exe`, `tailcamw.exe`, and the Python behind the add-on when there is one | Those are the programs that listen |
| What the macOS and Windows notes call the program | Python | TailCam, or Python where HomeKit is meant | That is the name the system's prompt shows |
| Two of `--check`, `--remove`, `--summary` at once | Refused in a frame drawn by the `rich` library | Plain, like every other usage error in 2.0 | |
| Where the HomeKit bridge runs | Inside the server; HAP-python is one of TailCam's own requirements | The server decides everything (which cameras, their numbers, the setup code, the name, the port, what `ffmpeg` is told). A small Python process in the add-on runs HAP-python and nothing else | HomeKit's camera protocol has no finished Rust implementation |
| Getting the library | Comes with TailCam | The installers and `tailcam update` run `tailcam addon install homekit --if-wanted`: where this node shows cameras in Apple Home and cannot yet, it fetches the library into the add-on's own environment, and says nothing otherwise. The Docker image carries it | 2.0 itself has no Python to carry it in |
| When the library is not there | Cannot happen | HomeKit stays off and says why in one sentence, in the dashboard, `tailcam homekit` and `doctor`: not installed (with the command to run), no Python 3.9 or newer on this computer, or an image built without it. It starts by itself once the library is there | |
| HAP-python older than 5.2 | Ruled out by TailCam's own requirement | Refused when the bridge would start, by the server and again by the add-on, with the command that replaces it | Before 5.2 anyone on the network could pair without the setup code, and a 1.10 environment that 2.0 borrows may hold one |
| Motion and online state in Apple Home | The bridge reads them every second | The server sends a change when it happens, and everything every 10 seconds | Two processes |
| `tailcam addon install homekit` while TailCam runs | | Asks the running service to start the bridge, so no restart is needed | |
| Settings version 4: HomeKit on unless switched off | In force | Written and tested; in force when 1.11 is the release on `main` | 2.0 is held to the release on `main`, which writes version 3 |
| Home Assistant: the form that adds a camera | Five fixed fields, without the camera's name | Exactly the fields the form says it has: the name when adding, none when changing the address | A real Home Assistant (2026.2.3) requires the name and refuses the form. With 1.11.0 the approval goes through, it says "not ready yet" from then on, and no camera ever arrives |
| Home Assistant refuses the camera's details | "Home Assistant is not ready yet. TailCam keeps trying.", for ever | "Home Assistant did not accept the camera's details (name). Update TailCam; if it is up to date, this version of Home Assistant is one it does not know yet." Only field names are shown, never what was sent | The next change to that form should cost its owner one sentence, not an evening |
| Home Assistant: the sensors of a renamed camera | Registered again under the new name | The same, and renamed in Home Assistant's own list unless their owner already named them there | A real Home Assistant goes on showing the first name a sensor registered with |
| Home Assistant: the camera's short entity id | Renamed to `camera.<name>` after adding, counting its own id as taken | Left alone when Home Assistant already gave it that id | With the name in the form Home Assistant chooses `camera.porch` itself; renaming it to its own id made `camera.porch_2` |

## Not carried over

| What | Why |
|---|---|
| `/api-docs`, `/api-redoc` | Their scripts load from a CDN that the content security policy blocks, so they never rendered. `/openapi.json` is served. |
| OpenCV video writer fallback when ffmpeg is missing | There is no encoder without ffmpeg; recording reports that ffmpeg is not installed. |
| `python_version` in node health | Present for compatibility, always empty. |

## Analysis

| What | 1.10 | 2.0 | Why |
|---|---|---|---|
| Built-in detector engine | OpenCV's DNN module, or Ultralytics when its extra was installed | One engine, `tract`, running the same YOLOv4-tiny weights converted in memory. `/api/detection` reports `engine: "tract"` | No OpenCV and no Python at inference time |
| `[detection] engine = "ultralytics"` | Ran an Ultralytics model in-process | Logged once; the built-in engine is used | That engine needs Python. Detection keeps working instead of stopping |
| `[detection] model` | An Ultralytics model name or path | Ignored | Same reason |
| Model download | No integrity check; a truncated file was caught by size | SHA-256 pinned in the binary. A file that does not match, on disk or freshly downloaded, is never loaded | A model file is code the node runs |
| Network description (`.cfg`) | Downloaded from a `master` branch | Shipped inside the binary | An upstream edit can never disagree with the pinned weights |
| Detector with detection switched off or routed to another node | Stayed loaded until restart | Unloaded | An idle detector costs no memory |
| Picture shrunk for the detector | Sampled without filtering | Averaged (anti-aliased) | Less noise from fine texture; scores differ by a few points |
| Frame handed to analysis from a JPEG camera | Full decode | Decoded at reduced size, never below 768 wide or 416 high | Cheaper, and nothing the models use is lost |
| `POST /api/detect-image` body | Anything OpenCV could read | JPEG | TailCam nodes only send JPEG; another format answers 400 |
| A model deselected after it failed to load | `/api/ai` kept showing the old failure | The message is cleared | Nothing is selected, so there is nothing to explain |

## Plugins

| What | 1.10 | 2.0 | Why |
|---|---|---|---|
| The four published plugins (ntfy, Slack, motion event log, OpenAI-compatible analyzer) | Python files loaded into the server | Part of the binary. Installing, disabling and removing the file from the Plugins page works as before and is still what switches each one on; the same `[plugins.settings.*]` tables configure them | No Python needed for anything in the marketplace today |
| Any other plugin (someone's own, or an edited copy of a published one) | Imported into the server process | Runs in the Python add-on's plugin host: a separate Python process the server starts only when such a plugin is installed and enabled, and stops when none is. It uses the add-on's own environment (`tailcam addon install plugins`) or, failing that, any Python 3.9+ on the machine. With no Python at all the plugin is kept and listed with the reason it is not running | The server is no longer Python. A plugin that crashes, hangs or prints can no longer take the server down with it |
| A plugin importing `tailcam.*` | The whole 1.x package was importable | Only what plugins use: `tailcam.plugins.sdk`, `tailcam.plugins.hookspecs`, `tailcam.paths`, `tailcam.ai.analyzer`, `tailcam.notify.service`, `tailcam.logging_setup`. Anything else is a load error naming the missing module | The rest of the 1.x package does not exist any more |
| `pluggy` | Required | Not needed: `@hookimpl` sets the same marker pluggy's did, so plugins written against either work | The plugin host runs on a bare Python |
| One plugin raising inside a hook | The exception took the whole hook call down, other plugins' results included | Reported under that plugin's name; the others still contribute | |
| Packages that register the `tailcam` entry-point group | Loaded at start | Loaded whenever the plugin host runs. To start it with no drop-in files, set `TAILCAM_PLUGIN_HOST=1` | The host is not started for nothing |
| Order of alert channels | Strictly last-registered first across all plugins | Python plugins' channels, then the published ones last file first, then the built-in three | Only the order of sends and of the list changes |
| ntfy alerts | Any alert whose title has a character outside ASCII was dropped: the HTTP client refused the header. Every motion, camera and node alert has a "·" in its title, so only the test message ever arrived | All alerts are sent, with the title as UTF-8 | A bug in the plugin; fixed |
| A plugin channel that fails | Logged, and reported as sent. A test alert always said it worked | Reported as failed, like the built-in channels | A test button has to tell the truth |
| Switching to the OpenAI-compatible provider | Needed a restart | Takes effect on the next event | The provider is read when it is used |
| Reply from the OpenAI-compatible endpoint that is JSON but not an object | Unhandled error in the motion worker | Treated as no answer | |

## Settings

| What | 1.10 | 2.0 |
|---|---|---|
| `POST /api/notifications` with a field set to `null` | Stored the null, which then could not be written to the settings file | Treated as not sent |
| HomeKit | Bridge runs in the server process when HAP-python is installed beside it | The same bridge (HAP-python) runs in the Python add-on, as a child process started while HomeKit is on and stopped when it is off. `tailcam addon install homekit` installs the library; the Integrations page notices within a minute, with no restart. If the bridge's process dies it is started again within seconds |
| HomeKit pairing code drawn in the log | HAP-python printed a QR code to the terminal at each start | Not printed; the Integrations page shows it |
| Retention cleanup | Every 5 minutes and at start | The same, from the housekeeping loop's first pass |

## Smart alerts, people and activity (new in 2.0)

None of this exists in 1.10, and all of it is off until switched on: a node upgraded from 1.10
labels and alerts exactly as before. With `[watch] enabled = true`:

| What | 1.10, and 2.0 with smart alerts off | 2.0 with smart alerts on |
|---|---|---|
| What decides an event's label | The first frame of motion, looked at once | Up to eight frames over two seconds; the event is confirmed when enough show something watched for |
| When an alert is sent | Every event that passes the label, confidence and cooldown filters | The same filters, and by default only confirmed events. An event the model did not confirm is logged, with a thumbnail and a clip, without an alert |
| The alert's picture | The 320-pixel thumbnail, read back from disk; none from a camera-only node | The clearest frame, up to 1280 wide, from memory: a camera-only node sends pictures too |
| The alert's title | `Label · camera` | The names of the people recognised, or `Unknown person`, then the camera |
| An event's `description` | The model's description of the first frame | The same, headed by who was recognised (`Sam — person (92%)`); with describing on, the sentence about what they are doing. 1.10 hubs, the MCP tools and Home Assistant read it as before |
| Alerts to a phone | The ntfy plugin: text only | ntfy built in, with the picture, a priority and a link. The plugin still works |
| A second alert for one event | Never | One, with the sentence, when describing and follow-up are on. It is not held back by the cooldown: it is the same event |
| Config | No `[watch]` section | `[watch]` is written only once something in it is changed, so an untouched node's config file is the one 1.10 wrote |
| Database | | Three new tables (`event_insights`, `people`, `faces`). 1.10's tables are untouched, and 1.10 started on the same database ignores the new ones |

## Dashboard

| What | 1.10 | 2.0 |
|---|---|---|
| Typefaces | Linked from a font CDN, which the server's own content security policy blocked: they never loaded and the system fonts showed instead | Shipped with the dashboard. No request leaves the node |
| Camera page | Three fixed resolutions, and brightness and contrast on a made-up 0 to 100 scale | The sizes and rates the device lists, and its own controls with their real ranges; motion and detection settings per camera. A camera on a 1.x node keeps the older controls |
| AI Studio overview | A status card, a test panel and a checklist | One view: where boxes and labels come from, the state of each source, the next step for anything not working, and a live check with timings. Below it, the three steps of smart alerts (confirm, who, what) with what each is waiting for |
| Events | Camera, label, time, description | Also the model's confidence, whether the event was confirmed, who was recognised, what they were doing, and the full-size picture behind the thumbnail. On a 1.x node's events, as before |
| People | | A screen for enrolling people, naming the faces the cameras saw, and forgetting them. Hidden on a 1.x server |
| Settings | | Smart alerts and Phone alerts panels. Hidden on a 1.x server |

## Cameras on Windows and macOS

| What | 1.10 | 2.0 |
|---|---|---|
| Windows backend | OpenCV over DirectShow, then Media Foundation. Cameras recorded as `dshow` | Media Foundation. Cameras recorded as `msmf`. With several cameras, the system may number them differently than DirectShow did, so camera "0" can be a different device after upgrading; names and settings follow the number |
| Camera names on macOS | "Camera 0", "Camera 1" | The device's own name |
| Controls on Windows and macOS | Brightness and contrast on a made-up scale | The controls the system reports, with their ranges. An automatic mode cannot be switched back on through this path yet |
| macOS camera permission | Asked for by whichever program started Python | The executable carries its own usage description, so a background service can be granted access |

## Unified storage

The catalog, the transfer protocol and what is written to disk and to the database are the same,
byte for byte where another node or a 1.10 process reads them. These are the differences:

| What | 1.10 | 2.0 | Why |
|---|---|---|---|
| A number beyond 64 bits in a storage request (`policy_revision`, `expected_revision`) | Accepted | 422 with the fixed message | No such revision can exist |
| `NaN` or `Infinity` as a number in a storage request or artifact metadata | Accepted in some fields | 422 | They are not JSON, and a peer cannot read them back |
| Digits from other scripts in a number or UUID sent as text | Accepted | 422 | Only ASCII digits are read |
| `GET /api/v1/artifacts/changes?after=` beyond 64 bits | 500 | 422 | |
| A peer whose `/api/v1/node/config` carries a `node_id` that is not text | The destinations list answered 500 | That answer is ignored, like any other answer that cannot be used | One broken peer should not hide the others |
| The worker that delivers queued content | Stopped for good on an unexpected error | Logs it and keeps going | Queued content must not wait for a restart |
| Time limits on requests to a peer | Separate limits for connecting, reading and writing | One limit on how long a request may make no progress | Same purpose: a stalled peer is given up on; a slow, moving transfer is not |
| Type of a file found by a migration preview | From the operating system's table of types | From a fixed table | The same answer on every node |
| A location path starting with `~name` | Expanded to that user's home | Only `~` and `~/` are expanded | |
| A storage folder on Windows | Recognised by volume serial and file index | Also by the 128-bit file id where the file system has one; a folder registered by 1.10 is still recognised | The file index is not unique on every file system |
| A link or junction in place of a transfer's file on Windows | Followed | Refused | It is refused on every other system |
| The database | One connection shared by all of storage | Storage opens its own connections | A reader never waits for a transfer being written; writers still queue for five seconds and then fail, as before |
| A motion clip that cannot be stored when the event ends (its destination went away while it was recording) | The camera's motion detection stops with the error and the event is left open | The error is logged, the event is closed without a clip, and detection carries on | One clip that cannot be kept should not blind the camera |
| A recording or timelapse that fails to start after its workspace was reserved | The reservation is never given back | It is released | Each lost reservation takes a quarter of the scratch budget for good |

## Training and active learning

The routes, the database rows and the files on disk are the same as 1.10; a dataset made by one
opens in the other. What differs:

| What | 1.10 | 2.0 | Why |
|---|---|---|---|
| Where training and trained models run | In the server process, when Ultralytics is installed beside it | In the Python add-on, as a process that exists only while a model is loaded or a run is in progress | PyTorch is hundreds of megabytes; it is not kept around for nothing, and a crash in it cannot take the server down |
| "Is an engine installed?" | Imports PyTorch in the server | Asked of the add-on's Python without importing, and remembered for ten minutes | Opening the Training page does not start PyTorch |
| A frame saved as a sample from a JPEG camera | Re-encoded at quality 88 | Saved as the camera sent it | No second lossy pass |
| Frames given to labelers and the vision model | Full size | Decoded at reduced size, at least 768 wide | Boxes are fractions of the frame, so they mean the same |
| Export text files on Windows | `\r\n` line endings | `\n` everywhere | One export, whatever made it |
| The exported `dataset.zip` | Written by Python's `zipfile` | A stored ZIP written natively; same contents, not the same bytes | |
| A model kept as a zipped folder | Unpacked | Refused | 1.10 never writes one: the only source, vision-model fine-tuning, is refused under unified storage |
| A Label Studio rectangle with unreadable numbers | The whole sync fails with a 500 | That rectangle is skipped | One bad annotation should not block the rest |
| Stopping collection and starting it again at once | Could leave the old thread running | Each start has its own stop flag | A race in 1.10 |
| Training's progress bars | Printed to the server's output | Switched off; epochs are reported to the run record | Every redraw would be a log line |

## Agent access (MCP)

The tool list, schemas, resources, prompts and every reply are the same as 1.10. What differs is at
the edges:

| What | 1.10 | 2.0 | Why |
|---|---|---|---|
| `tailcam mcp stdio` in a client's config | Ran the Python entry point | The same words run this binary. The settings page still shows `tailcam mcp stdio`, not an absolute path | The dashboard builds its snippets by splitting that text on spaces, so a path with a space in it would break them |
| Internal errors (`-32603`) | The text of a Python exception, for example `'list' object has no attribute 'items'` | Says what was wrong, for example `prompt arguments must be an object` | Same code; a message a person can act on |
| A reply from the node with the wrong JSON shape | Usually `-32603`, with a few shapes let through by accident | Always `-32603` | |
| A proxy prefix ending in a newline | Passed the guard, then refused by the HTTP library | Refused at the guard | The guard should be the thing that refuses |
| An audit record that cannot be written | Raised after the action had already happened | Logged as a warning; the tool result is still returned | The action is done either way, and the caller should be told so |
| stdio input that is not UTF-8 | Crashed | Answered with a parse error | |
| An integer argument beyond 64 bits | Accepted | Refused as "must be an integer" | Nothing in TailCam counts that high |
| An in-process reply | Unbounded | Capped at 64 MiB | A bound on memory |
| stdio client timeout | 30 s for each phase of a request | 30 s for the whole request | |

## Updating and the network

| What | 1.10 | 2.0 |
|---|---|---|
| Where an update comes from | `pip install` of the `main` branch | The latest published release: one archive per platform, checked against the release's `SHA256SUMS` |
| What "newer" means | The first run of numbers in the version | Every number, then a pre-release is older than its release (`2.0.0-beta.1` before `2.0.0`) |
| Windows update | Hands over to the PowerShell installer in a background window | The same swap as elsewhere: the running program is renamed aside, the new one put in place |
| `tailcam update` when GitHub cannot be reached | Says so | Says so, with the reason |
| Trusted certificate authorities | The system's (through Python) | The system's, including `SSL_CERT_FILE`, plus a bundled set so a machine with no certificate store still works |


## Installing and upgrading

| What | 1.10 | 2.0 |
|---|---|---|
| What the installer installs | A Python environment with TailCam and its libraries in it | One program in `~/.local/bin` (or `%LOCALAPPDATA%\TailCam\bin`), checked against the release's `SHA256SUMS` before anything is changed |
| System libraries | OpenCV's and numpy's, installed with apt | None. Capture nodes still want `ffmpeg` |
| An upgrade that fails | The previous environment is restored | The previous program is put back and its service registered again |
| The 1.x Python environment after upgrading | Is the install | Left where it is. The server does not need it; the Python add-on uses it, so HomeKit, training and third-party plugins carry on without reinstalling |
| Optional features (`tailcam[homekit]`, `[training]`, ...) | pip extras in the server's environment | `tailcam addon install homekit` (and `training`, `activelearning`, `florence2`, `qwen-vl`, `plugins`), into a private environment under the data directory |
| Container image | Python runtime with OpenCV | No Python. Same entrypoint, same volumes, same environment variables |
| The manual inside the dashboard | Describes pip and virtual environments | On a 2.x server: the native install, the upgrade from 1.x and the Python add-on. On a 1.x server: unchanged |
| Desktop app (`tailcam app`) | Tray icon and an embedded dashboard window (pywebview, pystray); the browser when the window library was missing | Opens the dashboard in the browser, and `tailcam app install` adds a launcher (applications menu, `~/Applications/TailCam.app`, Start menu). No tray icon and no embedded window; `--no-window` and `--autostart` say so. The service already starts at login without a tray |
