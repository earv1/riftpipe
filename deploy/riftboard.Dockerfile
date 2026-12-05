# syntax=docker/dockerfile:1
# riftboard — the riftpipe kanban board as the homeserver (hal) runs it; the chart is the homeserver
# repo's kubernetes/yaml/apps/src/misc/riftboard.ts. One image, four uses:
#   riftpipe boards run                          the always-on board host (container `peer`, env
#                                                RIFTPIPE_CONFIG_DIR=/data/config RIFTPIPE_BOARDS_DIR=/data/boards RIFTPIPE_KEYSTORE=file
#                                                RIFTPIPE_PORTMAPPER=off — a pod has no UPnP/PCP gateway to probe; the
#                                                chart sets the env, see ticket-peer-idle.md step 3)
#   riftboard-layout /data riftpipe              init container: moves a one-tree volume to a folder per board
#   /srv/riftboard/web                           the built kanban bundle, copied out by an init container
#   riftpipe requests|approve|members|access <board>   admin commands, via kubectl exec into `peer`
# Build + push: deploy/riftboard-build.sh <tag> (hal's Docker, linux/amd64).
FROM denoland/deno:bin-2.9.7 AS deno

FROM rust:1-bookworm AS build
# clang/llvm-ar: iroh's ring compiles C to wasm (same as .github/workflows/pages.yml).
RUN apt-get update && apt-get install -y --no-install-recommends clang llvm \
    && rm -rf /var/lib/apt/lists/*
RUN rustup target add wasm32-unknown-unknown
RUN curl -fsSL https://github.com/rustwasm/wasm-pack/releases/download/v0.15.0/wasm-pack-v0.15.0-x86_64-unknown-linux-musl.tar.gz \
    | tar -xz --strip-components=1 -C /usr/local/bin wasm-pack-v0.15.0-x86_64-unknown-linux-musl/wasm-pack
COPY --from=deno /deno /usr/local/bin/deno
ENV CC_wasm32_unknown_unknown=clang AR_wasm32_unknown_unknown=llvm-ar
WORKDIR /src
COPY . .
# The native binary. target/ is a cache mount, so copy the binary out in the same RUN.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --bin riftpipe && cp target/release/riftpipe /usr/local/bin/riftpipe
# The kanban wasm payload (its own workspace, so its own target dir), then the vite bundle → projects/kanban/dist.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/projects/kanban/wasm/target \
    cd projects/kanban/wasm && wasm-pack build --target web --out-dir pkg
RUN cd projects/kanban && deno install && deno task build

FROM debian:bookworm-slim
# curl: the pod's heartbeat sidecar pushes to Uptime Kuma. coreutils (stat, date, sha256sum) is already in the base.
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/riftpipe /usr/local/bin/riftpipe
COPY deploy/riftboard-layout.sh /usr/local/bin/riftboard-layout
RUN chmod 0755 /usr/local/bin/riftboard-layout
COPY --from=build /src/projects/kanban/dist /srv/riftboard/web
ARG RIFTPIPE_COMMIT=unknown
LABEL org.opencontainers.image.revision=$RIFTPIPE_COMMIT
# Served as /version.txt, so `curl https://riftboard.rat-catfish.ts.net/version.txt` shows what is deployed.
RUN echo "$RIFTPIPE_COMMIT" > /srv/riftboard/web/version.txt
# Smoke test: the binary runs on this libc.
RUN riftpipe device-id /tmp/smoke >/dev/null && rm -r /tmp/smoke
RUN RIFTPIPE_CONFIG_DIR=/tmp/c RIFTPIPE_BOARDS_DIR=/tmp/b RIFTPIPE_KEYSTORE=file riftpipe boards host smoke && RIFTPIPE_CONFIG_DIR=/tmp/c riftpipe boards list | grep -q smoke && rm -r /tmp/c /tmp/b
USER 1000:1000
CMD ["riftpipe"]
