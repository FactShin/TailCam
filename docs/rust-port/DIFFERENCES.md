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
| A peer list item that does not fit its schema | The whole list answered 500 | That item is dropped |
| `DELETE /api/cameras/{id}` for an unknown id | 404, and the id was added to the hidden list anyway | 404, nothing hidden |
| Security headers on a 403 from the host or origin check | Absent | Present |
| JSON body with no `Content-Type` | Depends on the FastAPI version | Accepted |

## Not carried over

| What | Why |
|---|---|
| `/api-docs`, `/api-redoc` | Their scripts load from a CDN that the content security policy blocks, so they never rendered. `/openapi.json` is served. |
| OpenCV video writer fallback when ffmpeg is missing | There is no encoder without ffmpeg; recording reports that ffmpeg is not installed. |
| `python_version` in node health | Present for compatibility, always empty. |
