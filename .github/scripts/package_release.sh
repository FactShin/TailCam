#!/usr/bin/env bash
# Packages one release build: tailcam-<version>-<name>.tar.gz and its checksum,
# in rust/dist. Run from rust/ by the rust-binaries workflow.
#
#   package_release.sh <name> <target>     e.g. linux-arm64 aarch64-unknown-linux-gnu
set -euo pipefail

name="$1"
target="$2"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

# A release tag must be the version the binary reports, or the updater would
# install it again on every run.
if [ "${GITHUB_REF_TYPE:-}" = "tag" ] && [ "v${version}" != "${GITHUB_REF_NAME:-}" ]; then
    echo "::error::tag ${GITHUB_REF_NAME} does not match the workspace version ${version}"
    exit 1
fi

package="tailcam-${version}-${name}"
mkdir -p "dist/${package}"
cp ../LICENSE "dist/${package}/" 2>/dev/null || true
cp ../docs/rust-port/HARDWARE_CHECKLIST.md "dist/${package}/"
if [ -f "target/${target}/release/tailcam.exe" ]; then
    cp "target/${target}/release/tailcam.exe" "target/${target}/release/tailcamw.exe" "dist/${package}/"
else
    cp "target/${target}/release/tailcam" "dist/${package}/"
fi
(cd dist && tar -czf "${package}.tar.gz" "${package}")
if command -v sha256sum >/dev/null; then
    (cd dist && sha256sum "${package}.tar.gz" > "${package}.tar.gz.sha256")
else
    (cd dist && shasum -a 256 "${package}.tar.gz" > "${package}.tar.gz.sha256")
fi
ls -l dist
