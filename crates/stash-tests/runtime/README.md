# Stash AgentCore Runtime integration tests

`scripts/test-runtime.sh` builds the `stash` CLI for ARM64 and packages it with
the test receiver of this directory. It pushes a uniquely tagged image, creates
a disposable Memory, and runs the Runtime scenarios one at a time. These tests
create and delete AWS resources. Run them only in a test account.

## What you need

- `aws`, `cargo` with `cargo zigbuild`, `curl`, `docker` with `buildx`, `git`,
  and `jq`.
- Credentials for the test account. `STASH_TEST_RUNTIME_ACCOUNT_ID` names it,
  and the script stops when the STS account is another one.
- `AWS_REGION` (default `us-west-2`).
- Two SSM parameters with JSON values, made by your test infrastructure:

  | variable | default name | fields |
  |---|---|---|
  | `STASH_TEST_RUNTIME_CONFIG_PARAMETER` | `/stash/test-infra/runtime/<region>/config` | `baseRoleArn`, `s3FsFuseRoleArn`, `s3FilesReadWriteRoleArn`, `s3FilesReadOnlyRoleArn`, `s3Bucket`, `s3FilesAccessPointArn`, `subnetIds`, `runtimeSecurityGroupIds`, `ecrRepositoryUri` |
  | `STASH_TEST_RUNTIME_AUTH_CONFIG_PARAMETER` | `/stash/test-infra/runtime/<region>/jwt-auth` | `gatewayUrl`, `gatewayTarget`, `tokenEndpoint`, `scope`, `clientSecretArn` |

  The first holds the execution roles, storage, network, and image repository
  (`Foundation` in `stash-tests/src/runtime.rs`). The second holds a JWT
  Gateway and its machine client. Before it creates anything, the script checks
  that each ARN and the repository are in the test account and Region, and
  that the VPC identifiers and the bucket name have a valid shape.

## Scenarios

`make test-runtime` runs the CI scenario, S3 Files read/write. It checks that:
session state survives `StopRuntimeSession`; two mounts stay independent;
delete and create again work; Runtime sessions stay isolated; a conflicting
session selection is refused; `stash mcp` lists and runs `search` through the
Runtime daemon; the real `StrandsStash` manager adds session context, registers
and invokes the Stash MCP search and note-taking tools, searches projected
context through its store, saves a session-scoped note, and writes a completed
agent turn to Memory; Claude transcript capture reaches the Memory; an
allowlisted request header and a bearer token reach a downstream MCP server
through session `/tmp` files, and a new value applies with no daemon restart;
and the Cognito token reaches a JWT-protected Gateway.

`make test-runtime-release` also runs the release-gate scenarios. Each runs by
its exact test name, and a missing or failed scenario fails the run:

- with no storage prefix, `create` says that `STASH_STORAGE_PREFIX` is
  required;
- on S3 Files read-only, Stash reports a storage error that tells what to do;
- with s3fs-FUSE on Runtime V2 (`/dev/fuse`), a session S3 mount survives
  `StopRuntimeSession`. The receiver runs as root, because Runtime needs root
  to mount FUSE.

Each disposable Runtime asks for platform V2. The test target needs the
`runtime-tests` Cargo feature, which the script turns on, so `make test-e2e`
never runs these tests. Pull requests do not run them. A maintainer runs them
from the `End-to-end tests` workflow with `run_runtime`.

## Cleanup

The script records each disposable Runtime when its create call returns. Its
exit trap deletes each recorded Runtime and endpoint, the Memory, the image,
and the s3fs session prefix, on success, failure, or timeout. It retries, and a
run that passed fails when the cleanup cannot be confirmed.

The daily `Runtime test cleanup` workflow removes resources older than 24 hours
only when their name and description match the test fingerprints. It removes
only `stash-runtime-e2e-*` sessions, deletes the exact object versions under
`sessions/<session-id>/`, and gives the expected bucket owner on each request.
As a fallback, the S3 lifecycle expires `sessions/` after seven days, and the
ECR lifecycle expires test images after seven days.
