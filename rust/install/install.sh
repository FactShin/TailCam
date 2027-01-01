#!/usr/bin/env bash
# TailCam 2 installer for Linux and macOS.
#
# Downloads the release binary for this machine, checks it against the
# release's SHA256SUMS, puts it in ~/.local/bin, sets the node up, and
# registers the background service. An existing TailCam (1.x or 2.x) is
# upgraded in place: recordings, settings, the database and the service's
# name are kept, and if the new service does not come up the old program is
# put back.
#
# This is the installer for the native build. Until 2.0 is released the
# scripts at the top of the repository still install TailCam 1.x.
set -eu

REPO="${TAILCAM_REPO:-factshin/tailcam}"
VERSION="${TAILCAM_VERSION:-}"
# Where the release files are. Set to a folder or URL prefix holding
# tailcam-<version>-<platform>.tar.gz and SHA256SUMS to install from a mirror
# or a build of your own; then --version is required.
RELEASE_BASE="${TAILCAM_RELEASE_BASE:-}"
PRESET="${TAILCAM_PRESET:-}"
NODE_NAME="${TAILCAM_NODE_NAME:-}"
NONINTERACTIVE="${TAILCAM_INSTALL_NONINTERACTIVE:-0}"
NO_COLOR="${NO_COLOR:-}"
PORT="${TAILCAM_PORT:-}"
BIN_DIR="${TAILCAM_BIN_DIR:-$HOME/.local/bin}"
DO_SERVICE=1
DO_TAILSCALE=1
DO_TAILSCALE_INSTALL=1
DO_UVC_QUIRK=1
DO_PACKAGES=1
DO_DESKTOP=0
DO_HOMEKIT=1
DO_HOMEASSISTANT=1
OLD_REF="${TAILCAM_REF:-}"
TS_LOGIN_TIMEOUT="${TAILCAM_TAILSCALE_LOGIN_TIMEOUT:-600}"
# $USER is not exported in some provisioning shells.
USER_NAME="${USER:-$(id -un)}"

log()  { if [ -n "$NO_COLOR" ] || [ ! -t 1 ]; then printf '==> %s\n' "$*"; else printf '\033[1;34m==>\033[0m %s\n' "$*"; fi; }
warn() { printf '!! %s\n' "$*" >&2; }
err()  { printf 'xx %s\n' "$*" >&2; }
have() { command -v "$1" >/dev/null 2>&1; }

usage() {
    cat <<'EOF'
Usage: install.sh [options]

Setup:      --preset hub|camera|storage|compute|all-in-one   --node-name NAME   --port N
Release:    --version X.Y.Z (default: the latest release)
Automation: --non-interactive  --no-color
            --no-service            install and configure, but do not register the service
            --no-packages           do not install ffmpeg and v4l-utils with the package manager
            --no-tailscale          skip everything Tailscale-related
            --no-tailscale-install  do not install Tailscale when it is missing
            --no-uvc-quirk          Raspberry Pi: do not set the uvcvideo USB-bandwidth fix
Home:       --no-homekit            do not show the cameras in Apple Home
            --no-homeassistant      do not look for Home Assistant
Desktop:    --desktop               Linux: also add TailCam to the applications menu
                                    (macOS always gets TailCam.app)
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --port) PORT="$2"; shift ;;
        --version) VERSION="$2"; shift ;;
        --preset) PRESET="$2"; shift ;;
        --node-name) NODE_NAME="$2"; shift ;;
        --non-interactive) NONINTERACTIVE=1 ;;
        --no-color) NO_COLOR=1 ;;
        --no-service) DO_SERVICE=0 ;;
        --no-packages) DO_PACKAGES=0 ;;
        --no-tailscale) DO_TAILSCALE=0 ;;
        --no-tailscale-install) DO_TAILSCALE_INSTALL=0 ;;
        --no-uvc-quirk) DO_UVC_QUIRK=0 ;;
        --desktop) DO_DESKTOP=1 ;;
        --no-homekit) DO_HOMEKIT=0 ;;
        --no-homeassistant) DO_HOMEASSISTANT=0 ;;
        # From the 1.x installer, whose command lines are still written down
        # in people's notes: it chose a branch to install from source.
        --ref) OLD_REF="$2"; shift ;;
        -h|--help) usage; exit 0 ;;
        *) err "Unknown option: $1"; usage >&2; exit 2 ;;
    esac
    shift
