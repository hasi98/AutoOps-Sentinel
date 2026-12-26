//! Log lines, failed sign-ins and changed files.
use super::unhealthy;
use crate::{config::*, model::Outcome, store::Store};
use std::time::Duration;

/// Store key of a file check's accepted hash. The engine deletes it on reset.
pub fn file_key(check: &str) -> String {
    format!("file:{check}")
}

pub async fn log(_name: &str, _c: &Log, _store: &Store, _timeout: Duration) -> Outcome {
    unhealthy("not implemented")
}
pub async fn login(_c: &Login, _timeout: Duration) -> Outcome {
    unhealthy("not implemented")
}
pub async fn file(_name: &str, _c: &File, _store: &Store) -> Outcome {
    unhealthy("not implemented")
}
