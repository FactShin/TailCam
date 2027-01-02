# Security & access

TailCam's security model rests on three ideas: **Tailscale is the perimeter**,
**identity is verified only where it can be trusted**, and **privileged actions
are explicit and audited**.

## The perimeter

TailCam is meant to run on your tailnet, not the public internet. Tailscale
encrypts traffic and ensures only your devices can reach a node. TailCam does not
enable Funnel, and the [MCP](mcp-security) HTTP endpoint is off by default and
restricted to Tailscale-served access.

## Principals and roles

When a request arrives, TailCam derives a **principal**: who is calling, from
where, and with what roles. Roles are hierarchical:

| Role | Can do |
| --- | --- |
| `viewer` | View cameras, streams, events, media. |
| `operator` | + control cameras (snapshot, record, motion, settings, restart). |
| `admin` | + node/fleet reloads, AI/training/model changes, audit log. |

A principal also records its `source`: `local`, `tailscale-user`,
`tailscale-node`, or `unverified`.

These roles are enforced by the management and MCP APIs. Ordinary camera/media
REST operations still rely on the network perimeter and request guards; a
restricted MCP role is not a general read-only account for the entire dashboard.

## Where identity is trusted

Tailscale Serve terminates TLS and forwards identity headers (the user's login,
display name, and app-capability grants) to TailCam **over loopback**. TailCam
therefore trusts those identity headers **only when the request comes from
loopback** (`127.0.0.1` / `::1`). A request from anywhere else is `unverified`
with no roles.

To keep that loopback anchor honest, TailCam runs its web server with
`proxy_headers=false`, so a forwarded `X-Forwarded-For` can never make a remote
request look like loopback.

- **Local requests** (localhost) are treated as a trusted local admin — the
  personal-computer model.
- **Verified Tailscale users** default to admin when no TailCam capability
  is supplied (personal mode). An explicit TailCam capability overrides that
  default, including restricted or empty roles. Configure tailnet ACL
  **grants** (app capabilities) when sharing access.
- **Everything else** is unverified and denied privileged actions.

## App capability grants

TailCam advertises a Tailscale app capability so your ACL can map tailnet users
and nodes to TailCam roles. A grant looks like:

```json
{
  "app": {
    "factshin.github.io/cap/tailcam": [
      { "roles": ["admin"] }
    ]
  }
}
```

Fleet relay between nodes also relies on app capabilities so a peer can present a
verifiable role when it relays a management call. The node-to-node serve command
uses `--accept-app-caps` when supported.

## Audit log

Every state-changing management action is recorded: actor, source, action,
target, result, and metadata. View it with `GET /api/v1/node/audit` (admin) or, in
the dashboard, via the node's audit view. [MCP](mcp-security) writes are audited
too, tagged with the transport (`stdio` / `streamable_http`) and client name.

## Jarvis, if you add it

[Jarvis](jarvis) is an optional voice assistant with its own way in, so it follows its
own rules:

- **A separate program.** It listens on `127.0.0.1:8765` only, and is shared on your tailnet at port 8444. It never uses Funnel.
- **A pairing code, not roles.** Anyone on your tailnet who has the code can talk to Jarvis at your cost and ask about your cameras, whatever TailCam role they have. `tailcam jarvis token --new` makes every phone pair again.
- **A short list of things it can do:** list cameras, look through one, read recent events, start and stop a recording, keep notes and search the web. It can't change TailCam's settings or delete media.
- **It sends data out.** During a session your voice, the phone's camera picture and what it looks up go to OpenAI, and to Anthropic too with a Claude brain. See [where sound and pictures go](jarvis#where-sound-and-pictures-go).
- **Its keys are in its own folder,** not in `config.toml`. They are in plain text and readable only by your user account.

TailCam sees Jarvis on the same computer as a local request. So what limits Jarvis is
that short list, not a TailCam role.

## What TailCam never does

- No arbitrary HTTP proxy or "call any URL" capability.
- No arbitrary shell execution.
- No public-internet exposure by default.
- No management actions tunneled through the generic camera proxy — the proxy
  strips `tailscale-*` headers and refuses the `/api/v1/node` and `/api/v1/fleet`
  paths, `/mcp`, and nested proxy requests. Encoded/dot-segment paths are checked
  before forwarding.

The Host allowlist also covers reads (footage and configuration), protecting
against DNS rebinding. Use localhost, a numeric loopback/LAN/tailnet IP, or a
full `*.ts.net` hostname. Arbitrary custom DNS aliases are not accepted.

## MCP specifics

The agent-facing [MCP](mcp-overview) layer enforces the same role model, is
fail-closed over HTTP (unverified callers get 401), filters tools by role, and
requires explicit confirmation strings for destructive and fleet actions. See
[MCP security](mcp-security) for the full model.
