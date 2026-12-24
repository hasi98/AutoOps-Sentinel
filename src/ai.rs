//! Explains a failing check with the Claude API. The answer is text for a human; it is never executed.
use crate::{config::Config, model::Diagnosis, store::Store};
use anyhow::Result;

/// Gathers context, asks the model, stores and returns the diagnosis.
pub async fn diagnose(cfg: &Config, store: &Store, check: &str) -> Result<Diagnosis> { let _ = (cfg, store, check); todo!() }
