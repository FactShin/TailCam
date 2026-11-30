# syntax=docker/dockerfile:1
#
# TailCam 2 container image: the native build.
#
#   docker build -f rust/Dockerfile -t tailcam:2 .      (from the repository root)
#
# Three stages: build the dashboard with Node, build the server with Rust, and
# ship a slim Debian with ffmpeg, Tailscale and one program. There is no
# Python in the image. It starts the same way the 1.x image does and keeps the
# same volumes, so an existing container's /data and /config carry over.

# ---- Stage 1: the React dashboard ----
FROM node:22-slim AS web
WORKDIR /app/web-ui
COPY web-ui/package.json web-ui/package-lock.json ./
RUN npm ci
COPY web-ui/ ./
# Vite writes to ../src/tailcam/web/spa (OUT_DIR in vite.config.ts).
RUN npm run build

# ---- Stage 2: the server ----
FROM rust:1-bookworm AS build
WORKDIR /src
COPY rust/ rust/
# Embedded in the binary: the dashboard just built (so the image always
# matches the source), the fallback pages' assets, the API description the
# server publishes, and the launcher icon.
COPY src/tailcam/web/static/ src/tailcam/web/static/
COPY --from=web /app/src/tailcam/web/spa/ src/tailcam/web/spa/
COPY contract/openapi.json contract/openapi.json
COPY src/tailcam/desktop/assets/app-icon-512.png src/tailcam/desktop/assets/app-icon-512.png
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/rust/target \
    cd rust && cargo build --release --locked -p tailcam \
    && cp target/release/tailcam /usr/local/bin/tailcam

# ---- Stage 3: runtime ----
FROM debian:bookworm-slim AS runtime

ENV TAILCAM_DATA_DIR=/data \
    TAILCAM_CONFIG_DIR=/config

# ffmpeg encodes recordings and timelapses; curl and certificates install
# Tailscale and let the server reach its peers; iptables and iproute2 are for
# tailscaled's kernel networking.
RUN apt-get update && apt-get install -y --no-install-recommends \
        ffmpeg \
        curl \
        ca-certificates \
        iptables \
        iproute2 \
    && rm -rf /var/lib/apt/lists/*

# Tailscale (the CLI and tailscaled). TailCam runs `tailscale serve`.
RUN curl -fsSL https://tailscale.com/install.sh | sh

COPY --from=build /usr/local/bin/tailcam /usr/local/bin/tailcam
COPY docker/entrypoint.sh /usr/local/bin/tailcam-entrypoint
RUN chmod +x /usr/local/bin/tailcam-entrypoint && tailcam --version

# The database and media, the settings, and Tailscale's node state.
VOLUME ["/data", "/config", "/var/lib/tailscale"]

# Local HTTP port. Tailnet access goes over tailscaled, not a published port.
EXPOSE 8088

ENTRYPOINT ["/usr/local/bin/tailcam-entrypoint"]
