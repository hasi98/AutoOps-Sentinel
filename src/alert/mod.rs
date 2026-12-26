//! Alerts: cooldown, the JSON Lines log, and delivery to channels through a persistent retry queue.
use crate::{
    config::Config,
    model::{AlertEvent, ApprovalStatus, Severity, now},
    store::Store,
};
use anyhow::{Context, Result};
use std::{
    collections::HashSet,
    io::Write as _,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::task::JoinSet;

mod queue;
mod schedule;
mod services;
mod summary;
mod telegram;

use queue::Queued;
pub use services::channels;
pub(crate) use services::{describe, http};

const FIRST_RETRY_SECS: i64 = 10;
const MAX_RETRY_SECS: i64 = 15 * 60;
const GIVE_UP_SECS: i64 = 24 * 3600;
/// From this age on, a message says when its problem happened.
const LATE_SECS: i64 = 10 * 60;
const STORE_RETRY: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct Alerter {
    pub cfg: Arc<Config>,
    pub store: Store,
    /// Channels with a delivery in progress. Each channel sends one alert at a time, in order,
    /// so a dead channel only holds up itself and no item is sent twice at once.
    busy: Arc<Mutex<HashSet<String>>>,
    apis: Arc<services::Apis>,
}

impl Alerter {
    pub fn new(cfg: Arc<Config>, store: Store) -> Self {
        Self {
            cfg,
            store,
            busy: Arc::default(),
            apis: Arc::default(),
        }
    }

    /// Fills in time and host, applies the cooldown (per check and status), writes the log file,
    /// records the alert and queues it for every channel. Returns false when the cooldown held it back.
    pub fn send(
        &self,
        check: &str,
        severity: Severity,
        status: &str,
        detail: &str,
        message: &str,
    ) -> Result<bool> {
        let key = format!("{check}:{status}");
        // A broken store must not silence alerts, so an unreadable cooldown counts as over.
        let last = self.store.last_alert(&key).ok().flatten();
        if status != "recovered" && cooling_down(last, now(), self.cfg.alert_cooldown.0) {
            crate::info!("alert suppressed by cooldown", "check" => check);
            return Ok(false);
        }

        let event = new_event(check, severity, status, detail, message);
        let logged = self.log(&event);
        self.queue(&event)
            .and_then(|()| self.store.set_last_alert(&key))
            .context("queue alert")?;
        crate::warning!("alert sent", "check" => check, "status" => status, "detail" => detail);
        logged.map(|()| true)
    }

    fn log(&self, event: &AlertEvent) -> Result<()> {
        match self.cfg.log_file.as_str() {
            "" => Ok(()),
            path => append_line(path, event).with_context(|| format!("write alert log {path}")),
        }
    }

    fn queue(&self, event: &AlertEvent) -> Result<()> {
        // One failed insert must not keep the alert from the other channels.
        let mut result = self.store.add_alert(event).map(drop);
        let window = self.cfg.group_alerts.as_secs().max(0);
        for channel in channels(&self.cfg) {
            if channel == "pagerduty" && services::pagerduty_actions(event).is_empty() {
                continue;
            }
            let wait = if services::is_machine(channel) || event.status == "summary" {
                0
            } else {
                window
            };
            // Looked up now: when the message goes out, a newer request may have replaced this one.
            let approval = (channel == "telegram" && event.status == "approval_needed")
                .then(|| self.requested_approval(&event.check))
                .flatten();
            result = result.and(queue::add(
                &self.store,
                channel,
                event,
                approval,
                now() + wait,
            ));
        }
        result
    }

    /// The approval to offer buttons for, if this Telegram chat may have them.
    fn requested_approval(&self, check: &str) -> Option<i64> {
        telegram::control_chat(self.cfg.channels.telegram.as_ref()?)?;
        let open = self.store.open_approval(check).ok().flatten()?;
        (open.status == ApprovalStatus::Pending).then_some(open.id)
    }

    /// Delivers queued alerts forever, retrying with backoff. Also sends the daily summary and
    /// answers Telegram. Dropping the future stops all of it.
    pub async fn run(&self) {
        let mut tasks = JoinSet::new();
        // Tasks of their own, so that nothing in them can stop deliveries.
        let mut helpers = JoinSet::new();
        let alerter = self.clone();
        helpers.spawn(async move { schedule::run(&alerter).await });
        let alerter = self.clone();
        helpers.spawn(async move { telegram::run(&alerter).await });
        loop {
            let pause = match self.start_deliveries(&mut tasks) {
                Ok(()) => Duration::from_secs(1),
                Err(err) => {
                    crate::error!("alert queue unavailable", "error" => format!("{err:#}"));
                    STORE_RETRY
                }
            };
            tokio::time::sleep(pause).await;
            while tasks.try_join_next().is_some() {}
            while let Some(ended) = helpers.try_join_next() {
                if let Err(err) = ended {
                    crate::error!("the daily summary or the Telegram bot stopped", "error" => err);
                }
            }
        }
    }

    /// Tries everything that is due once, for `-once`. There is no later to group with, so
    /// `group_alerts` doesn't delay anything; quiet hours still do.
    pub async fn flush(&self, limit: Duration) {
        let mut tasks = JoinSet::new();
        if let Err(err) =
            queue::release(&self.store, now()).and_then(|()| self.start_deliveries(&mut tasks))
        {
            crate::error!("alert queue unavailable", "error" => format!("{err:#}"));
        }
        let all = async { while tasks.join_next().await.is_some() {} };
        if tokio::time::timeout(limit, all).await.is_err() {
            crate::warning!("some alerts were not delivered in time and stay queued");
        }
    }

    /// Sends a test alert straight to every configured channel: (channel, error if it failed).
    pub async fn test(&self) -> Vec<(String, Option<String>)> {
        let event = Arc::new(new_event(
            "test",
            Severity::Info,
            "test",
            "This is a test alert.",
            "No action is needed.",
        ));
        let started: Vec<_> = channels(&self.cfg)
            .into_iter()
            .map(|channel| {
                let (alerter, event) = (self.clone(), event.clone());
                (
                    channel,
                    tokio::spawn(async move { alerter.deliver(channel, &event).await }),
                )
            })
            .collect();
        let mut results = vec![];
        for (channel, task) in started {
            let error = match task.await {
                Ok(result) => result.err().map(|e| format!("{e:#}")),
                Err(_) => Some("delivery crashed".into()),
            };
            results.push((channel.to_owned(), error));
        }
        results
    }

    fn start_deliveries(&self, tasks: &mut JoinSet<()>) -> Result<()> {
        for channel in queue::due_channels(&self.store, now())? {
            let Some(claim) = Claim::take(&self.busy, &channel) else {
                continue;
            };
            let alerter = self.clone();
            tasks.spawn(async move {
                if let Err(err) = alerter.drain(&channel).await {
                    crate::error!("alert queue unavailable", "channel" => channel, "error" => format!("{err:#}"));
                    // Keep the claim: a sent alert that can't be marked as such would repeat every second.
                    tokio::time::sleep(STORE_RETRY).await;
                }
                drop(claim);
            });
        }
        Ok(())
    }

    /// Sends what is due on a channel, oldest first. Everything sent, failed or held back leaves
    /// the queue or moves to a later time, so this ends.
    async fn drain(&self, channel: &str) -> Result<()> {
        loop {
            let mut items = queue::pending(&self.store, channel)?;
            let now = now();
            let quiet = self
                .cfg
                .quiet_hours
                .as_ref()
                .filter(|quiet| schedule::is_quiet(quiet, now));
            let group = self.cfg.group_alerts.as_secs() > 0 && !services::is_machine(channel);
            let plan = queue::plan(channel, &items, now, group, |event| {
                quiet.is_some_and(|quiet| schedule::can_wait(quiet, event))
            });
            for (id, until) in plan.postpone {
                queue::postpone(&self.store, id, until)?;
            }
            if plan.send.is_empty() {
                return Ok(());
            }
            let mut position = 0;
            items.retain(|_| {
                position += 1;
                plan.send.contains(&(position - 1))
            });
            self.attempt(channel, &items).await?;
        }
    }

    /// Sends the items as one message. Errors only when the store fails.
    async fn attempt(&self, channel: &str, items: &[Queued]) -> Result<()> {
        let ids: Vec<i64> = items.iter().map(|queued| queued.item.id).collect();
        let events: Vec<&AlertEvent> = items.iter().map(|queued| &queued.item.event).collect();
        if !channels(&self.cfg).contains(&channel) {
            crate::warning!("alert dropped, channel is no longer configured", "channel" => channel, "check" => names(items.iter()));
            return queue::remove(&self.store, &ids);
        }
        let result = match items {
            [
                Queued {
                    item,
                    approval: Some(id),
                },
            ] => telegram::send_approval(self, &item.event, *id).await,
            [Queued { item, .. }] => {
                let event = self.with_time(channel, &item.event);
                self.deliver(channel, &event).await
            }
            _ => self.deliver(channel, &queue::group(&events)).await,
        };
        let Err(err) = result else {
            return queue::remove(&self.store, &ids);
        };
        let error = format!("{err:#}");
        let now = now();
        let (old, retry): (Vec<&Queued>, Vec<_>) = items
            .iter()
            .partition(|queued| self.waited_secs(&queued.item.event, now) >= GIVE_UP_SECS);
        if !old.is_empty() {
            crate::error!("alert delivery given up", "channel" => channel, "check" => names(old.iter().copied()), "error" => error);
            let ids: Vec<i64> = old.iter().map(|queued| queued.item.id).collect();
            queue::remove(&self.store, &ids)?;
        }
        let Some(attempts) = retry.iter().map(|queued| queued.item.attempts).max() else {
            return Ok(());
        };
        let asked = err
            .downcast_ref::<services::Rejected>()
            .and_then(|r| r.retry_after);
        let wait = backoff_secs(attempts).max(asked.unwrap_or(0).min(queue::MAX_WAIT_SECS));
        crate::warning!("alert delivery failed", "channel" => channel, "check" => names(retry.iter().copied()), "error" => error, "retry_in" => format!("{wait}s"));
        let ids: Vec<i64> = retry.iter().map(|queued| queued.item.id).collect();
        queue::retry(&self.store, &ids, now + wait)
    }

    async fn deliver(&self, channel: &str, event: &AlertEvent) -> Result<()> {
        services::deliver(&self.cfg, &self.apis, channel, event).await
    }

    /// Says when it happened if the message comes late, after quiet hours or an outage.
    fn with_time(&self, channel: &str, event: &AlertEvent) -> AlertEvent {
        let mut event = event.clone();
        let late = LATE_SECS + self.cfg.group_alerts.as_secs();
        if !services::is_machine(channel)
            && let Some(time) = epoch(&event)
            && now() - time > late
        {
            let note = format!("This happened at {}.", schedule::clock(time));
            event.message = format!("{}\n{note}", event.message);
        }
        event
    }

    /// How long delivery has been possible: hours spent waiting for the end of quiet hours don't count.
    fn waited_secs(&self, event: &AlertEvent, now: i64) -> i64 {
        let age = age_secs(event, now);
        match (&self.cfg.quiet_hours, epoch(event)) {
            (Some(quiet), Some(time))
                if age >= GIVE_UP_SECS && schedule::can_wait(quiet, event) =>
            {
                schedule::awake_secs(quiet, time, now, GIVE_UP_SECS)
            }
            _ => age,
        }
    }
}

/// The checks of some items, for the log.
fn names<'a>(items: impl Iterator<Item = &'a Queued>) -> String {
    let names: Vec<&str> = items
        .map(|queued| queued.item.event.check.as_str())
        .collect();
    names.join(", ")
}

