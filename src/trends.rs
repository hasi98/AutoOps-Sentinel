//! Early warnings from a check's own history: a disk that will be full soon, and unusual values.
//! They only alert; no fix runs for them.
use crate::{
    alert::Alerter,
    config::Kind,
    model::{Severity, now},
    store::Store,
};
use anyhow::Result;
use std::time::Duration;
use tokio::time::Instant;

const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;

const FORECAST_EVERY: Duration = Duration::from_secs(10 * 60);
const FORECAST_HISTORY: i64 = 7 * DAY;
const FORECAST_MIN_SPAN: i64 = 6 * HOUR;
const FORECAST_MIN_POINTS: usize = 12;
/// Every pair of points is compared, so their number is limited.
const FORECAST_MAX_POINTS: usize = 500;
/// Percentage points. A larger fall is a cleanup, a smaller one is ordinary coming and going.
const CLEANUP: f64 = 5.0;
/// An incident stays open at least this long, so that a forecast near the limit alerts once.
const FORECAST_HOLD: i64 = 6 * HOUR;

const USUAL_EVERY: Duration = Duration::from_secs(10 * 60);
const USUAL_HISTORY: i64 = 14 * DAY;
const USUAL_MAX_POINTS: usize = 3000;
const USUAL_MIN_POINTS: usize = 20;
/// Days with data at this time of day before only those times are compared.
const SAME_TIME_DAYS: usize = 3;
/// Runs in a row that open and close an incident.
const ODD_RUNS: u32 = 3;
const NORMAL_RUNS: u32 = 10;

/// Watches one check. Open incidents are stored, so a restart does not repeat their alerts.
pub struct Trends {
    check: String,
    kind: Kind,
    anomaly: bool,
    forecast_at: Option<Instant>,
    /// When the current forecast alert went out.
    forecast_open: Option<i64>,
    usual: Option<(Instant, Option<Usual>)>,
    streak: Streak,
}

impl Trends {
    pub fn new(check: &str, kind: &Kind, anomaly: bool, store: &Store) -> Self {
        let read = |key: String| store.setting(&key).ok().flatten();
        Self {
            check: check.into(),
            kind: kind.clone(),
            anomaly,
            forecast_at: None,
            forecast_open: read(forecast_key(check)).and_then(|raw| raw.parse().ok()),
            usual: None,
            streak: read(anomaly_key(check))
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .map_or_else(Streak::default, |(open, runs)| Streak { open, runs }),
        }
    }

    pub fn enabled(&self) -> bool {
        self.anomaly || self.forecast_days() > 0
    }

    /// Call after a healthy run that is not under maintenance.
    pub fn watch(&mut self, alerter: &Alerter, metric: f64) -> Result<()> {
        let forecast = if self.forecast_days() > 0 {
            self.forecast(alerter)
        } else {
            Ok(())
        };
        if self.anomaly {
            self.compare(alerter, metric)?;
        }
        forecast
    }

    fn forecast_days(&self) -> u32 {
        match &self.kind {
            Kind::Disk(disk) => disk.forecast_days,
            _ => 0,
        }
    }

