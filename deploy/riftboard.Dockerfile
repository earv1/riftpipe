# syntax=docker/dockerfile:1
# riftboard — the riftpipe kanban board as the homeserver (hal) runs it; the chart is the homeserver
# repo's kubernetes/yaml/apps/src/misc/riftboard.ts. One image, four uses:
#   riftpipe boards run                          the always-on board host (container `peer`, env
#                                                RIFTPIPE_CONFIG_DIR=/data/config RIFTPIPE_BOARDS_DIR=/data/boards RIFTPIPE_KEYSTORE=file
#                                                RIFTPIPE_PORTMAPPER=off — a pod has no UPnP/PCP gateway to probe; the
#                                                chart sets the env, see maintainer/notes/ticket-peer-idle.md step 3)
#   riftboard-layout /data riftpipe              init container: moves a one-tree volume to a folder per board
#   /srv/riftboard/web                           the built kanban bundle (plus a join-only config.json), copied out by an
#                                                init container
#   riftpipe requests|approve|members|access <board>   admin commands, via kubectl exec into `peer`
# Build + push + deploy: deploy/fastloop.sh (docs/ci.md). The build context is the tar deploy/ci/gate.sh --artifacts
# streams out of a passing gate — riftpipe (release), riftboard-layout.sh, web/ (the kanban bundle) — so the image holds
# exactly what the gate tested, with no compile here (and no cache mount that could ship an old binary).
FROM debian:bookworm-slim
# curl: the pod's heartbeat sidecar pushes to Uptime Kuma. coreutils (stat, date, sha256sum) is already in the base.
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
COPY riftpipe /usr/local/bin/riftpipe
COPY riftboard-layout.sh /usr/local/bin/riftboard-layout
RUN chmod 0755 /usr/local/bin/riftpipe /usr/local/bin/riftboard-layout
COPY web /srv/riftboard/web
# hal's site is join-only (tk_f088ac4d; projects/kanban/README.md → Join-only sites): no New board, no first-board
# form; board links and the boards already on a device still open. The gate's bundle and local builds have no config.json.
RUN echo '{"newBoards": false}' > /srv/riftboard/web/config.json
# Smoke test: the binary runs on this libc.
RUN riftpipe device-id /tmp/smoke >/dev/null && rm -r /tmp/smoke
RUN RIFTPIPE_CONFIG_DIR=/tmp/c RIFTPIPE_BOARDS_DIR=/tmp/b RIFTPIPE_KEYSTORE=file riftpipe boards host smoke && RIFTPIPE_CONFIG_DIR=/tmp/c riftpipe boards list | grep -q smoke && rm -r /tmp/c /tmp/b
ARG RIFTPIPE_COMMIT=unknown
LABEL org.opencontainers.image.revision=$RIFTPIPE_COMMIT
# Served as /version.txt, so `curl https://riftboard.rat-catfish.ts.net/version.txt` shows what is deployed.
RUN echo "$RIFTPIPE_COMMIT" > /srv/riftboard/web/version.txt
USER 1000:1000
CMD ["riftpipe"]
