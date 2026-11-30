#!/usr/bin/env bash
set -euo pipefail

export HOME="${HOME:-/home/agent}"
export CLAUDE_CODE_USE_BEDROCK=1
export DISABLE_AUTOUPDATER=1

workspace="${STASH_AGENT_WORKSPACE:?run-with-stash.sh must set STASH_AGENT_WORKSPACE}"
mkdir -p "$HOME/.claude" "$workspace"

python3 - "$workspace" <<'PY'
import json
import pathlib
import sys

workspace = sys.argv[1]
settings_path = pathlib.Path.home() / ".claude" / "settings.json"
try:
    settings = json.loads(settings_path.read_text())
except (FileNotFoundError, json.JSONDecodeError):
    settings = {}
settings.setdefault("permissionMode", "dontAsk")
settings["hasCompletedOnboarding"] = True
settings["skipDangerousModePermissionPrompt"] = True
settings_path.write_text(json.dumps(settings, indent=2) + "\n")

projects_path = pathlib.Path.home() / ".claude.json"
try:
    projects = json.loads(projects_path.read_text())
except (FileNotFoundError, json.JSONDecodeError):
    projects = {}
entry = projects.setdefault("projects", {}).setdefault(workspace, {})
entry["hasTrustDialogAccepted"] = True
entry["hasCompletedProjectOnboarding"] = True
projects["numStartups"] = max(1, projects.get("numStartups", 0))
projects["hasCompletedOnboarding"] = True
projects_path.write_text(json.dumps(projects, indent=2) + "\n")
PY

model="${CLAUDE_MODEL_ID:-global.anthropic.claude-sonnet-5-5}"
cd "$workspace"

if [ "${1:-}" = "--prompt" ]; then
  [ "$#" -eq 2 ] || {
    echo "run-claude.sh --prompt requires one prompt" >&2
    exit 2
  }
  exec claude --dangerously-skip-permissions --print --model "$model" "$2"
fi

exec claude --dangerously-skip-permissions --model "$model" "$@"
