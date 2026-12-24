//! Runs fix steps: shell commands and built-in actions.
use crate::config::Step;
use std::time::Duration;

pub struct StepResult {
    pub ok: bool,
    /// Combined output, or the reason it failed. Shell failures read `command "x" failed: exit status 1: <output>`.
    pub text: String,
    pub duration_ms: i64,
}

/// The exact text shown in approvals, logs and the audit log.
pub fn describe(step: &Step) -> String { let _ = step; todo!() }

pub async fn run(step: &Step, timeout: Duration) -> StepResult { let _ = (step, timeout); todo!() }
