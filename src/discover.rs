//! Finds things on this server worth watching and suggests checks for them.
use anyhow::{Result, bail};
use std::path::Path;

pub async fn run(_config: &Path, _words: &[&str], _json: bool) -> Result<()> {
    bail!("not implemented")
}
