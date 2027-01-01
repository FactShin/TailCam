# The Python add-on

TailCam 2 is a native program and needs no Python. A few features are built on
libraries that only exist for Python, so they run in a small Python helper that
ships inside TailCam and is started only when one of them is in use:

| Feature | Starts when | Needs |
|---|---|---|
| Plugins other people wrote | such a plugin is installed and enabled | any Python 3.9 or newer |
| Apple HomeKit bridge | HomeKit is switched on | the `homekit` part |
| Training and running your own models | a model is trained or loaded | the `training` part |
| Florence-2, Qwen2.5-VL, Label Studio | active learning uses them | the `florence2`, `qwen-vl`, `activelearning` parts |

Each runs as its own process, separate from the server. If one crashes or
hangs, the server carries on and starts it again; when the feature is switched
off the process is stopped. With none of these in use, no Python runs at all.

The four plugins from the marketplace (ntfy, Slack, the motion event log and
the OpenAI-compatible analyzer) are built into TailCam and do not use the
add-on.

## See what is there

```bash
tailcam addon status
```

shows which Python the add-on would use and which parts are installed.

## Install a part

```bash
tailcam addon install homekit
```

Parts are `plugins`, `training`, `activelearning`, `florence2`, `qwen-vl` and
`homekit` (or `all`). They go into a private environment under TailCam's data
folder, so nothing else on the machine is changed, and

```bash
tailcam addon remove
```

deletes that environment again. The dashboard notices a newly installed part
within a minute; no restart is needed.

Installing needs a Python 3.9 or newer on the machine to create the
environment with. On Debian, Ubuntu and Raspberry Pi OS that is
`sudo apt install python3 python3-venv`.

## Which Python is used

In this order:

1. The one named in the `TAILCAM_PYTHON` environment variable, if set.
2. The add-on's own environment, once `tailcam addon install` has made it.
3. The environment a TailCam 1.x install on this machine ran in, if it is
   still there. This is why HomeKit, training and plugins keep working after
   an upgrade from 1.x with nothing to reinstall.
4. For plugins only, any `python3` on the machine. A plugin that uses only
   Python's standard library needs nothing else.

## Plugins

A plugin written for TailCam 1.x works unchanged: it imports the same
`tailcam.plugins.sdk`, reads the same `[plugins.settings.<name>]` table, and
contributes alert channels, analyzers and motion hooks the same way. If it
imports a library the add-on's Python does not have, **Settings → Plugins**
names the missing module; `tailcam addon install plugins` adds the ones most
plugins use (`httpx`, `numpy`, `opencv`).

A plugin is ordinary code running as the user TailCam runs as. Only install
plugins you trust.

## Status in this build

Plugins and HomeKit run through the add-on today. Training, your own `.pt`
models and the active-learning labelers are being moved onto it; until that
lands, the Training page reports that no training engine is installed.