done

case "$PRESET" in
    ""|hub|camera|storage|compute|all-in-one) ;;
    *) err "Unknown preset: $PRESET"; exit 2 ;;
esac
case "$VERSION" in *[!0-9A-Za-z.+-]*) err "That does not look like a version: $VERSION"; exit 2 ;; esac
if [ -n "$PORT" ]; then
    case "$PORT" in *[!0-9]*) err "Port must be numeric"; exit 2 ;; esac
    [ "$PORT" -ge 1 ] && [ "$PORT" -le 65535 ] || { err "Port must be 1..65535"; exit 2; }
fi

# --- which build ----------------------------------------------------------------
case "$(uname -s)" in
    Linux) OS=linux ;;
    Darwin) OS=macos ;;
    *) err "This installer is for Linux and macOS. On Windows use install.ps1."; exit 1 ;;
esac
case "$(uname -m)" in
    x86_64|amd64) ARCH=x86_64 ;;
    aarch64|arm64) ARCH=arm64 ;;
    # 32-bit Raspberry Pi OS on a Pi 2 or newer.
    armv7l|armv8l) ARCH=armv7 ;;
    armv6l)
        err "This processor (ARMv6: a Raspberry Pi Zero or Pi 1) is too old for TailCam 2."
        err "TailCam 1.x still runs here."
        exit 1 ;;
    i386|i686)
        err "TailCam 2 needs a 64-bit system on Intel and AMD processors, and this one is 32-bit."
        exit 1 ;;
    *) err "No TailCam build exists for $(uname -m) processors yet."; exit 1 ;;
esac
# A 64-bit kernel under 32-bit software calls its processor by the 64-bit
# name, and a 64-bit program cannot start there. The 32-bit Raspberry Pi OS
# on a Pi 4 is the common case, and has a build of its own.
if [ "$OS" = linux ] && [ "$(getconf LONG_BIT 2>/dev/null)" = 32 ]; then
    case "$ARCH" in
        arm64) ARCH=armv7 ;;
        x86_64)
            err "TailCam 2 needs a 64-bit system on Intel and AMD processors, and this one runs 32-bit software."
            err "Install the 64-bit version of the operating system to use it. TailCam 1.x still runs here."
            exit 1 ;;
    esac
fi
PLATFORM="${OS}-${ARCH}"

# The Linux builds are made for the GNU C library 2.28 and newer (Debian 10,
# Ubuntu 20.04, Raspberry Pi OS "Buster", RHEL 8). On anything else the
# program would die at start with a loader error, after the old one had been
# replaced; say so here instead, in words, with nothing touched.
if [ "$OS" = linux ]; then
    LIBC="$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $2}')"
    case "$LIBC" in
        [0-9]*.[0-9]*)
            LIBC_MAJOR="${LIBC%%.*}"
            LIBC_MINOR="${LIBC#*.}"; LIBC_MINOR="${LIBC_MINOR%%.*}"
            case "${LIBC_MAJOR}${LIBC_MINOR}" in *[!0-9]*) LIBC_MAJOR=""; ;; esac
            if [ -n "$LIBC_MAJOR" ] && { [ "$LIBC_MAJOR" -lt 2 ] || { [ "$LIBC_MAJOR" -eq 2 ] && [ "$LIBC_MINOR" -lt 28 ]; }; }; then
                err "This system is too old for the TailCam 2 build: it has glibc $LIBC, and 2.28 or newer is needed."
                err "Upgrade the system (Debian 10, Ubuntu 20.04, Raspberry Pi OS Buster or later), or run TailCam in Docker."
                exit 1
            fi ;;
        *)
            # No answer is not a refusal, except where it is plainly another
            # C library: Alpine's musl cannot run the program at all.
            if ldd --version 2>&1 | grep -qi musl; then
                err "This system uses the musl C library (Alpine?); the TailCam 2 build needs glibc."
                err "Run TailCam in Docker here instead."
                exit 1
            fi ;;
    esac
fi

# sudo: without a password first; otherwise let it prompt on the terminal.
# Under `curl ... | bash` stdin is the pipe, but sudo asks on /dev/tty.
SUDO_CHECKED=""
can_sudo() {
    [ -n "$SUDO_CHECKED" ] && return "$SUDO_CHECKED"
    if ! have sudo; then
        SUDO_CHECKED=1
    elif sudo -n true 2>/dev/null; then
        SUDO_CHECKED=0
    elif [ "$NONINTERACTIVE" = 0 ] && [ -c /dev/tty ] && sudo -v </dev/tty; then
        SUDO_CHECKED=0
    else
        SUDO_CHECKED=1
    fi
    return "$SUDO_CHECKED"
}

