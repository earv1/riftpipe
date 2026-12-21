# Kubernetes Scale-to-Zero Deploy (`riftpipe server`)

Generic Kustomize package for deploying `riftpipe server` on Kubernetes with
[KEDA](https://keda.sh/) and the [KEDA HTTP Add-on](https://github.com/kedacore/http-add-on)
(`http.keda.sh/v1alpha1` `HTTPScaledObject`).

The image is pulled from GHCR (`ghcr.io/earv1/riftpipe-server`); no home-cluster
or in-cluster builds are required.

## Prerequisites

1. **KEDA + KEDA HTTP Add-on** installed in your cluster (with
   `keda-add-ons-http-interceptor-proxy` reachable on port `8080`, and
   interceptor `responseHeaderTimeout >= 20s`).
2. **S3-compatible object storage** (MinIO, R2, S3, GCS XML/HMAC) with a single
   bucket (default `riftpipe`) and an explicit bucket policy:
   - `heads/*` — **public read-only** (`s3:GetObject` only; no bucket listing).
   - `server/*`, `meta/*`, `bundles/*` — **strictly private** (accessible only
     to the server's S3 credentials).
3. A Kubernetes `Secret` named `riftpipe-server-secret` in the target namespace:

```sh
kubectl create secret generic riftpipe-server-secret \
  --from-literal=SERVER_STORAGE_KEY="$(openssl rand -hex 32)" \
  --from-literal=ADMIN_TOKEN="$(openssl rand -hex 32)" \
  --from-literal=S3_ENDPOINT="http://minio:9000" \
  --from-literal=S3_BUCKET="riftpipe" \
  --from-literal=S3_REGION="us-east-1" \
  --from-literal=S3_ACCESS_KEY_ID="riftpipe" \
  --from-literal=S3_SECRET_ACCESS_KEY="$(openssl rand -hex 24)"
```

> **Alternative: PVC (`DATA_DIR`)** — for a single-node cluster without S3,
> mount a `ReadWriteOnce` PVC and set `DATA_DIR=/data` instead of `S3_*`, and
> serve `/data/heads/*` via a static sidecar/nginx bypassing KEDA.

## Usage

Create an overlay `kustomization.yaml` referencing this directory, pinning a
release tag (e.g. `v0.1.23`), and patching the hostnames in `deployment.yaml`,
`httpscaledobject.yaml`, and `ingress.yaml`:

```yaml
apiVersion: kustomize.config.k8s.io/v1beta1
kind: Kustomization
namespace: riftpipe-server
resources:
  - https://github.com/earv1/riftpipe//deploy/k8s?ref=v0.1.23
images:
  - name: ghcr.io/earv1/riftpipe-server
    newTag: "v0.1.23"
```

To run **always-on** without KEDA, omit `httpscaledobject.yaml`, point the
Ingress directly at `Service/riftpipe-server:8080`, set `replicas: 1`, and pass
`args: ["server", "--always-on"]`.

## Security & Cost Invariants

- **Max-1-pod cost bound:** `HTTPScaledObject` sets `replicas: { min: 0, max: 1 }`
  and the container limits are `250m` CPU / `256 MiB` RAM. Even under sustained
  unauthenticated traffic below the ingress rate limit (`10 req/min`, burst `5`),
  compute is hard-capped to one small pod with zero horizontal scaling and zero
  storage/iroh amplification on `401`.
- **Kubelet-only `/healthz`:** `/healthz` is intentionally excluded from both
  `HTTPScaledObject.spec.pathPrefixes` and public `Ingress` rules so probes or
  internet scanners cannot keep the pod awake.
- **Public head checks bypass KEDA:** `/heads/*` routes directly to object
  storage (`GET`/`HEAD` only, `Access-Control-Allow-Origin: *`,
  `Cache-Control: no-store`). Devices compare the 161-byte two-layer encrypted
  head object without waking the pod.
- **Graceful flush on scale-down:** `terminationGracePeriodSeconds: 90` exceeds
  the `60 s` wake cap so an active wake flushes bundle → meta → head cleanly on
  `SIGTERM`.
- **Storage-rollback trust boundary:** Per-board rollback protection checks
  `bundle_gen >= meta.min_bundle_gen`, catching torn/partial writes or stale
  bundle swaps. A compromised storage backend that atomically rolls back **all**
  objects (`meta/*`, `bundles/*`, and `heads/*`) together to an older consistent
  snapshot is outside the storage-only threat model and is mitigated by object
  versioning/immutability at the storage layer and online peers' monotonic
  `TrustLog` / CRDT state.

## Smoke Verification

After deploying, run [`smoke.sh`](./smoke.sh) to verify external `/healthz`
rejection, `0 -> 1` cold wake + sync, public 161-byte head object headers, and
scale-down back to `0`:

```sh
WAKE_URL="https://riftpipe-server.example.com" \
HEAD_BASE_URL="https://riftpipe-server.example.com/heads" \
ADMIN_TOKEN="..." \
RIFTPIPE_BIN="riftpipe" \
KUBECTL_NS="riftpipe-server" \
  ./deploy/k8s/smoke.sh
```
