#![cfg(unix)]
//! The engine's state machine, driven one cycle at a time with real shell commands.
use autoops_sentinel::{alert::Alerter, config::Config, engine::Engine, model::*, store::Store};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc, time::Duration};
use tempfile::TempDir;

struct Bench {
    dir: TempDir,
    store: Store,
}

impl Bench {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            store: Store::in_memory().unwrap(),
        }
    }

    fn path(&self, name: &str) -> String {
        let path = self.dir.path().join(name).display().to_string();
        path.replace('\\', "/")
    }

    /// A command that leaves one line in `name` each time it runs.
    fn mark(&self, name: &str) -> String {
        format!("echo x >> {}", self.path(name))
    }

    fn marks(&self, name: &str) -> usize {
        std::fs::read_to_string(self.path(name))
            .unwrap_or_default()
            .lines()
            .count()
    }

    /// One check, healthy while the file "ok" exists. Backoff is off unless `check` sets it.
    fn engine(&self, check: Value) -> Engine {
        let mut full = json!({"name": "c", "command": format!("test -e {}", self.path("ok")), "backoff": "0s"});
        full.as_object_mut()
            .unwrap()
            .extend(check.as_object().unwrap().clone());
        self.engine_with(json!({"command_checks": [full]}))
    }

    fn engine_with(&self, cfg: Value) -> Engine {
        let cfg = Arc::new(Config::parse(&cfg.to_string()).unwrap());
        let alerter = Alerter::new(cfg.clone(), self.store.clone());
        Engine::new(cfg, self.store.clone(), alerter, false)
    }

    fn state(&self) -> CheckState {
        self.store.state("c").unwrap().unwrap()
    }

    /// Alert statuses, oldest first.
    fn alerts(&self) -> Vec<String> {
        self.store
            .alerts(None, 100)
            .unwrap()
            .into_iter()
            .rev()
            .map(|a| a.event.status)
            .collect()
    }

    /// Audit results, oldest first.
    fn audit(&self) -> Vec<FixResult> {
        self.store
            .audit(None, None, 100)
            .unwrap()
            .into_iter()
            .rev()
            .map(|e| e.result)
            .collect()
    }

    fn pending(&self) -> Approval {
        let approval = self
            .store
            .open_approval("c")
            .unwrap()
            .expect("an open approval");
        assert_eq!(approval.status, ApprovalStatus::Pending);
        approval
    }
}

#[tokio::test]
async fn waits_for_the_threshold() {
    let b = Bench::new();
    let engine = b.engine(json!({"fail_threshold": 3, "remediation": [b.mark("ran")]}));
    for failures in 1..3 {
        engine.run_once().await.unwrap();
        assert_eq!(
            (b.state().phase, b.state().consecutive_failures),
            (Phase::Failing, failures)
        );
    }
    assert_eq!(b.marks("ran"), 0);
    assert!(b.alerts().is_empty());
    engine.run_once().await.unwrap();
    assert_eq!(b.marks("ran"), 1);
}

#[tokio::test]
async fn a_fix_that_works_closes_the_incident() {
    let b = Bench::new();
    let engine = b.engine(
        json!({"remediation": [format!("touch {}", b.path("ok"))], "alert_on_remediate": true}),
    );
    engine.run_once().await.unwrap();
    engine.run_once().await.unwrap();
    let state = b.state();
    assert_eq!(
        (state.phase, state.attempts, state.alerted),
        (Phase::Healthy, 0, false)
    );
    assert_eq!(b.alerts(), ["remediated"]);
    assert_eq!(b.audit(), [FixResult::Succeeded]);
}

#[tokio::test]
async fn alerts_and_recovers_without_a_fix() {
    let b = Bench::new();
    let engine = b.engine(json!({}));
    engine.run_once().await.unwrap();
    std::fs::write(b.path("ok"), "").unwrap();
    engine.run_once().await.unwrap();
    engine.run_once().await.unwrap();
    assert_eq!(b.alerts(), ["unhealthy", "recovered"]);
}

