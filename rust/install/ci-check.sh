#!/usr/bin/env bash
# Runs install.sh for real against the build in target/debug.
#
# The build is packaged the way a release is (an archive and SHA256SUMS in a
# folder), and the installer is pointed at that folder with a scratch home
# directory. No service is registered and nothing outside the scratch
# directory is touched, so this is safe on a developer's machine and in CI.
set -eu

here="$(cd "$(dirname "$0")" && pwd)"
bin="${1:-$here/../target/debug/tailcam}"
[ -x "$bin" ] || { echo "no build at $bin (run: cargo build -p tailcam)" >&2; exit 2; }
version="$("$bin" --version | awk '{print $NF}')"
case "$(uname -s)" in Linux) os=linux ;; Darwin) os=macos ;; *) echo "unsupported system" >&2; exit 2 ;; esac
case "$(uname -m)" in x86_64|amd64) arch=x86_64 ;; aarch64|arm64) arch=arm64 ;; *) echo "unsupported processor" >&2; exit 2 ;; esac

work="$(mktemp -d 2>/dev/null || mktemp -d -t tailcam-install-check)"
trap 'rm -rf "$work"' EXIT
package="tailcam-${version}-${os}-${arch}"
mkdir -p "$work/release" "$work/package/$package" "$work/home"
cp "$bin" "$work/package/$package/tailcam"
(cd "$work/package" && tar -czf "$work/release/$package.tar.gz" "$package")
(cd "$work/release" && { sha256sum "$package.tar.gz" 2>/dev/null || shasum -a 256 "$package.tar.gz"; } > SHA256SUMS)

installed="$work/home/.local/bin/tailcam"
install() {  # install RELEASE_FOLDER [installer options]
    release="$1"; shift
    env -u TAILCAM_CONFIG_DIR -u TAILCAM_DATA_DIR -u XDG_CONFIG_HOME -u XDG_DATA_HOME \
        -u TAILCAM_PRESET -u TAILCAM_NODE_NAME -u TAILCAM_PORT -u TAILCAM_VERSION \
        HOME="$work/home" TAILCAM_RELEASE_BASE="$release" \
        bash "$here/install.sh" --version "$version" --no-service --no-tailscale --no-packages \
        --no-uvc-quirk --non-interactive --no-color "$@"
}
settings() { find "$work/home" -name config.toml -print | head -n1; }
# The installed program, looking at the scratch home as the installer does.
tailcam() {
    env -u TAILCAM_CONFIG_DIR -u TAILCAM_DATA_DIR -u XDG_CONFIG_HOME -u XDG_DATA_HOME \
        HOME="$work/home" "$installed" "$@"
}
# One section of the settings file.
section() { awk -v s="[$1]" '$0 == s { on = 1; next } /^\[/ { on = 0 } on' "$config"; }
fail() { echo "FAILED: $*" >&2; exit 1; }
step() { printf '\n--- %s\n' "$*"; }

step "a fresh install"
install "$work/release" --preset camera --port 18555 --node-name ci-box
[ -x "$installed" ] || fail "the program was not installed"
"$installed" --version | grep -q "$version" || fail "the installed program reports another version"
config="$(settings)"
[ -n "$config" ] || fail "setup wrote no settings"
grep -q '^port = 18555$' "$config" || fail "the port was not set"
grep -q '^name = "ci-box"$' "$config" || fail "the node name was not set"
grep -q '"capture"' "$config" || fail "the camera preset was not applied"

step "an upgrade over a 1.x install keeps the settings"
old="$work/home/.local/share/tailcam/venv/bin"
mkdir -p "$old"
printf '#!/bin/sh\necho "TailCam 1.10.0"\n' > "$old/tailcam"
chmod 755 "$old/tailcam"
ln -sf "$old/tailcam" "$installed"
before="$(cat "$config")"
install "$work/release"
[ ! -L "$installed" ] || fail "the 1.x link was not replaced"
"$installed" --version | grep -q "$version" || fail "the upgrade did not install the new program"
[ "$(cat "$config")" = "$before" ] || fail "an upgrade with no options changed the settings"
[ -x "$old/tailcam" ] || fail "the 1.x environment was removed"

