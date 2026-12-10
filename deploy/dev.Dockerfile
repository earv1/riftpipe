# syntax=docker/dockerfile:1
# riftpipe-dev — the build/test toolbox on hal. deploy/hal-check.sh runs commands in it; deploy/ci/gate.sh (the gate)
# and deploy/ci/periodic.sh (the periodic tier, also the riftpipe-ci CronJob's image) run in it (docs/ci.md).
# hal-check.sh tags it riftpipe-dev:<first 12 hex of sha256(this file)> and builds that tag when hal lacks it, so an
# edit here makes a new image instead of replacing the one other checkouts are using.
# The CronJob pulls it from the registry: deploy/ci/push-dev-image.sh.
FROM denoland/deno:bin-2.9.7 AS deno
FROM node:22-bookworm-slim AS node

FROM rust:1-bookworm
# chromium + chromium-driver: web/test-headless.sh. coturn, lsof, python3, jq, openssl, procps: the e2e run-*.sh scripts.
RUN apt-get update && apt-get install -y --no-install-recommends clang llvm rsync \
      chromium chromium-driver coturn lsof python3 jq openssl procps \
    && rm -rf /var/lib/apt/lists/*
RUN rustup target add wasm32-unknown-unknown && rustup component add clippy rustfmt
RUN curl -fsSL https://github.com/rustwasm/wasm-pack/releases/download/v0.15.0/wasm-pack-v0.15.0-x86_64-unknown-linux-musl.tar.gz \
    | tar -xz --strip-components=1 -C /usr/local/bin wasm-pack-v0.15.0-x86_64-unknown-linux-musl/wasm-pack
# cargo-nextest: the gate and the periodic tier (.config/nextest.toml).
RUN curl -fsSL https://get.nexte.st/0.9.152/linux | tar -xz -C /usr/local/cargo/bin
# iroh-relay (n0's relay server) at Cargo.lock's iroh version, bump the two together: deploy/ci/hermetic-net.sh runs
# `iroh-relay --dev` as the gate's local relay (docs/ci.md → Hermetic network).
RUN cargo install iroh-relay --version 1.5.0 --features server --locked --root /usr/local \
    && rm -rf /usr/local/cargo/registry /usr/local/cargo/git
# wasm-opt from binaryen version_117 — the version wasm-pack 0.15 downloads; deploy/ci/wasm-opt-cached.sh runs it.
RUN curl -fsSL https://github.com/WebAssembly/binaryen/releases/download/version_117/binaryen-version_117-x86_64-linux.tar.gz \
    | tar -xz -C /opt && ln -s /opt/binaryen-version_117/bin/wasm-opt /usr/local/bin/wasm-opt
COPY --from=deno /deno /usr/local/bin/deno
# Node 22 + npm for the Playwright e2e (projects/kanban/e2e).
COPY --from=node /usr/local/bin/node /usr/local/bin/node
COPY --from=node /usr/local/lib/node_modules/npm /usr/local/lib/node_modules/npm
RUN ln -s ../lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm \
    && ln -s ../lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx
# Playwright's Chromium at the e2e lockfile's version (projects/kanban/e2e/package-lock.json: playwright 1.65.1) and its
# system libraries, in a shared dir so uid 1000 finds it. Bump both together.
ENV PLAYWRIGHT_BROWSERS_PATH=/ms-playwright
RUN npx -y playwright@1.65.1 install --with-deps chromium && chmod -R a+rX /ms-playwright
ENV CC_wasm32_unknown_unknown=clang AR_wasm32_unknown_unknown=llvm-ar \
    CHROMEDRIVER=/usr/bin/chromedriver DENO_DIR=/cache/deno WASM_OPT_CACHE=/cache/wasm-opt
# Run as uid 1000, not root: some tests make a file unremovable with chmod and expect the remove to
# fail, which root ignores. Named volumes take the ownership of these dirs on first mount.
RUN useradd -m -u 1000 dev && mkdir -p /src/target /src/web/target /src/projects/kanban/wasm/target \
      /cache/deno /cache/wasm-opt /cache/target-release /home/dev/.cache/.wasm-pack /usr/local/cargo/registry \
    && chown -R dev /src /cache /usr/local/cargo /home/dev/.cache
USER dev
WORKDIR /src