    fn forecast(&mut self, alerter: &Alerter) -> Result<()> {
        if (self.forecast_at).is_some_and(|at| at.elapsed() < FORECAST_EVERY) {
            return Ok(());
        }
        self.forecast_at = Some(Instant::now());
        let Kind::Disk(disk) = &self.kind else {
            return Ok(());
        };
        let samples =
            alerter
                .store
                .samples(&self.check, now() - FORECAST_HISTORY, FORECAST_MAX_POINTS)?;
        let points: Vec<_> = samples
            .into_iter()
            .filter_map(|s| Some((s.time, s.metric?)))
            .collect();
        let limit = i64::from(disk.forecast_days).saturating_mul(DAY);
        let outlook = outlook(&points);
        match (outlook, self.forecast_open) {
            (Outlook::FullIn(secs), None) if secs <= limit => {
                let sent = alerter.send(
                    &self.check,
                    Severity::Warning,
                    "forecast",
                    &format!(
                        "disk {} will be full in {} at its recent growth",
                        disk.path,
                        about(secs)
                    ),
                    "free some space or make the disk larger before then",
                )?;
                if sent {
                    self.set_forecast(&alerter.store, Some(now()))?;
                }
            }
            (Outlook::FullIn(secs), Some(_)) if secs <= limit.saturating_add(limit / 2) => {}
            (Outlook::FullIn(_) | Outlook::Fine, Some(since))
                if !(0..FORECAST_HOLD).contains(&(now() - since)) =>
            {
                self.set_forecast(&alerter.store, None)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn set_forecast(&mut self, store: &Store, open: Option<i64>) -> Result<()> {
        self.forecast_open = open;
        let value = open.map(|time| time.to_string());
        store.set_setting(&forecast_key(&self.check), value.as_deref())
    }

    fn compare(&mut self, alerter: &Alerter, value: f64) -> Result<()> {
        let metric = metric(&self.kind);
        let fresh = |(at, _): &&(Instant, _)| at.elapsed() < USUAL_EVERY;
        let usual = match self.usual.as_ref().filter(fresh) {
            Some((_, usual)) => usual.clone(),
            None => {
                let samples =
                    alerter
                        .store
                        .samples(&self.check, now() - USUAL_HISTORY, USUAL_MAX_POINTS)?;
                let points: Vec<_> = samples
                    .into_iter()
                    .filter(|s| s.healthy)
                    .filter_map(|s| Some((s.time, s.metric?)))
                    .collect();
                let usual = usual(&points, now(), metric.noise);
                self.usual = Some((Instant::now(), usual.clone()));
                usual
            }
        };
        let Some(usual) = usual else {
            return Ok(());
        };
        let odd = metric.high && value > usual.high || metric.low && value < usual.low;
        let before = self.streak;
        let mut next = before.after(odd);
        if next.open && !before.open {
            let sent = alerter.send(
                &self.check,
                Severity::Warning,
                "anomaly",
                &usual.describe(&metric, value),
                "the check itself is still healthy, so no fix runs",
            )?;
            if !sent {
                next = before;
            }
        }
        if next != before {
            self.streak = next;
            let value = (next != Streak::default())
                .then(|| serde_json::to_string(&(next.open, next.runs)))
                .transpose()?;
            alerter
                .store
                .set_setting(&anomaly_key(&self.check), value.as_deref())?;
        }
        Ok(())
    }
}

fn forecast_key(check: &str) -> String {
    format!("forecast:{check}")
}

fn anomaly_key(check: &str) -> String {
    format!("anomaly:{check}")
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Outlook {
    /// Too little data.
    Unknown,
    /// Not filling up.
    Fine,
    /// Seconds until 100%.
    FullIn(i64),
}

/// `points` are (time, percent used), oldest first.
fn outlook(points: &[(i64, f64)]) -> Outlook {
    let start = after_cleanup(points);
    let recent = &points[start..];
    let trend = project(recent);
    if trend == Outlook::Unknown {
        // Just after a cleanup the old growth says nothing any more.
        return if start > 0 { Outlook::Fine } else { trend };
    }
    // A sudden leak hides in a week of calm. A single day may also be one tooth of a daily
    // up and down, so it is only trusted for the next day.
    let last = recent[recent.len() - 1].0;
    let day = &recent[recent.partition_point(|(time, _)| *time < last - DAY)..];
    match (trend, project(day)) {
        (Outlook::FullIn(a), Outlook::FullIn(b)) if b <= DAY => Outlook::FullIn(a.min(b)),
        (Outlook::Fine, Outlook::FullIn(b)) if b <= DAY => Outlook::FullIn(b),
        _ => trend,
    }
}

/// Index of the first point after the last big drop.
fn after_cleanup(points: &[(i64, f64)]) -> usize {
    let (mut start, mut peak) = (0, f64::MIN);
    for (i, (_, used)) in points.iter().enumerate() {
        if *used < peak - CLEANUP {
            (start, peak) = (i, *used);
        }
        peak = peak.max(*used);
    }
    start
}

/// Theil-Sen: the median slope of all pairs, which a few odd points do not move.
fn project(points: &[(i64, f64)]) -> Outlook {
    let (Some(first), Some(last)) = (points.first(), points.last()) else {
        return Outlook::Unknown;
    };
    let span = last.0 - first.0;
    if points.len() < FORECAST_MIN_POINTS || span < FORECAST_MIN_SPAN {
        return Outlook::Unknown;
    }
    let mut slopes = Vec::with_capacity(points.len() * points.len() / 2);
    for (i, a) in points.iter().enumerate() {
        for b in &points[i + 1..] {
            if b.0 > a.0 {
                slopes.push((b.1 - a.1) / (b.0 - a.0) as f64);
            }
        }
    }
    let slope = median(&mut slopes);
    // Less than one percentage point of growth in all is noise.
    if slope * (span as f64) < 1.0 || !still_growing(points, slope) {
        return Outlook::Fine;
    }
    let level = median(&mut values(&points[points.len() - 3..]));
    Outlook::FullIn(((100.0 - level).max(0.0) / slope) as i64)
}

/// False when the growth ended in the last third of the time.
fn still_growing(points: &[(i64, f64)], slope: f64) -> bool {
    let last = points[points.len() - 1].0;
    let third = (last - points[0].0) / 3;
    let from = |time| points.partition_point(|p| p.0 < time);
    let (start, middle) = (from(last - third), from(last - third / 2));
    if start == middle || middle == points.len() {
        return true;
    }
    let rise = median(&mut values(&points[middle..])) - median(&mut values(&points[start..middle]));
    rise > 0.2 * slope * (third / 2) as f64
}

/// "about 2 days"
fn about(secs: i64) -> String {
    if secs < HOUR {
        return "less than an hour".into();
    }
    // Up to a day and a half, hours say more.
    let (unit, size) = if secs < DAY * 3 / 2 {
        ("hour", HOUR)
    } else {
        ("day", DAY)
    };
    let count = (secs + size / 2) / size;
    format!("about {count} {unit}{}", if count == 1 { "" } else { "s" })
}

/// The range a metric normally stays in.
#[derive(Debug, Clone, PartialEq)]
struct Usual {
    /// Values outside these are unusual.
    low: f64,
    high: f64,
    /// Where nearly all values were, for the alert text.
    from: f64,
    to: f64,
    same_time: bool,
}

impl Usual {
    fn describe(&self, metric: &Metric, value: f64) -> String {
        let Metric { label, unit, .. } = metric;
        let (from, to) = (number(self.from), number(self.to));
        let range = if from == to {
            format!("about {from}{unit}")
        } else {
            format!("between {from} and {to}{unit}")
        };
        let when = if self.same_time { " at this time" } else { "" };
        format!(
            "{label} is {}{unit}; it is usually {range}{when}",
            number(value)
        )
    }
}

/// `points` are (time, value), oldest first. None with less than a day of data.
/// `noise` is a distance from the median that never counts as unusual.
fn usual(points: &[(i64, f64)], now: i64, noise: f64) -> Option<Usual> {
    if points.first()?.0 > now - DAY {
        return None;
    }
    let from_same_time = |time: i64| {
        let offset = (now - time).rem_euclid(DAY);
        offset.min(DAY - offset)
    };
    // Today's values are left out, so that an incident does not become the norm while it lasts.
    let same: Vec<_> = points
        .iter()
        .filter(|(time, _)| *time < now - DAY / 2 && from_same_time(*time) <= HOUR)
        .copied()
        .collect();
    let mut days: Vec<_> = same
        .iter()
        .map(|(time, _)| (now - time + DAY / 2) / DAY)
        .collect();
    days.dedup();
    let same_time = days.len() >= SAME_TIME_DAYS && same.len() >= USUAL_MIN_POINTS;
    let mut values = if same_time {
        values(&same)
    } else {
        values(&points[..points.partition_point(|(time, _)| *time < now - HOUR)])
    };
    if values.len() < USUAL_MIN_POINTS {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let rank = |share: f64| values[((values.len() - 1) as f64 * share).round() as usize];
    let middle = rank(0.5);
    let mut distances: Vec<_> = values.iter().map(|v| (v - middle).abs()).collect();
    // 1.4826 makes the median distance comparable to a standard deviation.
    let spread = 5.0 * 1.4826 * median(&mut distances);
    let margin = spread.max(noise).max(middle.abs() * 0.2);
    // Rare but regular peaks, such as a nightly backup, are inside the outer ranks.
    Some(Usual {
        low: (middle - margin).min(rank(0.02) - noise / 2.0),
        high: (middle + margin).max(rank(0.98) + noise / 2.0),
        from: rank(0.05),
        to: rank(0.95),
        same_time,
    })
}

/// How to talk about a kind's metric, and which of its changes matter.
struct Metric {
    label: &'static str,
    unit: &'static str,
    noise: f64,
    /// Whether unusually low or high values are worth an alert.
    low: bool,
    high: bool,
}

fn metric(kind: &Kind) -> Metric {
    let (label, unit, noise, low, high) = match kind {
        Kind::Disk(_) => ("disk use", "%", 10.0, false, true),
        Kind::Inode(_) => ("inode use", "%", 10.0, false, true),
        Kind::Memory(_) => ("available memory", " MB", 100.0, true, false),
        Kind::Swap(_) => ("swap use", "%", 10.0, false, true),
        Kind::Cpu(_) => ("CPU use", "%", 15.0, true, true),
        Kind::Load(_) => ("load", "", 1.0, true, true),
        Kind::Network(_) => ("network traffic", " Mbit/s", 10.0, true, true),
        Kind::Temperature(_) | Kind::Smart(_) | Kind::Gpu(_) => {
            ("temperature", " °C", 10.0, false, true)
        }
        Kind::Http(_) | Kind::Tcp(_) | Kind::Ping(_) | Kind::Dns(_) | Kind::Database(_) => {
            ("response time", " ms", 100.0, false, true)
        }
        Kind::Process(_) => ("the number of processes", "", 3.0, true, true),
        Kind::Heartbeat(_) => ("time since the last ping", " s", 300.0, false, true),
        Kind::Log(_) => ("the number of matching lines", "", 5.0, false, true),
        Kind::Login(_) => ("the number of failed sign-ins", "", 5.0, false, true),
        Kind::Command(_) => ("the value", "", 1.0, true, true),
        // Counts down every day and jumps on renewal, so nothing about it is unusual.
        Kind::Tls(_) => ("days left", "", 0.0, false, false),
        Kind::Systemd(_) | Kind::Container(_) | Kind::File(_) => ("the value", "", 1.0, true, true),
    };
    Metric {
        label,
        unit,
        noise,
        low,
        high,
    }
}

/// Runs in a row that disagree with whether an incident is open.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Streak {
    open: bool,
    runs: u32,
}

impl Streak {
    fn after(self, odd: bool) -> Self {
        if odd == self.open {
            return Self { runs: 0, ..self };
        }
        let needed = if self.open { NORMAL_RUNS } else { ODD_RUNS };
        if self.runs + 1 >= needed {
            return Self { open: odd, runs: 0 };
        }
        Self {
            runs: self.runs + 1,
            ..self
        }
    }
}

fn values(points: &[(i64, f64)]) -> Vec<f64> {
    points.iter().map(|(_, value)| *value).collect()
}

/// 0 for no values. Reorders them.
fn median(values: &mut [f64]) -> f64 {
    let middle = values.len() / 2;
    if values.is_empty() {
        return 0.0;
    }
    *values.select_nth_unstable_by(middle, f64::total_cmp).1
}

/// As many decimals as help: 0.04, 6.1, 230.
fn number(value: f64) -> String {
    let decimals = match value.abs() {
        ..0.1 => 2,
        ..100.0 => 1,
        _ => 0,
    };
    let text = format!("{value:.decimals$}");
    if decimals == 0 {
        return text;
    }
    let short = text.trim_end_matches('0').trim_end_matches('.');
    if short == "-0" { "0" } else { short }.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{Config, Disk, Load},
        model::Sample,
    };
    use std::sync::Arc;

    /// One point every ten minutes for `hours`.
    fn series(hours: i64, value: impl Fn(f64) -> f64) -> Vec<(i64, f64)> {
        (0..=hours * 6)
            .map(|i| (i * 600, value(i as f64 / 144.0)))
            .collect()
    }

    /// Repeatable noise between -1 and 1.
    fn noise(day: f64) -> f64 {
        (day * 7919.0).sin()
    }

    fn days_left(points: &[(i64, f64)]) -> Option<f64> {
        match outlook(points) {
            Outlook::FullIn(secs) => Some(secs as f64 / DAY as f64),
            _ => None,
        }
    }

    #[test]
    fn forecasts_steady_growth() {
        let left = days_left(&series(7 * 24, |day| 60.0 + 4.0 * day + noise(day))).unwrap();
        assert!((left - 3.0).abs() < 0.5, "{left}");
        // Reported in whole percent.
        let left = days_left(&series(48, |day| (80.0 + 5.0 * day).floor())).unwrap();
        assert!((left - 2.0).abs() < 0.5, "{left}");
    }

    #[test]
    fn no_forecast_without_real_growth() {
        assert_eq!(outlook(&[]), Outlook::Unknown);
        assert_eq!(
            outlook(&series(5, |day| 50.0 + 100.0 * day)),
            Outlook::Unknown
        );
        for points in [
            series(7 * 24, |day| 85.0 + noise(day)),
            series(7 * 24, |day| 90.0 - day),
            // Grew for four days, then stopped.
            series(7 * 24, |day| 70.0 + 5.0 * day.min(4.0)),
            // Fills by day and is emptied every night.
            series(7 * 24, |day| 80.0 + 4.0 * day.fract()),
        ] {
            assert_eq!(outlook(&points), Outlook::Fine);
        }
    }

    #[test]
    fn ignores_the_time_before_a_cleanup() {
        let cleaned = |hours| {
            series(hours, |day| {
                if day < 3.0 {
                    50.0 + 15.0 * day
                } else {
                    40.0 + 2.0 * (day - 3.0)
                }
            })
        };
        assert_eq!(outlook(&cleaned(3 * 24 + 2)), Outlook::Fine);
        let left = days_left(&cleaned(6 * 24)).unwrap();
        assert!((left - 27.0).abs() < 2.0, "{left}");
    }

    #[test]
    fn notices_a_sudden_leak() {
        let points = series(7 * 24, |day| 50.0 + 40.0 * (day - 6.2).max(0.0));
        let left = days_left(&points).unwrap();
        assert!(left < 1.0, "{left}");
    }

    #[test]
    fn says_how_long() {
        let texts = [600, HOUR, 20 * HOUR, 40 * HOUR, 2 * DAY + HOUR].map(about);
        assert_eq!(
            texts,
            [
                "less than an hour",
                "about 1 hour",
                "about 20 hours",
                "about 2 days",
                "about 2 days"
            ]
        );
    }

    #[test]
    fn numbers_are_short() {
        let texts = [0.0, 0.04, 0.9, 6.13, 40.0, 100.0, 1234.5, -0.001].map(number);
        assert_eq!(texts, ["0", "0.04", "0.9", "6.1", "40", "100", "1234", "0"]);
    }

    #[test]
    fn needs_a_day_of_data() {
        let points = series(20, |_| 1.0);
        assert_eq!(usual(&points, 20 * HOUR, 1.0), None);
        let points = series(25, |_| 1.0);
        assert!(usual(&points, 25 * HOUR, 1.0).is_some());
    }

    #[test]
    fn flat_series_have_room_for_noise() {
        let range = usual(&series(48, |_| 0.0), 2 * DAY, 1.0).unwrap();
        assert!(range.low <= -1.0 && range.high >= 1.0);
        let range = usual(&series(48, |_| 1000.0), 2 * DAY, 1.0).unwrap();
        assert!(range.low <= 800.0 && range.high >= 1200.0);
    }

    #[test]
    fn compares_with_the_same_time_of_day() {
        // Busy in the first quarter of each day.
        let busy = |day: f64| if day.fract() < 0.25 { 20.0 } else { 1.0 };
        let points = series(7 * 24, busy);
        let night = usual(&points, 6 * DAY + 3 * HOUR, 1.0).unwrap();
        let noon = usual(&points, 6 * DAY + 12 * HOUR, 1.0).unwrap();
        assert!(night.same_time && noon.same_time);
        assert!(night.high >= 20.0 && night.low > 10.0);
        assert!(noon.high < 5.0);
        // With two days of data the busy times are inside the range at any time.
        let points = series(48, busy);
        let range = usual(&points, 2 * DAY + 12 * HOUR, 1.0).unwrap();
        assert!(!range.same_time && range.high >= 20.0);
    }

    #[test]
    fn a_streak_opens_and_closes_an_incident() {
        let run = |mut s: Streak, odd, times| {
            for _ in 0..times {
                s = s.after(odd);
            }
            s
        };
        let closed = Streak::default();
        assert!(!run(closed, true, ODD_RUNS - 1).open);
        assert!(!run(run(closed, true, ODD_RUNS - 1).after(false), true, 1).open);
        let open = run(closed, true, ODD_RUNS);
        assert!(open.open);
        assert!(run(open, false, NORMAL_RUNS - 1).open);
        assert_eq!(run(open, false, NORMAL_RUNS), closed);
    }

    fn alerter() -> Alerter {
        let cfg = Config {
            alert_cooldown: crate::duration::GoDuration(-1),
            ..Config::default()
        };
        Alerter::new(Arc::new(cfg), Store::in_memory().unwrap())
    }

    fn seed(alerter: &Alerter, points: Vec<(i64, f64)>) {
        let shift = now() - points[points.len() - 1].0;
        for (time, metric) in points {
            let sample = Sample {
                time: time + shift,
                healthy: true,
                detail: String::new(),
                metric: Some(metric),
            };
            alerter.store.add_sample("c", &sample).unwrap();
        }
    }

    fn details(alerter: &Alerter) -> Vec<String> {
        let alerts = alerter.store.alerts(None, 10).unwrap();
        alerts.into_iter().map(|a| a.event.detail).collect()
    }

    #[test]
    fn a_forecast_alerts_once_also_after_a_restart() {
        let alerter = alerter();
        seed(&alerter, series(48, |day| 80.0 + 5.0 * day));
        let disk = |days| {
            Kind::Disk(Disk {
                path: "/".into(),
                max_used_percent: 95.0,
                forecast_days: days,
            })
        };
        let run = |days| {
            let mut trends = Trends::new("c", &disk(days), false, &alerter.store);
            trends.watch(&alerter, 90.0).unwrap();
        };
        run(1);
        assert!(details(&alerter).is_empty());
        run(3);
        run(3);
        assert_eq!(
            details(&alerter),
            ["disk / will be full in about 2 days at its recent growth"]
        );
    }

    #[test]
    fn an_anomaly_alerts_once_also_after_a_restart() {
        let alerter = alerter();
        seed(
            &alerter,
            series(5 * 24, |day| 0.5 + 0.4 * (day * 700.0).sin()),
        );
        let start = || {
            let load = Kind::Load(Load { max_load_1: 100.0 });
            Trends::new("c", &load, true, &alerter.store)
        };
        let mut trends = start();
        for _ in 0..5 {
            trends.watch(&alerter, 1.2).unwrap();
        }
        trends.watch(&alerter, 6.13).unwrap();
        trends.watch(&alerter, 6.13).unwrap();
        assert!(details(&alerter).is_empty());
        for _ in 0..3 {
            trends = start();
            trends.watch(&alerter, 6.13).unwrap();
        }
        assert_eq!(
            details(&alerter),
            ["load is 6.1; it is usually between 0.1 and 0.9 at this time"]
        );
    }
}
