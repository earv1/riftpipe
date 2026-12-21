# syntax=docker/dockerfile:1

# Multi-arch slim OCI image for `riftpipe server` (linux/amd64, linux/arm64).
#
# CI (`release.yml`) extracts the Linux release binaries into
# `dist/riftpipe-<triple>/riftpipe` and builds with the default `BIN_STAGE=prebuilt`.
# For local builds straight from source without prebuilt `dist/` artifacts:
#   docker build -f deploy/server.Dockerfile --build-arg BIN_STAGE=builder .

ARG BIN_STAGE=prebuilt

FROM scratch AS bin-amd64
COPY dist/riftpipe-x86_64-unknown-linux-gnu/riftpipe /riftpipe

FROM scratch AS bin-arm64
COPY dist/riftpipe-aarch64-unknown-linux-gnu/riftpipe /riftpipe

FROM bin-${TARGETARCH} AS prebuilt

FROM rust:1-bookworm AS builder
WORKDIR /src
COPY . .
RUN cargo build --release --locked --bin riftpipe \
    && cp target/release/riftpipe /riftpipe

FROM ${BIN_STAGE} AS bin

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 riftpipe \
    && useradd --uid 10001 --gid 10001 --home-dir /nonexistent --no-create-home --shell /usr/sbin/nologin riftpipe

COPY --from=bin --chmod=0755 /riftpipe /usr/local/bin/riftpipe

ENV RIFTPIPE_PORTMAPPER=off \
    PORT=8080

EXPOSE 8080
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/riftpipe"]
CMD ["server"]