#[tokio::test]
async fn escalates_then_gives_up() {
    let b = Bench::new();
    let engine = b.engine(json!({
        "remediation": [b.mark("first")],
        "max_attempts": 2,
        "escalation": [{"steps": [b.mark("second"), "exit 3", b.mark("never")]}],
    }));
    engine.run_once().await.unwrap();
    assert_eq!((b.state().level, b.state().attempts), (0, 1));
    engine.run_once().await.unwrap();
    assert_eq!((b.state().level, b.state().attempts), (1, 0));
    assert!(engine.run_once().await.is_err());
    assert_eq!(b.state().phase, Phase::GaveUp);
    engine.run_once().await.unwrap();
    assert_eq!(
        (b.marks("first"), b.marks("second"), b.marks("never")),
        (2, 1, 0)
    );
    // The cooldown holds back repeats.
    assert_eq!(
        b.alerts(),
        ["remediation_ineffective", "remediation_failed", "gave_up"]
    );
    assert_eq!(
        b.audit(),
        [
            FixResult::Ineffective,
            FixResult::Ineffective,
            FixResult::Succeeded,
            FixResult::Failed
        ]
    );
}

#[tokio::test]
async fn a_restart_keeps_attempts_and_backoff() {
    let b = Bench::new();
    let check = json!({"remediation": [b.mark("ran")], "backoff": "1h"});
    b.engine(check.clone()).run_once().await.unwrap();
    b.engine(check).run_once().await.unwrap();
    assert_eq!(b.marks("ran"), 1);
    assert_eq!(b.state().attempts, 1);
    assert!(b.state().next_attempt_at > now() + 3500);
}

#[tokio::test]
async fn an_approval_covers_one_attempt() {
    let b = Bench::new();
    let engine = b.engine(json!({"remediation": [b.mark("ran")], "approval": true}));
    engine.run_once().await.unwrap();
    engine.run_once().await.unwrap();
    assert_eq!(b.marks("ran"), 0);
    assert_eq!(b.state().phase, Phase::AwaitingApproval);
    assert_eq!(b.alerts(), ["approval_needed"]);

    let first = b.pending();
    b.store
        .decide_approval(first.id, true, "cli")
        .unwrap()
        .unwrap();
    engine.run_once().await.unwrap();
    assert_eq!(b.marks("ran"), 1);
    assert_eq!(
        b.store.approval(first.id).unwrap().unwrap().status,
        ApprovalStatus::Used
    );
    assert_eq!(b.store.audit(None, None, 1).unwrap()[0].actor, "cli");

    engine.run_once().await.unwrap();
    assert_eq!(b.marks("ran"), 1);
    assert_ne!(b.pending().id, first.id);
}

#[tokio::test]
async fn a_denied_fix_never_runs() {
    let b = Bench::new();
    let engine = b.engine(json!({"remediation": [b.mark("ran")], "approval": true}));
    engine.run_once().await.unwrap();
    b.store
        .decide_approval(b.pending().id, false, "cli")
        .unwrap()
        .unwrap();
    engine.run_once().await.unwrap();
    engine.run_once().await.unwrap();
    assert_eq!(b.marks("ran"), 0);
    assert_eq!(b.state().phase, Phase::GaveUp);
    assert_eq!(b.audit(), [FixResult::Denied]);
}

#[tokio::test]
async fn changed_actions_invalidate_an_approval() {
    let b = Bench::new();
    b.engine(json!({"remediation": [b.mark("old")], "approval": true}))
        .run_once()
        .await
        .unwrap();
    let old = b.pending();
    b.store
        .decide_approval(old.id, true, "cli")
        .unwrap()
        .unwrap();
    b.engine(json!({"remediation": [b.mark("new")], "approval": true}))
        .run_once()
        .await
        .unwrap();
    assert_eq!((b.marks("old"), b.marks("new")), (0, 0));
    assert_ne!(b.pending().id, old.id);
    assert_eq!(
        b.store.approval(old.id).unwrap().unwrap().status,
        ApprovalStatus::Expired
    );
}

