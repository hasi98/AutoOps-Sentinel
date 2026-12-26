# Web API

JSON over HTTP. Times are unix seconds. Types named below are the Rust structs in `src/model.rs`, serialized as is.

## Sign-in

- `POST /api/login` with `{"token": "..."}`, or `{"username": "...", "password": "..."}` for an account, returns 204 and sets an HttpOnly, SameSite=Strict session cookie. A wrong token gives 401; too many tries give 429.
- `POST /api/logout` returns 204.
- Every other `/api` route needs the cookie, or `Authorization: Bearer <token>`. Without it: 401.
- `GET /api/me` returns `{name, role}`. The token signs in as `{"name": "", "role": "admin"}`.
- Roles: a `viewer` may only read; any `POST` or `DELETE` except logout and changing their own password gives 403. An `admin` may do everything.
- Every `POST` and `DELETE` that uses the cookie must send the header `X-AutoOps: 1`, else 403.

Errors are `{"error": "message"}` with a 4xx or 5xx status.

## Reads

| Route | Returns |
|---|---|
| `GET /api/overview` | `{host, version, now, dry_run, ai_enabled, hub, last_run, counts: {healthy, failing, unhealthy, awaiting_approval, gave_up, pending}, checks: [CheckView], pending_approvals: [Approval]}` |
| `GET /api/checks/{name}?hours=24` | `{check: CheckView, config: {...}, levels: [{steps: [text], attempts, approval}], samples: [Sample], audit: [AuditEntry], diagnoses: [Diagnosis]}`; 404 if unknown |
| `GET /api/alerts?before=<id>&limit=50` | `[AlertRecord]`, newest first |
| `GET /api/audit?check=<name>&before=<id>&limit=50` | `[AuditEntry]`, newest first |
| `GET /api/approvals` | `[Approval]`, newest first |
| `GET /api/maintenance` | `{scheduled: [Window], temporary: [Maintenance]}` |
| `GET /api/servers` | `[{name, host, version, added_at, last_seen, online, counts, checks: [CheckState], pending_approvals: [Approval]}]`; `host` and `version` are null and lists empty before the first report. 404 unless `web.hub` is on |
| `GET /api/server` | `Inventory`, see below. 404 when `web.server_page` is off |
| `GET /api/server/history?hours=24` | `[{time, cpu, memory, swap, disk, rx, tx}]`, oldest first, at most 300 points; percent, and Mbit/s for `rx` and `tx`; values may be null. A gap in time means the agent was not running |
| `GET /api/users` | `[User]`; admins only |
| `GET /api/settings` | `{config: {...without secrets}, channels: [name]}` |

`CheckView` is `CheckState` plus `maintenance` (reason text or null), `has_fix` (bool) and `uptime_24h` (0-100 or null).

- `samples` is thinned to 500 points, and each point prefers a failure from its time slice. Don't count failures from it; use `uptime_24h`.
- `level` counts from 0. An audit entry with an empty `check` covers every check, or none when it is about users or servers.
- `metric` units depend on the kind: percent (disk), MB (memory), milliseconds (http, tcp), days left (tls), count (process), degrees Celsius (smart, temperature, gpu), seconds since the last ping (heartbeat), percent (cpu, swap, inode), megabits per second (network, the busier direction), milliseconds (ping, dns, database), matches (log), failures (login). File checks have none.
- `/api/settings` leaves out known secrets (webhook URLs, tokens, passwords), but shows check URLs and commands as written. Don't put passwords in them.

### Inventory

What is on this server, collected only while somebody looks at it. Everything is read-only.

```
{
  collected_at, host, os, kernel, uptime,          // uptime in seconds; os like "Ubuntu 24.04"
  notes: {services?: "why it is missing or incomplete", jobs?, programs?, containers?, ports?},
  usage: {
    cpu, cores, load: [1, 5, 15 minutes],          // cpu in percent of all cores
    memory: {total_mb, available_mb}, swap: {total_mb, used_mb},
    disks: [{path, total_mb, available_mb, used_percent} + Watch],
    network: [{name, rx_mbps, tx_mbps}],
    cpu_watch: Watch, memory_watch: Watch, swap_watch: Watch
  },
  services: [{name, description, state, enabled, system, since, memory_mb} + Watch],
  jobs: [{name, source, schedule, user, next, last, runs} + Watch],
  programs: [{name, count, user, cpu, memory_mb}],
  containers: [{name, image, state, status} + Watch],
  ports: [{port, address, program, public} + Watch]
}
```

- `Watch` is `watched`: names of the checks that cover it, and `add`: the command that would start watching it, such as `sudo autoops-sentinel add service nginx`, or null when it is watched already or can't be.
- `state` of a service is `running`, `finished` (did its work and ended), `stopped` or `failed`. `system` marks parts of the operating system that rarely need watching. `memory_mb` may be null.
- `source` of a job is `cron` or `timer`. `schedule` is the text as written. `runs` is only the program's file name, because full commands can hold passwords. `next` and `last` are unix seconds or null; cron does not record `last`. A job is watched when a heartbeat check has its name.
- `programs` groups processes by name and user, busiest first, at most 50. `cpu` is percent of one core, as in `top`. Command lines are never sent.
- `public` is true when the port listens on an address other than loopback. A firewall may still block it.

## Actions

| Route | Body | Returns |
|---|---|---|
| `POST /api/checks/{name}/run` | none | 202; the engine picks it up within a second |
| `POST /api/checks/{name}/reset` | none | 202; clears attempts so fixing starts again |
| `POST /api/checks/{name}/diagnose` | none | `Diagnosis`; can take a minute; 409 if AI is off |
| `POST /api/approvals/{id}` | `{"approve": true}` | the `Approval`; 409 if already decided or expired |
| `POST /api/maintenance` | `{"reason", "checks": [names], "minutes", "starts_at"?}` | the `Maintenance`; no checks means all; the reason must be 1-200 characters |
| `DELETE /api/maintenance/{id}` | | 204 |
| `POST /api/alerts/test` | none | `[{channel, error}]` |
| `POST /api/users` | `{"name", "password", "role"}` | 201 and the `User`; 409 if the name is taken; admins only |
| `DELETE /api/users/{name}` | | 204; admins only |
| `POST /api/users/{name}/password` | `{"password"}` | 204; admins, or the user themself. Ends that user's other sessions |
| `POST /api/servers` | `{"name"}` | 201 `{name, token}`; the token is shown only once; 409 if the name is taken |
| `DELETE /api/servers/{name}` | | 204 |

`actor` in audit entries is `agent`, `web` (the token), `web:<account>`, `cli`, or `telegram:<name>`.

## Heartbeats

`GET` or `POST /ping/{token}` records that a job ran. No sign-in; the token is the secret. Returns 200 `ok`, or 404.

## Other pages

- `POST /api/hub/report` with `Authorization: Bearer <server token>` and a `Report` body returns 204. Only when `web.hub` is on. A server token gives access to nothing else.
- `GET /metrics` serves Prometheus text to signed-in clients, when `web.metrics` is on.
- `GET /status` is a public HTML page, and `GET /status.json` returns `{title, ok, updated, checks: [{name, state, uptime_24h}]}` with `state` one of `up`, `down`, `maintenance`, `unknown`. `ok` is true when none is `down` or `unknown`. Both exist only when `web.status_page.enabled` is on, need no sign-in, and never show details, hosts or errors.

Commands and checks cannot be edited here: the agent runs as root, so they change only through the config file.
