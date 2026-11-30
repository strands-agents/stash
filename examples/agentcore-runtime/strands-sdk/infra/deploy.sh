#!/usr/bin/env bash
set -euo pipefail

region="${1:-${AWS_REGION:-}}"
[ -n "$region" ] || {
  echo "Pass a Region or set AWS_REGION." >&2
  exit 2
}

script_dir="$(cd "$(dirname "$0")" && pwd)"
sample_dir="$(dirname "$script_dir")"
account_id="$(aws sts get-caller-identity --query Account --output text)"
stack_name="${STACK_NAME:-stash-strands-runtime-infra}"
bucket_name="${BUCKET_NAME:-stash-strands-${account_id}-${region}}"

if ! aws s3api head-bucket --bucket "$bucket_name" 2>/dev/null; then
  if [ "$region" = "us-east-1" ]; then
    aws s3api create-bucket --bucket "$bucket_name" --region "$region"
  else
    aws s3api create-bucket \
      --bucket "$bucket_name" \
      --region "$region" \
      --create-bucket-configuration "LocationConstraint=${region}"
  fi
fi

aws s3api put-public-access-block \
  --bucket "$bucket_name" \
  --region "$region" \
  --public-access-block-configuration \
    BlockPublicAcls=true,IgnorePublicAcls=true,BlockPublicPolicy=true,RestrictPublicBuckets=true

aws s3api put-bucket-versioning \
  --bucket "$bucket_name" \
  --region "$region" \
  --versioning-configuration Status=Enabled

aws cloudformation deploy \
  --template-file "${script_dir}/template.yaml" \
  --stack-name "$stack_name" \
  --region "$region" \
  --parameter-overrides "BucketName=${bucket_name}" \
  --capabilities CAPABILITY_NAMED_IAM \
  --no-fail-on-empty-changeset

outputs="$(aws cloudformation describe-stacks \
  --stack-name "$stack_name" \
  --region "$region" \
  --query 'Stacks[0].Outputs' \
  --output json)"

output() {
  python3 -c '
import json
import sys
key = sys.argv[1]
for item in json.load(sys.stdin):
    if item["OutputKey"] == key:
        print(item["OutputValue"])
        break
' "$1" <<<"$outputs"
}

target="${sample_dir}/.env"
if [ -e "$target" ]; then
  echo "$target already exists; preserve it and copy these values manually:"
  prefix="# "
else
  cp "${sample_dir}/sample.env" "$target"
  prefix=""
fi

cat <<EOF
${prefix}AWS_REGION=${region}
${prefix}SUBNET_IDS=$(output PrivateSubnet1Id),$(output PrivateSubnet2Id)
${prefix}SECURITY_GROUP_IDS=$(output SecurityGroupId)
${prefix}S3_FILES_ACCESS_POINT_ARN=$(output S3FilesAccessPointArn)
EOF

if [ -z "$prefix" ]; then
  python3 - "$target" "$region" \
    "$(output PrivateSubnet1Id),$(output PrivateSubnet2Id)" \
    "$(output SecurityGroupId)" \
    "$(output S3FilesAccessPointArn)" <<'PY'
import pathlib
import sys

path = pathlib.Path(sys.argv[1])
values = {
    "AWS_REGION": sys.argv[2],
    "SUBNET_IDS": sys.argv[3],
    "SECURITY_GROUP_IDS": sys.argv[4],
    "S3_FILES_ACCESS_POINT_ARN": sys.argv[5],
}
lines = []
for line in path.read_text().splitlines():
    key = line.partition("=")[0]
    lines.append(f"{key}={values[key]}" if key in values else line)
path.write_text("\n".join(lines) + "\n")
PY
  echo "Wrote infrastructure values to $target."
fi

echo "Stack: $stack_name"
echo "Bucket: $bucket_name"
echo "The NAT gateway and other stack resources incur charges until deleted."
