//! Runs checks, applies fixes level by level, and raises alerts.
use crate::{alert::Alerter, config::Config, store::Store};
use anyhow::Result;
use std::sync::Arc;

pub struct Engine {
    pub cfg: Arc<Config>,
    pub store: Store,
    pub alerter: Alerter,
    pub dry_run: bool,
}

impl Engine {
    /// Runs until the future is dropped.
    pub async fn run(&self) -> Result<()> { todo!() }
    /// One evaluation of every check. An error means handling some check failed.
    pub async fn run_once(&self) -> Result<()> { todo!() }
}
