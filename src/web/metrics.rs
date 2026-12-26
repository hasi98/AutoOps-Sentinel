//! Prometheus text format: https://prometheus.io/docs/instrumenting/exposition_formats/
use super::{Error, api::Api, lock};
use crate::{
    model::{FixResult, Phase},
    store::Store,
};
use axum::{
    Router, extract::State, http::header::CONTENT_TYPE, response::IntoResponse, routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    fmt::{Display, Write},
    sync::Mutex,
};

const PHASES: [Phase; 6] = [
    Phase::Pending,
    Phase::Healthy,
    Phase::Failing,
    Phase::Unhealthy,
    Phase::AwaitingApproval,
    Phase::GaveUp,
];
const RESULTS: [FixResult; 6] = [
    FixResult::Succeeded,
    FixResult::Ineffective,
    FixResult::Failed,
    FixResult::DryRun,
    FixResult::Denied,
    FixResult::Expired,
];

pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/metrics", get(metrics))
        .with_state(api)
}

async fn metrics(State(api): State<Api>) -> Result<impl IntoResponse, Error> {
    Ok((
        [(CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
        render(&api)?,
    ))
}

#[derive(Default)]
struct Page(String);

impl Page {
    fn family(&mut self, name: &str, kind: &str, help: &str) {
        let _ = writeln!(self.0, "# HELP {name} {help}\n# TYPE {name} {kind}");
    }

    fn sample(&mut self, name: &str, labels: &[(&str, &str)], value: impl Display) {
        let labels: Vec<_> = labels
            .iter()
            .map(|(key, value)| format!("{key}=\"{}\"", escape(value)))
            .collect();
        let labels = match labels.join(",") {
            none if none.is_empty() => none,
            some => format!("{{{some}}}"),
        };
        let _ = writeln!(self.0, "{name}{labels} {value}");
    }
}

fn escape(label: &str) -> String {
    label
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn render(api: &Api) -> anyhow::Result<String> {
    let store = &api.app.store;
    let states: HashMap<_, _> = store
        .states()?
        .into_iter()
        .map(|state| (state.name.clone(), state))
        .collect();
    let checks: Vec<_> = api
        .checks
        .iter()
        .map(|(common, kind)| {
            let state = states.get(&common.name).cloned().unwrap_or_default();
            (common, kind.name(), state)
        })
        .collect();
    let ran = || checks.iter().filter(|(_, _, s)| s.phase != Phase::Pending);
    let mut page = Page::default();

    page.family(
        "autoops_build_info",
        "gauge",
        "The running version, as a label.",
    );
    page.sample(
        "autoops_build_info",
        &[("version", env!("CARGO_PKG_VERSION"))],
        1,
    );

    let name = "autoops_check_up";
    page.family(
        name,
        "gauge",
        "1 when the check passed on its last run, 0 when it failed. Missing until the first run.",
    );
    for (common, kind, state) in ran() {
        let up = u8::from(state.phase == Phase::Healthy);
        page.sample(name, &[("check", &common.name), ("kind", kind)], up);
    }

    let name = "autoops_check_phase";
    page.family(name, "gauge", "1 for the phase the check is in, else 0.");
    for (common, _, state) in &checks {
        for phase in PHASES {
            let labels = [("check", &common.name[..]), ("phase", &text(&phase))];
            page.sample(name, &labels, u8::from(state.phase == phase));
        }
    }

    let name = "autoops_check_value";
    page.family(
        name,
        "gauge",
        "The number the check measured; its unit depends on the kind.",
    );
    for (common, kind, state) in ran() {
        if let Some(value) = state.metric {
            page.sample(name, &[("check", &common.name), ("kind", kind)], value);
        }
    }

    let name = "autoops_check_last_run_timestamp_seconds";
    page.family(name, "gauge", "When the check last ran, in unix time.");
    for (common, _, state) in ran() {
        page.sample(name, &[("check", &common.name)], state.last_run);
    }

    let name = "autoops_check_consecutive_failures";
    page.family(name, "gauge", "How many times in a row the check failed.");
    for (common, _, state) in &checks {
        page.sample(name, &[("check", &common.name)], state.consecutive_failures);
    }

    let name = "autoops_fixes_total";
    page.family(name, "counter", "Fix steps by result.");
    let fixes = count_fixes(store)?;
    for (common, _, _) in &checks {
        let counted = fixes.get(&common.name);
        // A counter that starts at 0 lets Prometheus see its first increase.
        if counted.is_none() && common.levels().is_empty() {
            continue;
        }
        for result in RESULTS.map(|result| text(&result)) {
            let count = counted.and_then(|c| c.get(&result)).unwrap_or(&0);
            page.sample(name, &[("check", &common.name), ("result", &result)], count);
        }
    }

    let name = "autoops_pending_approvals";
    page.family(name, "gauge", "Fixes waiting for a decision.");
    page.sample(name, &[], store.pending_approvals()?.len());
    Ok(page.0)
}

fn text(value: &impl Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(text)) => text,
        _ => String::new(),
    }
}

/// Count by result, by check.
type Fixes = BTreeMap<String, BTreeMap<String, u64>>;

#[derive(Default, Deserialize, Serialize)]
struct Totals {
    /// Audit entries up to this id are counted.
    last: i64,
    fixes: Fixes,
}

/// Old audit entries are deleted, and a counter that goes down reads as a restart, so the totals
/// are kept apart and only new entries are added to them.
fn count_fixes(store: &Store) -> anyhow::Result<Fixes> {
    const KEY: &str = "metrics:fixes";
    static COUNTING: Mutex<()> = Mutex::new(());
    let _counting = lock(&COUNTING);
    let mut totals: Totals = store
        .setting(KEY)?
        .and_then(|saved| serde_json::from_str(&saved).ok())
        .unwrap_or_default();
    // Operator actions such as "pause" are entries too: succeeded, but no attempt at a fix.
    let new = store.rows(
        r#"SELECT check_name, result, count(*), max(id), sum(attempt > 0 OR result <> '"succeeded"')
           FROM audit WHERE id > ?1 GROUP BY check_name, result"#,
        [totals.last],
        |r| {
            let names: (String, String) = (r.get(0)?, r.get(1)?);
            Ok((names, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?))
        },
    )?;
    if new.is_empty() {
        return Ok(totals.fixes);
    }
    for ((check, result), last, count) in new {
        totals.last = totals.last.max(last);
        if count > 0 {
            let result = result.trim_matches('"').to_owned();
            *totals
                .fixes
                .entry(check)
                .or_default()
                .entry(result)
                .or_default() += count.unsigned_abs();
        }
    }
    store.set_setting(KEY, Some(&serde_json::to_string(&totals)?))?;
    Ok(totals.fixes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AuditEntry, now};

    #[test]
    fn labels_are_escaped() {
        let mut page = Page::default();
        page.sample("m", &[("a", "x\"\\\n"), ("b", "é")], 1.5);
        page.sample("m", &[], 2);
        assert_eq!(page.0, "m{a=\"x\\\"\\\\\\n\",b=\"é\"} 1.5\nm 2\n");
    }

    #[test]
    fn fixes_are_counted_once_and_outlive_the_audit_log() {
        let store = Store::in_memory().unwrap();
        let add = |attempt, result| {
            let entry = AuditEntry {
                id: 0,
                time: now(),
                check: "c".into(),
                action: "x".into(),
                level: 0,
                attempt,
                result,
                output: String::new(),
                duration_ms: 0,
                actor: "agent".into(),
            };
            store.add_audit(&entry).unwrap();
        };
        let count = |result: &str| {
            let fixes = count_fixes(&store).unwrap();
            fixes["c"].get(result).copied()
        };
        add(1, FixResult::Succeeded);
        add(0, FixResult::Succeeded); // an operator's action
        add(0, FixResult::Denied);
        assert_eq!((count("succeeded"), count("denied")), (Some(1), Some(1)));
        store.execute("DELETE FROM audit", []).unwrap();
        add(2, FixResult::Succeeded);
        assert_eq!((count("succeeded"), count("failed")), (Some(2), None));
    }
}
