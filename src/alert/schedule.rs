//! Quiet hours and the time of the daily summary, in the server's local time.
use super::Alerter;
use crate::{
    config::QuietHours,
    model::{AlertEvent, Severity},
};
use anyhow::Result;
use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta};
use std::time::Duration;

const SUMMARY_CHECK: Duration = Duration::from_secs(30);
/// How late a summary is still worth sending, after downtime or a clock change.
const SUMMARY_GRACE: TimeDelta = TimeDelta::hours(1);
const SUMMARY_KEY: &str = "alert:last_summary";

pub(super) fn rank(severity: Severity) -> u8 {
    match severity {
        Severity::Info => 0,
        Severity::Warning => 1,
        Severity::Critical => 2,
    }
}

pub(super) fn is_recovery(event: &AlertEvent) -> bool {
    matches!(event.status.as_str(), "recovered" | "remediated")
}

/// Whether this event must wait when quiet hours are on.
pub(super) fn can_wait(quiet: &QuietHours, event: &AlertEvent) -> bool {
    event.status != "summary" && rank(event.severity) < rank(quiet.allow)
}

pub(super) fn is_quiet(quiet: &QuietHours, unix: i64) -> bool {
    local(unix).is_some_and(|at| contains(quiet, at.time()))
}

/// Compares wall clock times, so a daylight-saving change needs no special care.
fn contains(quiet: &QuietHours, at: NaiveTime) -> bool {
    let (Some(start), Some(end)) = (time(&quiet.start), time(&quiet.end)) else {
        return false;
    };
    if start < end {
        start <= at && at < end
    } else {
        at >= start || at < end
    }
}

/// Seconds since `from` that were outside quiet hours, to the minute. Stops counting at `enough`.
pub(super) fn awake_secs(quiet: &QuietHours, from: i64, now: i64, enough: i64) -> i64 {
    // Quiet hours are at most a day minus a minute; anything this old waited long enough.
    if now.saturating_sub(from) > 7 * 86_400 {
        return enough;
    }
    let mut awake = 0;
    let mut at = from;
    while at < now && awake < enough {
        if !is_quiet(quiet, at) {
            awake += 60.min(now - at);
        }
        at += 60;
    }
    awake
}

fn time(raw: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(raw, "%H:%M").ok()
}

fn local(unix: i64) -> Option<DateTime<Local>> {
    Some(DateTime::from_timestamp(unix, 0)?.with_timezone(&Local))
}

/// For people: "Dec 26, 14:05".
pub(super) fn clock(unix: i64) -> String {
    local(unix).map_or_else(String::new, |at| at.format("%b %-d, %H:%M").to_string())
}

/// Queues the daily summary when it is time. Returns at once when none is configured.
pub(super) async fn run(alerter: &Alerter) {
    let Some(at) = alerter.cfg.summary.as_ref().and_then(|s| time(&s.time)) else {
        return;
    };
    loop {
        // First, so that checks have run when the agent starts at just this time.
        tokio::time::sleep(SUMMARY_CHECK).await;
        if let Err(err) = summarize(alerter, at, Local::now().naive_local()) {
            crate::error!("daily summary failed", "error" => format!("{err:#}"));
        }
    }
}

/// Returns whether a summary was queued.
fn summarize(alerter: &Alerter, at: NaiveTime, now: NaiveDateTime) -> Result<bool> {
    let Some(day) = summary_day(at, now) else {
        return Ok(false);
    };
    let day = day.to_string();
    if alerter.store.setting(SUMMARY_KEY)?.as_deref() == Some(&day) {
        return Ok(false);
    }
    let event = super::summary::event(&alerter.cfg, &alerter.store)?;
    // Noted first: a crash in between skips one summary instead of repeating it.
    alerter.store.set_setting(SUMMARY_KEY, Some(&day))?;
    alerter.queue(&event).and(alerter.log(&event))?;
    crate::info!("daily summary queued");
    Ok(true)
}

