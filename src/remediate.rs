//! Runs fix steps: shell commands and built-in actions.
use crate::{
    config::{Builtin, Step},
    exec,
};
use std::time::{Duration, Instant};

pub struct StepResult {
    pub ok: bool,
    /// Combined output, or the reason it failed. Shell failures read `command "x" failed: exit status 1: <output>`.
    pub text: String,
    pub duration_ms: i64,
}

/// The exact text shown in approvals, logs and the audit log.
pub fn describe(step: &Step) -> String {
    match step {
        Step::Shell(command) => command.clone(),
        Step::Builtin(Builtin::DiskCleanup { journal_days }) => {
            format!("disk_cleanup: keep {journal_days} days of journal, clean the package cache")
        }
        Step::Builtin(Builtin::RestartService { service }) => format!("restart_service: {service}"),
        Step::Builtin(Builtin::RestartContainer { container }) => {
            format!("restart_container: {container}")
        }
        Step::Builtin(Builtin::RotateLogs { config }) => format!("rotate_logs: {config}"),
    }
}

pub async fn run(step: &Step, timeout: Duration) -> StepResult {
    let start = Instant::now();
    let result = match step {
        Step::Shell(command) => finish(command, exec::shell(command, timeout).await),
        Step::Builtin(action) => builtin(action, timeout).await,
    };
    let ok = result.is_ok();
    let (Ok(text) | Err(text)) = result;
    StepResult {
        ok,
        text,
        duration_ms: start.elapsed().as_millis() as i64,
    }
}

async fn builtin(action: &Builtin, timeout: Duration) -> Result<String, String> {
    match action {
        Builtin::DiskCleanup { journal_days } => {
            let vacuum = format!("--vacuum-time={journal_days}d");
            let mut text = program("journalctl", &[&vacuum], timeout).await?;
            let cleaners: [(&str, &[&str]); 3] = [
                ("apt-get", &["clean"]),
                ("dnf", &["clean", "all"]),
                ("yum", &["clean", "all"]),
            ];
            if let Some((name, args)) = cleaners.into_iter().find(|(name, _)| installed(name)) {
                text += &program(name, args, timeout).await?;
            }
            Ok(text)
        }
        Builtin::RestartService { service } => {
            program(
                "systemctl",
                &["restart", "--", operand("service", service)?],
                timeout,
            )
            .await
        }
        Builtin::RestartContainer { container } => {
            let container = operand("container", container)?;
            let engine = ["docker", "podman"]
                .into_iter()
                .find(|name| installed(name))
                .ok_or("neither docker nor podman is installed")?;
            program(engine, &["restart", "--", container], timeout).await
        }
        Builtin::RotateLogs { config } => {
            program(
                "logrotate",
                &["--force", operand("config", config)?],
                timeout,
            )
            .await
        }
    }
}

/// A name that a program could mistake for an option is refused.
fn operand<'a>(what: &str, value: &'a str) -> Result<&'a str, String> {
    if value.is_empty() || value.starts_with('-') {
        return Err(format!("invalid {what} {value:?}"));
    }
    Ok(value)
}

async fn program(name: &str, args: &[&str], timeout: Duration) -> Result<String, String> {
    if !installed(name) {
        return Err(format!("{name} is not installed"));
    }
    finish(
        &format!("{name} {}", args.join(" ")),
        exec::run(name, args, timeout).await,
    )
}

fn finish(command: &str, out: exec::Output) -> Result<String, String> {
    if out.ok() {
        return Ok(out.text);
    }
    Err(format!(
        "command {command:?} failed: {}: {}",
        out.error, out.text
    ))
}

fn installed(name: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(name).is_file()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn refuses_names_that_look_like_options() {
        for step in [
            Builtin::RestartService {
                service: "--force".into(),
            },
            Builtin::RestartService {
                service: String::new(),
            },
            Builtin::RotateLogs {
                config: "-s/tmp/x".into(),
            },
        ] {
            let result = run(&Step::Builtin(step), Duration::from_secs(1)).await;
            assert!(!result.ok);
            assert!(result.text.starts_with("invalid "), "{}", result.text);
        }
    }
}
