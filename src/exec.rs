//! Runs external commands with a timeout that kills the whole process group.
use std::{
    io::{ErrorKind, PipeReader, Read},
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::{process::Command, sync::oneshot, time};

const MAX_OUTPUT: usize = 64 * 1024;
/// How long to wait for leftover output and the exit status after a kill.
const KILL_GRACE: Duration = Duration::from_secs(1);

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

    fn failed(error: String) -> Self {
        Self {
            code: None,
            text: String::new(),
            error,
        }
    }
}

/// The start error of a program that is not installed.
pub fn not_installed(program: &str) -> String {
    format!("{program} is not installed")
}

/// `sh -c <script>`
pub async fn shell(script: &str, timeout: Duration) -> Output {
    run("sh", &["-c", script], timeout).await
}

/// Runs a program without a shell. Dropping the future also kills the process group.
pub async fn run(program: &str, args: &[&str], timeout: Duration) -> Output {
    run_capped(program, args, MAX_OUTPUT, timeout).await
}

/// Like `run`, but keeps up to `max_output` bytes of output.
pub async fn run_capped(
    program: &str,
    args: &[&str],
    max_output: usize,
    timeout: Duration,
) -> Output {
    let timed_out = || format!("timed out after {timeout:?}");
    if timeout.is_zero() {
        return Output::failed(timed_out());
    }

    let tail = Arc::new(Mutex::new(Tail::new(max_output)));
    let started = start(program, args, tail.clone());
    let (mut child, eof) = match started {
        Ok(started) => started,
        Err(e) if e.kind() == ErrorKind::NotFound => return Output::failed(not_installed(program)),
        Err(e) => return Output::failed(format!("start {program}: {e}")),
    };
    // Declared after `child`, so on drop the group is killed while the unreaped leader still reserves its id.
    let mut group = KillGroup::new(&child);

    let finished = time::timeout(timeout, async {
        // Output ends first: reaping earlier would free the group id while members may still run.
        let _ = eof.await;
        child.wait().await
    })
    .await;

    let (code, error) = match finished {
        Ok(status) => {
            group.disarm();
            match status {
                Ok(status) => (status.code(), describe(status)),
                Err(e) => (None, e.to_string()),
            }
        }
        Err(_) => {
            drop(group);
            let _ = child.start_kill();
            // `eof` was consumed above, so the reader's progress is watched through the shared buffer.
            let _ = time::timeout(KILL_GRACE, async {
                let _ = child.wait().await;
                while !lock(&tail).done {
                    time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            (None, timed_out())
        }
    };
    let text = lock(&tail).text();
    Output { code, text, error }
}

/// Starts the program and a thread that collects its output. The receiver resolves at end of output.
fn start(
    program: &str,
    args: &[&str],
    tail: Arc<Mutex<Tail>>,
) -> std::io::Result<(tokio::process::Child, oneshot::Receiver<()>)> {
    let (reader, writer) = std::io::pipe()?;
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer)
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);

    let (done, eof) = oneshot::channel();
    // A plain thread: a pipe held open by an escaped process must not block runtime shutdown.
    std::thread::Builder::new()
        .name("exec-output".into())
        .spawn(move || {
            collect(reader, &tail);
            let _ = done.send(());
        })?;
    // `command` holds the parent's writer ends; dropping it on return lets the reader see EOF.
    Ok((command.spawn()?, eof))
}

fn collect(mut reader: PipeReader, tail: &Mutex<Tail>) {
    let mut chunk = [0; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => lock(tail).push(&chunk[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    lock(tail).done = true;
}

fn lock(tail: &Mutex<Tail>) -> std::sync::MutexGuard<'_, Tail> {
    tail.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Tail {
    bytes: Vec<u8>,
    max: usize,
    done: bool,
}

impl Tail {
    fn new(max: usize) -> Self {
        Self {
            bytes: Vec::new(),
            max,
            done: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
        if self.bytes.len() > 2 * self.max {
            // The extra bytes keep a character cut here outside the part that is returned.
            self.bytes.drain(..self.bytes.len() - self.max - 4);
        }
    }

    fn text(&self) -> String {
        let text = String::from_utf8_lossy(&self.bytes);
        let mut from = text.len().saturating_sub(self.max);
        while !text.is_char_boundary(from) {
            from += 1;
        }
        text[from..].to_owned()
    }
}

fn describe(status: ExitStatus) -> String {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return format!("signal {signal}");
    }
    match status.code() {
        Some(0) => String::new(),
        Some(code) => format!("exit status {code}"),
        None => status.to_string(),
    }
}

/// Kills the child's process group on drop unless disarmed.
struct KillGroup(Option<u32>);

impl KillGroup {
    fn new(child: &tokio::process::Child) -> Self {
        Self(child.id())
    }

    /// Call once the child is reaped: its id may then belong to someone else.
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for KillGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(id) = self.0.and_then(|id| i32::try_from(id).ok()) {
            use nix::{sys::signal, unistd::Pid};
            let _ = signal::killpg(Pid::from_raw(id), signal::Signal::SIGKILL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_keeps_the_end_on_a_char_boundary() {
        let mut tail = Tail::new(MAX_OUTPUT);
        for _ in 0..40_000 {
            tail.push("aé€".as_bytes());
        }
        tail.push(b"end");
        let text = tail.text();
        assert!(text.len() <= MAX_OUTPUT && text.len() > MAX_OUTPUT - 4);
        assert!(text.ends_with("€end") && !text.contains('\u{fffd}'));
    }

    #[tokio::test]
    async fn zero_timeout_and_missing_program_fail() {
        let out = run("no-such-program-here", &[], Duration::ZERO).await;
        assert_eq!(
            (out.code, out.error.as_str()),
            (None, "timed out after 0ns")
        );
        let out = run("no-such-program-here", &[], Duration::from_secs(5)).await;
        assert_eq!(
            (out.code, out.error),
            (None, not_installed("no-such-program-here"))
        );
    }

    #[cfg(unix)]
    mod unix {
        use super::super::*;
        use nix::{sys::signal::kill, unistd::Pid};
        use std::time::Instant;

        const LONG: Duration = Duration::from_secs(20);

        /// Gone, or a zombie waiting for an init that may be slow (or absent, in a container).
        fn is_dead(pid: i32) -> bool {
            kill(Pid::from_raw(pid), None).is_err()
                || std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |stat| {
                    stat.rsplit(')')
                        .next()
                        .is_some_and(|s| s.trim_start().starts_with('Z'))
                })
        }

        async fn assert_dies(pid: i32) {
            for _ in 0..100 {
                if is_dead(pid) {
                    return;
                }
                time::sleep(Duration::from_millis(50)).await;
            }
            panic!("process {pid} is still running");
        }

        #[tokio::test]
        async fn interleaves_stdout_and_stderr() {
            let out = shell("echo a; echo b >&2; echo c; echo d >&2", LONG).await;
            assert!(out.ok());
            assert_eq!(
                (out.text.as_str(), out.error.as_str()),
                ("a\nb\nc\nd\n", "")
            );
        }

        #[tokio::test]
        async fn reports_exit_code_and_signal() {
            let out = shell("echo no; exit 3", LONG).await;
            assert_eq!(
                (out.code, out.text.as_str(), out.error.as_str()),
                (Some(3), "no\n", "exit status 3")
            );
            let out = shell("kill -9 $$", LONG).await;
            assert_eq!((out.code, out.error.as_str()), (None, "signal 9"));
        }

        #[tokio::test]
        async fn stdin_is_empty() {
            assert!(shell("cat", LONG).await.ok());
        }

        #[tokio::test]
        async fn timeout_kills_grandchildren_and_keeps_output() {
            let begin = Instant::now();
            let out = shell("sleep 60 & echo $!; wait", Duration::from_millis(500)).await;
            assert!(
                begin.elapsed() < Duration::from_secs(5),
                "took {:?}",
                begin.elapsed()
            );
            assert_eq!(
                (out.code, out.error.as_str()),
                (None, "timed out after 500ms")
            );
            assert_dies(out.text.trim().parse().unwrap()).await;
        }

        #[tokio::test]
        async fn drop_kills_the_group() {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("pid");
            let script = format!(
                "sleep 60 & echo $! > '{0}.tmp'; mv '{0}.tmp' '{0}'; wait",
                file.display()
            );
            let task = tokio::spawn(async move { shell(&script, LONG).await.code });
            let mut pid = None;
            for _ in 0..200 {
                pid = std::fs::read_to_string(&file).ok();
                if pid.is_some() {
                    break;
                }
                time::sleep(Duration::from_millis(50)).await;
            }
            let pid = pid.expect("script did not start").trim().parse().unwrap();
            assert!(!is_dead(pid));
            task.abort();
            assert!(task.await.is_err());
            assert_dies(pid).await;
        }
    }
}
