//! Runs checks, applies fixes level by level, and raises alerts.
use crate::{
    ai,
    alert::Alerter,
    checks,
    config::{Common, Config, Kind, Level},
    error, info, maintenance,
    model::{
        Approval, ApprovalStatus, AuditEntry, CheckState, FixResult, Outcome, Phase, Request,
        Sample, Severity, now,
    },
    remediate,
    store::Store,
    warning,
};
use anyhow::{Result, anyhow};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{
    sync::{Mutex, mpsc},
    task::JoinSet,
    time::{Instant, MissedTickBehavior, interval, interval_at},
};

const MAX_BACKOFF_SECS: i64 = 3600;
const PRUNE_EVERY: Duration = Duration::from_secs(3600);

#[derive(Clone)]
pub struct Engine {
    pub cfg: Arc<Config>,
    pub store: Store,
    pub alerter: Alerter,
    pub dry_run: bool,
}

impl Engine {
    /// Runs until the future is dropped.
    pub async fn run(&self) -> Result<()> {
        let mut store_errors = StoreErrors::default();
        let names: Vec<_> = self
            .cfg
            .checks()
            .into_iter()
            .map(|(common, _)| common.name)
            .collect();
        store_errors.log(self.store.retain_states(&names));
        info!("autoops sentinel started", "interval" => self.cfg.interval);

        let start = Instant::now();
        let mut inboxes = HashMap::new();
        let mut tasks = JoinSet::new();
        for worker in self.workers() {
            let (tx, rx) = mpsc::unbounded_channel();
            inboxes.insert(worker.common.name.clone(), tx);
            tasks.spawn(worker.run(start, rx));
        }

        let mut poll = interval(Duration::from_secs(1));
        poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut pruned: Option<Instant> = None;
        loop {
            tokio::select! {
                // Workers never return, so one that ended has panicked. Exit and let systemd start over.
                Some(ended) = tasks.join_next() => {
                    return Err(ended.map_or_else(Into::into, |()| anyhow!("check task ended")));
                }
                _ = poll.tick() => {}
            }
            store_errors.log(self.expire_approvals());
            for request in store_errors
                .log(self.store.take_requests())
                .unwrap_or_default()
            {
                let (Request::RunNow(check) | Request::Reset(check)) = &request;
                if let Some(inbox) = inboxes.get(check) {
                    let _ = inbox.send(request);
                }
            }
            if pruned.is_none_or(|at| at.elapsed() >= PRUNE_EVERY) {
                pruned = Some(Instant::now());
                store_errors.log(self.store.prune(self.cfg.history_days));
            }
        }
    }

    /// One evaluation of every check. An error means handling some check failed.
    pub async fn run_once(&self) -> Result<()> {
        let mut result = self.expire_approvals();
        let mut tasks = JoinSet::new();
        for mut worker in self.workers() {
            tasks.spawn(async move { worker.evaluate().await });
        }
        while let Some(done) = tasks.join_next().await {
            if let Err(e) = done.unwrap_or_else(|e| Err(e.into())) {
                result = Err(e);
            }
        }
        result
    }

    fn workers(&self) -> Vec<Worker> {
        let fixing = Arc::new(Mutex::new(()));
        self.cfg
            .checks()
            .into_iter()
            .map(|(common, kind)| Worker::new(self.clone(), fixing.clone(), common, kind))
            .collect()
    }

    fn expire_approvals(&self) -> Result<()> {
        for approval in self.store.expire_approvals()? {
            self.store.add_audit(&AuditEntry {
                id: 0,
                time: now(),
                check: approval.check,
                action: approval.actions.join("; "),
                level: approval.level,
                attempt: 0,
                result: FixResult::Expired,
                output: String::new(),
                duration_ms: 0,
                actor: "agent".into(),
            })?;
        }
        Ok(())
    }
}

/// Logs a store error once, not every second while it lasts.
#[derive(Default)]
struct StoreErrors(Option<String>);

