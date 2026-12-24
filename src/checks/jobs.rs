//! Checks for scheduled jobs and custom commands.
use super::{first_line, outcome, unhealthy};
use crate::{
    config::{Command, Heartbeat},
    exec,
    model::{Outcome, now},
    store::Store,
};
use std::time::Duration;

pub fn heartbeat(name: &str, cfg: &Heartbeat, store: &Store) -> Outcome {
    let beats = store
        .heartbeat_start(name)
        .and_then(|start| Ok((start, store.last_beat(name)?)));
    match beats {
        Ok((start, last)) => judge_heartbeat(cfg, start, last, now()),
        Err(e) => unhealthy(format!("cannot read heartbeats: {e:#}")),
    }
}

fn judge_heartbeat(cfg: &Heartbeat, start: i64, last: Option<i64>, now: i64) -> Outcome {
    let due = last
        .unwrap_or(start)
        .saturating_add(cfg.period.as_secs())
        .saturating_add(cfg.grace.as_secs());
    let late = now > due;
    let seen = match last {
        Some(last) => format!("last seen {} ago", human(now - last)),
        None => "never seen".into(),
    };
    let deadline = if late {
        format!("late by {}", human(now - due))
    } else {
        format!("due within {}", human(due - now))
    };
    outcome(
        !late,
        format!("{seen}, {deadline}"),
        last.map(|last| (now - last).max(0) as f64),
    )
}

/// The two largest units: "3d 4h", "5m 10s".
fn human(secs: i64) -> String {
    let secs = secs.max(0);
    let (d, h, m, s) = (secs / 86400, secs / 3600 % 24, secs / 60 % 60, secs % 60);
    match (d, h, m) {
        (0, 0, 0) => format!("{s}s"),
        (0, 0, _) => format!("{m}m {s}s"),
        (0, _, _) => format!("{h}h {m}m"),
        _ => format!("{d}d {h}h"),
    }
}

pub async fn command(cfg: &Command, timeout: Duration) -> Outcome {
    let out = exec::shell(&cfg.command, timeout).await;
    let line = first_line(&out.text);
    let metric = leading_number(&line);
    let detail = match (line.is_empty(), out.code) {
        (true, _) if out.ok() => "exit status 0".into(),
        (true, _) => out.error.clone(),
        // The output alone would hide that the command never finished.
        (false, None) => format!("{line} ({})", out.error),
        (false, Some(_)) => line,
    };
    outcome(out.ok(), detail, metric)
}

fn leading_number(line: &str) -> Option<f64> {
    let line = line.trim_start();
    let unsigned = line.strip_prefix(['-', '+']).unwrap_or(line);
    let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    let whole = digits(unsigned);
    let mut len = line.len() - unsigned.len() + whole;
    if let Some(fraction) = unsigned[whole..].strip_prefix('.') {
        len += 1 + digits(fraction);
    }
    line[..len].parse().ok().filter(|n: &f64| n.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::duration::GoDuration;

    #[test]
    fn heartbeat_is_late_only_after_period_and_grace() {
        let cfg = Heartbeat {
            token: String::new(),
            period: GoDuration::secs(3600),
            grace: GoDuration::secs(60),
        };
        let out = judge_heartbeat(&cfg, 0, Some(1000), 1000 + 3660);
        assert_eq!((out.healthy, out.metric), (true, Some(3660.0)));
        assert_eq!(out.detail, "last seen 1h 1m ago, due within 0s");
        let out = judge_heartbeat(&cfg, 0, Some(1000), 1000 + 3661);
        assert!(!out.healthy);
        assert_eq!(out.detail, "last seen 1h 1m ago, late by 1s");

        let out = judge_heartbeat(&cfg, 5000, None, 5010);
        assert_eq!((out.healthy, out.metric), (true, None));
        assert_eq!(out.detail, "never seen, due within 1h 0m");
        assert!(!judge_heartbeat(&cfg, 5000, None, 9000).healthy);
    }

    #[test]
    fn reads_leading_numbers() {
        for (line, number) in [
            ("42", Some(42.0)),
            ("87.5% used", Some(87.5)),
            (" -3 below", Some(-3.0)),
            ("3. done", Some(3.0)),
            (".5", Some(0.5)),
            ("queue 7", None),
            ("-", None),
            (".", None),
            ("", None),
            ("é1", None),
        ] {
            assert_eq!(leading_number(line), number, "{line:?}");
        }
    }

    #[test]
    fn first_line_is_trimmed_and_capped() {
        assert_eq!(first_line("\n  ok  \nmore"), "ok");
        assert_eq!(first_line(&"é".repeat(600)).chars().count(), 500);
    }
}
