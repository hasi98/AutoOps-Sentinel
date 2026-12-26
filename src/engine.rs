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
    trends::Trends,
    warning,
};
use anyhow::{Result, anyhow};
use std::{
    collections::{HashMap, HashSet},
    sync::{self, Arc, PoisonError},
    time::Duration,
};
use tokio::{
    sync::{Mutex, mpsc, watch},
    task::JoinSet,
    time::{Instant, MissedTickBehavior, interval, interval_at},
};

const MAX_BACKOFF_SECS: i64 = 3600;
const PRUNE_EVERY: Duration = Duration::from_secs(3600);
/// Longest wait for a dependency's fresh result. Checks have timeouts, so this is a last resort.
const DEPENDENCY_WAIT: Duration = Duration::from_secs(120);

type Inboxes = HashMap<String, mpsc::UnboundedSender<Request>>;

#[derive(Clone)]
pub struct Engine {
    pub cfg: Arc<Config>,
    pub store: Store,
    pub alerter: Alerter,
    pub dry_run: bool,
    /// Held while fixing: fixes of different checks can interfere.
    fixing: Arc<Mutex<()>>,
    /// The newest states. Retry limits must hold even when the database can't be written.
    memory: Arc<sync::Mutex<HashMap<String, CheckState>>>,
    board: Arc<watch::Sender<Board>>,
}

/// What every check last found, for the checks that depend on it and for the watchdog.
#[derive(Default)]
struct Board {
    results: HashMap<String, Latest>,
    /// When a check or fix step last ended.
    progress: Option<Instant>,
}

#[derive(Clone, Copy)]
struct Latest {
    failing: bool,
    started: Instant,
    finished: Instant,
}

impl Board {
    fn failing(&self, check: &str) -> bool {
        self.results.get(check).is_some_and(|r| r.failing)
    }

    fn fresh(&self, check: &str, since: Instant) -> bool {
        self.results.get(check).is_some_and(|r| r.started >= since)
    }

    fn progressing(&self, now: Instant, limit: Duration) -> bool {
        self.progress.is_some_and(|at| now - at < limit)
            // A failing check may be waiting for the fixes of others, a healthy one only for itself.
            && (self.results.values()).all(|r| r.failing || now - r.finished < limit)
    }
}

impl Engine {
    pub fn new(cfg: Arc<Config>, store: Store, alerter: Alerter, dry_run: bool) -> Self {
        Self {
            cfg,
            store,
            alerter,
            dry_run,
            fixing: Arc::default(),
            memory: Arc::default(),
            board: Arc::default(),
        }
    }

    /// An engine for a changed config that keeps what this one knows. Stop this one first.
    pub fn reloaded(&self, cfg: Arc<Config>, store: Store, alerter: Alerter) -> Self {
        Self {
            memory: self.memory.clone(),
            ..Self::new(cfg, store, alerter, self.dry_run)
        }
    }

    /// Runs until the future is dropped.
    pub async fn run(&self) -> Result<()> {
        self.run_until(std::future::pending()).await
    }

