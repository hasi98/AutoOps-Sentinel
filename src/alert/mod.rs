//! Alerts: cooldown, the JSON Lines log, and delivery to channels through a persistent retry queue.
use crate::{config::Config, model::{AlertEvent, Severity}, store::Store};
use anyhow::Result;
use std::{sync::Arc, time::Duration};

#[derive(Clone)]
pub struct Alerter {
    pub cfg: Arc<Config>,
    pub store: Store,
}

impl Alerter {
    pub fn new(cfg: Arc<Config>, store: Store) -> Self {
        Self { cfg, store }
    }

    /// Fills in time and host, applies the cooldown (per check and status), writes the log file,
    /// records the alert and queues it for every channel. Returns false when the cooldown held it back.
    pub fn send(&self, check: &str, severity: Severity, status: &str, detail: &str, message: &str) -> Result<bool> {
        let _ = (check, severity, status, detail, message);
        todo!()
    }

    /// Delivers queued alerts forever, retrying with backoff.
    pub async fn run(&self) { todo!() }

    /// Tries everything that is due once, for `-once`.
    pub async fn flush(&self, limit: Duration) { let _ = limit; todo!() }

    /// Sends a test alert straight to every configured channel: (channel, error if it failed).
    pub async fn test(&self) -> Vec<(String, Option<String>)> { todo!() }
}

/// Names of configured channels: webhook, slack, discord, telegram, email.
pub fn channels(cfg: &Config) -> Vec<&'static str> { let _ = cfg; todo!() }

/// Delivers one event to one channel. Errors never contain URLs or tokens.
pub async fn deliver(cfg: &Config, channel: &str, event: &AlertEvent) -> Result<()> { let _ = (cfg, channel, event); todo!() }
