# Fly.io Scale-to-Zero Deploy (`riftpipe server`)

Thin template for running the portable `ghcr.io/earv1/riftpipe-server` image on
Fly.io Machines with `auto_stop_machines = "stop"`, `auto_start_machines = true`,
and `min_machines_running = 0`.

> **Note:** This directory is for `riftpipe server` (the on-demand board
> server). The legacy `deploy/fly.toml` at the root of `deploy/` is for the
> `riftpipe signal` WebSocket signaling server and is intentionally untouched.

## Prerequisites

1. [Fly CLI (`flyctl`)](https://fly.io/docs/flyctl/install/) authenticated to
   your account.
2. **S3-compatible object storage** — e.g. Fly Tigris (`fly storage create`),
   Cloudflare R2, or AWS S3 — with bucket policy:
   - `heads/*` — **public read-only** (`s3:GetObject` only; no bucket listing)
     so devices check the 161-byte encrypted head object directly without
     waking the Fly Machine.
   - `server/*`, `meta/*`, `bundles/*` — **strictly private**.

## 1. Create App & Set Secrets

Never put tokens or keys in `fly.server.toml`. Set them via `fly secrets set`:

```sh
APP="riftpipe-server-CHANGEME"

fly apps create "${APP}"

fly secrets set --app "${APP}" \
  SERVER_STORAGE_KEY="$(openssl rand -hex 32)" \
  ADMIN_TOKEN="$(openssl rand -hex 32)" \
  S3_ACCESS_KEY_ID="YOUR_S3_ACCESS_KEY_ID" \
  S3_SECRET_ACCESS_KEY="YOUR_S3_SECRET_ACCESS_KEY"
```

Optional secrets you can set with `fly secrets set`:
- `SERVER_DEPOSIT_TOKEN` — dedicated bearer token (≥ 32 bytes) for offline
  pickup deposits (falls back to `ADMIN_TOKEN` when unset).
- `SERVER_STORAGE_KEY_PREV` — previous storage key during key rotation.
- `ADMIN_CORS_ORIGINS` — comma-separated origins allowed to call `/admin/*`.

## 2. Configure & Deploy (Single Machine)

Edit `deploy/fly/fly.server.toml` to update `app`, `HEAD_BASE_URL`,
`S3_ENDPOINT`, `S3_BUCKET`, and pin `ghcr.io/earv1/riftpipe-server:latest` to a
versioned release tag (e.g. `:v0.1.23`). Then deploy without standby HA clones:

```sh
fly deploy --config deploy/fly/fly.server.toml --ha=false
fly scale count 1 --app "${APP}" --yes
```

Your `WAKE_URL` is `https://<app>.fly.dev`.

## 3. Budget / Spend Guard

1. **Single-machine compute cap:**
   - `fly deploy --ha=false` + `fly scale count 1` caps the app to a single
     `shared-cpu-1x` (`256mb`) Machine (no standby replica).
   - `auto_stop_machines = "stop"` and `min_machines_running = 0` stop the
     Machine when idle so you only pay for active wake seconds (plus minimal
     rootfs/volume storage).
   - `WAKE_CAP_SECS=60` and `kill_timeout = "90s"` bound each wake session and
     give `SIGTERM` enough time to flush cleanly before stopping.
   - Even at 100% continuous utilization, one `shared-cpu-1x` 256 MiB Machine
     costs only a few dollars per month.
2. **Fly.io billing alert / spend guard:**
   - In the Fly.io dashboard (**Organization → Billing → Notifications / Spend
     Limits**), configure a monthly spend notification (e.g. `$5/mo`).

## Streaming & Security Notes

- **Streaming:** Fly Proxy forwards held-open `POST /wake` NDJSON responses
  (`Content-Type: application/x-ndjson`, `X-Accel-Buffering: no`) without
  buffering.
- **Health checks:** `[[http_service.checks]]` probes `GET /healthz` on port
  `8080` while the Machine is running; stopped Machines are not woken by health
  checks.
- **Non-root:** The upstream image runs as UID/GID `10001:10001` with
  `RIFTPIPE_PORTMAPPER=off`.
