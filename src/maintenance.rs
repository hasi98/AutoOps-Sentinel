//! Decides whether a check is under maintenance now.
use crate::{
    config::{Config, Window},
    model::now,
    store::Store,
    warning,
};
use anyhow::{Context, Result, ensure};
use chrono::{Datelike, NaiveDateTime, NaiveTime, Weekday};

pub fn validate(window: &Window) -> Result<()> {
    let name = &window.name;
    for day in &window.days {
        ensure!(
            weekday(day).is_some(),
            "maintenance {name:?}: unknown day {day:?}, use mon to sun"
        );
    }
    let start = time(&window.start)
        .with_context(|| format!("maintenance {name:?}: start must be HH:MM"))?;
    let end =
        time(&window.end).with_context(|| format!("maintenance {name:?}: end must be HH:MM"))?;
    ensure!(
        start != end,
        "maintenance {name:?}: start and end must differ"
    );
    Ok(())
}

/// Reason text when `check` is in a configured or temporary window. Fixes and alerts pause; checks still run.
pub fn active(cfg: &Config, store: &Store, check: &str) -> Option<String> {
    let covers = |checks: &[String]| checks.is_empty() || checks.iter().any(|c| c == check);
    let local = chrono::Local::now().naive_local();
    if let Some(window) = cfg
        .maintenance
        .iter()
        .find(|w| covers(&w.checks) && contains(w, local))
    {
        return Some(window.name.clone());
    }
    let temporary = store.maintenance().unwrap_or_else(|e| {
        warning!("read maintenance windows", "error" => format!("{e:#}"));
        vec![]
    });
    let now = now();
    temporary
        .into_iter()
        .find(|m| m.starts_at <= now && now < m.ends_at && covers(&m.checks))
        .map(|m| m.reason)
}

fn contains(window: &Window, at: NaiveDateTime) -> bool {
    let (Some(start), Some(end)) = (time(&window.start), time(&window.end)) else {
        return false;
    };
    let on = |day: Weekday| {
        window.days.is_empty() || window.days.iter().any(|d| weekday(d) == Some(day))
    };
    let (today, time) = (at.weekday(), at.time());
    if start < end {
        on(today) && start <= time && time < end
    } else {
        (time >= start && on(today)) || (time < end && on(today.pred()))
    }
}

fn weekday(raw: &str) -> Option<Weekday> {
    raw.parse().ok().filter(|_| raw.len() == 3)
}

fn time(raw: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(raw, "%H:%M")
        .ok()
        .filter(|_| raw.len() == 5)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(days: &[&str], start: &str, end: &str) -> Window {
        Window {
            name: "w".into(),
            days: days.iter().map(|d| d.to_string()).collect(),
            start: start.into(),
            end: end.into(),
            checks: vec![],
        }
    }

    #[test]
    fn validates() {
        assert!(validate(&window(&["Mon", "SUN"], "22:00", "06:00")).is_ok());
        for bad in [
            window(&["monday"], "01:00", "02:00"),
            window(&["xyz"], "01:00", "02:00"),
            window(&[], "24:00", "02:00"),
            window(&[], "1:00", "02:00"),
            window(&[], "01:00", "02:60"),
            window(&[], "01:00", "01:00"),
        ] {
            assert!(validate(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn matches_day_and_overnight_windows() {
        // 2026-12-21 is a Monday.
        let at = |raw: &str| NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M").unwrap();
        let day = window(&["mon"], "09:00", "17:00");
        assert!(contains(&day, at("2026-12-21 09:00")));
        assert!(!contains(&day, at("2026-12-21 17:00")));
        assert!(!contains(&day, at("2026-12-22 10:00")));

        let night = window(&["mon"], "22:00", "06:00");
        assert!(contains(&night, at("2026-12-21 23:00")));
        assert!(contains(&night, at("2026-12-22 05:59")));
        assert!(!contains(&night, at("2026-12-22 06:00")));
        assert!(!contains(&night, at("2026-12-22 23:00")));
        assert!(!contains(&night, at("2026-12-21 05:00")));

        assert!(contains(
            &window(&[], "22:00", "06:00"),
            at("2026-12-21 05:00")
        ));
    }
}