    /// Runs until `stop` resolves, then lets a fix in progress finish.
    pub async fn run_until(&self, stop: impl Future<Output = ()>) -> Result<()> {
        let mut store_errors = StoreErrors::default();
        let names: Vec<_> = self
            .cfg
            .checks()
            .into_iter()
            .map(|(common, _)| common.name)
            .collect();
        store_errors.log(self.store.retain_states(&names));
        self.memory().retain(|name, _| names.contains(name));

        let start = Instant::now();
        let (inboxes, receivers): (Inboxes, Vec<_>) = names
            .into_iter()
            .map(|name| {
                let (tx, rx) = mpsc::unbounded_channel();
                ((name, tx), rx)
            })
            .unzip();
        let inboxes = Arc::new(inboxes);
        let mut tasks = JoinSet::new();
        for (worker, inbox) in self.workers(&inboxes).into_iter().zip(receivers) {
            tasks.spawn(worker.run(start, inbox));
        }

        let mut poll = interval(Duration::from_secs(1));
        poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut pruned: Option<Instant> = None;
        tokio::pin!(stop);
        loop {
            tokio::select! {
                // Workers never return, so one that ended has panicked. Exit and let systemd start over.
                Some(ended) = tasks.join_next() => {
                    return Err(ended.map_or_else(Into::into, |()| anyhow!("check task ended")));
                }
                () = &mut stop => {
                    let _no_fix_runs = self.fixing.lock().await;
                    // Also waits for the workers, so that the last state is saved.
                    tasks.shutdown().await;
                    return Ok(());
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

    /// One evaluation of every check, dependencies first. An error means handling some check failed.
    pub async fn run_once(&self) -> Result<()> {
        let mut result = self.expire_approvals();
        // Without inboxes nobody waits for a fresh result: what a check depends on has just run.
        let mut waiting = self.workers(&Arc::default());
        let mut done = HashSet::new();
        let mut tasks = JoinSet::new();
        loop {
            let ready = |w: &mut Worker| w.dependencies.iter().all(|d| done.contains(d));
            for mut worker in waiting.extract_if(.., ready) {
                tasks.spawn(async move {
                    let result = worker.evaluate().await;
                    (worker.common.name, result)
                });
            }
            let Some(ended) = tasks.join_next().await else {
                return result;
            };
            let evaluated = ended.map_or_else(
                |e| Err(e.into()),
                |(name, evaluated)| {
                    done.insert(name);
                    evaluated
                },
            );
            result = evaluated.and(result);
        }
    }

    /// Whether checks and fixes still complete. False until the first one has.
    pub fn progressing(&self) -> bool {
        let checks = self.cfg.checks();
        if checks.is_empty() {
            return true;
        }
        let longest = (checks.iter().map(|(_, kind)| kind_timeout(kind)))
            .fold(self.cfg.command_timeout.std(), Duration::max);
        // Some checks and built-in fixes run two programs in a row.
        let limit = self.cfg.interval.std() + 2 * longest + Duration::from_secs(30);
        self.board.borrow().progressing(Instant::now(), limit)
    }

    /// In the order of the config's checks.
    fn workers(&self, inboxes: &Arc<Inboxes>) -> Vec<Worker> {
        let checks = self.cfg.checks();
        let direct: HashMap<&str, &[String]> = checks
            .iter()
            .map(|(common, _)| (common.name.as_str(), common.depends_on.as_slice()))
            .collect();
        let dependencies: Vec<_> = checks
            .iter()
            .map(|(common, _)| {
                let mut all = vec![];
                add_dependencies(&common.name, &direct, &mut all);
                all
            })
            .collect();
        checks
            .into_iter()
            .zip(dependencies)
            .map(|((common, kind), dependencies)| {
                Worker::new(self.clone(), inboxes.clone(), dependencies, common, kind)
            })
            .collect()
    }

    fn memory(&self) -> sync::MutexGuard<'_, HashMap<String, CheckState>> {
        self.memory.lock().unwrap_or_else(PoisonError::into_inner)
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

/// Everything `check` depends on, directly or through others, deepest first.
/// The config has no circles, so this ends.
fn add_dependencies(check: &str, direct: &HashMap<&str, &[String]>, all: &mut Vec<String>) {
    for name in direct.get(check).copied().unwrap_or_default() {
        if !all.contains(name) {
            add_dependencies(name, direct, all);
            all.push(name.clone());
        }
    }
}

fn kind_timeout(kind: &Kind) -> Duration {
    match kind {
        Kind::Http(c) => c.timeout.std(),
        Kind::Tcp(c) => c.timeout.std(),
        Kind::Tls(c) => c.timeout.std(),
        Kind::Ping(c) => c.timeout.std(),
        Kind::Dns(c) => c.timeout.std(),
        Kind::Database(c) => c.timeout.std(),
        _ => Duration::ZERO,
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
    inboxes: Arc<Inboxes>,
    /// Direct and indirect, deepest first.
    dependencies: Vec<String>,
    common: Common,
    kind: Kind,
    levels: Vec<Level>,
    state: CheckState,
    trends: Trends,
    /// The last evaluation was held back by a failing dependency.
    held_back: bool,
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
    fn new(
        engine: Engine,
        inboxes: Arc<Inboxes>,
        dependencies: Vec<String>,
        common: Common,
        kind: Kind,
    ) -> Self {
        let known = engine.memory().get(&common.name).cloned();
        let saved = known.or_else(|| {
            engine.store.state(&common.name).unwrap_or_else(|e| {
                error!("load check state", "check" => common.name, "error" => format!("{e:#}"));
                None
            })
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
            trends: Trends::new(&common.name, &kind, common.anomaly, &engine.store),
            engine,
            inboxes,
            dependencies,
            held_back: false,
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
        let mut board = self.engine.board.subscribe();
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                Ok(()) = board.changed(), if self.held_back => {
                    board.borrow_and_update();
                    if self.failing_dependency().is_some() {
                        continue;
                    }
                }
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
        if self.failing_dependency().is_some() {
            return false;
        }
        let store = &self.engine.store;
        let closed = store
            .open_approval(&self.common.name)
            .is_ok_and(|open| open.is_none_or(|a| a.status != ApprovalStatus::Pending));
        closed && !self.in_maintenance()
    }

    fn reset(&mut self) {
        self.note(self.engine.store.cancel_approvals(&self.common.name));
        self.set_phase(Phase::Pending);
        self.clear_counters();
        if matches!(self.kind, Kind::File(_)) {
            // Accepts the file's present content.
            let key = checks::file_key(&self.common.name);
            self.note(self.engine.store.set_setting(&key, None));
        }
        self.save();
    }

    async fn evaluate(&mut self) -> Result<()> {
        let mut held = None;
        self.held_back = false;
        loop {
            let outcome = self.check().await;
            if outcome.healthy {
                info!("check healthy", "check" => self.common.name, "detail" => outcome.detail);
                self.recover(&outcome.detail, false);
                self.watch_trends(&outcome);
                break;
            }
            warning!("check unhealthy", "check" => self.common.name, "detail" => outcome.detail);
            self.state.consecutive_failures = self.state.consecutive_failures.saturating_add(1);
            self.refresh_dependencies().await;
            if let Some(dependency) = self.failing_dependency() {
                self.hold_back(&outcome.detail, &dependency);
                break;
            }
            let Some(fix) = self.plan(&outcome.detail) else {
                break;
            };
            self.save();
            let _guard = match held
                .take()
                .map_or_else(|| self.engine.fixing.clone().try_lock_owned(), Ok)
            {
                Ok(guard) => guard,
                Err(_) => {
                    // Another fix may repair this check too, or take long enough to change the picture.
                    held = Some(self.engine.fixing.clone().lock_owned().await);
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

    /// The deepest dependency whose latest run failed.
    fn failing_dependency(&self) -> Option<String> {
        let board = self.engine.board.borrow();
        self.dependencies
            .iter()
            .find(|name| board.failing(name))
            .cloned()
    }

    /// Before a fix or alert, runs dependencies again that were healthy: they may not have noticed
    /// the same outage yet. This can't deadlock, even while holding the fixing lock, because only a
    /// check whose latest run failed ever waits for that lock or for others.
    async fn refresh_dependencies(&self) {
        if self.dependencies.is_empty()
            || !self.about_to_act()
            || self.failing_dependency().is_some()
        {
            return;
        }
        let since = Instant::now();
        let mut board = self.engine.board.subscribe();
        for name in &self.dependencies {
            // Without an inbox this is `run_once`, where they have just run.
            let Some(inbox) = self.inboxes.get(name) else {
                return;
            };
            let _ = inbox.send(Request::RunNow(name.clone()));
        }
        let known = board.wait_for(|board| {
            let mut names = self.dependencies.iter();
            names.clone().any(|name| board.failing(name))
                || names.all(|name| board.fresh(name, since))
        });
        if tokio::time::timeout(DEPENDENCY_WAIT, known).await.is_err() {
            warning!("dependencies gave no result in time, going on without", "check" => self.common.name);
        }
    }

    /// Whether `plan` may run a fix or send an alert that is not a repeat.
    fn about_to_act(&self) -> bool {
        self.state.consecutive_failures >= self.common.fail_threshold
            && self.state.phase != Phase::GaveUp
            && !(self.levels.is_empty() && self.state.alerted)
            && !self.backing_off()
            && !self.in_maintenance()
    }

    fn hold_back(&mut self, detail: &str, dependency: &str) {
        info!("waiting for a dependency", "check" => self.common.name, "dependency" => dependency);
        self.held_back = true;
        self.state.detail = format!("{detail}; waiting for {dependency} to recover first");
        // Attempts stay counted, or a dependency that comes and goes would lift the retry limit.
        self.state.consecutive_failures = 0;
        if !matches!(self.state.phase, Phase::GaveUp | Phase::AwaitingApproval) {
            self.set_phase(Phase::Failing);
        }
    }

    fn watch_trends(&mut self, outcome: &Outcome) {
        let Some(metric) = outcome.metric.filter(|m| m.is_finite()) else {
            return;
        };
        if self.trends.enabled() && !self.in_maintenance() && self.failing_dependency().is_none() {
            let watched = self.trends.watch(&self.engine.alerter, metric);
            self.note(watched);
        }
    }

    fn in_maintenance(&self) -> bool {
        maintenance::active(&self.engine.cfg, &self.engine.store, &self.common.name).is_some()
    }

    /// A longer wait than the maximum means the clock was set back.
    fn backing_off(&self) -> bool {
        (1..=MAX_BACKOFF_SECS).contains(&(self.state.next_attempt_at - now()))
    }

    async fn check(&mut self) -> Outcome {
        let started = Instant::now();
        let Engine { cfg, store, .. } = &self.engine;
        let outcome = checks::run(
            &self.common.name,
            &self.kind,
            store,
            cfg.command_timeout.std(),
        )
        .await;
        let finished = Instant::now();
        self.engine.board.send_modify(|board| {
            board.progress = Some(finished);
            let latest = Latest {
                failing: !outcome.healthy,
                started,
                finished,
            };
            board.results.insert(self.common.name.clone(), latest);
        });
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
        if self.in_maintenance() {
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
        if self.backing_off() {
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
            (self.engine.board).send_modify(|board| board.progress = Some(Instant::now()));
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
        // A dependency can fail while a fix runs. Good news and approvals are not repeated later.
        let repeats = !matches!(status, "recovered" | "remediated" | "approval_needed");
        if repeats && self.failing_dependency().is_some() {
            return false;
        }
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
        let state = self.state.clone();
        self.engine.memory().insert(state.name.clone(), state);
        self.note(self.engine.store.save_state(&self.state));
    }

    /// Store and alert errors are reported at the end of the evaluation; they never stop it.
    fn note<T>(&mut self, result: Result<T>) -> Option<T> {
        result.map_err(|e| self.failure = Some(e)).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dependencies_are_listed_deepest_first() {
        let names = |list: &[&str]| list.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let (app, api, db) = (names(&["api", "cache"]), names(&["db"]), names(&["disk"]));
        let direct = HashMap::from([
            ("app", app.as_slice()),
            ("api", api.as_slice()),
            ("cache", api.as_slice()),
            ("db", db.as_slice()),
        ]);
        let mut all = vec![];
        add_dependencies("app", &direct, &mut all);
        assert_eq!(all, ["disk", "db", "api", "cache"]);
    }

    #[test]
    fn progress_ends_when_checks_stop() {
        let limit = Duration::from_secs(60);
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut board = Board::default();
        assert!(!board.progressing(start, limit));
        let mut report = |name: &str, failing, secs| {
            board.progress = Some(at(secs));
            let latest = Latest {
                failing,
                started: at(secs),
                finished: at(secs),
            };
            board.results.insert(name.into(), latest);
        };
        report("stuck", false, 0);
        report("waiting", true, 0);
        report("fine", false, 50);
        assert!(board.progressing(at(59), limit));
        // One healthy check no longer comes back, though another one does.
        assert!(!board.progressing(at(61), limit));
        board.results.remove("stuck");
        assert!(board.progressing(at(61), limit));
        assert!(!board.progressing(at(111), limit));
    }
}