impl StoreErrors {
    fn log<T>(&mut self, result: Result<T>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(e) => {
                let text = format!("{e:#}");
                if self.0.as_ref() != Some(&text) {
                    error!("store error", "error" => text);
                    self.0 = Some(text);
                }
                None
            }
        }
    }
}

/// Owns one check, so it is never evaluated twice at once. The state stays in memory too:
/// retry limits must hold even when the database can't be written.
struct Worker {
    engine: Engine,
    /// Held while fixing: fixes of different checks can interfere.
    fixing: Arc<Mutex<()>>,
    common: Common,
    kind: Kind,
    levels: Vec<Level>,
    state: CheckState,
    /// What went wrong in the current evaluation, if anything.
    failure: Option<anyhow::Error>,
}

/// A fix that may run now.
struct Fix {
    level: Level,
    actions: Vec<String>,
    approval: Option<Approval>,
}

enum Permission {
    Granted(Approval),
    Denied(Approval),
    Waiting,
}

impl Worker {
    fn new(engine: Engine, fixing: Arc<Mutex<()>>, common: Common, kind: Kind) -> Self {
        let saved = engine.store.state(&common.name).unwrap_or_else(|e| {
            error!("load check state", "check" => common.name, "error" => format!("{e:#}"));
            None
        });
        let state = CheckState {
            name: common.name.clone(),
            kind: kind.name().into(),
            severity: common.severity,
            ..saved.unwrap_or_else(|| CheckState {
                since: now(),
                ..Default::default()
            })
        };
        Self {
            engine,
            fixing,
            levels: common.levels(),
            common,
            kind,
            state,
            failure: None,
        }
    }

