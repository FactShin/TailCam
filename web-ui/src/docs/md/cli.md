# CLI reference

Everything TailCam does from the terminal goes through the `tailcam` command. Run
`tailcam --help` or `tailcam <command> --help` for the latest details.

## Server

| Command | What it does |
| --- | --- |
| `tailcam run` | Start the web server in the foreground. |
| `tailcam run --host <addr>` | Override the bind address. |
| `tailcam run --port <n>` | Override the bind port (also `$TAILCAM_PORT`). |
| `tailcam run --no-tailscale` | Don't run `tailscale serve` (local only). |

## Background service

| Command | What it does |
| --- | --- |
| `tailcam install-service` | Install TailCam as a background service. |
| `tailcam uninstall-service` | Remove the service. |
| `tailcam start` | Start the background service. |
| `tailcam stop` | Stop it. |
| `tailcam restart` | Restart it (e.g. after editing config). |

## Status & diagnostics

| Command | What it does |
| --- | --- |
| `tailcam status` | Cameras, tailnet nodes, and access URLs. |
| `tailcam doctor` | Run diagnostic checks (paths, devices, Tailscale). |
| `tailcam cameras` | List detected cameras. |
| `tailcam version` | Print the TailCam version. |

## Configuration

| Command | What it does |
| --- | --- |
| `tailcam setup --preset hub` | Configure a hub before its first startup; preserve other settings. |
| `tailcam setup --roles capture,storage` | Choose a custom workload combination. |
| `tailcam setup --interactive` | Choose a purpose at the terminal. |
| `tailcam setup --node-name "Workshop" --port 8088` | Set a friendly name and local port. |
| `tailcam setup --if-missing` | Initialize a new config; validate and preserve an existing one. |
| `tailcam setup --dry-run --json` | Preview effective setup without saving or migrating legacy data. |
| `tailcam setup --quiet` | Apply setup and print only errors. |
| `tailcam config` | Show the current config. |
| `tailcam config --init` | Write a default config file if none exists. |
| `tailcam config --reset` | Reset to defaults. |
| `tailcam config --edit` | Open the config in your editor. |
| `tailcam config --port <n>` | Set the local bind port. |
| `tailcam config --serve-port <n>` | Set the Tailscale HTTPS port (default 8443). |
| `tailcam config --host <addr>` | Set the bind address. |

See the [Configuration reference](configuration) for every setting.
Setup never starts cameras, models, or a service. Start or restart TailCam to
apply the saved roles. Invalid preserved settings stop setup for repair.

## Tailscale

| Command | What it does |
| --- | --- |
| `tailcam tailscale serve` | Enable Tailscale Serve. `--https-port` sets the port. |
| `tailcam tailscale serve-off` | Disable Tailscale Serve. |
| `tailcam tailscale status` | Show Tailscale state. |

See [Tailscale setup](tailscale).

## MCP (agents)

| Command | What it does |
| --- | --- |
| `tailcam mcp stdio` | Run the MCP server over stdio for an agent. |

See [Connecting agents](mcp-connect).

## Jarvis (optional)

[Jarvis](jarvis) is a voice assistant you talk to from your phone. It needs your own
OpenAI API key, and sends your voice and pictures to OpenAI while you talk. Nothing of
it is installed until you run the first command here.

| Command | What it does |
| --- | --- |
| `tailcam jarvis install` | Add Jarvis's packages to TailCam's environment, or repair them. |
| `tailcam jarvis setup` | Ask for the OpenAI key and the brain, and find TailCam. |
| `tailcam jarvis setup --non-interactive` | Ask nothing; take the keys from `OPENAI_API_KEY` and `ANTHROPIC_API_KEY`. |
| `tailcam jarvis install-service` | Run Jarvis in the background, also after a restart, and show the pairing code. |
| `tailcam jarvis uninstall-service` | Stop that and remove it. Settings and keys stay. |
| `tailcam jarvis start` | Start the background service. |
| `tailcam jarvis stop` | Stop it, until the next start of the computer or the next update. |
| `tailcam jarvis restart` | Restart it. |
| `tailcam jarvis run` | Run Jarvis in this window instead. Ctrl+C stops it. |
| `tailcam jarvis run --no-tailscale` | The same, without sharing it on your tailnet. |
| `tailcam jarvis run --check` | Start it, make sure it answers, and stop. |
| `tailcam jarvis pair` | Show the phone's pairing code again. |
| `tailcam jarvis login` | Choose what does the thinking, from a list. |
| `tailcam jarvis login <name>` | Set up `chatgpt`, `claude`, `openai-key` or `claude-key`. |
| `tailcam jarvis logout <name>` | Forget one of them. |
| `tailcam jarvis brain` | Show how all four are doing, and which one is used. |
| `tailcam jarvis brain <name>` | Use another one. |
| `tailcam jarvis doctor` | Check everything and say how to fix it. |
| `tailcam jarvis token --new` | Make a new pairing token; every phone has to pair again. |

## Updates & migration

| Command | What it does |
| --- | --- |
| `tailcam update` | Install the latest build from GitHub main. Jarvis, if installed, stays and is restarted. |
| `tailcam update --check` | Check for updates without installing. |
| `tailcam migrate` | Migrate data from a pre-rename AnyCam install. |

For published PyPI releases use `pipx upgrade tailcam` or, in TailCam's
virtual environment, `python -m pip install --upgrade tailcam`, then restart
the server. The dashboard updater uses GitHub main too. See
[Installation](installation) for environment-specific commands.

## Environment variables

| Variable | Effect |
| --- | --- |
| `TAILCAM_PORT` | Default local bind port (overridden by `--port`). |
| `TAILCAM_URL` | Node URL the MCP stdio server connects to. |
| `TAILCAM_DATA_DIR` | Where media and the database live. |
| `TAILCAM_CONFIG_DIR` | Where the config file lives. |
| `TAILCAM_SYNTHETIC` | `1` to use a built-in synthetic camera (no hardware). |
| `TAILCAM_HOST` | Override this node's identity/hostname. |
| `TAILCAM_PEERS` | Extra peer base URLs for [fleet](fleet) discovery. |
| `JARVIS_HOME` | Where [Jarvis](jarvis) keeps its settings, keys, notes and log. Otherwise it uses `jarvis` inside `TAILCAM_DATA_DIR` if that is set, else a `jarvis-hub` folder of its own. |
