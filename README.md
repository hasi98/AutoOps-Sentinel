# AutoOps Sentinel

A self-healing monitoring agent for Linux, written in Rust. One program checks your server, fixes problems within limits you set, confirms that the fix worked, and tells you when it can't. It includes a web dashboard.

## What it does

- **Checks:** disk space, memory, load, systemd services, websites, TCP ports, TLS certificate expiry, processes, Docker or Podman containers, disk health (S.M.A.R.T.), missed cron jobs, CPU, swap, inodes, network traffic, temperature, NVIDIA GPUs, ping, DNS, databases, log errors, failed SSH sign-ins, changed files, and any script of your own.
- **Fixes safely:** retry limits with growing waits, step-by-step escalation, human approval for risky steps, maintenance windows, a log of every fix, and "fix the database before the app" ordering.
- **Alerts:** Telegram (with Approve and Reject buttons), Slack, Discord, email, ntfy, PagerDuty, webhook and a local log file. Quiet hours, grouping and a daily summary keep them bearable.
- **Warns early:** when a disk will be full in a few days, or a value is far from its usual range.
- **Several servers:** one dashboard can show the others and alert when one goes silent.
- **Shares:** accounts that can act or only look, a public status page, and Prometheus metrics.
- **Explains:** optional AI diagnosis of a failing check. It only suggests; it never runs anything.

## Build

Needs Rust 1.88 or newer and a C compiler.

```sh
cargo build --release
```

GitHub Actions also builds a Linux x86-64 program with no library dependencies. Download it from the latest run under **Actions**.

## Install

You need a Linux server with systemd. Once a release has been published:

```sh
curl -fsSL https://raw.githubusercontent.com/hasi98/AutoOps-Sentinel/main/scripts/install.sh | sudo sh
```

Or, with a program you built or downloaded yourself:

```sh
sudo ./autoops-sentinel install
```

Either way, it copies the program to `/usr/local/bin`, makes a starting config that watches the basics, and starts the service now and at every boot. Running it again never overwrites your config.

`sudo autoops-sentinel update` gets the newest release, and goes back to the old version if the new one doesn't stay up. `sudo autoops-sentinel uninstall` removes the program and keeps your config and history. Downloads are compared with a published checksum. That catches damaged files, but it can't protect you if someone takes over the project's GitHub account.

## Choose what to watch

```sh
sudo autoops-sentinel discover                    # lists what could be watched
sudo autoops-sentinel discover add service:nginx  # adds one, or: discover add all
sudo autoops-sentinel add website https://example.com
sudo autoops-sentinel remove example.com
sudo autoops-sentinel channel telegram            # sets up alerts, step by step
```

These commands never save a broken config, and keep a backup of the one before. `add help` lists every kind of check. You can also edit `/etc/autoops-sentinel/config.json` yourself; [configs/full-example.json](configs/full-example.json) shows every setting.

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

The **This server** page shows what runs on the server: processor, memory, disk and network use with graphs, services, scheduled jobs, programs, containers and open ports. Each one that can be watched says whether it is, with the command to add it. The page can't change anything and never shows full commands, because they can hold passwords. Details are collected only while the page is open. Any signed-in account can see it; turn it off with `"server_page": false` under `web`.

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
| `discover`, `add`, `remove`, `set`, `channel` | Changes what is watched and where alerts go |
| `user`, `server` | Manages dashboard accounts, and servers that report here |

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

| `depends_on` | none | Names of other checks. While one of them fails, this check waits: no fixes, no alerts |
| `anomaly` | false | Also alert when the value is far from its usual range (needs a day of history) |

Disk checks also take `forecast_days`: with `"forecast_days": 3` you hear when the disk will be full within three days at its recent growth.

The agent notices when you save the config file and starts using it, without a restart. If the file has a mistake, it says so in its log and goes on with the old settings.

Built-in actions are `disk_cleanup`, `restart_service`, `restart_container` and `rotate_logs`.

A fix that starts a background program must redirect that program's output, or the fix counts as still running until `command_timeout`, when it and everything it started is stopped.

**Missed jobs:** add a `heartbeat_checks` entry with a long random token, then have the job call the dashboard address when it finishes: `curl -fsS http://127.0.0.1:8080/ping/<token>`. This needs the dashboard turned on.

**Logs and failed sign-ins:** these checks count matches within a time (`within`, 5 minutes by default), so they stay unhealthy until the old matches are out of that time, even after a fix that worked. They suit alerts better than fixes.

**Changed files:** a file check remembers the content it first saw. After a change you expected, accept it with `sudo autoops-sentinel reset <check>`.

**Databases:** the check connects as a made-up user, so it needs no password; the refused sign-in may show up in the database's log. If fail2ban watches that log, exempt the agent's address. For MySQL or MariaDB on another machine, use this check and not a `tcp_checks` entry: connections that hang up early can make MySQL block the agent's machine.

**AI diagnosis:** set `"ai": {"enabled": true}` and put `ANTHROPIC_API_KEY=...` in `/etc/autoops-sentinel/env`. It sends the check's details and recent logs to the Claude API. Obvious secrets are removed first, but logs can still hold private data.

## Alerts

Set these up under `channels`; [configs/full-example.json](configs/full-example.json) shows each one.

**Telegram:** in a private chat with your bot, approval requests have Approve and Reject buttons, and the bot answers `/status`, `/approvals`, `/pause 1h`, `/resume` and `/run <check>`. In a group this works only for the Telegram user ids in `allowed_users`, because approving runs commands as root. Set `"buttons": false` to turn it off. Give each server its own bot.

**ntfy:** anyone who knows the topic can read your alerts, so pick a long random one.

| Setting | Meaning |
|---|---|
| `"quiet_hours": {"start": "22:00", "end": "07:00"}` | Only critical alerts are sent at night; the rest wait until morning. `allow` changes the limit |
| `"group_alerts": "30s"` | Alerts within 30 seconds of each other become one message |
| `"summary": {"time": "08:00"}` | One message a day about how things are |
| `"watchdog": {"url": "https://hc-ping.com/..."}` | Calls an outside service such as healthchecks.io every minute. If this whole server dies, the calls stop and that service tells you |

## Accounts, status page and metrics

Add accounts with `sudo autoops-sentinel user add <name>`, or `user add <name> viewer` for someone who may only look. The sign-in token keeps working.

```json
"web": {
  "enabled": true, "listen": "127.0.0.1:8080",
  "metrics": true,
  "status_page": { "enabled": true, "title": "My services", "checks": ["website"] }
}
```

The status page is at `/status`. It needs no sign-in and shows only the names you list and whether they work. Prometheus reads `/metrics` with the sign-in token as its bearer token.

## Several servers

On the server that will show the others (the hub), set `"hub": true` under `web`, then run `sudo autoops-sentinel server add <name>`. It prints the settings to put on the other server. The hub alerts when a server stops reporting. It can only look: it can't approve or run anything elsewhere.

The other servers must be able to reach the hub's dashboard, so put it behind an HTTPS proxy or on a private network.

## Coming from the Go version

Old config files and flags still work. What changed:

- A fix is tried 3 times, then the agent stops and alerts. Set `max_attempts` to 0 for the old endless retry.
- A timed-out command is stopped together with everything it started.
- The alert cooldown applies per check and status, and survives restarts.
- Two checks can't share a name.

## Development

`cargo test` runs the tests. `sudo scripts/e2e.sh <binary>` breaks a throwaway service on a real Linux machine and checks that the agent repairs it; `scripts/e2e-install.sh` tests a real install, so use it only on a throwaway machine. The web API is described in [docs/api.md](docs/api.md).
