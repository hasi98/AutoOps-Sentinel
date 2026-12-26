#!/usr/bin/env bash
# End-to-end test. Needs root, systemd, curl and jq. Creates a throwaway service, breaks it,
# and expects the agent to repair it; also covers escalation, approval, alerts,
# heartbeats, the API, dependencies, reload, accounts, the hub, the status page and metrics.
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
  rm -f "/run/systemd/system/$unit" /etc/cron.d/autoops-e2e-job
  systemctl daemon-reload
  if [ $status -ne 0 ]; then
    echo "--- agent log"; tail -80 "$work/agent.log" 2>/dev/null || true
    # GitHub shows annotations without sign-in, unlike logs.
    if [ -n "${GITHUB_ACTIONS:-}" ]; then
      details=$(echo "$reason"; tail -25 "$work/agent.log" 2>/dev/null | cut -c1-300 || true)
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
mkdir -p /etc/cron.d
echo '0 0 1 1 * root TOKEN=e2e-secret /bin/true --password e2e-secret' >/etc/cron.d/autoops-e2e-job

cat >"$work/config.json" <<C
{
  "interval": "1s", "command_timeout": "5s", "alert_cooldown": "10m",
  "state_dir": "$work/state", "log_file": "$work/alerts.jsonl",
  "web": {"enabled": true, "listen": "$listen", "metrics": true, "hub": true,
    "status_page": {"enabled": true, "title": "E2E", "checks": ["demo-service"]}},
  "disk_checks": [{"name": "root-disk", "path": "/", "max_used_percent": 100}],
  "memory_checks": [{"name": "memory", "min_available_mb": 1}],
  "load_checks": [{"name": "load", "max_load_1": 10000}],
  "systemd_checks": [{"name": "demo-service", "service": "$unit", "alert_on_remediate": true,
    "remediation": [{"action": "restart_service", "service": "$unit"}]}],
  "tcp_checks": [{"name": "dashboard-port", "host": "127.0.0.1", "port": ${listen##*:}, "fail_threshold": 5}],
  "http_checks": [{"name": "dashboard-page", "url": "$base/", "contains": "AutoOps", "fail_threshold": 5}],
  "process_checks": [{"name": "init-process", "process": "systemd"}],
  "heartbeat_checks": [{"name": "backup", "token": "e2e-token-0123456789", "period": "1h"}],
  "cpu_checks": [{"name": "cpu", "max_used_percent": 101}],
  "swap_checks": [{"name": "swap", "max_used_percent": 101}],
  "inode_checks": [{"name": "inodes", "path": "/", "max_used_percent": 101}],
  "network_checks": [{"name": "loopback-traffic", "interface": "lo", "max_rx_mbps": 1000000}],
  "dns_checks": [{"name": "localhost-name", "host": "localhost", "expect": ["127.0.0.1"]}],
  "file_checks": [{"name": "watched-file", "path": "$work/watched"}],
  "log_checks": [
    {"name": "app-log", "file": "$work/app.log", "pattern": "ERROR", "within": "3s"},
    {"name": "demo-journal", "service": "$unit", "pattern": "never-logged"}
  ],
  "login_checks": [{"name": "failed-logins", "max_failures": 1000000}],
  "command_checks": [
    {"name": "database", "command": "test -e $work/db"},
    {"name": "app", "command": "test -e $work/db", "depends_on": ["database"], "remediation": ["touch $work/app-was-fixed"]},
    {"name": "stubborn", "command": "echo 42; exit 1", "max_attempts": 2, "backoff": "1s", "remediation": ["echo tried >> $work/stubborn"]},
    {"name": "risky", "command": "test -e $work/fixed", "remediation": ["touch $work/fixed"], "approval": true}
  ]
}
C

echo one >"$work/watched"
: >"$work/app.log"
touch "$work/db"
"$bin" check-config -config "$work/config.json" && pass "config is valid"
"$bin" -config "$work/config.json" >"$work/agent.log" 2>&1 &
agent=$!

state() { "$bin" status --json -config "$work/config.json" | jq -er --arg n "$1" '.. | objects | select(.name? == $n) | .phase' | head -1; }
is() { [ "$(state "$1")" = "$2" ]; }
for check in root-disk memory load demo-service dashboard-port dashboard-page init-process backup \
  cpu swap inodes loopback-traffic localhost-name watched-file app-log demo-journal failed-logins database app; do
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

[ "$(curl -s -o /dev/null -w '%{http_code}' "$base/api/server")" = 401 ] || fail "the server page is open without sign-in"
[ "$(curl -s -o /dev/null -w '%{http_code}' "$base/api/server/history")" = 401 ] || fail "the server history is open without sign-in"
api "$base/api/server" >"$work/server.json" || fail "server page"
page() { jq -e "$2" "$work/server.json" >/dev/null || { jq -c '{notes, usage, ports}' "$work/server.json" | cut -c1-2000; fail "server page: $1"; }; }
page "demo service" 'any(.services[]; .name == "autoops-e2e-demo" and .state == "running" and .watched == ["demo-service"] and .since > 0)'
page "command to add a service" 'any(.services[]; .add != null and (.add | contains(" add service ")))'
page "numbers" '(.usage.cpu | type) == "number" and .usage.memory.total_mb > 0 and .uptime > 0 and (.os | type) == "string"'
page "root disk" 'any(.usage.disks[]; .path == "/" and .used_percent > 0 and .watched == ["root-disk"])'
page "network" '.usage.network | length > 0 and all(.[]; .rx_mbps != null)'
page "programs" '.programs | length > 5 and all(.[]; .count > 0 and .cpu != null)'
page "own port" 'any(.ports[]; .port == '"${listen##*:}"' and .program != null and (.watched | contains(["dashboard-port", "dashboard-page"])))'
page "timers" 'any(.jobs[]; .source == "timer" and .next != null)'
page "cron job" 'any(.jobs[]; .name == "autoops-e2e-job" and .runs == "true" and .next != null and .watched == [])'
if grep -q e2e-secret "$work/server.json"; then fail "a secret from a crontab is on the server page"; fi
pass "server page shows what runs here"
server_history() { api "$base/api/server/history?hours=1" | jq -e 'length > 0 and .[-1].cpu != null and .[-1].memory > 0 and .[-1].disk > 0 and .[-1].rx != null'; }
for _ in 1 2; do server_history >/dev/null 2>&1 || sleep 15; done
wait_for "server history has samples" server_history

# What the agent costs with the server page closed and open. Reported, not judged: machines differ.
if [ -n "${GITHUB_ACTIONS:-}" ]; then
  ticks() { awk '{ print $14 + $15 + $16 + $17 }' "/proc/$agent/stat"; }
  ram() { awk '/^VmRSS/ { print int($2 / 1024) " MB" }' "/proc/$agent/status"; }
  cost() { awk -v a="$1" -v b="$(ticks)" -v hz="$(getconf CLK_TCK)" -v s="$2" 'BEGIN { printf "%.2f%% of a core", (b - a) / hz / s * 100 }'; }
  sleep 65 # What the page keeps in memory is dropped after a minute.
  before=$(ticks); closed_ram=$(ram); sleep 20; closed=$(cost "$before" 20)
  before=$(ticks); for _ in 1 2 3 4 5 6; do api "$base/api/server" >/dev/null; sleep 5; done
  opened=$(cost "$before" 30)
  echo "::notice title=Cost of the server page::closed: $closed_ram, $closed; open: $(ram), $opened; services: $(jq '.services | length' "$work/server.json")"
fi

rm "$work/db"
wait_for "database failure is noticed" is database unhealthy
sleep 4
[ ! -e "$work/app-was-fixed" ] || fail "app was fixed while its database was down"
pass "app waits for its database"
touch "$work/db"
wait_for "app recovers with its database" is app healthy

echo two >"$work/watched"
wait_for "changed file is noticed" is watched-file unhealthy
"$bin" reset watched-file -config "$work/config.json" >/dev/null
wait_for "changed file is accepted by reset" is watched-file healthy

echo "an ERROR line" >>"$work/app.log"
wait_for "error in a log is noticed" is app-log unhealthy
wait_for "log check recovers when the error is old" is app-log healthy

echo e2e-password-1 | "$bin" user add eve viewer -config "$work/config.json" >/dev/null
jar="$work/cookies"
curl -fsS -c "$jar" -H 'Content-Type: application/json' -d '{"username":"eve","password":"e2e-password-1"}' "$base/api/login"
curl -fsS -b "$jar" "$base/api/me" | jq -e '.name == "eve" and .role == "viewer"' >/dev/null || fail "account sign-in"
[ "$(curl -s -o /dev/null -w '%{http_code}' -b "$jar" -H 'X-AutoOps: 1' -X POST "$base/api/checks/load/run")" = 403 ] || fail "a viewer could act"
curl -fsS -b "$jar" "$base/api/server" | jq -e '.services | length > 0' >/dev/null || fail "a viewer could not see the server page"
pass "a viewer can look but not act"

curl -fsS "$base/status.json" | jq -e '.checks | length == 1 and .[0].name == "demo-service"' >/dev/null || fail "status page"
[ "$(curl -s -o /dev/null -w '%{http_code}' "$base/metrics")" = 401 ] || fail "metrics are open without sign-in"
api "$base/metrics" | grep -q demo-service || fail "metrics"
pass "status page and metrics"

# The agent becomes its own hub client, through a changed config file.
server_token=$(api -X POST -H 'Content-Type: application/json' -d '{"name":"itself"}' "$base/api/servers" | jq -er .token)
jq --arg url "$base" --arg token "$server_token" '. + {hub: {url: $url, token: $token, interval: "10s"}}' \
  "$work/config.json" >"$work/config.new"
mv "$work/config.new" "$work/config.json"
wait_for "changed config is loaded without a restart" grep -q "config reloaded" "$work/agent.log"
server_online() { api "$base/api/servers" | jq -e '.[0].online and (.[0].checks | length > 10)'; }
wait_for "server reports to the hub" server_online
kill -0 "$agent" || fail "agent ended during the reload"

"$bin" add file /etc/hostname --name added-file -config "$work/config.json" >/dev/null
wait_for "added check is running" is added-file healthy
"$bin" remove added-file -config "$work/config.json" >/dev/null
[ "$(state added-file || true)" = "" ] || fail "removed check is still there"
pass "checks are added and removed by command"
"$bin" discover --json -config "$work/config.json" | jq -e 'length > 0 and all(.[]; .id and .adds)' >/dev/null || fail "discover"
pass "discover suggests checks"
{ printf '`'; cat "$work/config.json"; } >"$work/stray.json"
if "$bin" check-config -config "$work/stray.json" 2>"$work/stray.txt"; then fail "stray character was accepted"; fi
grep -q "stray" "$work/stray.txt" || fail "stray character is not explained"
pass "a stray character is explained"

echo '{ broken' >"$work/config.json"
wait_for "broken config is refused" grep -q "changed config is not valid" "$work/agent.log"
api "$base/api/overview" >/dev/null || fail "agent stopped on a broken config"
pass "agent goes on with the old config"

kill -TERM "$agent"
wait "$agent" || fail "agent did not stop cleanly"
agent=
pass "agent stopped cleanly"
echo "All end-to-end checks passed."
