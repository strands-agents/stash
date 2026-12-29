#!/usr/bin/env bash
set -euo pipefail

readonly REGION="${AWS_REGION:-us-west-2}"
readonly CONFIG_PARAMETER="${STASH_TEST_RUNTIME_CONFIG_PARAMETER:-/stash/test-infra/runtime/${REGION}/config}"
readonly AUTH_CONFIG_PARAMETER="${STASH_TEST_RUNTIME_AUTH_CONFIG_PARAMETER:-/stash/test-infra/runtime/${REGION}/jwt-auth}"
readonly TEST_SUITE="${1:-ci}"

case "${TEST_SUITE}" in
    ci | release) ;;
    *)
        printf 'unknown Runtime test suite %q; expected ci or release\n' "${TEST_SUITE}" >&2
        exit 64
        ;;
esac

readonly EXPECTED_ACCOUNT="${STASH_TEST_RUNTIME_ACCOUNT_ID:?set STASH_TEST_RUNTIME_ACCOUNT_ID to the test account}"
readonly TARGET="aarch64-unknown-linux-gnu.2.17"

export AWS_REGION="${REGION}"
export AWS_DEFAULT_REGION="${REGION}"
export STASH_TEST_RUNTIME_CONFIG_PARAMETER="${CONFIG_PARAMETER}"

for command in aws cargo curl docker git jq; do
    command -v "${command}" >/dev/null || {
        echo "${command} is required" >&2
        exit 1
    }
done
cargo zigbuild --help >/dev/null
docker buildx version >/dev/null

actual_account="$(aws sts get-caller-identity --query Account --output text)"
if [[ "${actual_account}" != "${EXPECTED_ACCOUNT}" ]]; then
    echo "refusing Runtime test mutations: STS account is ${actual_account}, expected ${EXPECTED_ACCOUNT}" >&2
    exit 64
fi

foundation="$(
    aws ssm get-parameter \
        --region "${REGION}" \
        --name "${CONFIG_PARAMETER}" \
        --query 'Parameter.Value' \
        --output text
)"
repository_uri="$(jq -er '.ecrRepositoryUri' <<<"${foundation}")"
runtime_auth="$(
    aws ssm get-parameter \
        --region "${REGION}" \
        --name "${AUTH_CONFIG_PARAMETER}" \
        --query 'Parameter.Value' \
        --output text
)"
jwt_gateway_url="$(jq -er '.gatewayUrl | select(startswith("https://"))' <<<"${runtime_auth}")"
jwt_gateway_target="$(jq -er '.gatewayTarget' <<<"${runtime_auth}")"
jwt_token_url="$(jq -er '.tokenEndpoint | select(startswith("https://"))' <<<"${runtime_auth}")"
jwt_scope="$(jq -er '.scope' <<<"${runtime_auth}")"
jwt_client_secret_arn="$(jq -er '.clientSecretArn' <<<"${runtime_auth}")"
expected_repository_prefix="${EXPECTED_ACCOUNT}.dkr.ecr.${REGION}.amazonaws.com/"
if [[ "${repository_uri}" != "${expected_repository_prefix}"* ]]; then
    echo "${CONFIG_PARAMETER} points outside ${EXPECTED_ACCOUNT}/${REGION}: ${repository_uri}" >&2
    exit 64
fi

repository_name="${repository_uri#"${expected_repository_prefix}"}"
git_sha="$(git rev-parse --short=12 HEAD)"
run_id="${GITHUB_RUN_ID:-local}"
run_attempt="${GITHUB_RUN_ATTEMPT:-$(date +%s)}"
image_tag="stash-runtime-e2e-${git_sha}-${run_id}-${run_attempt}"
image_tag="${image_tag//[^a-zA-Z0-9_.-]/-}"
image_uri="${repository_uri}:${image_tag}"
build_context="$(mktemp -d)"
setup=(cargo run -q -p stash-tests --bin stash-tests-setup --)
image_cleanup_required=0
export STASH_TEST_RUNTIME_RESOURCE_DIR="${build_context}/runtime-resources"

delete_runtime_image() {
    local response
    response="$(
        aws ecr batch-delete-image \
            --region "${REGION}" \
            --repository-name "${repository_name}" \
            --image-ids "imageTag=${image_tag}" \
            --output json
    )" || return
    if jq -e 'all(.failures[]?; .failureCode == "ImageNotFound")' <<<"${response}" >/dev/null; then
        return 0
    fi
    echo "ECR did not delete ${image_uri}: $(jq -c '.failures' <<<"${response}")" >&2
    return 1
}

retry_cleanup() {
    local description="$1"
    shift
    local attempt
    for attempt in 1 2 3; do
        if "$@"; then
            return 0
        fi
        echo "${description} cleanup attempt ${attempt}/3 failed" >&2
        sleep $((attempt * 2))
    done
    echo "${description} cleanup did not complete" >&2
    return 1
}

