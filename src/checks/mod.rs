//! One function per check kind. Checks never fail: a problem is an unhealthy outcome.
use crate::{config::Kind, model::Outcome, store::Store};
use std::time::Duration;

/// `timeout` bounds checks that run a program; network checks use their own setting.
pub async fn run(name: &str, kind: &Kind, store: &Store, timeout: Duration) -> Outcome {
    let _ = (name, kind, store, timeout);
    todo!()
}
