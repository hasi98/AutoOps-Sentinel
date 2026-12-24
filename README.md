# AutoOps Sentinel

A self-healing monitoring agent for Linux, written in Rust. One program checks your server, fixes problems within limits you set, confirms that the fix worked, and tells you when it can't. It includes a web dashboard.

## What it does

- **Checks:** disk space, memory, load, systemd services, websites, TCP ports, TLS certificate expiry, processes, Docker or Podman containers, disk health (S.M.A.R.T.), missed cron jobs, and any script of your own.
- **Fixes safely:** retry limits with growing waits, step-by-step escalation, human approval for risky steps, maintenance windows, and a log of every fix.
- **Alerts:** Slack, Discord, Telegram, email, webhook and a local log file. Failed deliveries are retried, and you hear when a problem recovers.
- **Explains:** optional AI diagnosis of a failing check. It only suggests; it never runs anything.

## Build

Needs Rust 1.88 or newer and a C compiler.

```sh
cargo build --release
```

GitHub Actions also builds a Linux x86-64 program with no library dependencies. Download it from the latest run under **Actions**.

## Install

```sh
sudo install -m 0755 target/release/autoops-sentinel /usr/local/bin/autoops-sentinel
sudo mkdir -p /etc/autoops-sentinel
sudo install -m 0600 configs/example.json /etc/autoops-sentinel/config.json
sudo install -m 0644 packaging/autoops-sentinel.service /etc/systemd/system/autoops-sentinel.service
sudo autoops-sentinel check-config
sudo systemctl daemon-reload
sudo systemctl enable --now autoops-sentinel.service
```

Edit `/etc/autoops-sentinel/config.json` for your server first. [configs/full-example.json](configs/full-example.json) shows every kind of check and alert.

To see what it would do without running any fix:

```sh
sudo autoops-sentinel -config configs/example.json -once -dry-run
```

## Dashboard

Turn it on in the config:

```json
"web": { "enabled": true, "listen": "127.0.0.1:8080" }
```

Get the sign-in token with `sudo autoops-sentinel token`. From your own computer, open a tunnel and then visit <http://localhost:8080>:

```sh
ssh -L 8080:127.0.0.1:8080 user@your-server
```

The dashboard can approve commands that run as root. It uses plain HTTP, so don't put it directly on the internet: use the tunnel, or an HTTPS reverse proxy with `"secure_cookie": true`.

## Commands

| Command | What it does |
|---|---|
| `status` | Shows every check |
| `history <check>`, `audit` | Past results; every fix that ran |
| `approvals`, `approve <id>`, `deny <id>` | Handles fixes waiting for you |
| `pause <duration> [check...]`, `resume` | Pauses fixes and alerts, for example `pause 1h` |
| `run <check>`, `reset <check>` | Checks now; starts fixing again after it gave up |
| `test-alerts` | Sends a test to every alert channel |
| `check-config` | Finds mistakes in the config |
| `token` | Prints the dashboard sign-in token |

## Settings for each check

| Setting | Default | Meaning |
|---|---|---|
| `fail_threshold` | 1 | Failures in a row before acting |
| `remediation` | none | Fix steps: shell commands or built-in actions |
| `max_attempts` | 3 | Tries before moving on; 0 means no limit |
| `backoff` | 30s | Wait after a failed try; doubles each time, up to an hour |
| `approval` | false | Ask before running the fix |
| `escalation` | none | More levels of `steps`, `attempts` and `approval` |
| `severity` | critical | `info`, `warning` or `critical` |
| `alert_on_remediate` | false | Also alert when a fix works |

Built-in actions are `disk_cleanup`, `restart_service`, `restart_container` and `rotate_logs`.

A fix that starts a background program must redirect that program's output, or the fix counts as still running until `command_timeout`, when it and everything it started is stopped.

**Missed jobs:** add a `heartbeat_checks` entry with a long random token, then have the job call the dashboard address when it finishes: `curl -fsS http://127.0.0.1:8080/ping/<token>`. This needs the dashboard turned on.

**AI diagnosis:** set `"ai": {"enabled": true}` and put `ANTHROPIC_API_KEY=...` in `/etc/autoops-sentinel/env`. It sends the check's details and recent logs to the Claude API. Obvious secrets are removed first, but logs can still hold private data.

## Coming from the Go version

Old config files and flags still work. What changed:

- A fix is tried 3 times, then the agent stops and alerts. Set `max_attempts` to 0 for the old endless retry.
- A timed-out command is stopped together with everything it started.
- The alert cooldown applies per check and status, and survives restarts.
- Two checks can't share a name.

## Development

`cargo test` runs the tests. `sudo scripts/e2e.sh <binary>` breaks a throwaway service on a real Linux machine and checks that the agent repairs it. The web API is described in [docs/api.md](docs/api.md).
