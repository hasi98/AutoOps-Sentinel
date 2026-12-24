//! Decides whether a check is under maintenance now.
use crate::{config::{Config, Window}, store::Store};
use anyhow::Result;

pub fn validate(window: &Window) -> Result<()> { let _ = window; todo!() }

/// Reason text when `check` is in a configured or temporary window. Fixes and alerts pause; checks still run.
pub fn active(cfg: &Config, store: &Store, check: &str) -> Option<String> { let _ = (cfg, store, check); todo!() }