/// Marks a channel busy until dropped, also when the task is aborted or panics.
struct Claim {
    busy: Arc<Mutex<HashSet<String>>>,
    channel: String,
}

impl Claim {
    fn take(busy: &Arc<Mutex<HashSet<String>>>, channel: &str) -> Option<Self> {
        lock(busy).insert(channel.to_owned()).then(|| Self {
            busy: busy.clone(),
            channel: channel.to_owned(),
        })
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        lock(&self.busy).remove(&self.channel);
    }
}

fn lock(busy: &Mutex<HashSet<String>>) -> MutexGuard<'_, HashSet<String>> {
    busy.lock().unwrap_or_else(PoisonError::into_inner)
}

fn new_event(
    check: &str,
    severity: Severity,
    status: &str,
    detail: &str,
    message: &str,
) -> AlertEvent {
    AlertEvent {
        check: check.into(),
        status: status.into(),
        detail: detail.into(),
        time: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        message: message.into(),
        severity,
        host: hostname(),
    }
}

fn hostname() -> String {
    #[cfg(unix)]
    let name = nix::unistd::gethostname()
        .ok()
        .map(|name| name.to_string_lossy().into_owned());
    #[cfg(not(unix))]
    let name = std::env::var("COMPUTERNAME").ok();
    name.unwrap_or_else(|| "unknown".into())
}

