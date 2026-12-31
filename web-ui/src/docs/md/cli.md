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
| `tailcam config --serve-port <n>` | Set the Tailscale HTTPS port (443/8443/10000). |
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

## Home Assistant & HomeKit

| Command | What it does |
| --- | --- |
| `tailcam homeassistant` | Show the Home Assistant connection. |
| `tailcam homeassistant find` | Look for Home Assistant. `--deep` tries every address on your local network. |
| `tailcam homeassistant connect [URL]` | Open the page to approve TailCam on. |
| `tailcam homeassistant disconnect` | End the connection. `--remove` also deletes what TailCam added. |
| `tailcam homekit` | Show the HomeKit setup code and whether it is running. |
| `tailcam homekit on` / `off` | Switch HomeKit on or off. |
| `tailcam network-setup` | Open this computer's firewall for both, from your local network only. |
| `tailcam network-setup --check` | Only report. `--remove` closes it again. |

See [Home automation](home-automation).

## MCP (agents)

| Command | What it does |
| --- | --- |
| `tailcam mcp stdio` | Run the MCP server over stdio for an agent. |

See [Connecting agents](mcp-connect).

## Updates & migration

| Command | What it does |
| --- | --- |
| `tailcam update` | Install the latest build from GitHub main. |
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
| `TAILCAM_HOMEKIT` | `0` keeps HomeKit off on this computer. |
| `TAILCAM_HOMEASSISTANT` | `0` stops TailCam looking for Home Assistant on the network. |
| `TAILCAM_PEERS` | Extra peer base URLs for [fleet](fleet) discovery. |
