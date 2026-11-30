#!/usr/bin/env bash
set -euo pipefail
umask 077

# AgentCore command shells can omit environment supplied to the container
# entrypoint. Recover only this sample's named, non-secret configuration.
for setting in \
  STASH_MEMORY_ARN \
  STASH_ACTOR_ID \
  STASH_GATEWAY_URL \
  STASH_GATEWAY_TARGET \
  STASH_S3FILES_ROOT \
  CLAUDE_MODEL_ID
do
  if ! printenv "$setting" >/dev/null && [ -r /proc/1/environ ]; then
    assignment=$(tr '\0' '\n' < /proc/1/environ | grep "^${setting}=" || true)
    if [ -n "$assignment" ]; then
      value=${assignment#*=}
      printf -v "$setting" '%s' "$value"
      export "$setting"
    fi
  fi
done

: "${STASH_RUNTIME_SESSION_ID:?connect.py must supply a Runtime session ID}"
if [[ ! "$STASH_RUNTIME_SESSION_ID" =~ ^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$ ]]; then
  echo "STASH_RUNTIME_SESSION_ID contains unsafe path characters" >&2
  exit 2
fi

storage_root="${STASH_S3FILES_ROOT:-/mnt/s3files}"
export STASH_STORAGE_PREFIX="${STASH_STORAGE_PREFIX:-${storage_root}/stash}"
session_root="${STASH_STORAGE_PREFIX}/sessions/${STASH_RUNTIME_SESSION_ID}"

export STASH_AGENT_WORKSPACE="${session_root}/workspace"

mkdir -p "$STASH_AGENT_WORKSPACE"

python3 /opt/stash-runtime/prepare_stash.py

if [ "${1:-}" = "--command" ]; then
  [ "$#" -eq 2 ] || {
    echo "run-with-stash.sh --command requires exactly one shell command" >&2
    exit 2
  }
  exec bash -lc "$2"
fi

exec /opt/stash-runtime/run-claude.sh "$@"
