#!/usr/bin/env bash
# Zero-dependency remote reporter for SSH-forwarded Agent Island (ssh -R 19876:127.0.0.1:19876 <host>)
# Usage: bash remote-report.sh <local_or_registered_project_id_or_path> <harness> <hop|think|wait|sleep|uncertain|disconnected> "<summary>" [remote_host] [session_id]
set -euo pipefail

PROJECT="${1:?project id or path required}"
HARNESS="${2:-codex}"
MODE="${3:-hop}"
SUMMARY="${4:-运行中}"
REMOTE_HOST="${5:-$(hostname)}"
SESSION_ID="${6:-remote-${HARNESS}-${REMOTE_HOST}}"
PORT="${AGENT_ISLAND_PORT:-19876}"

PAYLOAD=$(python3 -c '
import json, sys
project, harness, mode, summary, host, sid = sys.argv[1:7]
is_path = ("/" in project) or ("\\" in project) or (":" in project)
obj = {
    "session_id": sid,
    "harness": harness,
    "mode": mode,
    "label": summary,
    "traj_text": summary,
    "source": "remote",
    "remote_host": host,
}
if is_path:
    obj["cwd"] = project
else:
    obj["project_id"] = project
print(json.dumps(obj, ensure_ascii=False))
' "$PROJECT" "$HARNESS" "$MODE" "$SUMMARY" "$REMOTE_HOST" "$SESSION_ID")

TOKEN="${AGENT_ISLAND_TOKEN:-}"
if [ -z "$TOKEN" ] && [ -f "${HOME}/.agent-island/token" ]; then
  TOKEN="$(tr -d '\r\n' < "${HOME}/.agent-island/token")"
fi

AUTH_ARGS=()
if [ -n "$TOKEN" ]; then
  AUTH_ARGS=(-H "X-Island-Token: ${TOKEN}")
fi

curl -fsS --max-time 2 -X POST "http://127.0.0.1:${PORT}/v1/event" \
  -H "Content-Type: application/json" \
  "${AUTH_ARGS[@]}" \
  -d "$PAYLOAD" >/dev/null 2>&1 || true
