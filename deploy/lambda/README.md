# AWS Lambda Scale-to-Zero Deploy (`riftpipe server`)

Thin template for running the portable `ghcr.io/earv1/riftpipe-server` image on
AWS Lambda using [AWS Lambda Web Adapter](https://github.com/awslabs/aws-lambda-web-adapter)
(`RESPONSE_STREAM` Function URL), an ECR mirror script, a SAM/CloudFormation
template, and an AWS Budgets guard.

Zero Lambda-specific code exists in `riftpipe` itself: `Dockerfile.lambda`
layers `/opt/extensions/lambda-adapter` onto the upstream OCI image and bridges
Lambda's streaming Function URL to `riftpipe server` on `PORT=8080`.

## Prerequisites

1. AWS CLI (`aws`), Docker with `buildx`, and AWS SAM CLI (`sam`).
2. An S3 bucket (or Cloudflare R2 bucket) with:
   - `heads/*` — **public read-only** (`s3:GetObject` only; no bucket listing)
     so devices check the 161-byte encrypted head object without waking Lambda.
   - `server/*`, `meta/*`, `bundles/*` — **strictly private**.
3. Dedicated least-privilege S3 credentials (`S3_ACCESS_KEY_ID` /
   `S3_SECRET_ACCESS_KEY`) scoped to that bucket.
   > **Note:** `riftpipe server` signs S3 requests with pure-Rust SigV4 using
   > static `S3_ACCESS_KEY_ID` / `S3_SECRET_ACCESS_KEY` (it does not use
   > temporary `AWS_SESSION_TOKEN` credentials from the Lambda execution role).
   > Store a dedicated bucket-scoped IAM user key or R2 API token in Secrets
   > Manager.

## 1. Mirror & Layer the Image into Amazon ECR

AWS Lambda only pulls container images from Amazon ECR in the same region:

```sh
export AWS_REGION="us-east-1"
export IMAGE_TAG="v0.1.23"        # pin a release tag in production
export TARGET_ARCH="arm64"        # matches template.yaml default (Graviton2)

IMAGE_URI="$(./deploy/lambda/mirror-to-ecr.sh | tail -n1)"
```

`mirror-to-ecr.sh` builds `deploy/lambda/Dockerfile.lambda` with
`--provenance=false --sbom=false` so Docker produces a single-arch image
manifest accepted by AWS Lambda.

## 2. Create Secrets in AWS Secrets Manager

Never hardcode tokens or keys in `template.yaml`:

```sh
STORAGE_KEY_ARN="$(aws secretsmanager create-secret --name riftpipe/server-storage-key --secret-string "$(openssl rand -hex 32)" --query ARN --output text)"
ADMIN_TOKEN_ARN="$(aws secretsmanager create-secret --name riftpipe/admin-token --secret-string "$(openssl rand -hex 32)" --query ARN --output text)"
S3_KEY_ARN="$(aws secretsmanager create-secret --name riftpipe/s3-access-key-id --secret-string "YOUR_S3_ACCESS_KEY_ID" --query ARN --output text)"
S3_SECRET_ARN="$(aws secretsmanager create-secret --name riftpipe/s3-secret-access-key --secret-string "YOUR_S3_SECRET_ACCESS_KEY" --query ARN --output text)"
```

Optional environment variables you can add to `template.yaml` via the same
Secrets Manager pattern: `SERVER_DEPOSIT_TOKEN`, `SERVER_STORAGE_KEY_PREV`,
`HEAD_S3_BUCKET`, `ADMIN_CORS_ORIGINS`.

## 3. Deploy with SAM

```sh
sam deploy \
  --template-file deploy/lambda/template.yaml \
  --stack-name riftpipe-server \
  --capabilities CAPABILITY_IAM \
  --parameter-overrides \
    ImageUri="${IMAGE_URI}" \
    Architecture="arm64" \
    S3BucketName="your-riftpipe-bucket" \
    ServerStorageKeySecretArn="${STORAGE_KEY_ARN}" \
    AdminTokenSecretArn="${ADMIN_TOKEN_ARN}" \
    S3AccessKeyIdSecretArn="${S3_KEY_ARN}" \
    S3SecretAccessKeySecretArn="${S3_SECRET_ARN}" \
    MonthlyBudgetUsd="5" \
    BudgetAlertEmail="alerts@example.com"
```

The `WakeUrl` stack output is your `WAKE_URL` (`https://<id>.lambda-url.<region>.on.aws/`).
For Cloudflare R2 or another S3-compatible store, also pass `S3Endpoint="https://<account>.r2.cloudflarestorage.com"` and `S3Region="auto"` (plus `HeadBaseUrl` for your public R2/CDN heads URL).

## 4. Budget Guard

This template enforces a two-layer budget guard:

1. **Hard concurrency & timeout cap (in `template.yaml`):**
   - `ReservedConcurrentExecutions: 1` hard-caps the function to a single
     concurrent execution — zero horizontal scaling even under sustained floods.
   - `Timeout: 90` (aligned with `WAKE_CAP_SECS=60`).
   - Invalid `/wake` requests return `401` in <1 ms before touching S3 or iroh.
2. **AWS Budgets alert (`AWS::Budgets::Budget`):**
   - Setting `BudgetAlertEmail` creates a monthly cost budget (default `$5/mo`)
     with email alerts at 80% actual and 100% forecasted spend.

## Streaming & Security Notes

- **Streaming:** `AWS_LWA_INVOKE_MODE=RESPONSE_STREAM` plus Function URL
  `InvokeMode: RESPONSE_STREAM` streams held-open `POST /wake` NDJSON responses
  (`Content-Type: application/x-ndjson`, `X-Accel-Buffering: no`) back to the
  client while keeping CPU allocated for the sync session.
- **Readiness:** `AWS_LWA_READINESS_CHECK_PATH=/healthz` waits until
  `riftpipe server` binds `PORT=8080` before forwarding the invoking request.
- **Non-root:** `Dockerfile.lambda` preserves the base image's `USER 10001:10001`
  and `RIFTPIPE_PORTMAPPER=off`.