#[tokio::test]
async fn maintenance_pauses_fixes_and_alerts() {
    let b = Bench::new();
    let engine = b.engine(json!({"remediation": [b.mark("ran")]}));
    let window = b
        .store
        .add_maintenance("upgrade", &["c".into()], now() - 1, now() + 600, "cli")
        .unwrap();
    engine.run_once().await.unwrap();
    assert_eq!(b.marks("ran"), 0);
    assert!(b.alerts().is_empty());
    assert_eq!(b.state().phase, Phase::Unhealthy);
    assert!(b.store.end_maintenance(window.id).unwrap());
    engine.run_once().await.unwrap();
    assert_eq!(b.marks("ran"), 1);
}

#[tokio::test]
async fn dry_run_only_records() {
    let b = Bench::new();
    let mut engine = b.engine(json!({"remediation": [b.mark("ran")], "approval": true}));
    engine.dry_run = true;
    engine.run_once().await.unwrap();
    engine.run_once().await.unwrap();
    assert_eq!(b.marks("ran"), 0);
    assert_eq!(b.state().attempts, 0);
    assert_eq!(b.audit(), [FixResult::DryRun]);
    assert!(b.store.approvals(10).unwrap().is_empty());
}

#[tokio::test]
async fn a_slow_fix_holds_up_other_fixes_but_not_other_checks() {
    let b = Bench::new();
    let slow = b.path("slow-running");
    let engine = b.engine_with(json!({"interval": "1s", "command_checks": [
        {"name": "slow", "command": "false", "remediation": [format!("touch {slow}; sleep 4; rm {slow}")]},
        {"name": "fix", "command": "false", "max_attempts": 1, "remediation": [format!("test ! -e {slow}")]},
        {"name": "fine", "command": b.mark("fine")},
    ]}));
    let _ = tokio::time::timeout(Duration::from_millis(3500), engine.run()).await;
    assert!(Path::new(&slow).exists());
    assert!(b.marks("fine") >= 3, "{}", b.marks("fine"));
    assert!(!b.audit().contains(&FixResult::Failed));
}

