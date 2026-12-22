#!/usr/bin/env bash
set -euo pipefail

# Build `deploy/lambda/Dockerfile.lambda` (layering AWS Lambda Web Adapter onto
# `ghcr.io/earv1/riftpipe-server`) and push it to Amazon ECR.
#
# AWS Lambda requires container images to live in Amazon ECR in the same region
# as the function. No account IDs or secrets are hardcoded here; credentials
# come from the active AWS CLI profile/environment.
#
# Environment overrides:
#   AWS_REGION      Target AWS region (default: active aws cli region or us-east-1)
#   ECR_REPO        ECR repository name (default: riftpipe-server)
#   IMAGE_TAG       Tag to pull from GHCR and push to ECR (default: latest; pin e.g. v0.1.23)
#   RIFTPIPE_IMAGE  Upstream image (default: ghcr.io/earv1/riftpipe-server:${IMAGE_TAG})
#   LWA_IMAGE       Lambda Web Adapter image (default: public.ecr.aws/awsguru/aws-lambda-adapter:0.9.1)
#   TARGET_ARCH     Target CPU architecture: arm64 or amd64 (default: arm64)

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

AWS_REGION="${AWS_REGION:-$(aws configure get region 2>/dev/null || echo us-east-1)}"
ECR_REPO="${ECR_REPO:-riftpipe-server}"
IMAGE_TAG="${IMAGE_TAG:-latest}"
RIFTPIPE_IMAGE="${RIFTPIPE_IMAGE:-ghcr.io/earv1/riftpipe-server:${IMAGE_TAG}}"
LWA_IMAGE="${LWA_IMAGE:-public.ecr.aws/awsguru/aws-lambda-adapter:0.9.1}"
TARGET_ARCH="${TARGET_ARCH:-arm64}"

case "${TARGET_ARCH}" in
  arm64|amd64) ;;
  *)
    echo "error: TARGET_ARCH must be 'arm64' or 'amd64' (got '${TARGET_ARCH}')" >&2
    exit 1
    ;;
esac

AWS_ACCOUNT_ID="${AWS_ACCOUNT_ID:-$(aws sts get-caller-identity --query Account --output text)}"
ECR_REGISTRY="${AWS_ACCOUNT_ID}.dkr.ecr.${AWS_REGION}.amazonaws.com"
ECR_URI="${ECR_REGISTRY}/${ECR_REPO}:${IMAGE_TAG}"

echo "==> Ensuring ECR repository '${ECR_REPO}' exists in ${AWS_REGION}"
if ! aws ecr describe-repositories \
  --region "${AWS_REGION}" \
  --repository-names "${ECR_REPO}" >/dev/null 2>&1; then
  aws ecr create-repository \
    --region "${AWS_REGION}" \
    --repository-name "${ECR_REPO}" \
    --image-scanning-configuration scanOnPush=true >/dev/null
fi

echo "==> Logging in to ${ECR_REGISTRY}"
aws ecr get-login-password --region "${AWS_REGION}" \
  | docker login --username AWS --password-stdin "${ECR_REGISTRY}"

echo "==> Building ${ECR_URI} (linux/${TARGET_ARCH}) from ${RIFTPIPE_IMAGE}"
# --provenance=false --sbom=false is required so Docker emits a single-arch
# manifest that AWS Lambda accepts (Lambda rejects OCI attestation indexes).
docker buildx build \
  --platform "linux/${TARGET_ARCH}" \
  --provenance=false \
  --sbom=false \
  --build-arg "RIFTPIPE_IMAGE=${RIFTPIPE_IMAGE}" \
  --build-arg "LWA_IMAGE=${LWA_IMAGE}" \
  -f "${SCRIPT_DIR}/Dockerfile.lambda" \
  -t "${ECR_URI}" \
  --push \
  "${SCRIPT_DIR}"

echo "==> Pushed Lambda image:"
echo "${ECR_URI}"
