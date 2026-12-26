//! What the daily summary and the Telegram bot's /status say.
use super::{new_event, schedule::clock, services::truncate};
use crate::{
    config::Config,
    model::{AlertEvent, CheckState, FixResult, Phase, Severity, now},
    store::Store,
};
use anyhow::Result;
use std::fmt::Write as _;

const DAY: i64 = 86_400;
/// Longest list; services cut messages of more than about 3000 characters.
const MAX_LINES: usize = 8;
const MAX_LINE: usize = 160;

pub(super) fn event(cfg: &Config, store: &Store) -> Result<AlertEvent> {
    let detail = text(cfg, store)?;
    Ok(new_event("daily", Severity::Info, "summary", &detail, ""))
}

fn text(cfg: &Config, store: &Store) -> Result<String> {
    let since = now() - DAY;
    let mut out = health(cfg, store)?;

    let fixes: Vec<_> = store
        .audit(None, None, 5000)?
        .into_iter()
        // Operator actions such as "pause" have no attempt number.
        .filter(|e| e.time >= since && e.attempt > 0)
        .filter_map(|e| {
            let result = match e.result {
                FixResult::Succeeded => "worked",
                FixResult::Ineffective => "did not help",
                FixResult::Failed => "failed",
                _ => return None,
            };
            Some(format!("{}: {} ({result})", e.check, e.action))
        })
        .collect();
    let _ = write!(out, "\n\nFixes run in the last 24 hours: {}", fixes.len());
    list(&mut out, &fixes);

    let alerts: Vec<i64> = store.rows(
        "SELECT count(*) FROM alerts WHERE time >= ?1 AND json_extract(event, '$.status') <> 'summary'",
        [since],
        |r| r.get(0),
    )?;
    let _ = write!(
        out,
        "\nAlerts in the last 24 hours: {}",
        alerts.first().unwrap_or(&0)
    );

    let mut uptimes: Vec<_> = store.uptime(&names(cfg), since)?.into_iter().collect();
    if !uptimes.is_empty() {
        uptimes.retain(|(_, percent)| *percent < 100.0);
        uptimes.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        uptimes.truncate(3);
        if uptimes.is_empty() {
            out.push_str("\nEvery check was healthy all day.");
        } else {
            out.push_str("\nLowest uptime in the last 24 hours:");
            let lines: Vec<_> = uptimes
                .iter()
                // Rounded down: 99.99 is not 100.
                .map(|(name, percent)| format!("{name}: {:.1}%", (percent * 10.0).floor() / 10.0))
                .collect();
            list(&mut out, &lines);
        }
    }
    Ok(out)
}

/// How many checks are healthy, what is not and since when.
pub(super) fn health(cfg: &Config, store: &Store) -> Result<String> {
    let names = names(cfg);
    let mut states = store.states()?;
    states.retain(|state| names.contains(&state.name));
    let healthy = states.iter().filter(|s| s.phase == Phase::Healthy).count();
    let mut out = format!("{healthy} of {} checks are healthy.", names.len());

    let mut problems = vec![];
    for state in &states {
        let phase = match state.phase {
            Phase::Pending | Phase::Healthy => continue,
            Phase::Failing | Phase::Unhealthy => "unhealthy",
            Phase::AwaitingApproval => "waiting for your approval",
            Phase::GaveUp => "needs a person",
        };
        problems.push(format!(
            "{}: {phase}, since {}. {}",
            state.name,
            clock(failing_since(store, state)?),
            state.detail
        ));
    }
    if !problems.is_empty() {
        out.push_str("\nNot healthy:");
        list(&mut out, &problems);
    }
    let waiting = names.len() - healthy - problems.len();
    if waiting > 0 {
        let _ = write!(out, "\nNot checked yet: {waiting}");
    }
    Ok(out)
}

/// The state only knows when its current phase began, such as giving up.
fn failing_since(store: &Store, state: &CheckState) -> Result<i64> {
    let first: Vec<Option<i64>> = store.rows(
        "SELECT min(time) FROM samples WHERE check_name = ?1 AND healthy = 0 AND time > ifnull(
             (SELECT max(time) FROM samples WHERE check_name = ?1 AND healthy = 1), 0)",
        [&state.name],
        |r| r.get(0),
    )?;
    Ok(first.into_iter().flatten().next().unwrap_or(state.since))
}

pub(super) fn names(cfg: &Config) -> Vec<String> {
    cfg.checks()
        .into_iter()
        .map(|(common, _)| common.name)
        .collect()
}

pub(super) fn list(out: &mut String, lines: &[String]) {
    for line in lines.iter().take(MAX_LINES) {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        let _ = write!(out, "\n- {}", truncate(&line, MAX_LINE));
    }
    if lines.len() > MAX_LINES {
        let _ = write!(out, "\n- and {} more", lines.len() - MAX_LINES);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AuditEntry, Sample};

    #[test]
    fn tells_what_happened() {
        let cfg = Config::parse(
            r#"{"tcp_checks":[
                {"name":"db","host":"127.0.0.1","port":1},{"name":"web","host":"127.0.0.1","port":2},
                {"name":"new","host":"127.0.0.1","port":3}]}"#,
        )
        .unwrap();
        let store = Store::in_memory().unwrap();
        let start = now() - 3600;
        for (name, phase) in [
            ("db", Phase::GaveUp),
            ("web", Phase::Healthy),
            ("removed", Phase::Unhealthy),
        ] {
            let state = CheckState {
                name: name.into(),
                phase,
                detail: "connection\nrefused".into(),
                since: now(),
                ..Default::default()
            };
            store.save_state(&state).unwrap();
        }
        for (check, offset, healthy) in [
            ("db", 0, true),
            ("db", 60, false),
            ("db", 120, false),
            ("web", 0, true),
        ] {
            let sample = Sample {
                time: start + offset,
                healthy,
                detail: String::new(),
                metric: None,
            };
            store.add_sample(check, &sample).unwrap();
        }
        for (action, attempt, result) in [
            ("restart db", 1, FixResult::Ineffective),
            ("pause 1h", 0, FixResult::Succeeded),
        ] {
            let entry = AuditEntry {
                id: 0,
                time: start,
                check: "db".into(),
                action: action.into(),
                level: 0,
                attempt,
                result,
                output: String::new(),
                duration_ms: 0,
                actor: "agent".into(),
            };
            store.add_audit(&entry).unwrap();
        }
        store
            .add_alert(&new_event("db", Severity::Critical, "gave_up", "", ""))
            .unwrap();
        store.add_alert(&event(&cfg, &store).unwrap()).unwrap();

        let expected = format!(
            "1 of 3 checks are healthy.\nNot healthy:\n- db: needs a person, since {}. connection refused\n\
             Not checked yet: 1\n\nFixes run in the last 24 hours: 1\n- db: restart db (did not help)\n\
             Alerts in the last 24 hours: 1\nLowest uptime in the last 24 hours:\n- db: 33.3%",
            clock(start + 60)
        );
        assert_eq!(text(&cfg, &store).unwrap(), expected);
    }

    #[test]
    fn long_lists_are_cut() {
        let mut out = String::new();
        list(&mut out, &vec!["x".repeat(500); 20]);
        assert_eq!(out.lines().count(), MAX_LINES + 2);
        assert!(out.ends_with("- and 12 more") && out.len() < 1500);
    }
}
