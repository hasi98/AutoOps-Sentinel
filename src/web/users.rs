//! Dashboard accounts.
use anyhow::{Result, bail};
use std::path::Path;

/// `user add|remove|password|list`.
pub fn run(_config: &Path, _words: &[&str]) -> Result<()> {
    bail!("not implemented")
}