cleanup() {
    local status=$?
    local cleanup_failed=0
    trap - EXIT INT TERM
    retry_cleanup "recorded Runtime resources" \
        "${setup[@]}" cleanup-recorded-runtime-resources || cleanup_failed=1
    if [[ -n "${STASH_TEST_MEMORY_ID:-}" ]]; then
        retry_cleanup "Runtime test Memory ${STASH_TEST_MEMORY_ID}" \
            "${setup[@]}" teardown-runtime || cleanup_failed=1
    fi
    if [[ "${image_cleanup_required}" -eq 1 ]]; then
        retry_cleanup "Runtime test image ${image_uri}" \
            delete_runtime_image || cleanup_failed=1
    fi
    rm -rf "${build_context}"
    if [[ "${status}" -eq 0 && "${cleanup_failed}" -ne 0 ]]; then
        status=1
    fi
    exit "${status}"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

echo "Building Stash for ARM64..."
cargo zigbuild --release --locked -p stash-cli --target "${TARGET}"
cp target/aarch64-unknown-linux-gnu/release/stash "${build_context}/stash"
cp crates/stash-tests/runtime/Dockerfile "${build_context}/Dockerfile"
cp crates/stash-tests/runtime/agent.py "${build_context}/agent.py"
cp crates/stash-tests/runtime/stash.toml "${build_context}/stash.toml"
mkdir -p "${build_context}/stash_strands"
cp integrations/strands-memory-store/python/src/stash_strands/*.py \
    "${build_context}/stash_strands/"
mkdir -p "${build_context}/stash_langgraph"
cp integrations/langgraph/python/src/stash_langgraph/*.py \
    "${build_context}/stash_langgraph/"

echo "Building Runtime image ${image_uri}..."
aws ecr get-login-password --region "${REGION}" |
    docker login --username AWS --password-stdin "${EXPECTED_ACCOUNT}.dkr.ecr.${REGION}.amazonaws.com"
docker buildx build \
    --platform linux/arm64 \
    --build-arg "AWS_REGION=${REGION}" \
    --load \
    --tag "${image_uri}" \
    "${build_context}"
image_cleanup_required=1
docker push "${image_uri}"
image_digest="$(
    aws ecr batch-get-image \
        --region "${REGION}" \
        --repository-name "${repository_name}" \
        --image-ids "imageTag=${image_tag}" \
        --query 'images[0].imageId.imageDigest' \
        --output text
)"
echo "Published Runtime test image ${image_uri} (${image_digest})"

echo "Provisioning the disposable test Memory..."
setup_output="$("${setup[@]}" provision-runtime)"
while IFS='=' read -r name value; do
    case "${name}" in
        STASH_TEST_MEMORY_ID | STASH_TEST_MEMORY_ARN)
            export "${name}=${value}"
            ;;
    esac
done <<<"${setup_output}"
: "${STASH_TEST_MEMORY_ID:?Memory provisioning did not return an ID}"
: "${STASH_TEST_MEMORY_ARN:?Memory provisioning did not return an ARN}"
"${setup[@]}" await-active
"${setup[@]}" seed

echo "Minting the short-lived token for the Runtime JWT Gateway probe..."
jwt_client="$(
    aws secretsmanager get-secret-value \
        --region "${REGION}" \
        --secret-id "${jwt_client_secret_arn}" \
        --query SecretString \
        --output text
)"
jwt_client_id="$(jq -er '.clientId' <<<"${jwt_client}")"
jwt_client_secret="$(jq -er '.clientSecret' <<<"${jwt_client}")"
token_response="$(
    curl --fail --silent --show-error \
        --user "${jwt_client_id}:${jwt_client_secret}" \
        --data-urlencode 'grant_type=client_credentials' \
        --data-urlencode "scope=${jwt_scope}" \
        "${jwt_token_url}"
)"
export STASH_TEST_RUNTIME_GATEWAY_TOKEN
STASH_TEST_RUNTIME_GATEWAY_TOKEN="$(jq -er '.access_token' <<<"${token_response}")"
export STASH_TEST_RUNTIME_JWT_GATEWAY_URL="${jwt_gateway_url}"
export STASH_TEST_RUNTIME_JWT_GATEWAY_TARGET="${jwt_gateway_target}"
unset jwt_client jwt_client_id jwt_client_secret token_response

export STASH_TEST_RUNTIME_IMAGE_URI="${image_uri}"
export STASH_TEST_RUNTIME_ACCOUNT_ID="${EXPECTED_ACCOUNT}"
export CI=1

run_runtime_test() {
    local test_name="$1"
    local listed
    local match_count
    listed="$(
        cargo test -p stash-tests --features runtime-tests --test runtime "${test_name}" -- \
            --exact \
            --list
    )"
    match_count="$(
        awk -v expected="${test_name}: test" '
            $0 == expected { matches++ }
            END { print matches + 0 }
        ' <<<"${listed}"
    )"
    if [[ "${match_count}" -ne 1 ]]; then
        printf 'required Runtime scenario %q matched %s tests; expected exactly one\n' \
            "${test_name}" "${match_count}" >&2
        exit 1
    fi
    cargo test -p stash-tests --features runtime-tests --test runtime "${test_name}" -- \
        --exact \
        --nocapture \
        --test-threads=1
}

echo "Running Runtime integration tests..."
case "${TEST_SUITE}" in
    ci)
        tests=(
            s3_files_runtime_is_session_scoped_and_recovers_after_stop
        )
        ;;
    release)
        tests=(
            s3_files_runtime_is_session_scoped_and_recovers_after_stop
            runtime_without_storage_prefix_reports_required_configuration
            s3_files_read_only_reports_an_actionable_stash_error
            s3fs_fuse_runtime_uses_session_scoped_storage
        )
        ;;
esac
for test_name in "${tests[@]}"; do
    echo "Running required Runtime scenario: ${test_name}"
    run_runtime_test "${test_name}"
done
