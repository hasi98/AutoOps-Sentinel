# AutoOps Sentinel

A lightweight, self-healing Linux monitoring agent written in Go.

AutoOps Sentinel is a single binary that monitors local system health, evaluates simple rules, runs remediation commands, and alerts only when remediation is missing, fails, or is explicitly configured to notify.

## Current Checks

- Disk usage by mount path
- Available memory from `/proc/meminfo`
- 1-minute load average from `/proc/loadavg`
- `systemd` service state via `systemctl is-active`

## Build

```sh
go build -o autoops-sentinel ./cmd/sentinel
```

## Run

```sh
sudo ./autoops-sentinel -config configs/example.json
```

Run one cycle without executing fixes:

```sh
sudo ./autoops-sentinel -config configs/example.json -once -dry-run
```

## Install As A Linux Service

```sh
sudo install -m 0755 autoops-sentinel /usr/local/bin/autoops-sentinel
sudo mkdir -p /etc/autoops-sentinel /var/log/autoops-sentinel
sudo install -m 0644 configs/example.json /etc/autoops-sentinel/config.json
sudo install -m 0644 packaging/autoops-sentinel.service /etc/systemd/system/autoops-sentinel.service
sudo systemctl daemon-reload
sudo systemctl enable --now autoops-sentinel.service
```

## Alerting

Set `log_file` to write JSON Lines alert events locally. Set `webhook_url` to POST the same JSON payload to an HTTP endpoint.

Alerts are cooldown-limited by `alert_cooldown`.
