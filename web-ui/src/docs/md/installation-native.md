# Installation

TailCam 2 is a single native program for Linux (x86-64 and ARM, including
Raspberry Pi), macOS (Apple silicon and Intel) and Windows. It needs no Python
and no OpenCV. Only capture nodes need a camera; hubs, storage nodes and
compute nodes run without one, and a built-in test camera is offered when no
real one is found.

> Prefer containers? See [Running in Docker](docker).

## Install with the script

The installer downloads the release for your machine, checks it against the
release's published SHA-256 list, sets the node up, registers the background
service and waits until the server answers.

Linux and macOS:

```bash
curl -fsSL https://raw.githubusercontent.com/factshin/tailcam/main/rust/install/install.sh | bash
```

Windows (PowerShell):

```powershell
irm https://raw.githubusercontent.com/factshin/tailcam/main/rust/install/install.ps1 | iex
```

Useful options: `--preset hub|camera|storage|compute|all-in-one`,
`--node-name NAME`, `--port N`, `--version X.Y.Z`, `--no-service`,
`--no-tailscale`, `--non-interactive`. On Windows the same options are
`-Preset`, `-NodeName`, `-Port`, `-Version`, `-NoService`, `-NoTailscale`,
`-NonInteractive`.

## Upgrading from TailCam 1.x

Run the same installer on the machine. It upgrades in place:

- Recordings, snapshots, timelapses, settings, the database and the node's
  identity stay exactly where they are. Nothing is converted or moved.
- The background service keeps its name (`tailcam.service`, `com.tailcam`, or
  the `TailCam` scheduled task), so anything that manages it keeps working.
- The previous program is held until the new server has answered, and put
  back if it does not.
- The Python environment your 1.x install ran in is left alone. TailCam 2
  does not need it to run, but its [Python add-on](python-addon) uses it, so
  HomeKit, model training and your own plugins keep working with nothing to
  reinstall.

In a fleet, upgrade one node at a time. 1.x and 2.x nodes work together.

## Install by hand

Download `tailcam-<version>-<platform>.tar.gz` and `SHA256SUMS` from the
[releases page](https://github.com/factshin/tailcam/releases), check the
archive against the list, unpack it, and put `tailcam` somewhere on your
`PATH`. Then:

```bash
tailcam setup --preset camera --node-name "Workshop"
tailcam install-service
```

or run it in the foreground with `tailcam run`. Open `http://localhost:8088/`.

## Choose this node's purpose

```bash
tailcam setup --preset hub --node-name "Workshop hub"
```

Presets are `all-in-one`, `camera`, `hub`, `storage` and `compute`. The camera
preset includes local storage and skips analysis and training. Use
`--roles capture` for a camera whose recordings go to another node. Existing
settings keep their roles until you change them. See
[Node configuration](configuration).

## What else a node needs

- **ffmpeg**, on capture nodes, to encode recordings, timelapses and HomeKit
  video. The installer adds it on Debian, Ubuntu and Raspberry Pi OS; on macOS
  use `brew install ffmpeg`; on Windows `winget install ffmpeg`.
- **Tailscale**, to reach the dashboard from anywhere. The installer offers to
  set it up; see [Tailscale setup](tailscale).
- On a Raspberry Pi with two USB cameras on one bus, the installer sets the
  `uvcvideo` bandwidth fix that lets both stream.
- On macOS, the first start asks for permission to use the camera.

## Optional: the Python add-on

A few features are built on Python libraries and run in a separate process
only when you use them: plugins that other people wrote, the Apple HomeKit
bridge, and training your own models. See [The Python add-on](python-addon).

## Updating

```bash
tailcam update
```

downloads the newest release, checks it, replaces the program and restarts the
service. `tailcam update --check` only looks. The dashboard shows when a newer
version exists.

## Removing

```bash
tailcam uninstall-service
```

then delete the `tailcam` program. Your recordings and settings are not
touched; delete the data and config folders shown by `tailcam status` if you
want them gone too.

## Build from source

With Rust installed from [rustup.rs](https://rustup.rs):

```bash
cd rust && cargo build --release -p tailcam
```

The program is `rust/target/release/tailcam`.
