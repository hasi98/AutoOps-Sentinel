//! Ping, DNS and database servers.
use super::unhealthy;
use crate::{config::*, model::Outcome};

pub async fn ping(_c: &Ping) -> Outcome {
    unhealthy("not implemented")
}
pub async fn dns(_c: &Dns) -> Outcome {
    unhealthy("not implemented")
}
pub async fn database(_c: &Database) -> Outcome {
    unhealthy("not implemented")
}