#[tokio::test]
async fn reset_and_decisions_are_picked_up_between_cycles() {
    let b = Bench::new();
    let engine =
        b.engine(json!({"remediation": [b.mark("ran")], "approval": true, "max_attempts": 1}));
    let operator = async {
        let wait_for = |phase| {
            let b = &b;
            async move {
                while b.store.state("c").unwrap().is_none_or(|s| s.phase != phase) {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        };
        wait_for(Phase::AwaitingApproval).await;
        b.store
            .decide_approval(b.pending().id, true, "web")
            .unwrap()
            .unwrap();
        wait_for(Phase::GaveUp).await;
        assert_eq!(b.marks("ran"), 1);
        b.store.add_request(&Request::Reset("c".into())).unwrap();
        wait_for(Phase::AwaitingApproval).await;
    };
    tokio::select! {
        result = engine.run() => panic!("engine stopped: {result:?}"),
        done = tokio::time::timeout(Duration::from_secs(15), operator) => done.expect("in time"),
    }
}

/// Healthy while the file named after it exists; its fix leaves a mark.
fn service(b: &Bench, name: &str, depends_on: &[&str]) -> Value {
    json!({
        "name": name, "command": format!("test -e {}", b.path(name)), "depends_on": depends_on,
        "remediation": [b.mark(&format!("{name}-fixed"))], "backoff": "0s",
    })
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let waiting = async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let waited = tokio::time::timeout(Duration::from_secs(10), waiting).await;
    waited.unwrap_or_else(|_| panic!("never happened: {what}"));
}

/// Runs the engine until `story` ends.
async fn during(engine: &Engine, story: impl Future<Output = ()>) {
    tokio::select! {
        result = engine.run() => panic!("engine stopped: {result:?}"),
        () = story => {}
    }
}

#[tokio::test]
async fn a_failing_dependency_holds_back_everything_behind_it() {
    let b = Bench::new();
    std::fs::write(b.path("api"), "").unwrap();
    let engine = b.engine_with(json!({"command_checks": [
        service(&b, "app", &["api"]), service(&b, "api", &["db"]), service(&b, "db", &[]),
    ]}));
    for _ in 0..2 {
        engine.run_once().await.unwrap();
    }
    assert_eq!((b.marks("app-fixed"), b.marks("db-fixed")), (0, 2));
    let app = b.store.state("app").unwrap().unwrap();
    assert_eq!(
        (app.phase, app.attempts, app.consecutive_failures),
        (Phase::Failing, 0, 0)
    );
    assert!(app.detail.ends_with("waiting for db to recover first"));
    let alerts = b.store.alerts(None, 100).unwrap();
    assert!(alerts.iter().all(|a| a.event.check == "db"));

    std::fs::write(b.path("db"), "").unwrap();
    engine.run_once().await.unwrap();
    let app = b.store.state("app").unwrap().unwrap();
    assert_eq!((b.marks("app-fixed"), app.attempts), (1, 1));
}

#[tokio::test]
async fn an_outage_the_dependency_has_not_noticed_yet_holds_back_too() {
    let b = Bench::new();
    let (up, seen) = (b.path("up"), b.path("seen"));
    std::fs::write(&up, "").unwrap();
    let engine = b.engine_with(json!({"interval": "1m", "command_checks": [
        {"name": "db", "command": format!("echo x >> {seen}; test -e {up}")},
        {"name": "app", "command": format!("sleep 1; test -e {up}"), "depends_on": ["db"],
         "remediation": [b.mark("app-fixed")]},
    ]}));
    let phase = |name| b.store.state(name).unwrap().map(|s| s.phase);
    during(&engine, async {
        wait_until("db runs", || phase("db") == Some(Phase::Healthy)).await;
        std::fs::remove_file(&up).unwrap();
        wait_until("app waits", || phase("app") == Some(Phase::Failing)).await;
        assert_eq!(phase("db"), Some(Phase::Unhealthy));
        assert_eq!(b.marks("seen"), 2);
        // The dependant follows at once, not a minute later.
        std::fs::write(&up, "").unwrap();
        b.store.add_request(&Request::RunNow("db".into())).unwrap();
        wait_until("app recovers", || phase("app") == Some(Phase::Healthy)).await;
    })
    .await;
    assert_eq!(b.marks("app-fixed"), 0);
    assert_eq!(b.alerts(), ["unhealthy", "recovered"]);
}

#[tokio::test]
async fn slow_paused_or_fixing_checks_do_not_block_a_dependant() {
    let b = Bench::new();
    b.store
        .add_maintenance("upgrade", &["db".into()], now() - 1, now() + 600, "cli")
        .unwrap();
    // "other" holds the fixing lock first, so "app" asks for fresh results while it holds the lock.
    let engine = b.engine_with(json!({"interval": "1m", "command_checks": [
        {"name": "db", "command": "sleep 1"},
        {"name": "app", "command": "false", "depends_on": ["db"], "remediation": [b.mark("app-fixed")]},
        {"name": "other", "command": "false", "remediation": ["sleep 2"]},
    ]}));
    during(
        &engine,
        wait_until("app is fixed", || b.marks("app-fixed") == 1),
    )
    .await;
}

#[tokio::test]
async fn reset_accepts_a_changed_file() {
    let b = Bench::new();
    std::fs::write(b.path("watched"), "new").unwrap();
    let key = autoops_sentinel::checks::file_key("f");
    b.store.set_setting(&key, Some("old")).unwrap();
    let engine = b.engine_with(json!({"file_checks": [{"name": "f", "path": b.path("watched")}]}));
    b.store.add_request(&Request::Reset("f".into())).unwrap();
    let old = || b.store.setting(&key).unwrap().as_deref() == Some("old");
    during(&engine, wait_until("the old hash is gone", || !old())).await;
}

#[tokio::test]
async fn an_unusual_value_only_alerts() {
    let b = Bench::new();
    for i in 0..300 {
        let sample = Sample {
            time: now() - 48 * 3600 + i * 570,
            healthy: true,
            detail: String::new(),
            metric: Some(40.0),
        };
        b.store.add_sample("c", &sample).unwrap();
    }
    let check = json!({"command": "echo 90", "anomaly": true, "remediation": [b.mark("ran")]});
    for _ in 0..5 {
        b.engine(check.clone()).run_once().await.unwrap();
    }
    assert_eq!(b.alerts(), ["anomaly"]);
    assert_eq!(
        (b.marks("ran"), b.state().alerted, b.state().phase),
        (0, false, Phase::Healthy)
    );
}
