#!/usr/bin/env bash
# Really installs and uninstalls the service, so run it only on a throwaway machine, such as CI.
# Usage: sudo scripts/e2e-install.sh <binary>
set -euo pipefail

bin=$(realpath "$1")
config=/etc/autoops-sentinel/config.json
installed=/usr/local/bin/autoops-sentinel
for path in "$installed" /etc/autoops-sentinel /var/lib/autoops-sentinel; do
  [ ! -e "$path" ] || { echo "$path exists; this test would change a real installation" >&2; exit 1; }
done

fail() {
  echo "FAILED: $1" >&2
  journalctl -u autoops-sentinel -n 30 --no-pager -o cat || true
  if [ -n "${GITHUB_ACTIONS:-}" ]; then echo "::error title=Install test::$1"; fi
  exit 1
}
trap 'fail "line $LINENO: $BASH_COMMAND"' ERR
pass() { echo "ok: $1"; }

"$bin" install
systemctl is-active --quiet autoops-sentinel || fail "service is not active"
systemctl is-enabled --quiet autoops-sentinel || fail "service is not enabled"
[ "$(stat -c %a "$config")" = 600 ] || fail "config permissions"
"$installed" check-config
pass "install starts the service"

"$installed" add file /etc/hostname --name host-name
for _ in $(seq 40); do
  if "$installed" status --json | jq -e '.[] | select(.name == "host-name" and .phase == "healthy")' >/dev/null; then found=1; break; fi
  sleep 1
done
[ -n "${found:-}" ] || fail "the running service did not pick up the new check"
pass "the running service picks up a new check"

cp "$config" /tmp/before.json
"$installed" install
cmp "$config" /tmp/before.json || fail "a second install changed the config"
pass "installing again keeps the config"

"$installed" uninstall
[ ! -e "$installed" ] || fail "the program is still there"
[ -e "$config" ] || fail "uninstall removed the config"
if systemctl is-active --quiet autoops-sentinel; then fail "the service still runs"; fi
pass "uninstall removes the service and keeps the config"