fetch() {  # fetch URL FILE
    case "$1" in
        http://*|https://*)
            if have curl; then
                curl -fsSL --retry 3 -o "$2" "$1"
            elif have wget; then
                wget -q -O "$2" "$1"
            else
                err "Neither curl nor wget is installed."; return 1
            fi ;;
        *) cp "$1" "$2" ;;
    esac
}

sha256_of() {
    if have sha256sum; then sha256sum "$1" | cut -d' ' -f1
    elif have shasum; then shasum -a 256 "$1" | cut -d' ' -f1
    else err "Neither sha256sum nor shasum is installed; the download cannot be checked."; return 1
    fi
}

WORK="$(mktemp -d 2>/dev/null || mktemp -d -t tailcam-install)"
PREVIOUS=""
cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT

# --- download and verify --------------------------------------------------------
resolve_release() {
    if [ -n "$RELEASE_BASE" ]; then
        [ -n "$VERSION" ] || { err "TAILCAM_RELEASE_BASE needs --version too."; exit 2; }
        return 0
    fi
    if [ -z "$VERSION" ]; then
        log "Looking up the latest TailCam release"
        fetch "https://api.github.com/repos/${REPO}/releases/latest" "$WORK/latest.json" \
            || { err "Could not reach GitHub to find the latest release. Try again, or pass --version."; exit 1; }
        VERSION="$(sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"v\{0,1\}\([^"]*\)".*/\1/p' "$WORK/latest.json" | head -n1)"
        [ -n "$VERSION" ] || { err "GitHub did not name a latest release."; exit 1; }
    fi
    RELEASE_BASE="https://github.com/${REPO}/releases/download/v${VERSION}"
}

download_release() {
    ARCHIVE="tailcam-${VERSION}-${PLATFORM}.tar.gz"
    log "Downloading TailCam ${VERSION} for ${PLATFORM}"
    fetch "${RELEASE_BASE}/${ARCHIVE}" "$WORK/$ARCHIVE" \
        || { err "Could not download ${ARCHIVE}. Is there a ${PLATFORM} build of ${VERSION}?"; exit 1; }
    fetch "${RELEASE_BASE}/SHA256SUMS" "$WORK/SHA256SUMS" \
        || { err "Could not download SHA256SUMS; refusing to install something unchecked."; exit 1; }
    expected="$(awk -v name="$ARCHIVE" '{ file = $2; sub(/^\*/, "", file); if (file == name) print $1 }' "$WORK/SHA256SUMS" | head -n1)"
    [ -n "$expected" ] || { err "SHA256SUMS does not list ${ARCHIVE}."; exit 1; }
    actual="$(sha256_of "$WORK/$ARCHIVE")"
    if [ "$expected" != "$actual" ]; then
        err "Checksum mismatch for ${ARCHIVE}: the download is damaged or is not what was published."
        err "  expected ${expected}"
        err "  got      ${actual}"
        exit 1
    fi
    tar -xzf "$WORK/$ARCHIVE" -C "$WORK"
    NEW_BIN="$WORK/tailcam-${VERSION}-${PLATFORM}/tailcam"
    [ -f "$NEW_BIN" ] || { err "The archive has no tailcam program in it."; exit 1; }
    chmod 755 "$NEW_BIN"
    # A build for the wrong machine fails here, before anything is changed.
    "$NEW_BIN" --version >/dev/null 2>&1 \
        || { err "The downloaded program does not run on this machine."; exit 1; }
}

# --- put it in place ------------------------------------------------------------
TAILCAM="$BIN_DIR/tailcam"

install_binary() {
    mkdir -p "$BIN_DIR"
    # Keep whatever was there (a 1.x install leaves a link into its Python
    # environment) until the new service has been seen to work.
    if [ -e "$TAILCAM" ] || [ -L "$TAILCAM" ]; then
        PREVIOUS="$BIN_DIR/.tailcam.previous"
        rm -rf "$PREVIOUS"
        cp -P "$TAILCAM" "$PREVIOUS" 2>/dev/null || PREVIOUS=""
    fi
    # Written beside it and renamed over it, so a running server keeps the
    # file it has open and nothing ever sees half a program.
    cp "$NEW_BIN" "$BIN_DIR/.tailcam.new"
    chmod 755 "$BIN_DIR/.tailcam.new"
    mv -f "$BIN_DIR/.tailcam.new" "$TAILCAM"
    case ":$PATH:" in
        *":$BIN_DIR:"*) ;;
        *) warn "Add $BIN_DIR to your PATH to use 'tailcam' directly: export PATH=\"$BIN_DIR:\$PATH\"" ;;
    esac
}

