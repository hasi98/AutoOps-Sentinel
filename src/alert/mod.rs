//! Alerts: cooldown, the JSON Lines log, and delivery to channels through a persistent retry queue.
use crate::{
    config::Config,
    model::{AlertEvent, OutboxItem, Severity, now},
    store::Store,
};
use anyhow::{Context, Result};
use std::{
    collections::{BTreeSet, HashSet},
    io::Write as _,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::task::JoinSet;

mod services;
pub use services::{channels, deliver};
pub(crate) use services::{describe, http};

const FIRST_RETRY_SECS: i64 = 10;
const MAX_RETRY_SECS: i64 = 15 * 60;
const GIVE_UP_SECS: i64 = 24 * 3600;
const STORE_RETRY: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct Alerter {
    pub cfg: Arc<Config>,
    pub store: Store,
    /// Channels with a delivery in progress. Each channel sends one alert at a time, in order,
    /// so a dead channel only holds up itself and no item is sent twice at once.
    busy: Arc<Mutex<HashSet<String>>>,
}

impl Alerter {
    pub fn new(cfg: Arc<Config>, store: Store) -> Self {
        Self {
            cfg,
            store,
            busy: Arc::default(),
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
        let logged = match self.cfg.log_file.as_str() {
            "" => Ok(()),
            path => append_line(path, &event).with_context(|| format!("write alert log {path}")),
        };
        self.queue(&event)
            .and_then(|()| self.store.set_last_alert(&key))
            .context("queue alert")?;
        crate::warning!("alert sent", "check" => check, "status" => status, "detail" => detail);
        logged.map(|()| true)
    }

    fn queue(&self, event: &AlertEvent) -> Result<()> {
        // One failed insert must not keep the alert from the other channels.
        let mut result = self.store.add_alert(event).map(drop);
        for channel in channels(&self.cfg) {
            result = result.and(self.store.enqueue(channel, event));
        }
        result
    }

    /// Delivers queued alerts forever, retrying with backoff.
    pub async fn run(&self) {
        let mut tasks = JoinSet::new();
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
        }
    }

    /// Tries everything that is due once, for `-once`.
    pub async fn flush(&self, limit: Duration) {
        let mut tasks = JoinSet::new();
        if let Err(err) = self.start_deliveries(&mut tasks) {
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
                let (cfg, event) = (self.cfg.clone(), event.clone());
                (
                    channel,
                    tokio::spawn(async move { deliver(&cfg, channel, &event).await }),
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
        let due: BTreeSet<String> = self
            .store
            .due_deliveries()?
            .into_iter()
            .map(|item| item.channel)
            .collect();
        for channel in due {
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

    /// Sends a channel's due items, oldest first. Failed ones move to a later time, so this ends.
    async fn drain(&self, channel: &str) -> Result<()> {
        while let Some(item) = self
            .store
            .due_deliveries()?
            .into_iter()
            .find(|item| item.channel == channel)
        {
            self.attempt(&item).await?;
        }
        Ok(())
    }

    /// Errors only when the store fails.
    async fn attempt(&self, item: &OutboxItem) -> Result<()> {
        let (channel, check) = (&item.channel, &item.event.check);
        if !channels(&self.cfg).contains(&channel.as_str()) {
            crate::warning!("alert dropped, channel is no longer configured", "channel" => channel, "check" => check);
            return self.store.delivered(item.id);
        }
        let Err(err) = deliver(&self.cfg, channel, &item.event).await else {
            return self.store.delivered(item.id);
        };
        let error = format!("{err:#}");
        if age_secs(&item.event, now()) >= GIVE_UP_SECS {
            crate::error!("alert delivery given up", "channel" => channel, "check" => check, "error" => error);
            return self.store.delivered(item.id);
        }
        let asked = err
            .downcast_ref::<services::Rejected>()
            .and_then(|r| r.retry_after);
        let wait = backoff_secs(item.attempts).max(asked.unwrap_or(0).min(GIVE_UP_SECS));
        crate::warning!("alert delivery failed", "channel" => channel, "check" => check, "error" => error, "retry_in" => format!("{wait}s"));
        self.store.retry_delivery(item.id, now() + wait)
    }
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
    chrono::DateTime::parse_from_rfc3339(&event.time)
        .map_or(i64::MAX, |time| now - time.timestamp())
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
}
