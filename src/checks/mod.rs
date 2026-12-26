//! One function per check kind. Checks never fail: a problem is an unhealthy outcome.
mod jobs;
mod network;
mod probes;
pub(crate) mod resources;
mod services;
pub(crate) mod system;
mod watch;

pub use watch::file_key;

use crate::{config::Kind, model::Outcome, store::Store};
use std::time::Duration;

/// `timeout` bounds checks that run a program; network checks use their own setting.
pub async fn run(name: &str, kind: &Kind, store: &Store, timeout: Duration) -> Outcome {
    match kind {
        Kind::Disk(c) => system::disk(name, c, timeout).await,
        Kind::Memory(c) => system::memory(c),
        Kind::Load(c) => system::load(c),
        Kind::Process(c) => system::process(name, c, timeout).await,
        Kind::Smart(c) => system::smart(c, timeout).await,
        Kind::Systemd(c) => services::systemd(c, timeout).await,
        Kind::Container(c) => services::container(c, timeout).await,
        Kind::Http(c) => network::http(c).await,
        Kind::Tcp(c) => network::tcp(c).await,
        Kind::Tls(c) => network::tls(c).await,
        Kind::Heartbeat(c) => jobs::heartbeat(name, c, store),
        Kind::Command(c) => jobs::command(c, timeout).await,
        Kind::Cpu(c) => resources::cpu(c).await,
        Kind::Swap(c) => resources::swap(c),
        Kind::Inode(c) => resources::inode(name, c, timeout).await,
        Kind::Network(c) => resources::network(c).await,
        Kind::Temperature(c) => resources::temperature(name, c, timeout).await,
        Kind::Gpu(c) => resources::gpu(c, timeout).await,
        Kind::Ping(c) => probes::ping(c).await,
        Kind::Dns(c) => probes::dns(c).await,
        Kind::Database(c) => probes::database(c).await,
        Kind::Log(c) => watch::log(name, c, store, timeout).await,
        Kind::Login(c) => watch::login(c, timeout).await,
        Kind::File(c) => watch::file(name, c, store, timeout).await,
    }
}

fn outcome(healthy: bool, detail: String, metric: Option<f64>) -> Outcome {
    Outcome {
        healthy,
        detail,
        metric,
    }
}

fn unhealthy(detail: impl Into<String>) -> Outcome {
    outcome(false, detail.into(), None)
}

/// First line of the trimmed text, at most 500 characters.
fn first_line(text: &str) -> String {
    text.trim()
        .lines()
        .next()
        .unwrap_or_default()
        .trim_end()
        .chars()
        .take(500)
        .collect()
}
