#!/usr/bin/env bash
# TailCam Docker installer.
#
#   curl -fsSL https://raw.githubusercontent.com/factshin/tailcam/main/install-docker.sh | bash
#
# Pulls the prebuilt TailCam image and runs it as a container with persistent
# volumes (data, config, and Tailscale node identity). Pass --authkey to join
# your tailnet and serve over Tailscale; otherwise it runs local-only on a port.
#
# Cameras (Linux hosts): by default the host's /dev is bound into the container
# and every video4linux device (char major 81) is allowed, so webcams can be
# hot-plugged and a missing /dev/video0 doesn't stop the container. Pass
# --device to pin specific devices instead (the container then won't start if
# one is missing), or --no-hotplug to skip the /dev bind without pinning any.
#
# Apple Home and Home Assistant: a container normally sits on a network of its
# own, where neither can find it. On a Linux host, --host-network puts it on your
# home network directly. Docker Desktop (macOS, Windows) can't do that; install
# TailCam without Docker there.
#
# Examples:
#   ... | bash -s -- --authkey tskey-auth-xxxx
#   ... | bash -s -- --port 9000 --device /dev/video1
#   ... | bash -s -- --host-network
set -eu

IMAGE="${TAILCAM_IMAGE:-ghcr.io/factshin/tailcam:latest}"
NAME="${TAILCAM_CONTAINER:-tailcam}"
PORT="${TAILCAM_PORT:-8088}"
TS_NAME="${TS_HOSTNAME:-tailcam}"
AUTHKEY="${TS_AUTHKEY:-}"
DO_TAILSCALE=1
DEVICES=""
HOTPLUG=1
HOST_NETWORK=0
HOMEKIT=""
HOMEASSISTANT=""
PRESET="${TAILCAM_PRESET:-}"
NODE_NAME="${TAILCAM_NODE_NAME:-}"

log()  { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m!!\033[0m %s\n' "$*" >&2; }
err()  { printf '\033[1;31mxx\033[0m %s\n' "$*" >&2; }
have() { command -v "$1" >/dev/null 2>&1; }

while [ $# -gt 0 ]; do
    case "$1" in
        --authkey) AUTHKEY="$2"; shift ;;
        --hostname) TS_NAME="$2"; shift ;;
        --port) PORT="$2"; shift ;;
        --device) DEVICES="${DEVICES} $2"; shift ;;
        --image) IMAGE="$2"; shift ;;
        --name) NAME="$2"; shift ;;
        --preset) PRESET="$2"; shift ;;
        --node-name) NODE_NAME="$2"; shift ;;
        --no-tailscale) DO_TAILSCALE=0 ;;
        --no-hotplug) HOTPLUG=0 ;;
        --host-network) HOST_NETWORK=1 ;;
        --no-homekit) HOMEKIT=0 ;;
        --no-homeassistant) HOMEASSISTANT=0 ;;
        -h|--help)
            echo "Setup: --preset hub|camera|storage|compute|all-in-one --node-name NAME"
            echo "Usage: install-docker.sh [--authkey KEY] [--hostname NAME] [--port N]"
            echo "                         [--device /dev/videoN]... [--no-hotplug]"
            echo "                         [--image REF] [--name NAME] [--no-tailscale]"
            echo "  --device PATH   pass exactly this device (repeatable). Disables the hot-plug"
            echo "                  default; the container won't start if the device is missing."
            echo "  --no-hotplug    don't bind the host /dev (no cameras unless --device is given)"
            echo "  --host-network  Linux: share this computer's network, so Apple Home and"
            echo "                  Home Assistant can find TailCam"
            echo "  --no-homekit / --no-homeassistant   leave that part off"
            echo "  Default on Linux: bind /dev + allow all video4linux devices (hot-plug)."
            exit 0 ;;
        *) err "Unknown option: $1"; exit 2 ;;
    esac
    shift
done

case "$PRESET" in
    ""|hub|camera|storage|compute|all-in-one) ;;
    *) err "Unknown preset: $PRESET"; exit 2 ;;
esac
case "$PORT" in ""|*[!0-9]*) err "Port must be numeric"; exit 2 ;; esac
[ "$PORT" -ge 1 ] && [ "$PORT" -le 65535 ] || { err "Port must be 1..65535"; exit 2; }
case "$NAME" in ""|-*|*[!a-zA-Z0-9_.-]*) err "Invalid container name"; exit 2 ;; esac

