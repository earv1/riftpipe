# syntax=docker/dockerfile:1
# riftpipe-dev — a build/test toolbox that runs on hal, so the laptop stays idle.
# Same toolchain as deploy/riftboard.Dockerfile's build stage, plus chromium + chromedriver for
# web/test-headless.sh. Used by deploy/hal-check.sh; build it with
#   docker --context hal build -f deploy/dev.Dockerfile -t riftpipe-dev deploy
FROM denoland/deno:bin-2.9.7 AS deno

FROM rust:1-bookworm
RUN apt-get update && apt-get install -y --no-install-recommends clang llvm rsync \
      chromium chromium-driver \
    && rm -rf /var/lib/apt/lists/*
RUN rustup target add wasm32-unknown-unknown && rustup component add clippy rustfmt
RUN curl -fsSL https://github.com/rustwasm/wasm-pack/releases/download/v0.15.0/wasm-pack-v0.15.0-x86_64-unknown-linux-musl.tar.gz \
    | tar -xz --strip-components=1 -C /usr/local/bin wasm-pack-v0.15.0-x86_64-unknown-linux-musl/wasm-pack
COPY --from=deno /deno /usr/local/bin/deno
ENV CC_wasm32_unknown_unknown=clang AR_wasm32_unknown_unknown=llvm-ar \
    CHROMEDRIVER=/usr/bin/chromedriver DENO_DIR=/cache/deno
# Run as uid 1000, not root: some tests make a file unremovable with chmod and expect the remove to
# fail, which root ignores. Named volumes take the ownership of these dirs on first mount.
RUN useradd -m -u 1000 dev && mkdir -p /src/target /src/web/target /src/projects/kanban/wasm/target \
      /cache/deno /usr/local/cargo/registry && chown -R dev /src /cache /usr/local/cargo
USER dev
WORKDIR /src
