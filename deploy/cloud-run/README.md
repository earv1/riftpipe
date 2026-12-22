# Google Cloud Run Scale-to-Zero Deploy (`riftpipe server`)

Thin template for running the portable `ghcr.io/earv1/riftpipe-server` image on
Google Cloud Run with `minScale: 0`, `maxScale: 1`, request-based CPU billing,
and HTTP/1.1 streaming for held-open `POST /wake` sessions.

## Prerequisites

1. A GCP project with **Cloud Run API** and **Secret Manager API** enabled.
2. **S3-compatible object storage** — either:
   - **GCS XML/HMAC interop** (`S3_ENDPOINT=https://storage.googleapis.com`,
     `S3_PATH_STYLE=true`) with a dedicated bucket and HMAC key pair, or
   - **Cloudflare R2 / AWS S3** (`S3_PATH_STYLE=false`).
3. Bucket access policy:
   - `heads/*` — **public read-only** (`storage.objects.get` / `s3:GetObject`
     only; no bucket listing). Devices check the 161-byte encrypted head object
     directly without waking Cloud Run.
   - `server/*`, `meta/*`, `bundles/*` — **strictly private** (accessible only
     to the server's S3/HMAC credentials).

## 1. Create Secrets in Secret Manager

Never commit or inline secrets in `service.yaml`. Store them in Secret Manager:

```sh
PROJECT_ID="your-gcp-project"
SA_EMAIL="riftpipe-server@${PROJECT_ID}.iam.gserviceaccount.com"

gcloud iam service-accounts create riftpipe-server \
  --project="${PROJECT_ID}" \
  --display-name="riftpipe board server"

printf '%s' "$(openssl rand -hex 32)" | gcloud secrets create riftpipe-server-storage-key --project="${PROJECT_ID}" --data-file=-
printf '%s' "$(openssl rand -hex 32)" | gcloud secrets create riftpipe-admin-token --project="${PROJECT_ID}" --data-file=-
printf '%s' "YOUR_HMAC_OR_S3_ACCESS_KEY_ID" | gcloud secrets create riftpipe-s3-access-key-id --project="${PROJECT_ID}" --data-file=-
printf '%s' "YOUR_HMAC_OR_S3_SECRET_ACCESS_KEY" | gcloud secrets create riftpipe-s3-secret-access-key --project="${PROJECT_ID}" --data-file=-

for secret in \
  riftpipe-server-storage-key \
  riftpipe-admin-token \
  riftpipe-s3-access-key-id \
  riftpipe-s3-secret-access-key; do
  gcloud secrets add-iam-policy-binding "${secret}" \
    --project="${PROJECT_ID}" \
    --member="serviceAccount:${SA_EMAIL}" \
    --role="roles/secretmanager.secretAccessor"
done
```

Optional secrets you can add in `service.yaml` using the same `secretKeyRef`
pattern:
- `SERVER_DEPOSIT_TOKEN` — dedicated bearer token (≥ 32 bytes) for offline
  pickup deposits (falls back to `ADMIN_TOKEN` when unset).
- `SERVER_STORAGE_KEY_PREV` — previous storage key during key rotation.
- `ADMIN_CORS_ORIGINS` — comma-separated origins allowed to call `/admin/*`.

## 2. Configure & Deploy

Edit `deploy/cloud-run/service.yaml` to replace `PROJECT_ID`, `YOUR_BUCKET`,
and pin `ghcr.io/earv1/riftpipe-server:latest` to a release tag (e.g.
`:v0.1.23`), then deploy:

```sh
REGION="us-central1"

gcloud run services replace deploy/cloud-run/service.yaml \
  --project="${PROJECT_ID}" \
  --region="${REGION}"

# Allow public HTTPS reachability; riftpipe server enforces its own Ed25519 /
# BLAKE3 wake auth on /wake and Bearer ADMIN_TOKEN auth on /admin/*.
gcloud run services add-iam-policy-binding riftpipe-server \
  --project="${PROJECT_ID}" \
  --region="${REGION}" \
  --member="allUsers" \
  --role="roles/run.invoker"

gcloud run services describe riftpipe-server \
  --project="${PROJECT_ID}" \
  --region="${REGION}" \
  --format='value(status.url)'
```

Note: Cloud Run injects `PORT=8080` automatically (do not set `PORT` as a manual
env var in `service.yaml`).

## 3. Budget Guard

This template enforces a two-layer budget guard:

1. **Hard compute cap (in `service.yaml`):**
   - `autoscaling.knative.dev/minScale: "0"` (scales to zero when idle)
   - `autoscaling.knative.dev/maxScale: "1"` (hard cap of 1 instance — zero
     horizontal scaling under traffic spikes)
   - `run.googleapis.com/cpu-throttling: "true"` (billed only during active
     requests)
   - `containerConcurrency: 16` + `timeoutSeconds: 90` + `WAKE_CAP_SECS=60`
   - Invalid `/wake` requests are rejected with `401` in <1 ms before touching
     object storage or iroh.

2. **Cloud Billing budget alert (recommended):**

```sh
BILLING_ACCOUNT="$(gcloud billing projects describe "${PROJECT_ID}" --format='value(billingAccountName)' | cut -d/ -f2)"

gcloud billing budgets create \
  --billing-account="${BILLING_ACCOUNT}" \
  --display-name="riftpipe-server-monthly-guard" \
  --filter-projects="projects/${PROJECT_ID}" \
  --budget-amount="5USD" \
  --threshold-rule=percent=0.5 \
  --threshold-rule=percent=0.9 \
  --threshold-rule=percent=1.0
```

## Streaming & Security Notes

- **Streaming:** `POST /wake` holds the HTTP response open with
  `Content-Type: application/x-ndjson` and `X-Accel-Buffering: no`. Cloud Run
  supports response streaming over `http1` (configured in `ports[0].name: http1`)
  for up to `timeoutSeconds` (`90s`, aligned with `WAKE_CAP_SECS=60`).
- **Non-root:** The upstream image runs as UID/GID `10001:10001` with
  `RIFTPIPE_PORTMAPPER=off` (relay-only outbound TCP 443).
- **Health checks:** `/healthz` is used only for Cloud Run `startupProbe` /
  `livenessProbe` while an instance is starting or active; it does not wake a
  scaled-to-zero service.
