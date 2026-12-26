//! A light sample every half minute, for the graphs. Starts no programs.
use super::{
    one_decimal,
    usage::{Counters, Meminfo, disk_space, percent, two_decimals},
};
use crate::{config::Config, model::now, store::Store, warning};
use anyhow::Result;
use serde::Serialize;
use std::{sync::Arc, time::Duration};
use tokio::time::{Instant, MissedTickBehavior, interval_at};

const EVERY: Duration = Duration::from_secs(30);
/// About an hour of samples.
const PRUNE_AFTER: u32 = 120;
const MAX_POINTS: i64 = 300;

/// Made here and not in the store's schema, whose version would keep an older agent from starting.
const TABLE: &str = "CREATE TABLE IF NOT EXISTS server_history (
    time INTEGER PRIMARY KEY, cpu REAL, memory REAL, swap REAL, disk REAL, rx REAL, tx REAL)";

/// Percent, and Mbit/s for `rx` and `tx`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Point {
    pub time: i64,
    pub cpu: Option<f64>,
    pub memory: Option<f64>,
    pub swap: Option<f64>,
    pub disk: Option<f64>,
    pub rx: Option<f64>,
    pub tx: Option<f64>,
}

/// Runs until dropped, or ends at once when the page is off.
pub async fn keep_history(cfg: Arc<Config>, store: Store) {
    if !(cfg.web.enabled && cfg.web.server_page) {
        return;
    }
    let mut before = Counters::read();
    let mut ticks = interval_at(Instant::now() + EVERY, EVERY);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut until_prune = 0;
    let mut failed = false;
    loop {
        ticks.tick().await;
        let after = Counters::read();
        let point = sample(&before, &after).await;
        before = after;
        let mut result = save(&store, &point);
        if until_prune == 0 {
            until_prune = PRUNE_AFTER;
            result = result.and_then(|()| prune(&store, cfg.history_days, now()));
        }
        until_prune -= 1;
        // Once, not every half minute while it lasts.
        if let Err(e) = &result
            && !failed
        {
            warning!("save server history", "error" => format!("{e:#}"));
        }
        failed = result.is_err();
    }
}

async fn sample(before: &Counters, after: &Counters) -> Point {
    let memory = Meminfo::read();
    let disk = disk_space("/").await.ok().flatten();
    let traffic = after.traffic_since(before);
    // Nothing at all is not the same as no traffic.
    let sum = |rates: Vec<f64>| (!rates.is_empty()).then(|| two_decimals(rates.iter().sum()));
    Point {
        time: now(),
        cpu: after.cpu_since(before),
        memory: memory.as_ref().and_then(Meminfo::memory),
        swap: memory.as_ref().and_then(Meminfo::swap),
        disk: disk.and_then(|(total, available)| percent(total, available)),
        rx: sum(traffic.iter().filter_map(|i| i.rx_mbps).collect()),
        tx: sum(traffic.iter().filter_map(|i| i.tx_mbps).collect()),
    }
}

fn save(store: &Store, p: &Point) -> Result<()> {
    store.execute(TABLE, [])?;
    store.execute(
        "INSERT OR REPLACE INTO server_history (time, cpu, memory, swap, disk, rx, tx)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        (p.time, p.cpu, p.memory, p.swap, p.disk, p.rx, p.tx),
    )?;
    Ok(())
}

fn prune(store: &Store, history_days: u32, now: i64) -> Result<()> {
    let cutoff = now - i64::from(history_days) * 86_400;
    store.execute("DELETE FROM server_history WHERE time < ?1", [cutoff])?;
    Ok(())
}

/// Oldest first. Averages within spans of time of equal length, so a time without samples stays
/// a gap.
pub fn history(store: &Store, hours: i64, now: i64) -> Result<Vec<Point>> {
    store.execute(TABLE, [])?;
    let length = hours * 3600;
    // The spans start at fixed times, so points don't move when the page asks again. The window
    // can then touch one more of them.
    let span = length / (MAX_POINTS - 1) + 1;
    let points = store.rows(
        "SELECT CAST(avg(time) AS INTEGER), avg(cpu), avg(memory), avg(swap), avg(disk), avg(rx), avg(tx)
         FROM server_history WHERE time > ?1 AND time <= ?2 GROUP BY time / ?3 ORDER BY 1",
        [now - length, now, span],
        |r| {
            Ok(Point {
                time: r.get(0)?,
                cpu: r.get(1)?,
                memory: r.get(2)?,
                swap: r.get(3)?,
                disk: r.get(4)?,
                rx: r.get(5)?,
                tx: r.get(6)?,
            })
        },
    )?;
    let short = |point: Point| Point {
        time: point.time,
        cpu: point.cpu.map(one_decimal),
        memory: point.memory.map(one_decimal),
        swap: point.swap.map(one_decimal),
        disk: point.disk.map(one_decimal),
        rx: point.rx.map(two_decimals),
        tx: point.tx.map(two_decimals),
    };
    Ok(points.into_iter().map(short).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn add(store: &Store, time: i64, cpu: Option<f64>) {
        let point = Point {
            time,
            cpu,
            rx: Some(0.25),
            ..Point::default()
        };
        save(store, &point).unwrap();
    }

    #[test]
    fn keeps_a_short_history_as_it_is() {
        let store = Store::in_memory().unwrap();
        assert!(history(&store, 24, NOW).unwrap().is_empty());
        for (ago, cpu) in [(4000, 9.0), (90, 1.0), (60, 2.0), (30, 3.0), (0, 4.0)] {
            add(&store, NOW - ago, Some(cpu));
        }
        let points = history(&store, 1, NOW).unwrap();
        let seen: Vec<_> = points.iter().map(|p| (NOW - p.time, p.cpu)).collect();
        assert_eq!(
            seen,
            [
                (90, Some(1.0)),
                (60, Some(2.0)),
                (30, Some(3.0)),
                (0, Some(4.0))
            ]
        );
        assert_eq!((points[0].rx, points[0].swap), (Some(0.25), None));
    }

    #[test]
    fn thins_by_averaging_and_keeps_gaps() {
        let store = Store::in_memory().unwrap();
        for n in 0..2880 {
            // Off for six hours in the middle.
            if !(1000..1720).contains(&n) {
                let cpu = if n % 2 == 0 { Some(10.0) } else { Some(20.0) };
                add(&store, NOW - n * 30, cpu.filter(|_| n > 100));
            }
        }
        let points = history(&store, 24, NOW).unwrap();
        assert!((200..=300).contains(&points.len()), "{}", points.len());
        assert!(points.is_sorted_by_key(|p| p.time));
        let gaps: Vec<_> = points
            .windows(2)
            .map(|pair| pair[1].time - pair[0].time)
            .filter(|gap| *gap > 600)
            .collect();
        assert_eq!(gaps.len(), 1);
        assert!((6 * 3600 - 600..6 * 3600 + 900).contains(&gaps[0]));
        let middle = points[points.len() / 4].cpu.unwrap();
        assert!((14.0..=16.0).contains(&middle), "{middle}");
        assert_eq!(points.last().unwrap().cpu, None);
        for hours in [1, 7, 24, 720] {
            assert!(history(&store, hours, NOW + 13).unwrap().len() <= 300);
        }
    }

    #[test]
    fn forgets_old_samples() {
        let store = Store::in_memory().unwrap();
        add(&store, NOW - 3 * 86_400, None);
        add(&store, NOW - 86_400, None);
        prune(&store, 2, NOW).unwrap();
        assert_eq!(history(&store, 720, NOW).unwrap().len(), 1);
    }
}