    async fn run(mut self, start: Instant, mut inbox: mpsc::UnboundedReceiver<Request>) {
        let mut tick = interval_at(start, self.engine.cfg.interval.std());
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut poll = interval(Duration::from_secs(1));
        poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                Some(request) = inbox.recv() => {
                    let mut reset = matches!(request, Request::Reset(_));
                    while let Ok(request) = inbox.try_recv() {
                        reset |= matches!(request, Request::Reset(_));
                    }
                    if reset {
                        self.reset();
                    }
                }
                _ = poll.tick(), if self.state.phase == Phase::AwaitingApproval => {
                    if !self.approval_closed() {
                        continue;
                    }
                }
            }
            // Already logged.
            let _ = self.evaluate().await;
        }
    }

    /// The approval was decided or ran out, and acting on that is allowed now.
    fn approval_closed(&self) -> bool {
        let store = &self.engine.store;
        let closed = store
            .open_approval(&self.common.name)
            .is_ok_and(|open| open.is_none_or(|a| a.status != ApprovalStatus::Pending));
        closed && maintenance::active(&self.engine.cfg, store, &self.common.name).is_none()
    }

    fn reset(&mut self) {
        self.note(self.engine.store.cancel_approvals(&self.common.name));
        self.set_phase(Phase::Pending);
        self.clear_counters();
        self.save();
    }

    async fn evaluate(&mut self) -> Result<()> {
        let mut held = None;
        loop {
            let outcome = self.check().await;
            if outcome.healthy {
                info!("check healthy", "check" => self.common.name, "detail" => outcome.detail);
                self.recover(&outcome.detail, false);
                break;
            }
            warning!("check unhealthy", "check" => self.common.name, "detail" => outcome.detail);
            self.state.consecutive_failures = self.state.consecutive_failures.saturating_add(1);
            let Some(fix) = self.plan(&outcome.detail) else {
                break;
            };
            self.save();
            let _guard = match held
                .take()
                .map_or_else(|| self.fixing.clone().try_lock_owned(), Ok)
            {
                Ok(guard) => guard,
                Err(_) => {
                    // Another fix may repair this check too, or take long enough to change the picture.
                    held = Some(self.fixing.clone().lock_owned().await);
                    continue;
                }
            };
            self.fix(fix, &outcome.detail).await;
            break;
        }
        self.save();
        match self.failure.take() {
            Some(e) => {
                error!("unhealthy check handling failed", "check" => self.common.name, "error" => format!("{e:#}"));
                Err(e)
            }
            None => Ok(()),
        }
    }

    async fn check(&mut self) -> Outcome {
        let Engine { cfg, store, .. } = &self.engine;
        let outcome = checks::run(
            &self.common.name,
            &self.kind,
            store,
            cfg.command_timeout.std(),
        )
        .await;
        self.state.last_run = now();
        self.state.detail = outcome.detail.clone();
        self.state.metric = outcome.metric;
        let sample = Sample {
            time: self.state.last_run,
            healthy: outcome.healthy,
            detail: outcome.detail.clone(),
            metric: outcome.metric,
        };
        self.note(self.engine.store.add_sample(&self.common.name, &sample));
        outcome
    }

    fn recover(&mut self, detail: &str, fixed: bool) {
        let announced = fixed
            && self.common.alert_on_remediate
            && self.alert(
                Severity::Info,
                "remediated",
                detail,
                "remediation commands completed",
            );
        if self.state.alerted && !announced {
            self.alert(
                Severity::Info,
                "recovered",
                detail,
                "check is healthy again",
            );
        }
        if self.state.phase != Phase::Healthy {
            self.note(self.engine.store.cancel_approvals(&self.common.name));
        }
        self.set_phase(Phase::Healthy);
        self.clear_counters();
        self.state.alerted = false;
    }

    /// Updates the state of a failing check. Returns the fix to run now, if any.
    fn plan(&mut self, detail: &str) -> Option<Fix> {
        if self.state.consecutive_failures < self.common.fail_threshold {
            self.set_phase(Phase::Failing);
            return None;
        }
        if maintenance::active(&self.engine.cfg, &self.engine.store, &self.common.name).is_some() {
            if !matches!(self.state.phase, Phase::GaveUp | Phase::AwaitingApproval) {
                self.set_phase(Phase::Unhealthy);
            }
            return None;
        }
        if self.levels.is_empty() {
            self.set_phase(Phase::Unhealthy);
            self.alert(
                self.common.severity,
                "unhealthy",
                detail,
                "check is unhealthy and has no remediation configured",
            );
            return None;
        }
        if self.state.phase == Phase::GaveUp {
            self.alert_gave_up(detail);
            return None;
        }
        // A longer wait than the maximum means the clock was set back.
        if (1..=MAX_BACKOFF_SECS).contains(&(self.state.next_attempt_at - now())) {
            self.set_phase(Phase::Unhealthy);
            return None;
        }
        while self.state.phase != Phase::GaveUp {
            let Some(level) = self.levels.get(self.state.level as usize).cloned() else {
                self.give_up(detail);
                break;
            };
            if level.attempts > 0 && self.state.attempts >= level.attempts {
                self.next_level(detail);
                continue;
            }
            let actions: Vec<_> = level.steps.iter().map(remediate::describe).collect();
            if self.engine.dry_run {
                self.set_phase(Phase::Unhealthy);
                self.log_dry_run(&actions);
                break;
            }
            if !level.approval {
                self.set_phase(Phase::Unhealthy);
                return Some(Fix {
                    level,
                    actions,
                    approval: None,
                });
            }
            match self.permission(&actions, detail) {
                Permission::Granted(approval) => {
                    return Some(Fix {
                        level,
                        actions,
                        approval: Some(approval),
                    });
                }
                Permission::Waiting => break,
                Permission::Denied(approval) => {
                    let by = approval.decided_by.unwrap_or_default();
                    self.audit(actions.join("; "), FixResult::Denied, String::new(), 0, &by);
                    self.next_level(detail);
                }
            }
        }
        None
    }

    fn log_dry_run(&mut self, actions: &[String]) {
        for action in actions {
            info!("dry-run remediation", "check" => self.common.name, "command" => action);
        }
        let Some(last) = self.note(self.engine.store.audit(Some(&self.common.name), None, 1))
        else {
            return;
        };
        // Once per incident, not on every cycle.
        if last
            .first()
            .is_some_and(|e| e.result == FixResult::DryRun && e.time >= self.state.since)
        {
            return;
        }
        for action in actions {
            self.audit(action.clone(), FixResult::DryRun, String::new(), 0, "agent");
        }
    }

    fn permission(&mut self, actions: &[String], detail: &str) -> Permission {
        let store = self.engine.store.clone();
        let level = self.state.level;
        let current = |a: &Approval| a.level == level && a.actions == actions;
        let Some(open) = self.note(store.open_approval(&self.common.name)) else {
            return Permission::Waiting;
        };
        match open {
            Some(approval) if !current(&approval) => {
                if self
                    .note(store.cancel_approvals(&self.common.name))
                    .is_none()
                {
                    return Permission::Waiting;
                }
            }
            Some(approval) if approval.status == ApprovalStatus::Approved => {
                return Permission::Granted(approval);
            }
            Some(_) => {
                self.set_phase(Phase::AwaitingApproval);
                return Permission::Waiting;
            }
            None if self.state.phase == Phase::AwaitingApproval => {
                let Some(all) = self.note(store.approvals(1000)) else {
                    return Permission::Waiting;
                };
                match all
                    .into_iter()
                    .find(|a| a.check == self.common.name)
                    .filter(current)
                {
                    Some(approval) if approval.status == ApprovalStatus::Denied => {
                        return Permission::Denied(approval);
                    }
                    Some(approval) if approval.status == ApprovalStatus::Expired => {
                        self.set_phase(Phase::Unhealthy);
                        self.state.next_attempt_at =
                            approval.expires_at.min(now()) + self.backoff(1);
                        if self.state.next_attempt_at > now() {
                            return Permission::Waiting;
                        }
                    }
                    _ => {}
                }
            }
            None => {}
        }
        self.request_approval(actions, detail);
        Permission::Waiting
    }

    fn request_approval(&mut self, actions: &[String], detail: &str) {
        let ttl = self.engine.cfg.approval_ttl.as_secs();
        let requested = self.engine.store.request_approval(
            &self.common.name,
            self.state.level,
            actions,
            detail,
            ttl,
        );
        let Some(approval) = self.note(requested) else {
            return;
        };
        self.set_phase(Phase::AwaitingApproval);
        let message = format!(
            "approval needed to run: {}. Decide in the dashboard or with: autoops-sentinel approve {id} (or deny {id})",
            actions.join("; "),
            id = approval.id,
        );
        self.alert(self.common.severity, "approval_needed", detail, &message);
    }

    async fn fix(&mut self, fix: Fix, detail: &str) {
        let mut actor = "agent".to_owned();
        if let Some(approval) = fix.approval {
            match self.note(self.engine.store.use_approval(approval.id)) {
                Some(true) => actor = approval.decided_by.unwrap_or_default(),
                Some(false) => {
                    if self
                        .note(self.engine.store.cancel_approvals(&self.common.name))
                        .is_some()
                    {
                        self.request_approval(&fix.actions, detail);
                    }
                    return;
                }
                None => return,
            }
        }

        // Counted before it runs: a fix that reboots the machine or kills this agent must not repeat forever.
        self.set_phase(Phase::Unhealthy);
        self.state.attempts = self.state.attempts.saturating_add(1);
        self.state.next_attempt_at = now() + self.backoff(self.state.attempts);
        self.save();

        let timeout = self.engine.cfg.command_timeout.std();
        // The last step is audited after the check ran again, which decides its result.
        let mut unaudited: Option<(String, remediate::StepResult)> = None;
        for (step, action) in fix.level.steps.iter().zip(fix.actions) {
            if let Some((action, done)) = unaudited.take() {
                self.audit(
                    action,
                    FixResult::Succeeded,
                    done.text,
                    done.duration_ms,
                    &actor,
                );
            }
            let done = remediate::run(step, timeout).await;
            if !done.ok {
                self.audit(
                    action,
                    FixResult::Failed,
                    done.text.clone(),
                    done.duration_ms,
                    &actor,
                );
                self.alert(
                    self.common.severity,
                    "remediation_failed",
                    detail,
                    &done.text,
                );
                self.failure = Some(anyhow!(done.text));
                self.attempt_failed(&fix.level, detail);
                return;
            }
            info!("remediation completed", "check" => self.common.name, "command" => action, "output" => done.text);
            unaudited = Some((action, done));
        }

        let after = self.check().await;
        if let Some((action, done)) = unaudited {
            let result = if after.healthy {
                FixResult::Succeeded
            } else {
                FixResult::Ineffective
            };
            self.audit(action, result, done.text, done.duration_ms, &actor);
        }
        if after.healthy {
            info!("remediation restored check", "check" => self.common.name, "detail" => after.detail);
            self.recover(&after.detail, true);
        } else {
            self.alert(
                self.common.severity,
                "remediation_ineffective",
                &after.detail,
                "remediation commands completed but the check is still unhealthy",
            );
            self.attempt_failed(&fix.level, &after.detail);
        }
    }

    fn attempt_failed(&mut self, level: &Level, detail: &str) {
        self.state.next_attempt_at = now() + self.backoff(self.state.attempts);
        if level.attempts > 0 && self.state.attempts >= level.attempts {
            self.next_level(detail);
        }
    }

    fn next_level(&mut self, detail: &str) {
        if self.state.level as usize + 1 < self.levels.len() {
            self.state.level += 1;
            self.state.attempts = 0;
            self.set_phase(Phase::Unhealthy);
        } else {
            self.give_up(detail);
        }
    }

    fn give_up(&mut self, detail: &str) {
        self.set_phase(Phase::GaveUp);
        self.alert_gave_up(detail);
        self.save();
        let Engine { cfg, store, .. } = self.engine.clone();
        if cfg.ai.enabled && cfg.ai.auto {
            let check = self.common.name.clone();
            tokio::spawn(async move {
                if let Err(e) = ai::diagnose(&cfg, &store, &check).await {
                    error!("diagnosis failed", "check" => check, "error" => format!("{e:#}"));
                }
            });
        }
    }

    fn alert_gave_up(&mut self, detail: &str) {
        self.alert(
            Severity::Critical,
            "gave_up",
            detail,
            "no fixes are left to try; the check needs a person",
        );
    }

    fn backoff(&self, attempts: u32) -> i64 {
        let doublings = attempts.saturating_sub(1).min(12);
        self.common
            .backoff
            .as_secs()
            .max(0)
            .saturating_mul(1 << doublings)
            .min(MAX_BACKOFF_SECS)
    }

    fn clear_counters(&mut self) {
        self.state.consecutive_failures = 0;
        self.state.level = 0;
        self.state.attempts = 0;
        self.state.next_attempt_at = 0;
    }

    fn set_phase(&mut self, phase: Phase) {
        if self.state.phase != phase {
            self.state.phase = phase;
            self.state.since = now();
        }
    }

    /// Returns whether it was sent rather than held back by the cooldown.
    fn alert(&mut self, severity: Severity, status: &str, detail: &str, message: &str) -> bool {
        let sent = self
            .engine
            .alerter
            .send(&self.common.name, severity, status, detail, message);
        let sent = self.note(sent).unwrap_or(false);
        self.state.alerted |= sent;
        sent
    }

    fn audit(
        &mut self,
        action: String,
        result: FixResult,
        output: String,
        duration_ms: i64,
        actor: &str,
    ) {
        let entry = AuditEntry {
            id: 0,
            time: now(),
            check: self.common.name.clone(),
            action,
            level: self.state.level,
            attempt: self.state.attempts,
            result,
            output,
            duration_ms,
            actor: actor.into(),
        };
        self.note(self.engine.store.add_audit(&entry));
    }

    fn save(&mut self) {
        self.note(self.engine.store.save_state(&self.state));
    }

    /// Store and alert errors are reported at the end of the evaluation; they never stop it.
    fn note<T>(&mut self, result: Result<T>) -> Option<T> {
        result.map_err(|e| self.failure = Some(e)).ok()
    }
}