roll_back() {
    err "$1"
    if [ -n "$PREVIOUS" ] && { [ -e "$PREVIOUS" ] || [ -L "$PREVIOUS" ]; }; then
        warn "Putting the previous TailCam back."
        mv -f "$PREVIOUS" "$TAILCAM"
        "$TAILCAM" install-service >/dev/null 2>&1 \
            || warn "Could not restart the previous service; run: tailcam install-service"
    fi
    exit 1
}

# --- what the machine needs -----------------------------------------------------
config_file() {
    if [ -n "${TAILCAM_CONFIG_DIR:-}" ]; then echo "$TAILCAM_CONFIG_DIR/config.toml"
    elif [ "$OS" = macos ]; then echo "$HOME/Library/Application Support/TailCam/config.toml"
    else echo "${XDG_CONFIG_HOME:-$HOME/.config}/tailcam/config.toml"
    fi
}

node_has_role() {
    grep -Eq "^[[:space:]]*roles[[:space:]]*=.*\"$1\"" "$(config_file)" 2>/dev/null
}

ensure_packages() {
    [ "$DO_PACKAGES" -eq 1 ] || return 0
    node_has_role capture || return 0
    # Recording, timelapses and HomeKit video are encoded by ffmpeg.
    if have ffmpeg && { [ "$OS" = macos ] || have v4l2-ctl; }; then return 0; fi
    if [ "$OS" = macos ]; then
        have ffmpeg || warn "ffmpeg is not installed, so recordings cannot be encoded. Install it with: brew install ffmpeg"
        return 0
    fi
    if have apt-get; then
        if can_sudo; then
            log "Installing ffmpeg and v4l-utils"
            sudo apt-get update -y >/dev/null 2>&1 || warn "apt-get update failed."
            sudo apt-get install -y ffmpeg v4l-utils || warn "Could not install ffmpeg; recordings need it."
        else
            warn "Recordings need ffmpeg. Run once: sudo apt-get install -y ffmpeg v4l-utils"
        fi
    else
        have ffmpeg || warn "ffmpeg is not installed, so recordings cannot be encoded. Install it with your package manager."
    fi
}

# Raspberry Pi: let two USB webcams share one bus. UVC webcams (the Logitech
# C920 family especially) claim far more USB bandwidth than MJPEG needs; the
# kernel reserves what they claim, so the second camera is refused with
# "No space left on device" and shows as offline. quirks=0x80 makes uvcvideo
# reserve what the negotiated format really uses.
tune_raspberry_pi() {
    [ "$OS" = linux ] || return 0
    [ "$DO_UVC_QUIRK" -eq 1 ] || return 0
    node_has_role capture || return 0
    model=""
    [ -r /proc/device-tree/model ] && model="$(tr -d '\0' < /proc/device-tree/model 2>/dev/null)"
    case "$model" in *[Rr]aspberry*) ;; *) return 0 ;; esac
    conf=/etc/modprobe.d/tailcam-uvcvideo.conf
    grep -qs 'quirks' "$conf" 2>/dev/null && return 0
    if ! can_sudo; then
        warn "Raspberry Pi: the uvcvideo bandwidth fix needs sudo. Run once, then reboot:"
        echo "    echo 'options uvcvideo quirks=0x80' | sudo tee $conf"
        return 0
    fi
    log "Raspberry Pi: enabling the uvcvideo USB-bandwidth fix ($conf)"
    if echo 'options uvcvideo quirks=0x80' | sudo tee "$conf" >/dev/null 2>&1; then
        # Reload now if no camera is open; otherwise it applies at next boot.
        if have fuser && fuser /dev/video* >/dev/null 2>&1; then
            warn "A camera is in use; the uvcvideo bandwidth fix applies after the next reboot."
        else
            sudo modprobe -r uvcvideo 2>/dev/null && sudo modprobe uvcvideo 2>/dev/null \
                && log "uvcvideo reloaded with quirks=0x80" \
                || warn "uvcvideo will use the bandwidth fix after the next reboot."
        fi
    else
        warn "Could not write $conf (run: echo 'options uvcvideo quirks=0x80' | sudo tee $conf)."
    fi
}

