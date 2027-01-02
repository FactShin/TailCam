# FAQ

## Does TailCam send anything to the cloud?

Not by itself: there is no TailCam cloud service. Capture, storage, and built-in
detection run on your machines, with [Tailscale](tailscale) providing remote connectivity.
Downloads and update checks contact package, model, plugin, and GitHub services.
Optional notifications and AI-provider plugins may send events or frames to
the services you configure; review them before enabling them.

The optional [Jarvis](jarvis) voice assistant does use a cloud. While you talk to it,
your voice, the phone's camera picture and any TailCam picture you ask about go to
OpenAI, and to Anthropic too if you let Claude do the thinking. It isn't installed until
you add it, and it sends no sound or pictures when no session is running.

## Can I talk to my cameras?

Yes, with [Jarvis](jarvis). You open it in your phone's browser, ask "Is the garage door
shut?", and it looks and answers out loud. It is new, experimental and optional.

## What does Jarvis cost?

TailCam and Jarvis are free. OpenAI charges your own API key about 7 US cents a minute
while you talk, and more for harder questions unless a ChatGPT or Claude plan does that
part. Jarvis stops at 15 minutes a session and 5 dollars a day until you change that.
See [Jarvis](jarvis#what-it-costs).

## Do I need Tailscale?

Only for remote access. TailCam works fully on `localhost` without it. Add
Tailscale when you want to view cameras from other devices. See
[Tailscale setup](tailscale).

## Is the AI required?

No. [AI analysis](ai-analysis) is optional and off by default. Cameras,
streaming, recording, motion detection, and timelapse all work without it.

## What's the difference between the two ports?

`server.port` (default 8088) is the local HTTP port. `tailscale.serve_port`
(default 8443) is the tailnet HTTPS port. See [Tailscale setup](tailscale).
[Jarvis](jarvis), if you add it, has two of its own: 8765 and 8444.

## Can I change the port?

Yes — `tailcam config --port <n>` for the local port, `--serve-port <n>` for the
tailnet port. Use the same tailnet port on every node: each one looks for the others
on the port it uses itself. See the [CLI reference](cli).

## How do I see cameras from all my machines in one place?

Install TailCam on each machine on the same tailnet. They auto-discover each other
and aggregate cameras into one grid. See [Fleet](fleet).

## Where are my recordings and config stored?

Under TailCam's data and config directories (`TAILCAM_DATA_DIR` /
`TAILCAM_CONFIG_DIR`). Run `tailcam doctor` to see the resolved paths.

## How do I control storage usage?

Use [Storage](storage) for destination quotas, reserved free space and opt-in
artifact retention after applying a unified policy. Before applying, the legacy
**Auto-cleanup** setting uses `[retention]` `enabled`, `max_gb` and `max_age_days`;
it is off by default and prunes the oldest media first when enabled.
See [Recording & media](recording-media). The MCP `suggest_retention_cleanup`
tool analyzes usage non-destructively.

## Can an AI agent control TailCam?

Yes — that's the built-in [MCP](mcp-overview) server. Codex, Claude, Hermes, and
OpenClaw can read status and drive cameras, AI, and training. See
[Connecting agents](mcp-connect).

## Is it safe to let an agent in?

Local stdio agents act as the local admin (personal-computer model). Remote agents
are gated by your Tailscale role, can't touch admin tools without the `admin`
grant, must supply confirmation strings for destructive/fleet actions, and every
write is audited. See [MCP security](mcp-security).

## Can I train a model on my own footage?

Yes. Build a dataset (import events or collect frames), then run a classification
or detection training run, and activate the result. See [Training](training).

## How do I update TailCam?

For PyPI installs, use `pipx upgrade tailcam` or `python -m pip install
--upgrade tailcam` inside TailCam's virtual environment, then restart the server.
`tailcam update` and the dashboard update banner instead track **GitHub main**,
which may be ahead of PyPI. See [Installation](installation). Across a
[fleet](fleet), `check_fleet_version_drift` flags nodes on different versions.

## I used to run AnyCam — will my data carry over?

Yes. TailCam migrates your old config, media, and database automatically on first
run, or run `tailcam migrate` manually.

## Where do I report bugs or request features?

This wiki covers usage. For project-level issues, see the TailCam project
repository.
