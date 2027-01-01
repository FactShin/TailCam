# Contract

What a TailCam server promises to its dashboard, its browser extension, AI agents, other nodes, and
the files on a user's disk, written down as data. It is extracted from the Python implementation by
`dump.py` and exists so a second implementation (the Rust port, `docs/rust-port/PLAN.md`) can be
checked against it.

| File | Contents |
|---|---|
| `openapi.json` | Every HTTP route with its parameters and response schemas, in route registration order (the order is significant: routes are matched first-to-last) |
| `schemas/storage.json` | The models returned by the `/api/v1` storage routes, which declare no response model in OpenAPI |
| `golden/mcp.json` | MCP protocol versions, instructions, the 47 tools with input schemas and required roles, resources, prompts |
| `golden/cli.json` | The CLI command tree: commands, options, help text |
| `golden/config.default.toml` | The `config.toml` a fresh node writes |
| `golden/mqtt_discovery.json` | Home Assistant MQTT discovery topics and payloads for two sample cameras |
| `fixtures/tailcam-1.10.sql` | A populated database as release 1.10 writes it. `{MEDIA}/` stands for the node's media directory |
| `fixtures/tailcam-legacy.sql` | The same rows in the schema before any `ALTER TABLE` migration |
| `versions.json` | The dependency versions the contract was read from |

## Keeping it current

```bash
python contract/dump.py           # regenerate after an intended API change
python contract/dump.py --check   # what CI runs
```

CI fails when the Python API changes without these files. That is the signal that the Rust port
has something new to absorb. Wording-only differences between FastAPI releases (titles,
descriptions) are ignored by the check.

## Why `versions.json` matters

The package does not pin its web framework tightly (`fastapi~=0.115` admits every later 0.x), and
some behaviour follows the installed release. The reference is therefore "TailCam 1.10.1 with these
versions". The TailCam version follows `main`: it was 1.10.0 until the fresh-snapshot fix. One
known difference between framework releases: FastAPI 0.165 no longer parses a JSON body sent
without a `Content-Type` header; earlier releases did.
