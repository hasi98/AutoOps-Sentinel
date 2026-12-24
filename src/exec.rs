//! Runs external commands with a timeout that kills the whole process group.
use std::time::Duration;

pub struct Output {
    /// None when killed by a signal, timed out, or not started.
    pub code: Option<i32>,
    /// stdout and stderr interleaved, as UTF-8 (lossy), capped at 64 KiB (the tail is kept).
    pub text: String,
    /// Empty on success, else "exit status 2", "signal 9", "timed out after 20s" or the start error.
    pub error: String,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }
}

/// `sh -c <script>`
pub async fn shell(script: &str, timeout: Duration) -> Output {
    run("sh", &["-c", script], timeout).await
}

/// Runs a program without a shell. Dropping the future also kills the process group.
pub async fn run(program: &str, args: &[&str], timeout: Duration) -> Output {
    let _ = (program, args, timeout);
    todo!()
}
