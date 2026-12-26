//! SQLite state, shared by the agent, web dashboard and CLI (which may be separate processes).
use crate::model::*;
use anyhow::{Context, Result, ensure};
use rusqlite::{
    Connection, OptionalExtension, Params, Row, TransactionBehavior, params, types::Type,
};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

const SCHEMA_VERSION: i64 = 2;
/// Longest detail or output text kept.
const MAX_TEXT: usize = 64 * 1024;

/// Ids are AUTOINCREMENT so that a pruned approval's id is never given to another one.
const SCHEMA: &str = "
CREATE TABLE states (name TEXT PRIMARY KEY, state TEXT NOT NULL) WITHOUT ROWID;
CREATE TABLE samples (
    id INTEGER PRIMARY KEY, check_name TEXT NOT NULL, time INTEGER NOT NULL,
    healthy INTEGER NOT NULL, detail TEXT NOT NULL, metric REAL);
CREATE INDEX samples_check_time ON samples (check_name, time, healthy);
CREATE TABLE audit (
    id INTEGER PRIMARY KEY AUTOINCREMENT, time INTEGER NOT NULL, check_name TEXT NOT NULL,
    action TEXT NOT NULL, level INTEGER NOT NULL, attempt INTEGER NOT NULL, result TEXT NOT NULL,
    output TEXT NOT NULL, duration_ms INTEGER NOT NULL, actor TEXT NOT NULL);
CREATE INDEX audit_check_time ON audit (check_name, time);
CREATE TABLE approvals (
    id INTEGER PRIMARY KEY AUTOINCREMENT, check_name TEXT NOT NULL, level INTEGER NOT NULL,
    actions TEXT NOT NULL, detail TEXT NOT NULL, status TEXT NOT NULL, requested_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL, decided_at INTEGER, decided_by TEXT);
CREATE INDEX approvals_check_time ON approvals (check_name, requested_at);
CREATE INDEX approvals_status ON approvals (status);
CREATE TABLE maintenance (
    id INTEGER PRIMARY KEY AUTOINCREMENT, reason TEXT NOT NULL, checks TEXT NOT NULL,
    starts_at INTEGER NOT NULL, ends_at INTEGER NOT NULL, created_by TEXT NOT NULL);