/// The day whose summary should be out by now, unless it is too late for it.
fn summary_day(at: NaiveTime, now: NaiveDateTime) -> Option<NaiveDate> {
    // Just after midnight, yesterday's may still be missing.
    [Some(now.date()), now.date().pred_opt()]
        .into_iter()
        .flatten()
        .find(|day| {
            let late = now - day.and_time(at);
            late >= TimeDelta::zero() && late < SUMMARY_GRACE
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, store::Store};
    use std::sync::Arc;

    fn quiet(start: &str, end: &str) -> QuietHours {
        QuietHours {
            start: start.into(),
            end: end.into(),
            allow: Severity::Critical,
        }
    }

    fn at(raw: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M").unwrap()
    }

    #[test]
    fn quiet_hours_may_cross_midnight() {
        let inside = |q: &QuietHours, raw| contains(q, time(raw).unwrap());
        let night = quiet("22:00", "07:00");
        for (raw, expected) in [
            ("21:59", false),
            ("22:00", true),
            ("00:00", true),
            ("06:59", true),
            ("07:00", false),
        ] {
            assert_eq!(inside(&night, raw), expected, "{raw}");
        }
        let day = quiet("12:00", "13:00");
        assert!(inside(&day, "12:00") && !inside(&day, "13:00") && !inside(&day, "00:00"));
    }

    #[test]
    fn severity_and_summary_decide_what_waits() {
        let mut event = super::super::new_event("c", Severity::Warning, "gave_up", "", "");
        let mut quiet = quiet("22:00", "07:00");
        assert!(can_wait(&quiet, &event));
        quiet.allow = Severity::Warning;
        assert!(!can_wait(&quiet, &event));
        event.severity = Severity::Info;
        assert!(can_wait(&quiet, &event));
        event.status = "summary".into();
        assert!(!can_wait(&quiet, &event));
    }

    #[test]
    fn time_in_quiet_hours_does_not_count() {
        let from = 1_767_225_600;
        // Whatever the time zone, one full day holds 9 quiet hours (no clock change in January).
        let awake = awake_secs(&quiet("22:00", "07:00"), from, from + 86_400, i64::MAX);
        assert_eq!(awake, 15 * 3600);
        let night = quiet("22:00", "07:00");
        assert_eq!(awake_secs(&night, from, from + 86_400, 600), 600);
        assert_eq!(awake_secs(&night, 0, i64::MAX, 600), 600);
    }

    #[test]
    fn summaries_are_due_for_an_hour() {
        let eight = time("08:00").unwrap();
        assert_eq!(summary_day(eight, at("2026-03-29 07:59")), None);
        for now in ["2026-03-29 08:00", "2026-03-29 08:59"] {
            assert_eq!(summary_day(eight, at(now)), Some(at(now).date()));
        }
        assert_eq!(summary_day(eight, at("2026-03-29 09:00")), None);

        // 02:30 doesn't exist on the day clocks go forward; the summary comes at 03:00.
        let gap = time("02:30").unwrap();
        assert!(summary_day(gap, at("2026-03-29 01:59")).is_none());
        assert!(summary_day(gap, at("2026-03-29 03:00")).is_some());

        let late = time("23:30").unwrap();
        assert_eq!(
            summary_day(late, at("2026-03-30 00:10")),
            Some(at("2026-03-29 23:30").date())
        );
    }

    #[test]
    fn one_summary_a_day_even_after_a_restart() {
        let cfg = Arc::new(Config {
            webhook_url: "http://127.0.0.1:1".into(),
            ..Config::default()
        });
        let store = Store::in_memory().unwrap();
        let eight = time("08:00").unwrap();
        let send = |raw| {
            let alerter = Alerter::new(cfg.clone(), store.clone());
            summarize(&alerter, eight, at(raw)).unwrap()
        };
        assert!(send("2026-01-01 08:00"));
        assert!(!send("2026-01-01 08:01"));
        assert!(!send("2026-01-02 09:30"));
        assert!(send("2026-01-03 08:30"));
        assert_eq!(store.alerts(None, 10).unwrap().len(), 2);
    }
}