have docker || { err "Docker is not installed. Install it: https://docs.docker.com/get-docker/"; exit 1; }
docker info >/dev/null 2>&1 || { err "Cannot reach the Docker daemon. Is it running, and do you have permission?"; exit 1; }

# Explicit --device pins devices; otherwise Linux hosts get the hot-plug setup
# (bind /dev + cgroup rule for video4linux) so cameras can come and go.
[ -n "${DEVICES// /}" ] && HOTPLUG=0
[ "$(uname -s)" = "Linux" ] || HOTPLUG=0
if [ "$HOST_NETWORK" = 1 ] && { [ "$(uname -s)" != "Linux" ] \
    || docker info --format '{{.OperatingSystem}}' 2>/dev/null | grep -qi 'docker desktop'; }; then
    err "--host-network needs Docker Engine on Linux. Docker Desktop can't put a container on your"
    err "home network. Install TailCam without Docker, or leave the option out."
    exit 2
fi
# On the host's network TailCam listens on the chosen port itself.
INNER_PORT=8088
[ "$HOST_NETWORK" = 0 ] || INNER_PORT="$PORT"

log "Pulling ${IMAGE}"
if ! docker pull "$IMAGE"; then
    err "Could not pull ${IMAGE}."
    echo "    The image may not be published yet, or the package is private."
    echo "    Build it from a repo checkout instead:  docker compose up -d --build"
    exit 1
fi

# Resolve the pulled tag once; setup and runtime must execute the same image.
IMAGE="$(docker image inspect --format '{{index .RepoDigests 0}}' "$IMAGE")"
[ -n "$IMAGE" ] && [ "$IMAGE" != '<no value>' ] || { err "No immutable image digest"; exit 1; }
log "Using ${IMAGE}"

# Shared setup validates before stopping a running container, then applies only
# after it stops. Otherwise a save from the old process can overwrite new roles.
configure_node() {
    docker run --rm --entrypoint python \
        -v tailcam-data:/data -v tailcam-config:/config \
        -e "TAILCAM_PRESET=$PRESET" -e "TAILCAM_NODE_NAME=$NODE_NAME" \
        -e "TAILCAM_DEVICES=$DEVICES" -e "TAILCAM_SETUP_DRY_RUN=$1" \
        -e "TAILCAM_INNER_PORT=$INNER_PORT" -e "TAILCAM_SETUP_HOMEKIT=$HOMEKIT" \
        -e "TAILCAM_SETUP_HOMEASSISTANT=$HOMEASSISTANT" \
        "$IMAGE" -c '
import os
from tailcam.setup import configure
options = dict(preset=os.environ.get("TAILCAM_PRESET") or None,
               node_name=os.environ.get("TAILCAM_NODE_NAME") or None,
               port=int(os.environ["TAILCAM_INNER_PORT"]))
for name in ("homekit", "homeassistant"):
    if os.environ.get("TAILCAM_SETUP_" + name.upper()) == "0":
        options[name] = False
r = configure(dry_run=True, **options)
if "capture" not in r["roles"] and os.environ["TAILCAM_DEVICES"]:
    raise SystemExit("Camera devices require the capture role")
if os.environ["TAILCAM_SETUP_DRY_RUN"] != "1":
    r = configure(**options)
print("capture=" + str(int("capture" in r["roles"])))'
}

PREVIOUS="${NAME}-previous"
HAD_PREVIOUS=0
if docker ps -a --format '{{.Names}}' | grep -qx "$PREVIOUS"; then
    err "${PREVIOUS} exists from an earlier recovery; inspect it before retrying."; exit 1
fi
# An older image without role-aware setup fails here without replacing anything.
if ! configure_node 1 >/dev/null; then
    err "Node setup failed; existing container was left untouched."; exit 1
fi
if docker ps -a --format '{{.Names}}' | grep -qx "$NAME"; then
    log "Stopping existing container (config, data and identity volumes are preserved)"
    docker stop "$NAME" >/dev/null
    docker rename "$NAME" "$PREVIOUS"
    HAD_PREVIOUS=1
fi

restore_previous() {
    docker rm -f "$NAME" >/dev/null 2>&1 || true
    if [ "$HAD_PREVIOUS" = 1 ]; then
        docker rename "$PREVIOUS" "$NAME"
        # Setup may have changed roles; an older image may not enforce them.
        warn "Previous container restored and left stopped; inspect config before starting."
    fi
}

