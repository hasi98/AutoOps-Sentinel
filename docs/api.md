# Web API

JSON over HTTP. Times are unix seconds. Types named below are the Rust structs in `src/model.rs`, serialized as is.

## Sign-in

- `POST /api/login` with `{"token": "..."}` returns 204 and sets an HttpOnly, SameSite=Strict session cookie. A wrong token gives 401; too many tries give 429.
- `POST /api/logout` returns 204.
- Every other `/api` route needs the cookie, or `Authorization: Bearer <token>`. Without it: 401.
- Every `POST` and `DELETE` that uses the cookie must send the header `X-AutoOps: 1`, else 403.

Errors are `{"error": "message"}` with a 4xx or 5xx status.

## Reads

| Route | Returns |
|---|---|
| `GET /api/overview` | `{host, version, now, dry_run, ai_enabled, last_run, counts: {healthy, failing, unhealthy, awaiting_approval, gave_up, pending}, checks: [CheckView], pending_approvals: [Approval]}` |
| `GET /api/checks/{name}?hours=24` | `{check: CheckView, config: {...}, levels: [{steps: [text], attempts, approval}], samples: [Sample], audit: [AuditEntry], diagnoses: [Diagnosis]}`; 404 if unknown |
| `GET /api/alerts?before=<id>&limit=50` | `[AlertRecord]`, newest first |
| `GET /api/audit?check=<name>&before=<id>&limit=50` | `[AuditEntry]`, newest first |
| `GET /api/approvals` | `[Approval]`, newest first |
| `GET /api/maintenance` | `{scheduled: [Window], temporary: [Maintenance]}` |
| `GET /api/settings` | `{config: {...without secrets}, channels: [name]}` |

`CheckView` is `CheckState` plus `maintenance` (reason text or null), `has_fix` (bool) and `uptime_24h` (0-100 or null).

- `samples` is thinned to 500 points, and each point prefers a failure from its time slice. Don't count failures from it; use `uptime_24h`.
- `level` counts from 0. An audit entry with an empty `check` covers every check.
- `metric` units depend on the kind: percent (disk), MB (memory), milliseconds (http, tcp), days left (tls), count (process), degrees Celsius (smart), seconds since the last ping (heartbeat).
- `/api/settings` leaves out known secrets (webhook URLs, tokens, passwords), but shows check URLs and commands as written. Don't put passwords in them.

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

Commands and checks cannot be edited here: the agent runs as root, so they change only through the config file.

## Heartbeats

`GET` or `POST /ping/{token}` records that a job ran. No sign-in; the token is the secret. Returns 200 `ok`, or 404.