fn append_line(path: &str, event: &AlertEvent) -> Result<()> {
    let mut line = serde_json::to_vec(event)?;
    line.push(b'\n');
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o640);
    options.open(path)?.write_all(&line)?;
    Ok(())
}

/// A last alert in the future means the clock was set back; don't stay silent until it catches up.
fn cooling_down(last: Option<i64>, now: i64, cooldown_nanos: i64) -> bool {
    last.is_some_and(|last| {
        last <= now && (now - last).saturating_mul(1_000_000_000) < cooldown_nanos
    })
}

/// `attempts` counts the failures before this one.
fn backoff_secs(attempts: u32) -> i64 {
    (FIRST_RETRY_SECS << attempts.min(10)).min(MAX_RETRY_SECS)
}

/// An unreadable time counts as old, or its item would be retried forever.
fn age_secs(event: &AlertEvent, now: i64) -> i64 {
    epoch(event).map_or(i64::MAX, |time| now - time)
}

fn epoch(event: &AlertEvent) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(&event.time)
        .ok()
        .map(|time| time.timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::duration::GoDuration;

    #[test]
    fn backoff_doubles_up_to_the_cap() {
        let waits: Vec<_> = [0, 1, 2, 6, 7, u32::MAX].map(backoff_secs).into();
        assert_eq!(waits, [10, 20, 40, 640, 900, 900]);
    }

    #[test]
    fn cooldown_edges() {
        let cooldown = GoDuration::secs(600).0;
        assert!(!cooling_down(None, 1000, cooldown));
        assert!(cooling_down(Some(500), 1000, cooldown));
        assert!(!cooling_down(Some(400), 1000, cooldown));
        assert!(!cooling_down(Some(2000), 1000, cooldown));
        assert!(!cooling_down(Some(1000), 1000, 0));
        assert!(!cooling_down(Some(1000), 1000, -1));
    }

    #[test]
    fn age_of_an_event() {
        let mut event = new_event("c", Severity::Info, "test", "", "");
        event.time = "2026-01-01T00:00:00Z".into();
        assert_eq!(age_secs(&event, 1_767_225_600 + 60), 60);
        event.time = "?".into();
        assert!(age_secs(&event, 0) >= GIVE_UP_SECS);
    }

    #[test]
    fn a_channel_is_claimed_once() {
        let busy = Arc::default();
        let claim = Claim::take(&busy, "slack");
        assert!(claim.is_some());
        assert!(Claim::take(&busy, "slack").is_none());
        assert!(Claim::take(&busy, "email").is_some());
        drop(claim);
        assert!(Claim::take(&busy, "slack").is_some());
    }

    #[test]
    fn log_lines_append() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("alerts.log");
        let event = new_event("disk", Severity::Warning, "unhealthy", "a\nb", "m");
        for _ in 0..2 {
            append_line(path.to_str().unwrap(), &event).unwrap();
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<AlertEvent> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines, [event.clone(), event]);
        assert!(
            text.starts_with(r#"{"check":"disk","status":"unhealthy","detail":"a\nb","time":""#)
        );
    }

    fn alerter(cfg: Config) -> Alerter {
        Alerter::new(Arc::new(cfg), Store::in_memory().unwrap())
    }

    #[test]
    fn send_applies_the_cooldown_per_status() {
        let alerter = alerter(Config {
            webhook_url: "http://127.0.0.1:1".into(),
            ..Config::default()
        });
        let send = |status| {
            alerter
                .send("disk", Severity::Critical, status, "91%", "")
                .unwrap()
        };
        assert!(send("unhealthy"));
        assert!(!send("unhealthy"));
        assert!(send("gave_up"));
        assert!(send("recovered"));
        assert!(send("recovered"));
        assert_eq!(alerter.store.due_deliveries().unwrap().len(), 4);
    }

    #[test]
    fn log_failure_is_reported_after_queueing() {
        let dir = tempfile::tempdir().unwrap();
        let log_file = dir
            .path()
            .join("missing/alerts.log")
            .to_string_lossy()
            .into_owned();
        let alerter = alerter(Config {
            webhook_url: "http://127.0.0.1:1".into(),
            log_file,
            ..Config::default()
        });
        assert!(
            alerter
                .send("disk", Severity::Critical, "unhealthy", "", "")
                .is_err()
        );
        assert_eq!(alerter.store.due_deliveries().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn flush_delivers_and_reschedules_failures() {
        let (url, hits) = services::tests::serve("200 OK", "").await;
        let mut cfg = Config {
            webhook_url: url,
            ..Config::default()
        };
        cfg.channels.slack = Some(crate::config::Hook {
            url: "http://127.0.0.1:1".into(),
        });
        let alerter = alerter(cfg);
        for status in ["unhealthy", "gave_up"] {
            alerter
                .send("disk", Severity::Critical, status, "", "")
                .unwrap();
        }
        alerter.flush(Duration::from_secs(20)).await;
        assert_eq!(hits.lock().unwrap().len(), 2);
        assert!(alerter.store.due_deliveries().unwrap().is_empty());
    }

    fn local_minutes_from_now(minutes: i64) -> String {
        (chrono::Local::now() + chrono::TimeDelta::minutes(minutes))
            .format("%H:%M")
            .to_string()
    }

    #[tokio::test]
    async fn quiet_hours_hold_what_is_not_critical() {
        let (url, hits) = services::tests::serve("200 OK", "").await;
        let quiet = crate::config::QuietHours {
            start: local_minutes_from_now(-60),
            end: local_minutes_from_now(60),
            allow: Severity::Critical,
        };
        let cfg = Config {
            webhook_url: url,
            quiet_hours: Some(quiet),
            ..Config::default()
        };
        let night = alerter(cfg.clone());
        for (check, severity) in [("a", Severity::Warning), ("b", Severity::Critical)] {
            night.send(check, severity, "unhealthy", "", "").unwrap();
        }
        assert_eq!(night.store.alerts(None, 10).unwrap().len(), 2);
        night.flush(Duration::from_secs(20)).await;
        assert_eq!(hits.lock().unwrap().len(), 1);
        assert!(hits.lock().unwrap()[0].contains(r#""check":"b""#));

        // Quiet hours are over, and the agent was restarted.
        let morning = Alerter::new(
            Arc::new(Config {
                quiet_hours: None,
                ..cfg
            }),
            night.store.clone(),
        );
        morning.flush(Duration::from_secs(20)).await;
        assert_eq!(hits.lock().unwrap().len(), 2);
        assert!(hits.lock().unwrap()[1].contains(r#""check":"a""#));
    }

    #[tokio::test]
    async fn groups_for_people_but_not_for_programs() {
        let (webhook_url, single) = services::tests::serve("200 OK", "").await;
        let (slack, grouped) = services::tests::serve("200 OK", "").await;
        let mut cfg = Config {
            webhook_url,
            group_alerts: GoDuration::secs(600),
            ..Config::default()
        };
        cfg.channels.slack = Some(crate::config::Hook { url: slack });
        let alerter = alerter(cfg);
        for check in ["a", "b", "c"] {
            alerter
                .send(check, Severity::Critical, "unhealthy", "", "")
                .unwrap();
        }
        let due = queue::due_channels(&alerter.store, now()).unwrap();
        assert_eq!(due.into_iter().collect::<Vec<_>>(), ["webhook"]);
        alerter.flush(Duration::from_secs(20)).await;
        assert_eq!(single.lock().unwrap().len(), 3);
        assert_eq!(grouped.lock().unwrap().len(), 1);
        assert!(grouped.lock().unwrap()[0].contains("3 alerts on"));
        assert!(queue::pending(&alerter.store, "slack").unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failed_group_is_kept_whole_and_old_items_are_given_up() {
        let mut cfg = Config {
            group_alerts: GoDuration::secs(1),
            ..Config::default()
        };
        cfg.channels.slack = Some(crate::config::Hook {
            url: "http://127.0.0.1:1".into(),
        });
        let alerter = alerter(cfg);
        for check in ["old", "a", "b"] {
            let mut event = new_event(check, Severity::Critical, "unhealthy", "", "");
            if check == "old" {
                event.time = "2026-01-01T00:00:00Z".into();
            }
            alerter.queue(&event).unwrap();
        }
        alerter.flush(Duration::from_secs(20)).await;
        let left = queue::pending(&alerter.store, "slack").unwrap();
        let checks: Vec<_> = left.iter().map(|q| q.item.event.check.as_str()).collect();
        assert_eq!(checks, ["a", "b"]);
        assert!(left.iter().all(|q| q.item.attempts == 1));
        assert_eq!(left[0].item.next_try_at, left[1].item.next_try_at);
    }

    #[test]
    fn late_messages_say_when_it_happened() {
        let alerter = alerter(Config::default());
        let mut event = new_event("a", Severity::Info, "recovered", "", "m");
        assert_eq!(alerter.with_time("slack", &event), event);
        event.time = "2026-01-01T00:00:00Z".into();
        assert!(
            alerter
                .with_time("slack", &event)
                .message
                .starts_with("m\nThis happened at ")
        );
        assert_eq!(alerter.with_time("webhook", &event), event);
    }

    #[tokio::test]
    async fn dropping_run_stops_everything() {
        let mut cfg = Config {
            summary: Some(crate::config::Summary {
                time: "08:00".into(),
            }),
            ..Config::default()
        };
        cfg.channels.telegram = Some(crate::config::Telegram {
            bot_token: "1:SECRET".into(),
            chat_id: "42".into(),
            buttons: true,
            allowed_users: vec![],
        });
        let mut alerter = alerter(cfg);
        alerter.apis = Arc::new(services::Apis {
            telegram: "http://127.0.0.1:1".into(),
            ..Default::default()
        });
        let watch = Arc::downgrade(&alerter.busy);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), alerter.run())
                .await
                .is_err()
        );
        drop(alerter);
        for _ in 0..100 {
            if watch.strong_count() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("a task is still running");
    }
}