SETUP="$(configure_node 0)" || {
    restore_previous
    err "Node setup failed after stopping the container. Persistent volumes were preserved."; exit 1;
}
# The final saved result controls device access, including changes made to the
# old process between preflight and shutdown when no explicit preset was given.
HAS_CAMERAS=1
if ! printf '%s\n' "$SETUP" | grep -qx 'capture=1'; then
    HOTPLUG=0
    HAS_CAMERAS=0
    if [ -n "$DEVICES" ]; then
        restore_previous
        err "Camera devices require the capture role"; exit 2
    fi
fi

# Assemble the run arguments.
if [ "$HOST_NETWORK" = 1 ]; then set -- --network host; else set -- -p "${PORT}:8088"; fi
set -- -d --name "$NAME" --restart unless-stopped "$@" \
       -v tailcam-data:/data \
       -v tailcam-config:/config \
       -v tailcam-tsstate:/var/lib/tailscale

if [ "$DO_TAILSCALE" = 1 ] && [ -n "$AUTHKEY" ]; then
    set -- "$@" -e "TS_AUTHKEY=${AUTHKEY}" -e "TS_HOSTNAME=${TS_NAME}"
    if [ "$HOST_NETWORK" = 1 ]; then
        # Kernel networking here would fight with Tailscale on the host itself.
        log "Tailscale in the container uses its own (userspace) networking."
    elif [ "$HOTPLUG" = 1 ]; then
        # /dev is bound below; allow the tun char device through the cgroup.
        set -- "$@" --device-cgroup-rule 'c 10:200 rwm' --cap-add NET_ADMIN
    elif [ -e /dev/net/tun ]; then
        set -- "$@" --device /dev/net/tun:/dev/net/tun --cap-add NET_ADMIN
    else
        warn "/dev/net/tun not present — Tailscale will use userspace networking."
    fi
elif [ -n "$AUTHKEY" ]; then
    warn "--no-tailscale set; ignoring the provided auth key."
fi

if [ "$HOTPLUG" = 1 ]; then
    set -- "$@" -v /dev:/dev --device-cgroup-rule 'c 81:* rmw'
fi
for d in $DEVICES; do
    set -- "$@" --device "${d}:${d}"
done

set -- "$@" "$IMAGE"

log "Starting TailCam…"
if ! docker run "$@" >/dev/null; then
    restore_previous
    err "Container startup failed. Persistent volumes were preserved."; exit 1
fi
log "Waiting for TailCam to report its configured roles and installed version…"
# Detached creation succeeds before the entrypoint runs. Check from inside the
# replacement, with a bounded wait, so an unrelated host service cannot pass.
if ! docker exec "$NAME" python -m tailcam.service.readiness --timeout 30 --host 127.0.0.1; then
    restore_previous
    err "TailCam did not become ready. Persistent volumes were preserved."; exit 1
fi
if [ "$HAD_PREVIOUS" = 1 ]; then docker rm "$PREVIOUS" >/dev/null; fi

echo
if [ "$DO_TAILSCALE" = 1 ] && [ -n "$AUTHKEY" ]; then
    log "TailCam is starting and joining your tailnet as '${TS_NAME}'."
    echo "    Tailnet:  https://${TS_NAME}.<your-tailnet>.ts.net:8443/"
    echo "    Local:    http://localhost:${PORT}/"
else
    log "TailCam is running locally."
    echo "    Open:     http://localhost:${PORT}/"
    echo "    To serve over Tailscale, re-run with:  --authkey tskey-auth-xxxx"
fi
if [ "$HAS_CAMERAS" = 1 ] && { [ "$HOMEKIT" != 0 ] || [ "$HOMEASSISTANT" != 0 ]; }; then
    if [ "$HOST_NETWORK" = 1 ]; then
        docker exec "$NAME" tailcam network-setup --summary || true
    else
        echo "    Apple Home and Home Assistant can't find TailCam inside Docker's own network."
        if [ "$(uname -s)" = "Linux" ]; then
            echo "    To let them, run this again with:  --host-network"
        else
            echo "    To let them, install TailCam without Docker."
        fi
    fi
fi
echo "    Logs:     docker logs -f ${NAME}"
echo "    Stop:     docker rm -f ${NAME}   (data is kept in the tailcam-* volumes)"
