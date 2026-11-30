#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "$0")" && pwd)"
config="${script_dir}/.env"
[ -f "$config" ] || {
  echo "Copy sample.env to .env and fill in its values first." >&2
  exit 2
}

set -a
# shellcheck source=/dev/null
source "$config"
set +a

: "${AWS_REGION:?set AWS_REGION in .env}"
: "${ECR_REPOSITORY:?set ECR_REPOSITORY in .env}"
: "${STASH_VERSION:?set STASH_VERSION in .env}"
: "${STRANDS_VERSION:?set STRANDS_VERSION in .env}"
: "${STASH_STRANDS_VERSION:?set STASH_STRANDS_VERSION in .env}"
: "${AGENTCORE_VERSION:?set AGENTCORE_VERSION in .env}"

account_id="$(aws sts get-caller-identity --query Account --output text)"
registry="${account_id}.dkr.ecr.${AWS_REGION}.amazonaws.com"
image_uri="${registry}/${ECR_REPOSITORY}:latest"
metadata="$(mktemp)"
docker_config="$(mktemp -d)"
trap 'rm -f "$metadata"; rm -rf "$docker_config"' EXIT

aws ecr describe-repositories \
  --region "$AWS_REGION" \
  --repository-names "$ECR_REPOSITORY" >/dev/null 2>&1 \
  || aws ecr create-repository \
    --region "$AWS_REGION" \
    --repository-name "$ECR_REPOSITORY" >/dev/null

aws ecr get-login-password --region "$AWS_REGION" \
  | docker --config "$docker_config" login \
    --username AWS \
    --password-stdin "$registry"

docker --config "$docker_config" buildx build \
  --platform linux/arm64 \
  --build-arg "STASH_VERSION=${STASH_VERSION}" \
  --build-arg "STRANDS_VERSION=${STRANDS_VERSION}" \
  --build-arg "STASH_STRANDS_VERSION=${STASH_STRANDS_VERSION}" \
  --build-arg "AGENTCORE_VERSION=${AGENTCORE_VERSION}" \
  --tag "$image_uri" \
  --metadata-file "$metadata" \
  --push \
  "$script_dir"

digest="$(python3 -c '
import json
import sys
metadata = json.load(open(sys.argv[1]))
print(metadata["containerimage.digest"])
' "$metadata")"
immutable_uri="${registry}/${ECR_REPOSITORY}@${digest}"
printf '%s\n' "$immutable_uri" > "${script_dir}/.image-uri"
echo "Published $immutable_uri"