# --- configure and start --------------------------------------------------------
configure_node() {
    set --
    [ -n "$PRESET" ] && set -- "$@" --preset "$PRESET"
    [ -n "$NODE_NAME" ] && set -- "$@" --node-name "$NODE_NAME"
    [ -n "$PORT" ] && set -- "$@" --port "$PORT"
    [ "$DO_HOMEKIT" -eq 1 ] || set -- "$@" --no-homekit
    [ "$DO_HOMEASSISTANT" -eq 1 ] || set -- "$@" --no-homeassistant
    # Questions only on a real terminal; a piped or unattended run keeps the
    # node's existing roles (all-in-one for a new node).
    if [ -z "$PRESET" ] && [ "$NONINTERACTIVE" = 0 ] && [ -t 0 ]; then
        "$TAILCAM" setup --interactive "$@" || return 1
        set --
    fi
    "$TAILCAM" setup "$@" || return 1
}

setup_service() {
    if [ "$DO_SERVICE" -eq 0 ]; then
        warn "Service not registered (--no-service). Start it when ready with: tailcam install-service"
        [ -z "$PREVIOUS" ] || warn "The previous program is kept as $PREVIOUS until you are happy with this one."
        return 0
    fi
    log "Registering the background service"
    "$TAILCAM" install-service || roll_back "The service could not be registered."
    "$TAILCAM" service-readiness --timeout 60 \
        || roll_back "The new TailCam did not come up. Its log is shown by: tailcam status"
    rm -rf "$PREVIOUS"
    PREVIOUS=""
    # Lingering lets a user service start at boot with nobody logged in,
    # which is what a headless Pi needs. Note when we turned it on, so the
    # uninstaller can turn it off again.
    if [ "$OS" = linux ] && have loginctl; then
        marker="${XDG_DATA_HOME:-$HOME/.local/share}/tailcam/.linger-enabled-by-installer"
        if loginctl show-user "$USER_NAME" -p Linger 2>/dev/null | grep -q 'Linger=yes'; then
            :
        elif { can_sudo && sudo loginctl enable-linger "$USER_NAME" 2>/dev/null; } \
             || loginctl enable-linger "$USER_NAME" 2>/dev/null; then
            mkdir -p "$(dirname "$marker")" && : > "$marker"
        else
            warn "Could not enable lingering; run: sudo loginctl enable-linger $USER_NAME (so it starts at boot)."
        fi
    fi
}

# --- Apple Home and Home Assistant on the home network ---------------------------
# Both are part of TailCam and on unless switched off. Nothing here may fail
# the install: TailCam works without either.

# The HomeKit bridge is the one part of a camera node that runs on a Python
# library. Where this node shows cameras in Apple Home and cannot yet, fetch
# it once; the command says nothing when there is nothing to do.
prepare_homekit() {
    [ "$DO_HOMEKIT" -eq 1 ] || return 0
    "$TAILCAM" addon install homekit --if-wanted \
        || warn "Apple Home is not set up yet. When you want it, run: tailcam addon install homekit"
}

# They connect to this computer, so a firewall that is on needs opening for
# them, for the local network only.
open_home_network() {
    [ "$DO_HOMEKIT" -eq 1 ] || [ "$DO_HOMEASSISTANT" -eq 1 ] || return 0
    log "Apple Home and Home Assistant"
    set --
    [ "$NONINTERACTIVE" = 0 ] || set -- --non-interactive
    "$TAILCAM" network-setup "$@" || true
}

show_home_summary() {
    [ "$DO_SERVICE" -eq 1 ] || return 0
    [ "$DO_HOMEKIT" -eq 1 ] || [ "$DO_HOMEASSISTANT" -eq 1 ] || return 0
    echo
    log "Apple Home and Home Assistant (looking around your network...)"
    "$TAILCAM" network-setup --summary || true
}

