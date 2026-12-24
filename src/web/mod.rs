//! Dashboard and JSON API. See docs/api.md.
use crate::{alert::Alerter, config::Config, store::Store};
use anyhow::Result;
use std::sync::Arc;

#[derive(Clone)]
pub struct App {
    pub cfg: Arc<Config>,
    pub store: Store,
    pub alerter: Alerter,
    pub dry_run: bool,
}

/// Reads or creates the login token. Returns it with the path it lives at.
pub fn token(cfg: &Config) -> Result<(String, std::path::PathBuf)> { let _ = cfg; todo!() }

/// All routes, ready to serve or to call in tests.
pub fn router(app: App, token: String) -> axum::Router { let _ = (app, token); todo!() }

/// Binds `cfg.web.listen` and serves until dropped.
pub async fn serve(app: App) -> Result<()> { let _ = app; todo!() }