CREATE TABLE requests (id INTEGER PRIMARY KEY AUTOINCREMENT, request TEXT NOT NULL);
CREATE TABLE heartbeats (check_name TEXT PRIMARY KEY, started_at INTEGER NOT NULL, last_beat INTEGER) WITHOUT ROWID;
CREATE TABLE cooldowns (key TEXT PRIMARY KEY, time INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE alerts (id INTEGER PRIMARY KEY AUTOINCREMENT, time INTEGER NOT NULL, event TEXT NOT NULL);
CREATE TABLE outbox (
    id INTEGER PRIMARY KEY AUTOINCREMENT, channel TEXT NOT NULL, event TEXT NOT NULL,
    attempts INTEGER NOT NULL, next_try_at INTEGER NOT NULL);
CREATE TABLE diagnoses (
    id INTEGER PRIMARY KEY AUTOINCREMENT, time INTEGER NOT NULL, check_name TEXT NOT NULL,
    model TEXT NOT NULL, text TEXT NOT NULL);
CREATE INDEX diagnoses_check_time ON diagnoses (check_name, time);
";

/// Added in version 2. Secrets are stored hashed.
const SCHEMA_2: &str = "
CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
CREATE TABLE users (name TEXT PRIMARY KEY, role TEXT NOT NULL, password TEXT NOT NULL, created_at INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE sessions (id TEXT PRIMARY KEY, user TEXT NOT NULL, expires_at INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE servers (
    name TEXT PRIMARY KEY, token TEXT NOT NULL UNIQUE, added_at INTEGER NOT NULL,
    last_seen INTEGER NOT NULL DEFAULT 0, report TEXT) WITHOUT ROWID;
";

const APPROVAL: &str = "id, check_name, level, actions, detail, status, requested_at, expires_at, decided_at, decided_by";

/// Cheap to clone. Calls are short and synchronous.
#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
}

impl Store {
    /// Opens `<state_dir>/autoops.db`, creating the directory (0700) and schema if needed.
    pub fn open(state_dir: &Path) -> Result<Self> {
        create_private_dir(state_dir)?;
        let path = state_dir.join("autoops.db");
        restrict_file(&path).with_context(|| format!("open {}", path.display()))?;
        Self::init(Connection::open(&path)?).with_context(|| format!("open {}", path.display()))
    }

    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
        // The version is read inside the write lock: another process may be creating the schema.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!(
            version <= SCHEMA_VERSION,
            "database schema {version} is newer than this program supports"
        );
        if version == 0 {
            tx.execute_batch(SCHEMA)?;
        }
        if version < 2 {
            tx.execute_batch(SCHEMA_2)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        tx.commit()?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// SQLite rolls back an interrupted transaction, so the connection is still good after a panic.
    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// For modules that own a table, such as `web::auth` with users and sessions.
    pub(crate) fn execute(&self, sql: &str, params: impl Params) -> Result<usize> {
        Ok(self.conn().prepare_cached(sql)?.execute(params)?)
    }

    /// A small persistent value, such as a file's accepted hash.
    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        let found = self.rows(
            "SELECT value FROM settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )?;
        Ok(found.into_iter().next())
    }

    /// `None` deletes it.
    pub fn set_setting(&self, key: &str, value: Option<&str>) -> Result<()> {
        match value {
            Some(value) => self.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )?,
            None => self.execute("DELETE FROM settings WHERE key = ?1", params![key])?,
        };
        Ok(())
    }

    pub(crate) fn rows<T>(
        &self,
        sql: &str,
        params: impl Params,
        map: fn(&Row) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(sql)?;
        let rows = stmt
            .query_map(params, map)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn save_state(&self, state: &CheckState) -> Result<()> {
        let json = if state.detail.len() > MAX_TEXT {
            json(&CheckState {
                detail: cap(&state.detail).to_owned(),
                ..state.clone()
            })?
        } else {
            json(state)?
        };
        self.execute(
            "INSERT OR REPLACE INTO states (name, state) VALUES (?1, ?2)",
            params![state.name, json],
        )?;
        Ok(())
    }

    pub fn state(&self, check: &str) -> Result<Option<CheckState>> {
        Ok(self
            .rows("SELECT state FROM states WHERE name = ?1", [check], |r| {
                from_json(r, 0)
            })?
            .pop())
    }

    /// Ordered by name.
    pub fn states(&self) -> Result<Vec<CheckState>> {
        self.rows("SELECT state FROM states ORDER BY name", [], |r| {
            from_json(r, 0)
        })
    }

    /// Drops states of checks no longer in the config.
    pub fn retain_states(&self, names: &[String]) -> Result<()> {
        let names = json(names)?;
        self.execute(
            "DELETE FROM states WHERE name NOT IN (SELECT value FROM json_each(?1))",
            [&names],
        )?;
        // A heartbeat added back later gets a fresh start time instead of being late at once.
        self.execute(
            "DELETE FROM heartbeats WHERE check_name NOT IN (SELECT value FROM json_each(?1))",
            [&names],
        )?;
        Ok(())
    }

    pub fn add_sample(&self, check: &str, sample: &Sample) -> Result<()> {
        self.execute(
            "INSERT INTO samples (check_name, time, healthy, detail, metric) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![check, sample.time, sample.healthy, cap(&sample.detail), sample.metric],
        )?;
        Ok(())
    }

    /// Oldest first. Thins evenly to at most `max_points`, always keeping unhealthy samples' neighbourhood visible.
    pub fn samples(&self, check: &str, since: i64, max_points: usize) -> Result<Vec<Sample>> {
        let max = i64::try_from(max_points.max(1))?;
        let (count, first, last): (i64, Option<i64>, Option<i64>) = self.conn().query_row(
            "SELECT count(*), min(time), max(time) FROM samples WHERE check_name = ?1 AND time >= ?2",
            params![check, since],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let (Some(first), Some(last)) = (first, last) else {
            return Ok(vec![]);
        };
        let map = |r: &Row| {
            Ok(Sample {
                time: r.get(0)?,
                healthy: r.get(1)?,
                detail: r.get(2)?,
                metric: r.get(3)?,
            })
        };
        if count <= max {
            return self.rows(
                "SELECT time, healthy, detail, metric FROM samples
                 WHERE check_name = ?1 AND time BETWEEN ?2 AND ?3 ORDER BY time, id LIMIT ?4",
                params![check, first, last, max],
                map,
            );
        }
        // With a lone min(), SQLite takes the other columns from the row that has the minimum,
        // so a bucket with any unhealthy sample shows one.
        self.rows(
            "SELECT time, healthy, detail, metric, min(healthy) FROM samples
             WHERE check_name = ?1 AND time BETWEEN ?2 AND ?3
             GROUP BY (time - ?2) * ?4 / (?3 - ?2 + 1) ORDER BY time",
            params![check, first, last, max],
            map,
        )
    }

    /// Percent of healthy samples since `since`, for each named check that has any.
    pub fn uptime(&self, checks: &[String], since: i64) -> Result<HashMap<String, f64>> {
        let rows = self.rows(
            "SELECT value, (SELECT 100.0 * avg(healthy) FROM samples WHERE check_name = value AND time >= ?2)
             FROM json_each(?1)",
            params![json(checks)?, since],
            |r| Ok((r.get(0)?, r.get::<_, Option<f64>>(1)?)),
        )?;
        Ok(rows
            .into_iter()
            .filter_map(|(name, uptime)| Some((name, uptime?)))
            .collect())
    }

    pub fn add_audit(&self, entry: &AuditEntry) -> Result<i64> {
        self.insert(
            "INSERT INTO audit (time, check_name, action, level, attempt, result, output, duration_ms, actor)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) RETURNING id",
            params![
                entry.time, entry.check, cap(&entry.action), entry.level, entry.attempt, json(&entry.result)?,
                cap(&entry.output), entry.duration_ms, entry.actor
            ],
        )
    }

    /// Newest first. `before` pages by id.
    pub fn audit(
        &self,
        check: Option<&str>,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<AuditEntry>> {
        self.rows(
            "SELECT id, time, check_name, action, level, attempt, result, output, duration_ms, actor FROM audit
             WHERE (?1 IS NULL OR check_name = ?1) AND id < ?2 ORDER BY id DESC LIMIT ?3",
            params![check, before.unwrap_or(i64::MAX), i64::try_from(limit)?],
            |r| {
                Ok(AuditEntry {
                    id: r.get(0)?,
                    time: r.get(1)?,
                    check: r.get(2)?,
                    action: r.get(3)?,
                    level: r.get(4)?,
                    attempt: r.get(5)?,
                    result: from_json(r, 6)?,
                    output: r.get(7)?,
                    duration_ms: r.get(8)?,
                    actor: r.get(9)?,
                })
            },
        )
    }

    pub fn request_approval(
        &self,
        check: &str,
        level: u32,
        actions: &[String],
        detail: &str,
        ttl_secs: i64,
    ) -> Result<Approval> {
        let now = now();
        self.approval_rows(
            "INSERT INTO approvals (check_name, level, actions, detail, status, requested_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING",
            "",
            params![check, level, json(actions)?, cap(detail), json(&ApprovalStatus::Pending)?, now, now.saturating_add(ttl_secs)],
        )?
        .pop()
        .context("approval was not stored")
    }

    pub fn approval(&self, id: i64) -> Result<Option<Approval>> {
        Ok(self
            .approval_rows("SELECT", "FROM approvals WHERE id = ?1", [id])?
            .pop())
    }

    /// The newest approval for this check that is pending or approved, if any.
    pub fn open_approval(&self, check: &str) -> Result<Option<Approval>> {
        let filter = r#"FROM approvals WHERE check_name = ?1 AND status IN ('"pending"', '"approved"') ORDER BY id DESC LIMIT 1"#;
        Ok(self.approval_rows("SELECT", filter, [check])?.pop())
    }

    /// Newest first.
    pub fn approvals(&self, limit: usize) -> Result<Vec<Approval>> {
        self.approval_rows(
            "SELECT",
            "FROM approvals ORDER BY id DESC LIMIT ?1",
            [i64::try_from(limit)?],
        )
    }

    /// Pending and unexpired, newest first.
    pub fn pending_approvals(&self) -> Result<Vec<Approval>> {
        let filter =
            r#"FROM approvals WHERE status = '"pending"' AND expires_at > ?1 ORDER BY id DESC"#;
        self.approval_rows("SELECT", filter, [now()])
    }

    /// Atomic: succeeds only while pending and unexpired; returns None otherwise.
    pub fn decide_approval(&self, id: i64, approve: bool, by: &str) -> Result<Option<Approval>> {
        let status = if approve {
            ApprovalStatus::Approved
        } else {
            ApprovalStatus::Denied
        };
        let mut decided = self.approval_rows(
            r#"UPDATE approvals SET status = ?2, decided_at = ?3, decided_by = ?4
               WHERE id = ?1 AND status = '"pending"' AND expires_at > ?3 RETURNING"#,
            "",
            params![id, json(&status)?, now(), by],
        )?;
        Ok(decided.pop())
    }

    /// Atomic approved -> used, only while unexpired. True for exactly one caller.
    pub fn use_approval(&self, id: i64) -> Result<bool> {
        let sql = r#"UPDATE approvals SET status = '"used"' WHERE id = ?1 AND status = '"approved"' AND expires_at > ?2"#;
        Ok(self.execute(sql, [id, now()])? == 1)
    }

    /// Closes open approvals of a check that recovered or was reset (marks them expired).
    pub fn cancel_approvals(&self, check: &str) -> Result<()> {
        self.execute(
            r#"UPDATE approvals SET status = '"expired"' WHERE check_name = ?1 AND status IN ('"pending"', '"approved"')"#,
            [check],
        )?;
        Ok(())
    }

    /// Marks overdue pending or approved ones expired and returns them.
    pub fn expire_approvals(&self) -> Result<Vec<Approval>> {
        self.approval_rows(
            r#"UPDATE approvals SET status = '"expired"'
               WHERE status IN ('"pending"', '"approved"') AND expires_at <= ?1 RETURNING"#,
            "",
            [now()],
        )
    }

    /// Runs `<before> <approval columns> <after>`.
    fn approval_rows(
        &self,
        before: &str,
        after: &str,
        params: impl Params,
    ) -> Result<Vec<Approval>> {
        self.rows(&format!("{before} {APPROVAL} {after}"), params, |r| {
            Ok(Approval {
                id: r.get(0)?,
                check: r.get(1)?,
                level: r.get(2)?,
                actions: from_json(r, 3)?,
                detail: r.get(4)?,
                status: from_json(r, 5)?,
                requested_at: r.get(6)?,
                expires_at: r.get(7)?,
                decided_at: r.get(8)?,
                decided_by: r.get(9)?,
            })
        })
    }

    pub fn add_maintenance(
        &self,
        reason: &str,
        checks: &[String],
        starts_at: i64,
        ends_at: i64,
        by: &str,
    ) -> Result<Maintenance> {
        let id = self.insert(
            "INSERT INTO maintenance (reason, checks, starts_at, ends_at, created_by) VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id",
            params![cap(reason), json(checks)?, starts_at, ends_at, by],
        )?;
        Ok(Maintenance {
            id,
            reason: cap(reason).into(),
            checks: checks.to_vec(),
            starts_at,
            ends_at,
            created_by: by.into(),
        })
    }

    /// Active and upcoming windows, soonest first.
    pub fn maintenance(&self) -> Result<Vec<Maintenance>> {
        self.rows(
            "SELECT id, reason, checks, starts_at, ends_at, created_by FROM maintenance WHERE ends_at > ?1 ORDER BY starts_at, id",
            [now()],
            |r| {
                Ok(Maintenance {
                    id: r.get(0)?,
                    reason: r.get(1)?,
                    checks: from_json(r, 2)?,
                    starts_at: r.get(3)?,
                    ends_at: r.get(4)?,
                    created_by: r.get(5)?,
                })
            },
        )
    }

    pub fn end_maintenance(&self, id: i64) -> Result<bool> {
        Ok(self.execute(
            "DELETE FROM maintenance WHERE id = ?1 AND ends_at > ?2",
            [id, now()],
        )? == 1)
    }

    pub fn add_request(&self, request: &Request) -> Result<()> {
        self.execute(
            "INSERT INTO requests (request) VALUES (?1)",
            [json(request)?],
        )?;
        Ok(())
    }

    /// Removes and returns all queued requests, oldest first.
    pub fn take_requests(&self) -> Result<Vec<Request>> {
        let mut rows: Vec<(i64, Request)> =
            self.rows("DELETE FROM requests RETURNING id, request", [], |r| {
                Ok((r.get(0)?, from_json(r, 1)?))
            })?;
        // RETURNING promises no order.
        rows.sort_by_key(|(id, _)| *id);
        Ok(rows.into_iter().map(|(_, request)| request).collect())
    }

    pub fn beat(&self, check: &str) -> Result<()> {
        self.execute(
            "INSERT INTO heartbeats (check_name, started_at, last_beat) VALUES (?1, ?2, ?2)
             ON CONFLICT (check_name) DO UPDATE SET last_beat = excluded.last_beat",
            params![check, now()],
        )?;
        Ok(())
    }

    pub fn last_beat(&self, check: &str) -> Result<Option<i64>> {
        Ok(self
            .rows(
                "SELECT last_beat FROM heartbeats WHERE check_name = ?1",
                [check],
                |r| r.get(0),
            )?
            .pop()
            .flatten())
    }

    /// When this heartbeat was first seen in the config, set on first call. A job is not late before then.
    pub fn heartbeat_start(&self, check: &str) -> Result<i64> {
        self.execute(
            "INSERT OR IGNORE INTO heartbeats (check_name, started_at) VALUES (?1, ?2)",
            params![check, now()],
        )?;
        Ok(self.conn().query_row(
            "SELECT started_at FROM heartbeats WHERE check_name = ?1",
            [check],
            |r| r.get(0),
        )?)
    }

    /// Last time an alert was sent for a cooldown key.
    pub fn last_alert(&self, key: &str) -> Result<Option<i64>> {
        Ok(self
            .conn()
            .query_row("SELECT time FROM cooldowns WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn set_last_alert(&self, key: &str) -> Result<()> {
        self.execute(
            "INSERT OR REPLACE INTO cooldowns (key, time) VALUES (?1, ?2)",
            params![key, now()],
        )?;
        Ok(())
    }

    pub fn add_alert(&self, event: &AlertEvent) -> Result<i64> {
        self.insert(
            "INSERT INTO alerts (time, event) VALUES (?1, ?2) RETURNING id",
            params![now(), event_json(event)?],
        )
    }

    pub fn alerts(&self, before: Option<i64>, limit: usize) -> Result<Vec<AlertRecord>> {
        self.rows(
            "SELECT id, time, event FROM alerts WHERE id < ?1 ORDER BY id DESC LIMIT ?2",
            params![before.unwrap_or(i64::MAX), i64::try_from(limit)?],
            |r| {
                Ok(AlertRecord {
                    id: r.get(0)?,
                    time: r.get(1)?,
                    event: from_json(r, 2)?,
                })
            },
        )
    }

    pub fn enqueue(&self, channel: &str, event: &AlertEvent) -> Result<()> {
        self.execute(
            "INSERT INTO outbox (channel, event, attempts, next_try_at) VALUES (?1, ?2, 0, ?3)",
            params![channel, event_json(event)?, now()],
        )?;
        Ok(())
    }

    /// Items due now, oldest first.
    pub fn due_deliveries(&self) -> Result<Vec<OutboxItem>> {
        self.rows(
            "SELECT id, channel, event, attempts, next_try_at FROM outbox WHERE next_try_at <= ?1 ORDER BY id",
            [now()],
            |r| Ok(OutboxItem { id: r.get(0)?, channel: r.get(1)?, event: from_json(r, 2)?, attempts: r.get(3)?, next_try_at: r.get(4)? }),
        )
    }

    pub fn delivered(&self, id: i64) -> Result<()> {
        self.execute("DELETE FROM outbox WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn retry_delivery(&self, id: i64, next_try_at: i64) -> Result<()> {
        self.execute(
            "UPDATE outbox SET attempts = attempts + 1, next_try_at = ?2 WHERE id = ?1",
            [id, next_try_at],
        )?;
        Ok(())
    }

    pub fn add_diagnosis(&self, check: &str, model: &str, text: &str) -> Result<Diagnosis> {
        let (time, text) = (now(), cap(text));
        let id = self.insert(
            "INSERT INTO diagnoses (time, check_name, model, text) VALUES (?1, ?2, ?3, ?4) RETURNING id",
            params![time, check, model, text],
        )?;
        Ok(Diagnosis {
            id,
            time,
            check: check.into(),
            model: model.into(),
            text: text.into(),
        })
    }

    /// Newest first.
    pub fn diagnoses(&self, check: &str, limit: usize) -> Result<Vec<Diagnosis>> {
        self.rows(
            "SELECT id, time, check_name, model, text FROM diagnoses WHERE check_name = ?1 ORDER BY id DESC LIMIT ?2",
            params![check, i64::try_from(limit)?],
            |r| Ok(Diagnosis { id: r.get(0)?, time: r.get(1)?, check: r.get(2)?, model: r.get(3)?, text: r.get(4)? }),
        )
    }

    /// Deletes samples, alerts, audit entries, closed approvals, old windows and diagnoses past retention.
    pub fn prune(&self, history_days: u32) -> Result<()> {
        let cutoff = now() - i64::from(history_days) * 86_400;
        for sql in [
            "DELETE FROM samples WHERE time < ?1",
            "DELETE FROM alerts WHERE time < ?1",
            "DELETE FROM audit WHERE time < ?1",
            r#"DELETE FROM approvals WHERE requested_at < ?1 AND status NOT IN ('"pending"', '"approved"')"#,
            "DELETE FROM maintenance WHERE ends_at < ?1",
            "DELETE FROM diagnoses WHERE time < ?1",
            "DELETE FROM cooldowns WHERE time < ?1",
        ] {
            self.execute(sql, [cutoff])?;
        }
        Ok(())
    }

    fn insert(&self, sql: &str, params: impl Params) -> Result<i64> {
        self.rows(sql, params, |r| r.get(0))?
            .pop()
            .context("row was not stored")
    }
}

/// Creates a directory only its owner can enter. An existing one is left as it is.
pub(crate) fn create_private_dir(dir: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(dir)
        .with_context(|| format!("create {}", dir.display()))
}

/// Creates the file 0600 before SQLite does; SQLite gives the WAL files the same mode.
#[cfg(unix)]
fn restrict_file(path: &Path) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn restrict_file(_: &Path) -> Result<()> {
    Ok(())
}

/// The first `MAX_TEXT` bytes, cut at a character boundary.
fn cap(text: &str) -> &str {
    let mut end = text.len().min(MAX_TEXT);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn event_json(event: &AlertEvent) -> Result<String> {
    json(&AlertEvent {
        detail: cap(&event.detail).into(),
        message: cap(&event.message).into(),
        ..event.clone()
    })
}

fn json<T: Serialize + ?Sized>(value: &T) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

fn from_json<T: DeserializeOwned>(row: &Row, column: usize) -> rusqlite::Result<T> {
    let text = row.get_ref(column)?.as_str()?;
    serde_json::from_str(text)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(column, Type::Text, Box::new(e)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Store {
        Store::in_memory().unwrap()
    }

    fn sample(time: i64, healthy: bool) -> Sample {
        Sample {
            time,
            healthy,
            detail: "d".into(),
            metric: Some(1.5),
        }
    }

    fn event() -> AlertEvent {
        AlertEvent {
            check: "a".into(),
            status: "unhealthy".into(),
            detail: "d".into(),
            time: "2026-01-01T00:00:00Z".into(),
            message: "m".into(),
            severity: Severity::Warning,
            host: "h".into(),
        }
    }

    fn entry(check: &str, time: i64) -> AuditEntry {
        AuditEntry {
            id: 0,
            time,
            check: check.into(),
            action: "true".into(),
            level: 1,
            attempt: 2,
            result: FixResult::DryRun,
            output: "o".into(),
            duration_ms: 3,
            actor: "agent".into(),
        }
    }

    #[test]
    fn states_round_trip_and_retain() {
        let s = store();
        for name in ["b", "a"] {
            s.save_state(&CheckState {
                name: name.into(),
                phase: Phase::GaveUp,
                ..Default::default()
            })
            .unwrap();
            s.beat(name).unwrap();
        }
        let a = CheckState {
            name: "a".into(),
            attempts: 2,
            detail: "é".repeat(MAX_TEXT),
            ..Default::default()
        };
        s.save_state(&a).unwrap();
        let states = s.states().unwrap();
        assert_eq!(
            states.iter().map(|s| &s.name[..]).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!((states[0].attempts, states[0].detail.len()), (2, MAX_TEXT));
        s.retain_states(&["b".into()]).unwrap();
        assert_eq!(s.state("a").unwrap(), None);
        assert_eq!(s.last_beat("a").unwrap(), None);
        assert_eq!(s.state("b").unwrap().unwrap().phase, Phase::GaveUp);
        assert!(s.last_beat("b").unwrap().is_some());
    }

    #[test]
    fn samples_thin_but_keep_unhealthy() {
        let s = store();
        for t in 0..1000 {
            s.add_sample("a", &sample(t, t != 777)).unwrap();
        }
        s.add_sample("b", &sample(5, false)).unwrap();
        let thin = s.samples("a", 0, 50).unwrap();
        assert_eq!(thin.len(), 50);
        assert!(thin.is_sorted_by_key(|s| s.time));
        assert_eq!(
            thin.iter()
                .filter(|s| !s.healthy)
                .map(|s| s.time)
                .collect::<Vec<_>>(),
            [777]
        );
        assert_eq!(s.samples("a", 990, 50).unwrap().len(), 10);
        assert!(s.samples("none", 0, 50).unwrap().is_empty());
        let uptime = s
            .uptime(&["a".into(), "b".into(), "none".into()], 0)
            .unwrap();
        assert!((uptime["a"] - 99.9).abs() < 1e-9);
        assert_eq!((uptime["b"], uptime.len()), (0.0, 2));
    }

    #[test]
    fn audit_and_alerts_page_by_id() {
        let s = store();
        for check in ["a", "b", "a"] {
            s.add_audit(&entry(check, 9)).unwrap();
            s.add_alert(&event()).unwrap();
        }
        let ids = |v: Vec<AuditEntry>| v.iter().map(|e| e.id).collect::<Vec<_>>();
        assert_eq!(ids(s.audit(None, None, 2).unwrap()), [3, 2]);
        assert_eq!(ids(s.audit(Some("a"), Some(3), 9).unwrap()), [1]);
        assert_eq!(
            s.audit(None, None, 1).unwrap()[0],
            AuditEntry {
                id: 3,
                ..entry("a", 9)
            }
        );
        let alerts = s.alerts(Some(3), 1).unwrap();
        assert_eq!((alerts[0].id, &alerts[0].event), (2, &event()));
    }

    #[test]
    fn approval_is_decided_and_used_once() {
        let s = store();
        let a = s
            .request_approval("a", 1, &["reboot".into()], "why", 60)
            .unwrap();
        assert_eq!(s.open_approval("a").unwrap().as_ref(), Some(&a));
        assert!(!s.use_approval(a.id).unwrap());
        let decided = s.decide_approval(a.id, true, "web").unwrap().unwrap();
        assert_eq!(
            (decided.status, decided.decided_by.as_deref()),
            (ApprovalStatus::Approved, Some("web"))
        );
        assert_eq!(s.decide_approval(a.id, false, "cli").unwrap(), None);
        assert!(s.use_approval(a.id).unwrap());
        assert!(!s.use_approval(a.id).unwrap());
        assert_eq!(s.open_approval("a").unwrap(), None);
    }

    #[test]
    fn expired_or_cancelled_approvals_stay_closed() {
        let s = store();
        let late = s.request_approval("a", 0, &[], "", 0).unwrap();
        assert_eq!(s.decide_approval(late.id, true, "web").unwrap(), None);
        assert!(s.pending_approvals().unwrap().is_empty());
        let expired = s.expire_approvals().unwrap();
        assert_eq!(
            (expired.len(), expired[0].status),
            (1, ApprovalStatus::Expired)
        );
        assert!(s.expire_approvals().unwrap().is_empty());

        let approved = s.request_approval("a", 0, &[], "", 60).unwrap();
        s.decide_approval(approved.id, true, "web")
            .unwrap()
            .unwrap();
        s.conn()
            .execute(
                "UPDATE approvals SET expires_at = 1 WHERE id = ?1",
                [approved.id],
            )
            .unwrap();
        assert!(!s.use_approval(approved.id).unwrap());

        let open = s.request_approval("b", 0, &[], "", 60).unwrap();
        s.cancel_approvals("b").unwrap();
        assert_eq!(s.decide_approval(open.id, true, "web").unwrap(), None);
    }

    /// Separate connections, as with the daemon and the CLI.
    #[test]
    fn races_have_one_winner() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let id = s.request_approval("a", 0, &[], "", 60).unwrap().id;
        let race = |f: fn(&Store, i64) -> bool| {
            std::thread::scope(|scope| {
                let threads: Vec<_> = (0..8)
                    .map(|_| scope.spawn(|| f(&Store::open(dir.path()).unwrap(), id)))
                    .collect();
                threads
                    .into_iter()
                    .map(|t| t.join().unwrap())
                    .filter(|won| *won)
                    .count()
            })
        };
        assert_eq!(
            race(|s, id| s.decide_approval(id, true, "x").unwrap().is_some()),
            1
        );
        assert_eq!(race(|s, id| s.use_approval(id).unwrap()), 1);
        s.add_request(&Request::RunNow("a".into())).unwrap();
        assert_eq!(race(|s, _| !s.take_requests().unwrap().is_empty()), 1);
    }

    #[test]
    fn reopening_keeps_data_and_rejects_newer_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let s = Store::open(&path).unwrap();
        s.add_audit(&entry("a", 1)).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o700);
            for file in ["autoops.db", "autoops.db-wal", "autoops.db-shm"] {
                assert_eq!(mode(&path.join(file)), 0o600, "{file}");
            }
        }
        drop(s);
        let s = Store::open(&path).unwrap();
        assert_eq!(s.audit(None, None, 9).unwrap().len(), 1);
        s.conn()
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        assert!(Store::open(&path).is_err());
    }

    #[test]
    fn maintenance_requests_and_heartbeats() {
        let s = store();
        let t = now();
        s.add_maintenance("old", &[], t - 20, t - 10, "web")
            .unwrap();
        let later = s
            .add_maintenance("later", &["a".into()], t + 50, t + 99, "web")
            .unwrap();
        let active = s.add_maintenance("now", &[], t, t + 99, "cli").unwrap();
        assert_eq!(s.maintenance().unwrap(), [active, later.clone()]);
        assert!(s.end_maintenance(later.id).unwrap());
        assert!(!s.end_maintenance(later.id).unwrap());

        let requests = [Request::RunNow("a".into()), Request::Reset("b".into())];
        requests.iter().for_each(|r| s.add_request(r).unwrap());
        assert_eq!(s.take_requests().unwrap(), requests);
        assert!(s.take_requests().unwrap().is_empty());

        assert_eq!(s.last_beat("h").unwrap(), None);
        s.conn()
            .execute("INSERT INTO heartbeats VALUES ('h', 5, NULL)", [])
            .unwrap();
        s.beat("h").unwrap();
        assert_eq!(s.heartbeat_start("h").unwrap(), 5);
        assert!(s.last_beat("h").unwrap().unwrap() >= t);
    }

    #[test]
    fn outbox_and_cooldown() {
        let s = store();
        assert_eq!(s.last_alert("k").unwrap(), None);
        s.set_last_alert("k").unwrap();
        assert!(s.last_alert("k").unwrap().is_some());
        s.enqueue("slack", &event()).unwrap();
        s.enqueue("email", &event()).unwrap();
        let due = s.due_deliveries().unwrap();
        assert_eq!(
            (due.len(), &due[0].channel[..], due[0].attempts),
            (2, "slack", 0)
        );
        s.delivered(due[0].id).unwrap();
        s.retry_delivery(due[1].id, now() + 60).unwrap();
        assert!(s.due_deliveries().unwrap().is_empty());
        s.retry_delivery(due[1].id, 0).unwrap();
        assert_eq!(s.due_deliveries().unwrap()[0].attempts, 2);
    }

    #[test]
    fn prune_keeps_open_approvals_and_active_windows() {
        let s = store();
        s.add_sample("a", &sample(1, true)).unwrap();
        s.add_sample("a", &sample(now(), true)).unwrap();
        s.add_audit(&entry("a", 1)).unwrap();
        s.add_diagnosis("a", "m", "t").unwrap();
        s.add_maintenance("old", &[], 1, 2, "web").unwrap();
        s.add_maintenance("active", &[], 1, now() + 60, "web")
            .unwrap();
        let pending = s.request_approval("a", 0, &[], "", 60).unwrap();
        let denied = s.request_approval("a", 0, &[], "", 60).unwrap();
        s.decide_approval(denied.id, false, "web").unwrap();
        s.conn()
            .execute_batch("UPDATE approvals SET requested_at = 1; UPDATE diagnoses SET time = 1")
            .unwrap();
        s.prune(30).unwrap();
        assert_eq!(s.samples("a", 0, 9).unwrap().len(), 1);
        assert!(s.audit(None, None, 9).unwrap().is_empty());
        assert!(s.diagnoses("a", 9).unwrap().is_empty());
        assert_eq!(
            s.approvals(9)
                .unwrap()
                .iter()
                .map(|a| a.id)
                .collect::<Vec<_>>(),
            [pending.id]
        );
        let windows: i64 = s
            .conn()
            .query_row("SELECT count(*) FROM maintenance", [], |r| r.get(0))
            .unwrap();
        assert_eq!(windows, 1);
    }

    #[test]
    fn survives_a_poisoned_lock() {
        let s = store();
        let other = s.clone();
        let _ = std::thread::spawn(move || {
            let _guard = other.conn();
            panic!("poison");
        })
        .join();
        assert!(s.states().unwrap().is_empty());
    }
}