# --- Tailscale ------------------------------------------------------------------
# Tailscale is what makes TailCam reachable from anywhere. Every step here
# falls back to printing the command to run: the dashboard always works on
# the local network.
ts_state() {  # Running | NeedsLogin | Stopped | "" (not installed, or daemon down)
    tailscale status --json 2>/dev/null \
        | sed -n 's/.*"BackendState"[[:space:]]*:[[:space:]]*"\([A-Za-z]*\)".*/\1/p' | head -n1
}

install_tailscale() {
    if [ "$DO_TAILSCALE_INSTALL" -ne 1 ]; then
        warn "Tailscale is not installed. Get it from https://tailscale.com/download"
        return 1
    fi
    if [ "$OS" = macos ]; then
        warn "Tailscale is not installed. Get it from the App Store or https://tailscale.com/download, then run: tailcam tailscale serve"
        return 1
    fi
    if ! can_sudo; then
        warn "Installing Tailscale needs sudo. Run: curl -fsSL https://tailscale.com/install.sh | sh"
        return 1
    fi
    log "Installing Tailscale"
    fetch https://tailscale.com/install.sh "$WORK/tailscale-install.sh" && sh "$WORK/tailscale-install.sh" \
        || { warn "The Tailscale installer failed. See https://tailscale.com/download"; return 1; }
}

wait_for_tailscale() {
    [ "$(ts_state)" = Running ] && return 0
    if [ "$NONINTERACTIVE" != 0 ]; then
        warn "Tailscale is not logged in. Run: sudo tailscale up   then: tailcam tailscale serve"
        return 1
    fi
    log "Connecting this machine to your tailnet (a login address follows)"
    if [ "$OS" = linux ] && can_sudo; then
        sudo tailscale up --timeout "${TS_LOGIN_TIMEOUT}s" || true
    else
        tailscale up --timeout "${TS_LOGIN_TIMEOUT}s" || true
    fi
    [ "$(ts_state)" = Running ] && return 0
    warn "Tailscale is not connected yet. When it is, run: tailcam tailscale serve"
    return 1
}

ensure_tailscale() {
    [ "$DO_TAILSCALE" -eq 1 ] || return 0
    [ "$DO_SERVICE" -eq 1 ] || return 0
    if ! have tailscale; then
        install_tailscale || return 0
    fi
    wait_for_tailscale || return 0
    # `tailscale serve` needs operator rights or root.
    if [ "$OS" = linux ] && can_sudo; then
        sudo tailscale set --operator="$USER_NAME" 2>/dev/null \
            || warn "If serve is denied, run: sudo tailscale set --operator=$USER_NAME"
    fi
    log "Publishing the dashboard on your tailnet"
    "$TAILCAM" tailscale serve \
        || warn "tailscale serve failed. The dashboard still works on the local network."
}

# --- what an upgrade from 1.x leaves ----------------------------------------------
note_previous_install() {
    for old in "${XDG_DATA_HOME:-$HOME/.local/share}/tailcam/venv" "$HOME/.local/share/tailcam/venv"; do
        if [ -x "$old/bin/python" ]; then
            log "Your TailCam 1.x Python environment is kept at $old"
            echo "    TailCam 2 does not need it to run. Its optional Python add-on uses it for HomeKit,"
            echo "    model training and your own plugins, so those keep working. See: tailcam addon status"
            return 0
        fi
    done
}

setup_launcher() {
    # As the 1.x installer did: TailCam.app on a Mac; on Linux, where most
    # nodes have no screen, only when asked.
    if [ "$OS" = macos ] || [ "$DO_DESKTOP" -eq 1 ]; then
        if "$TAILCAM" app install >/dev/null 2>&1; then
            log "Added TailCam to your applications"
        else
            warn "Could not create the launcher (run 'tailcam app install' later)."
        fi
    fi
}

log "TAILCAM / download, check, install, configure, start"
if [ -n "$OLD_REF" ]; then
    warn "--ref is from the TailCam 1.x installer and is ignored: TailCam 2 installs a release (--version X.Y.Z)."
fi
resolve_release
download_release
install_binary
configure_node || roll_back "Setup failed."
ensure_packages
tune_raspberry_pi
prepare_homekit
open_home_network
setup_service
ensure_tailscale
setup_launcher
note_previous_install
echo
log "TailCam ${VERSION} installed."
"$TAILCAM" status || true
echo
if [ "$DO_SERVICE" -eq 1 ]; then
    log "Open the dashboard at one of the addresses above."
    show_home_summary
fi
