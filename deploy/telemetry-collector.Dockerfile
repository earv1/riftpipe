FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --locked --release -p riftpipe-cli --bin riftpipe --features telemetry-postgres

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 1000 riftpipe \
    && useradd --uid 1000 --gid 1000 --home-dir /data --shell /usr/sbin/nologin riftpipe \
    && mkdir -p /data /data/config \
    && chown -R 1000:1000 /data

COPY --from=build /src/target/release/riftpipe /usr/local/bin/riftpipe

USER 1000:1000
WORKDIR /data
ENV RIFTPIPE_CONFIG_DIR=/data/config \
    RIFTPIPE_KEYSTORE=file \
    RUST_LOG=info

EXPOSE 8080
VOLUME ["/data"]

ENTRYPOINT ["/usr/local/bin/riftpipe"]
CMD ["telemetry", "collector", "run", "/data/collector", "--auto-init", "--postgres", "--health-port", "8080"]
