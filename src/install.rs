//! Installs, updates and removes the service.
use anyhow::{Result, bail};
use std::path::Path;

pub async fn run(_config: &Path, _words: &[&str]) -> Result<()> {
    bail!("not implemented")
}
