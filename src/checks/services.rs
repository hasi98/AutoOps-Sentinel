//! Checks for managed services.
use super::{first_line, outcome, unhealthy};
use crate::{
    config::{Container, Systemd},
    exec,
    model::Outcome,
};
use std::time::Duration;

const STATE_FORMAT: &str = "{{.State.Status}} {{if .State.Health}}{{.State.Health.Status}}{{end}}";

pub async fn systemd(cfg: &Systemd, timeout: Duration) -> Outcome {
    let out = exec::run("systemctl", &["is-active", "--", &cfg.service], timeout).await;
    let state = match out.text.trim() {
        "" => out.error.as_str(),
        state => state,
    };
    outcome(
        out.ok() && state == "active",
        format!("{} state: {state}", cfg.service),
        None,
    )
}

pub async fn container(cfg: &Container, timeout: Duration) -> Outcome {
    let name = &cfg.container;
    let args = ["inspect", "--format", STATE_FORMAT, "--", name];
    let mut out = exec::run("docker", &args, timeout).await;
    if out.error == exec::not_installed("docker") {
        out = exec::run("podman", &args, timeout).await;
        if out.error == exec::not_installed("podman") {
            return unhealthy("neither docker nor podman is installed");
        }
    }
    if !out.ok() {
        let reason = first_line(&out.text);
        return unhealthy(format!(
            "{name}: {}",
            if reason.is_empty() {
                &out.error
            } else {
                &reason
            }
        ));
    }
    judge_container(name, &out.text)
}

/// Reads the last line, since the CLI may print warnings first.
fn judge_container(name: &str, output: &str) -> Outcome {
    let mut words = output
        .trim()
        .lines()
        .last()
        .unwrap_or_default()
        .split_whitespace();
    let status = words.next().unwrap_or("unknown");
    let health = words.next().unwrap_or_default();
    let healthy = status == "running" && matches!(health, "" | "none" | "healthy" | "starting");
    let health = if health.is_empty() {
        String::new()
    } else {
        format!(", health: {health}")
    };
    outcome(healthy, format!("{name} state: {status}{health}"), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn judges_container_state() {
        for (output, healthy, detail) in [
            ("running \n", true, "web state: running"),
            (
                "warning: x\nrunning healthy\n",
                true,
                "web state: running, health: healthy",
            ),
            (
                "running starting",
                true,
                "web state: running, health: starting",
            ),
            (
                "running unhealthy",
                false,
                "web state: running, health: unhealthy",
            ),
            ("exited ", false, "web state: exited"),
            ("", false, "web state: unknown"),
        ] {
            let out = judge_container("web", output);
            assert_eq!((out.healthy, out.detail.as_str()), (healthy, detail));
        }
    }
}
