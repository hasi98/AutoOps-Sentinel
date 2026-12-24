//! SQLite state, shared by the agent, web dashboard and CLI (which may be separate processes).
use crate::model::*;
use anyhow::Result;
use std::path::Path;

/// Cheap to clone. Calls are short and synchronous.
#[derive(Clone)]
pub struct Store {}

impl Store {
    /// Opens `<state_dir>/autoops.db`, creating the directory (0700) and schema if needed.
    pub fn open(state_dir: &Path) -> Result<Self> { let _ = state_dir; todo!() }
    pub fn in_memory() -> Result<Self> { todo!() }

    pub fn save_state(&self, state: &CheckState) -> Result<()> { let _ = state; todo!() }
    pub fn state(&self, check: &str) -> Result<Option<CheckState>> { let _ = check; todo!() }
    /// Ordered by name.
    pub fn states(&self) -> Result<Vec<CheckState>> { todo!() }
    /// Drops states of checks no longer in the config.
    pub fn retain_states(&self, names: &[String]) -> Result<()> { let _ = names; todo!() }

    pub fn add_sample(&self, check: &str, sample: &Sample) -> Result<()> { let _ = (check, sample); todo!() }
    /// Oldest first. Thins evenly to at most `max_points`, always keeping unhealthy samples' neighbourhood visible.
    pub fn samples(&self, check: &str, since: i64, max_points: usize) -> Result<Vec<Sample>> { let _ = (check, since, max_points); todo!() }

    pub fn add_audit(&self, entry: &AuditEntry) -> Result<i64> { let _ = entry; todo!() }
    /// Newest first. `before` pages by id.
    pub fn audit(&self, check: Option<&str>, before: Option<i64>, limit: usize) -> Result<Vec<AuditEntry>> { let _ = (check, before, limit); todo!() }

    pub fn request_approval(&self, check: &str, level: u32, actions: &[String], detail: &str, ttl_secs: i64) -> Result<Approval> { let _ = (check, level, actions, detail, ttl_secs); todo!() }
    pub fn approval(&self, id: i64) -> Result<Option<Approval>> { let _ = id; todo!() }
    /// The newest approval for this check that is pending or approved, if any.
    pub fn open_approval(&self, check: &str) -> Result<Option<Approval>> { let _ = check; todo!() }
    /// Newest first.
    pub fn approvals(&self, limit: usize) -> Result<Vec<Approval>> { let _ = limit; todo!() }
    /// Atomic: succeeds only while pending and unexpired; returns None otherwise.
    pub fn decide_approval(&self, id: i64, approve: bool, by: &str) -> Result<Option<Approval>> { let _ = (id, approve, by); todo!() }
    /// Atomic approved -> used, only while unexpired. True for exactly one caller.
    pub fn use_approval(&self, id: i64) -> Result<bool> { let _ = id; todo!() }
    /// Closes open approvals of a check that recovered or was reset (marks them expired).
    pub fn cancel_approvals(&self, check: &str) -> Result<()> { let _ = check; todo!() }
    /// Marks overdue pending or approved ones expired and returns them.
    pub fn expire_approvals(&self) -> Result<Vec<Approval>> { todo!() }

    pub fn add_maintenance(&self, reason: &str, checks: &[String], starts_at: i64, ends_at: i64, by: &str) -> Result<Maintenance> { let _ = (reason, checks, starts_at, ends_at, by); todo!() }
    /// Active and upcoming windows, soonest first.
    pub fn maintenance(&self) -> Result<Vec<Maintenance>> { todo!() }
    pub fn end_maintenance(&self, id: i64) -> Result<bool> { let _ = id; todo!() }

    pub fn add_request(&self, request: &Request) -> Result<()> { let _ = request; todo!() }
    /// Removes and returns all queued requests, oldest first.
    pub fn take_requests(&self) -> Result<Vec<Request>> { todo!() }

    pub fn beat(&self, check: &str) -> Result<()> { let _ = check; todo!() }
    pub fn last_beat(&self, check: &str) -> Result<Option<i64>> { let _ = check; todo!() }
    /// When this heartbeat was first seen in the config, set on first call. A job is not late before then.
    pub fn heartbeat_start(&self, check: &str) -> Result<i64> { let _ = check; todo!() }

    /// Last time an alert was sent for a cooldown key.
    pub fn last_alert(&self, key: &str) -> Result<Option<i64>> { let _ = key; todo!() }
    pub fn set_last_alert(&self, key: &str) -> Result<()> { let _ = key; todo!() }
    pub fn add_alert(&self, event: &AlertEvent) -> Result<i64> { let _ = event; todo!() }
    pub fn alerts(&self, before: Option<i64>, limit: usize) -> Result<Vec<AlertRecord>> { let _ = (before, limit); todo!() }

    pub fn enqueue(&self, channel: &str, event: &AlertEvent) -> Result<()> { let _ = (channel, event); todo!() }
    /// Items due now, oldest first.
    pub fn due_deliveries(&self) -> Result<Vec<OutboxItem>> { todo!() }
    pub fn delivered(&self, id: i64) -> Result<()> { let _ = id; todo!() }
    pub fn retry_delivery(&self, id: i64, next_try_at: i64) -> Result<()> { let _ = (id, next_try_at); todo!() }

    pub fn add_diagnosis(&self, check: &str, model: &str, text: &str) -> Result<Diagnosis> { let _ = (check, model, text); todo!() }
    /// Newest first.
    pub fn diagnoses(&self, check: &str, limit: usize) -> Result<Vec<Diagnosis>> { let _ = (check, limit); todo!() }

    /// Deletes samples, alerts, audit entries, closed approvals, old windows and diagnoses past retention.
    pub fn prune(&self, history_days: u32) -> Result<()> { let _ = history_days; todo!() }
}
