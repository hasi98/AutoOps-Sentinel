//! CPU, swap, inodes, network traffic, temperature and GPU.
use super::unhealthy;
use crate::{config::*, model::Outcome};
use std::time::Duration;

pub async fn cpu(_c: &Cpu) -> Outcome {
    unhealthy("not implemented")
}
pub fn swap(_c: &Swap) -> Outcome {
    unhealthy("not implemented")
}
pub async fn inode(_c: &Inode, _timeout: Duration) -> Outcome {
    unhealthy("not implemented")
}
pub async fn network(_c: &Network) -> Outcome {
    unhealthy("not implemented")
}
pub fn temperature(_c: &Temperature) -> Outcome {
    unhealthy("not implemented")
}
pub async fn gpu(_c: &Gpu, _timeout: Duration) -> Outcome {
    unhealthy("not implemented")
}
