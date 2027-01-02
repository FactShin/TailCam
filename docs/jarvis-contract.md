# Contract between the hub and its clients (v1)

One source of truth for the hub (`src/tailcam/jarvis/`) and its web page (`web/` in there).
If code and this page disagree, fix one of them.

## The pieces

```
phone, in its browser ═══════════════WebRTC audio + video══> OpenAI Live (the voice and eyes)
                          │                                     │ hands hard questions to the brain model
                          │ HTTPS over Tailscale                │
                          ▼                                     ▼
                     Jarvis hub on your computer <══sideband WebSocket (events, tool calls)
                          │
                          ├── TailCam (home cameras)
                          └── local memory (SQLite file)
```

- Keys and logins live only on the hub. A phone never sees them.
- The brain runs inside OpenAI's session, as drawn, when it uses the OpenAI key. With a ChatGPT login,
  a Claude login or an Anthropic key the hub runs it: OpenAI hands over the question (`client`
  delegation), the hub settles it and sends back what to say. Nothing changes for a client.
- Audio and video go straight from the phone to OpenAI. They do not pass through the hub.
- The hub listens on `127.0.0.1:8765` only. `tailscale serve` puts it on the tailnet at
  `https://<computer>.<tailnet>.ts.net:8444`. (TailCam uses 8443.) Never use Funnel.

## Authentication

Every `/api/*` route except `/api/health` and `/api/tools` needs `Authorization: Bearer <pair token>`, compared in
constant time. Loopback callers and Tailscale identity headers get no special treatment. No CORS
headers are sent. A request with an `Origin` that is not the hub's own host is refused.

Pairing link, shown as a QR code by the hub: `https://<hub>/#token=<token>`.
The web app stores the token in `localStorage` and removes the fragment from the address bar.

## Errors

Every non-2xx body is `{"error": {"code": "<code>", "message": "<one plain sentence for a person>"}}`.

| Status | Codes |
|---|---|
| 400 | `bad_request`, `bad_offer` |
| 401 | `unauthorized` |
| 403 | `forbidden_origin` |
| 404 | `not_found` |
| 409 | `session_active` |
| 500 | `internal` (a fault in the hub; details in its log) |
| 402 | `daily_limit_reached` |
| 503 | `openai_key_missing`, `openai_unreachable` |
| 502 | `openai_rejected` (message carries OpenAI's own reason, never the key) |

## Routes

### `GET /api/health` (no token)
`{"ok": true, "name": "jarvis-hub", "version": "0.1.0"}`

With `?prove=<any text>` the answer also has `proof`: the HMAC-SHA256 of `jarvis-hub <that text>`, in hex,
with the pairing token as the key. It shows that this is the owner's own hub, without giving the token
away. Any program could answer with the name alone.

### `GET /api/status`
```json
{
  "version": "0.1.0",
  "ready": true,
  "problems": ["plain sentence for each thing that needs fixing"],
  "voice_model": "gpt-live-1.2",
  "brain": "openai-key",
  "brain_model": "gpt-6.3-astra",
  "tailcam": {"connected": true, "cameras": 3, "message": "3 cameras"},
  "limits": {"max_session_seconds": 900, "daily_usd": 5.0},
  "spend": {"today_usd": 0.42, "estimate": true},
  "active_session": null,
  "phone_app": false
}
```
`brain` is `openai-key`, `chatgpt`, `claude` or `claude-key`. `brain_model` is its model, or the name of
the login when the plan decides that.

`ready` is false when a session cannot start. A missing TailCam, or a brain that can't be
used, is a problem but does not make `ready` false.

`phone_app` is always false.

### `POST /api/sessions`
Request:
```json
{
  "sdp": "<WebRTC offer>",
  "mode": "listen",
  "client": {"platform": "web", "version": "0.1.0", "video": "phone|none"}
}
```
- `mode: "listen"` (default): goes on standby after 60 s of quiet and wakes on speech. Cheaper.
- `mode: "watch"`: stays active and may speak up about what the camera shows.

Response `201`:
```json
{"session_id": "live_123", "sdp": "<answer>", "mode": "listen", "max_seconds": 900}
```
One session at a time. Send `"replace": true` to end a running one first.

### `GET /api/sessions/{id}`
Clients poll this every 3 s while connected. It is also the heartbeat: with no poll for 60 s the hub
ends the session, so a phone that vanished stops costing money.
```json
{
  "session_id": "live_123",
  "state": "connecting|active|standby|ended",
  "mode": "listen",
  "elapsed_seconds": 42,
  "remaining_seconds": 858,
  "cost_usd": 0.05,
  "activity": [{"id": 1, "at": "2026-12-24T07:00:00Z", "kind": "thinking|tool|error", "text": "Looking at Front Door"}],
  "ended_reason": null
}
```
`activity` holds the newest 20 entries, oldest first. `ended_reason` is one of `closed`,
`time_limit`, `daily_limit`, `client_gone`, `connection_lost`, `content`, `expired`, `error`.

### `DELETE /api/sessions/{id}`
Ends the session. Safe to repeat. Returns the same body as `GET`, with `state: "ended"`.

### `POST /api/tools` (not for clients)
Jarvis's tools for Claude Code, when that is the brain. It answers only on the hub's own computer, and only
to a password that is made for one session and dies with it. The pairing token doesn't open it.

## WebRTC offer (all clients)

1. One peer connection. Audio `sendrecv`. Video `sendonly` transceiver, present in the first offer
   even when video starts later (attach the track with `replaceTrack`).
2. H.264 must be in the video section. Put H.264 first in the codec preferences.
3. Create a data channel labelled `oai-events` before the offer.
4. Wait for ICE gathering to finish, or 2 s, then send the offer. There is no trickle channel.
5. Apply the answer, then wait for `session.started` on the data channel before sending any command.
   Never send `session.start`.

Data channel events a client may receive: `session.started`, `session.closed`, `session.paused`,
`session.resumed`, `session.input_transcript.delta`, `session.output_transcript.delta`,
`session.input_audio.muted`, `session.input_audio.unmuted`, `session.delegation.created`, `error`,
`info`. Clients may send only `session.input_audio.mute` and `session.input_audio.unmute`.
Unknown events must be ignored.

Video target: 504x896 or 720x1280 portrait, 10 to 15 fps, about 700 kbps. The model samples frames;
more is wasted battery.