step "a command line written for the 1.x installer still works"
before="$(cat "$config")"
install "$work/release" --ref main --desktop 2> "$work/notes.txt"
grep -q -- "--ref is from the TailCam 1.x installer" "$work/notes.txt" || fail "nothing said that --ref is ignored"
[ "$(cat "$config")" = "$before" ] || fail "the old options changed the settings"
if [ "$os" = linux ]; then
    [ -f "$work/home/.local/share/applications/tailcam.desktop" ] || fail "--desktop created no launcher"
else
    [ -d "$work/home/Applications/TailCam.app" ] || fail "no TailCam.app was created"
fi

step "Apple Home that is on where there is no Python says so, and the install goes on"
tailcam homekit on > /dev/null
section homekit | grep -q '^enabled = true$' || fail "homekit on did not switch it on"
TAILCAM_PYTHON="$work/no-python-here" install "$work/release" > "$work/home.txt" 2>&1 \
    || fail "an install without Python for Apple Home failed: $(cat "$work/home.txt")"
grep -q "Apple Home needs Python 3.9 or newer" "$work/home.txt" \
    || fail "nothing said why Apple Home is not set up: $(cat "$work/home.txt")"
grep -q "Apple Home and Home Assistant" "$work/home.txt" || fail "the firewall was not looked at"
section homekit | grep -q '^enabled = true$' || fail "the install switched Apple Home off"

step "Apple Home and Home Assistant can be left out"
install "$work/release" --no-homekit --no-homeassistant > "$work/home.txt" 2>&1 \
    || fail "an install without them failed: $(cat "$work/home.txt")"
section homekit | grep -q '^enabled = false$' || fail "--no-homekit left Apple Home on"
section homeassistant | grep -q '^discover = false$' || fail "--no-homeassistant left the search on"
if grep -q "Apple Home\|Home Assistant" "$work/home.txt"; then
    fail "an install without them still mentions them: $(cat "$work/home.txt")"
fi

step "a damaged download is refused and changes nothing"
mkdir -p "$work/damaged"
cp "$work/release/SHA256SUMS" "$work/damaged/"
head -c 100000 "$work/release/$package.tar.gz" > "$work/damaged/$package.tar.gz"
sum_before="$(cksum < "$installed")"
if install "$work/damaged" 2> "$work/refusal.txt"; then
    fail "a download that does not match its checksum was installed"
fi
grep -q "Checksum mismatch" "$work/refusal.txt" || fail "the refusal does not say why: $(cat "$work/refusal.txt")"
[ "$(cksum < "$installed")" = "$sum_before" ] || fail "a refused install changed the program"

step "a release with no build for this machine is refused"
mkdir -p "$work/empty"
cp "$work/release/SHA256SUMS" "$work/empty/"
if install "$work/empty" 2>/dev/null; then
    fail "an install with nothing to download succeeded"
fi

if [ "$os" = linux ]; then
    step "a system with too old a C library is told so, and nothing is changed"
    mkdir -p "$work/old-system"
    printf '#!/bin/sh\necho "glibc 2.24"\n' > "$work/old-system/getconf"
    chmod 755 "$work/old-system/getconf"
    sum_before="$(cksum < "$installed")"
    if PATH="$work/old-system:$PATH" install "$work/release" 2> "$work/refusal.txt"; then
        fail "the installer went ahead on a system that cannot run the program"
    fi
    grep -q "glibc 2.24" "$work/refusal.txt" || fail "the refusal does not say why: $(cat "$work/refusal.txt")"
    [ "$(cksum < "$installed")" = "$sum_before" ] || fail "a refused install changed the program"

    step "so is 32-bit software on a 64-bit Intel or AMD processor"
    printf '#!/bin/sh\ncase "$1" in LONG_BIT) echo 32 ;; *) echo "glibc 2.36" ;; esac\n' > "$work/old-system/getconf"
    if [ "$arch" = x86_64 ]; then
        if PATH="$work/old-system:$PATH" install "$work/release" 2> "$work/refusal.txt"; then
            fail "the installer went ahead on a 32-bit system"
        fi
        grep -q "64-bit" "$work/refusal.txt" || fail "the refusal does not say why: $(cat "$work/refusal.txt")"
        [ "$(cksum < "$installed")" = "$sum_before" ] || fail "a refused install changed the program"
    fi
fi

step "an option that does not exist is refused"
if bash "$here/install.sh" --no-such-option 2>/dev/null; then
    fail "an unknown option was accepted"
fi

printf '\nThe installer works.\n'
