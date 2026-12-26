//! Several servers in one dashboard: servers report to a hub, which alerts when one goes silent.
use crate::{alert::Alerter, config::Config, store::Store};
use anyhow::{Result, bail};
use std::{path::Path, sync::Arc};

/// `server add|remove|list` on the hub.
pub fn run(_config: &Path, _words: &[&str]) -> Result<()> {
    bail!("not implemented")
}

/// Sends reports to `cfg.hub` until dropped. Never returns; does nothing when no hub is set.
pub async fn send_reports(_cfg: Arc<Config>, _store: Store) {
    std::future::pending().await
}

/// On a hub, alerts when a server goes silent. Never returns; does nothing when `web.hub` is off.
pub async fn watch_servers(_cfg: Arc<Config>, _store: Store, _alerter: Alerter) {
    std::future::pending().await
}
