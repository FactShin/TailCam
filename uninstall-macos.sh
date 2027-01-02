#!/usr/bin/env bash
# TailCam uninstaller for macOS. Also cleans up pre-rename AnyCam installs.
set -eu

VENV_DIR="${HOME}/.local/share/tailcam/venv"
LEGACY_VENV_DIR="${HOME}/.local/share/anycam/venv"
DATA_DIRS=""
for d in "${TAILCAM_DATA_DIR:-}" "${ANYCAM_DATA_DIR:-}" "${HOME}/Library/Application Support/TailCam" "${HOME}/Library/Application Support/AnyCam"; do
    [ -n "$d" ] && [ -d "$d" ] && DATA_DIRS="${DATA_DIRS}|$d"
done
# Jarvis (the optional voice assistant) keeps API keys in its folder, so that
# folder gets a question of its own.
JARVIS_DIRS=""
for d in "${JARVIS_HOME:-}" "${TAILCAM_DATA_DIR:+${TAILCAM_DATA_DIR}/jarvis}" "${HOME}/Library/Application Support/jarvis-hub"; do
    [ -n "$d" ] && [ -d "$d" ] && JARVIS_DIRS="${JARVIS_DIRS}|$d"
done
JARVIS_PLIST="$HOME/Library/LaunchAgents/com.tailcam.jarvis.plist"
BIN=""
[ -x "${VENV_DIR}/bin/tailcam" ] && BIN="${VENV_DIR}/bin/tailcam"
[ -z "$BIN" ] && [ -x "${LEGACY_VENV_DIR}/bin/anycam" ] && BIN="${LEGACY_VENV_DIR}/bin/anycam"
[ -z "$BIN" ] && command -v tailcam >/dev/null 2>&1 && BIN="$(command -v tailcam)"
[ -z "$BIN" ] && command -v anycam >/dev/null 2>&1 && BIN="$(command -v anycam)"

log() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }

log "Removing TailCam"
# Jarvis first, while the virtualenv is still there: its own command also turns
# off its Tailscale address. No stdin, so that it never stops to ask something.
if [ -f "$JARVIS_PLIST" ]; then
    if [ -n "$BIN" ]; then "$BIN" jarvis uninstall-service </dev/null || true; fi
    if [ -f "$JARVIS_PLIST" ]; then
        launchctl unload "$JARVIS_PLIST" 2>/dev/null || true
        rm -f "$JARVIS_PLIST"
        log "Removed the Jarvis service"
        if tailscale serve status 2>/dev/null | grep -q ':8444'; then
            log "Tailscale still shares port 8444. If that was Jarvis: tailscale serve --https=8444 off"
        fi
    fi
fi
if [ -n "$BIN" ]; then
    "$BIN" uninstall-service || true
    "$BIN" tailscale serve-off >/dev/null 2>&1 || true
fi
# uninstall-service removes both names, but cover an install too old to do so.
launchctl unload "$HOME/Library/LaunchAgents/com.anycam.plist" 2>/dev/null || true
rm -f "$HOME/Library/LaunchAgents/com.anycam.plist"
rm -f "$HOME/.local/bin/tailcam" "$HOME/.local/bin/anycam"
rm -rf "$HOME/Applications/TailCam.app"
for v in "$VENV_DIR" "$LEGACY_VENV_DIR"; do
    [ -d "$v" ] && { rm -rf "$v"; log "Removed virtualenv $v"; }
done

OLD_IFS="$IFS"; IFS='|'
for d in $DATA_DIRS $JARVIS_DIRS; do
    [ -n "$d" ] && [ -d "$d" ] || continue
    what="stored media and database"; note=""
    case "${JARVIS_DIRS}|" in
        *"|$d|"*) what="Jarvis's settings, API keys and notes" ;;
        *"|$d/"*) note=" Jarvis's settings and API keys are in there too." ;;
    esac
    printf 'Delete %s at %s?%s [y/N] ' "$what" "$d" "$note"
    read -r reply || reply=""
    case "$reply" in [yY]*) rm -rf "$d"; log "Deleted ${d}" ;; *) log "Kept ${d}" ;; esac
done
IFS="$OLD_IFS"
log "TailCam uninstalled."
