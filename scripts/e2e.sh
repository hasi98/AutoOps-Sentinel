#!/usr/bin/env bash
# End-to-end test. Needs root, systemd, curl and jq. Creates a throwaway service, breaks it,
# and expects the agent to repair it; also covers escalation, approval, alerts, heartbeats and the API.
# Usage: sudo scripts/e2e.sh <binary> [listen address]
set -euo pipefail

bin=$(realpath "$1")
listen=${2:-127.0.0.1:18080}
base="http://127.0.0.1:${listen##*:}"
work=$(mktemp -d)
unit=autoops-e2e-demo.service
agent=
reason="a command failed"
trap 'reason="line $LINENO: $BASH_COMMAND"' ERR

cleanup() {
  status=$?
  [ -n "$agent" ] && kill "$agent" 2>/dev/null && wait "$agent" 2>/dev/null || true
  systemctl stop "$unit" 2>/dev/null || true
  rm -f "/run/systemd/system/$unit"
  systemctl daemon-reload
  if [ $status -ne 0 ]; then
    echo "--- agent log"; tail -80 "$work/agent.log" 2>/dev/null || true
    # GitHub shows annotations without sign-in, unlike logs.
    if [ -n "${GITHUB_ACTIONS:-}" ]; then
      details=$(echo "$reason"; tail -25 "$work/agent.log" 2>/dev/null | cut -c1-300)
      echo "::error title=End-to-end test::${details//$'\n'/%0A}"
    fi
  fi
  rm -rf "$work"
  exit $status
}
trap cleanup EXIT

pass() { echo "ok: $1"; }
fail() { reason="FAILED: $1"; echo "$reason" >&2; exit 1; }
wait_for() { # description, command...
  local what=$1; shift
  for _ in $(seq 60); do if "$@" >/dev/null 2>&1; then pass "$what"; return; fi; sleep 0.5; done
  fail "$what"
}

cat >"/run/systemd/system/$unit" <<U
[Service]
ExecStart=/bin/sleep infinity
U
systemctl daemon-reload
systemctl start "$unit"

cat >"$work/config.json" <<C
{
  "interval": "1s", "command_timeout": "5s", "alert_cooldown": "10m",
  "state_dir": "$work/state", "log_file": "$work/alerts.jsonl",
  "web": {"enabled": true, "listen": "$listen"},
  "disk_checks": [{"name": "root-disk", "path": "/", "max_used_percent": 100}],
  "memory_checks": [{"name": "memory", "min_available_mb": 1}],
  "load_checks": [{"name": "load", "max_load_1": 10000}],
  "systemd_checks": [{"name": "demo-service", "service": "$unit", "alert_on_remediate": true,
    "remediation": [{"action": "restart_service", "service": "$unit"}]}],
  "tcp_checks": [{"name": "dashboard-port", "host": "127.0.0.1", "port": ${listen##*:}, "fail_threshold": 5}],
  "http_checks": [{"name": "dashboard-page", "url": "$base/", "contains": "AutoOps", "fail_threshold": 5}],
  "process_checks": [{"name": "agent-process", "process": "autoops-sentinel"}],
  "heartbeat_checks": [{"name": "backup", "token": "e2e-token-0123456789", "period": "1h"}],
  "command_checks": [
    {"name": "stubborn", "command": "echo 42; exit 1", "max_attempts": 2, "backoff": "1s", "remediation": ["echo tried >> $work/stubborn"]},
    {"name": "risky", "command": "test -e $work/fixed", "remediation": ["touch $work/fixed"], "approval": true}
  ]
}
C

"$bin" check-config -config "$work/config.json" && pass "config is valid"
"$bin" -config "$work/config.json" >"$work/agent.log" 2>&1 &
agent=$!

state() { "$bin" status --json -config "$work/config.json" | jq -er --arg n "$1" '.. | objects | select(.name? == $n) | .phase' | head -1; }
is() { [ "$(state "$1")" = "$2" ]; }
for check in root-disk memory load demo-service dashboard-port dashboard-page agent-process backup; do
  wait_for "$check is healthy" is "$check" healthy
done

systemctl stop "$unit"
wait_for "stopped service was restarted" systemctl is-active "$unit"
wait_for "remediated alert was written" grep -q '"status":"remediated"' "$work/alerts.jsonl"

wait_for "hopeless fix gives up" is stubborn gave_up
sleep 3
[ "$(wc -l <"$work/stubborn")" -eq 2 ] || fail "retry limit: expected 2 attempts, got $(wc -l <"$work/stubborn")"
pass "retry limit held at 2"

wait_for "risky fix waits for approval" is risky awaiting_approval
[ ! -e "$work/fixed" ] || fail "risky fix ran without approval"
[ "$(curl -s -o /dev/null -w '%{http_code}' "$base/api/overview")" = 401 ] || fail "API is open without sign-in"
pass "API needs sign-in"

token=$(cat "$work/state/web-token")
[ "$(stat -c %a "$work/state/web-token")" = 600 ] || fail "token file permissions"
api() { curl -fsS -H "Authorization: Bearer $token" "$@"; }
id=$(api "$base/api/overview" | jq -er '.pending_approvals[0].id')
api -X POST -H 'Content-Type: application/json' -d '{"approve":true}' "$base/api/approvals/$id" >/dev/null
wait_for "approved fix ran" test -e "$work/fixed"
wait_for "check recovered after approval" is risky healthy

[ "$(curl -s "$base/ping/e2e-token-0123456789")" = ok ] || fail "heartbeat ping"
pass "heartbeat accepted"
api "$base/api/audit" | jq -e 'length >= 4' >/dev/null || fail "audit log is missing entries"
pass "fixes are in the audit log"

kill -TERM "$agent"
wait "$agent" || fail "agent did not stop cleanly"
agent=
pass "agent stopped cleanly"
echo "All end-to-end checks passed."
