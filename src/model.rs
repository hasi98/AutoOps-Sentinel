//! Types shared by the engine, store, alerts and web API. All timestamps are unix seconds (UTC).
use serde::{Deserialize, Serialize};

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    #[default]
    Critical,
}

/// What a single run of a check found.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Outcome {
    pub healthy: bool,
    pub detail: String,
    /// Main numeric value (percent used, load, milliseconds, days left), charted in the dashboard.
    pub metric: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Not run yet.
    #[default]
    Pending,
    Healthy,
    /// Failing, but fewer than `fail_threshold` times in a row.
    Failing,
    /// Failing; a fix ran or is waiting for its backoff, or no fix is configured.
    Unhealthy,
    /// A fix is waiting for a human decision.
    AwaitingApproval,
    /// Every fix level was used up. Nothing more runs until the check recovers or is reset.
    GaveUp,
}

/// Persisted state of one check; it survives restarts so retry limits do too.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct CheckState {
    pub name: String,
    pub kind: String,
    pub severity: Severity,
    pub phase: Phase,
    pub detail: String,
    pub metric: Option<f64>,
    /// When the current phase began.
    pub since: i64,
    pub last_run: i64,
    pub consecutive_failures: u32,
    /// Index of the current fix level, and attempts already made at that level.
    pub level: u32,
    pub attempts: u32,
    /// No fix runs before this time (backoff).
    pub next_attempt_at: i64,
    /// An alert went out for the current incident, so recovery should be announced.
    pub alerted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub time: i64,
    pub healthy: bool,
    pub detail: String,
    pub metric: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FixResult {
    Succeeded,
    /// Commands ran but the check is still unhealthy.
    Ineffective,
    Failed,
    DryRun,
    Denied,
    Expired,
}

/// Audit log entry. Append-only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditEntry {
    /// Assigned by the store; 0 when inserting.
    pub id: i64,
    pub time: i64,
    pub check: String,
    /// The command or built-in action, or an operator action such as "pause".
    pub action: String,
    pub level: u32,
    pub attempt: u32,
    pub result: FixResult,
    pub output: String,
    pub duration_ms: i64,
    /// "agent", or who approved or requested it ("web", "cli").
    pub actor: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Denied,
    Expired,
    /// Approved and already run. An approval is used at most once.
    Used,
}

/// Permission for exactly the listed actions, for one check, for a limited time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Approval {
    pub id: i64,
    pub check: String,
    pub level: u32,
    pub actions: Vec<String>,
    pub detail: String,
    pub status: ApprovalStatus,
    pub requested_at: i64,
    pub expires_at: i64,
    pub decided_at: Option<i64>,
    pub decided_by: Option<String>,
}

/// A temporary window added from the web or CLI. An empty `checks` means every check.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Maintenance {
    pub id: i64,
    pub reason: String,
    pub checks: Vec<String>,
    pub starts_at: i64,
    pub ends_at: i64,
    pub created_by: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Diagnosis {
    pub id: i64,
    pub time: i64,
    pub check: String,
    pub model: String,
    pub text: String,
}

/// Wire format of an alert. The first five fields match the Go version's JSON, in order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlertEvent {
    pub check: String,
    /// unhealthy, remediation_failed, remediation_ineffective, remediated, approval_needed, gave_up, recovered,
    /// forecast, anomaly, server_silent, summary, group
    pub status: String,
    pub detail: String,
    /// RFC 3339, UTC.
    pub time: String,
    pub message: String,
    pub severity: Severity,
    pub host: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlertRecord {
    pub id: i64,
    pub time: i64,
    pub event: AlertEvent,
}

/// One pending delivery of one alert to one channel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutboxItem {
    pub id: i64,
    /// Channel name from `alert::channels`, such as "slack".
    pub channel: String,
    pub event: AlertEvent,
    pub attempts: u32,
    pub next_try_at: i64,
}

/// Operator requests, written by the web or CLI and consumed by the engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "request", content = "check")]
pub enum Request {
    RunNow(String),
    /// Forget attempts and level so fixing starts again.
    Reset(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Reads everything, changes nothing.
    Viewer,
    Admin,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct User {
    pub name: String,
    pub role: Role,
    pub created_at: i64,
}

/// What a server sends to its hub.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub host: String,
    pub version: String,
    /// Seconds until the next report is due.
    pub interval: i64,
    pub checks: Vec<CheckState>,
    pub pending_approvals: Vec<Approval>,
}

/// A server that reports to this hub.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Server {
    pub name: String,
    pub added_at: i64,
    /// 0 before the first report.
    pub last_seen: i64,
    pub report: Option<Report>,
}
