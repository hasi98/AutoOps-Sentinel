//! Checks for the machine itself: disks, memory, load and processes.
use super::{first_line, outcome, unhealthy};
use crate::{
    config::{Disk, Load, Memory, Process, Smart},
    exec,
    model::Outcome,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    sync::{Mutex, PoisonError},
    time::Duration,
};
use tokio::sync::oneshot::{self, error::TryRecvError};

/// Runs blocking work in its own thread, so a hung mount cannot stall the agent or its shutdown.
/// While an earlier thread with the same name is still stuck, later runs wait on it instead of
/// adding another.
pub(crate) struct Guard<T>(Mutex<BTreeMap<String, oneshot::Receiver<T>>>);

impl<T: Send + 'static> Guard<T> {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(BTreeMap::new()))
    }

    pub(crate) async fn run(
        &self,
        name: &str,
        timeout: Duration,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, String> {
        let stuck = || self.0.lock().unwrap_or_else(PoisonError::into_inner);

        let previous = stuck()
            .remove(name)
            .and_then(|mut rx| matches!(rx.try_recv(), Err(TryRecvError::Empty)).then_some(rx));
        let mut rx = match previous {
            Some(rx) => rx,
            None => {
                let (tx, rx) = oneshot::channel();
                std::thread::Builder::new()
                    .name("check".into())
                    .spawn(move || {
                        let _ = tx.send(work());
                    })
                    .map_err(|e| format!("start thread: {e}"))?;
                rx
            }
        };
        match tokio::time::timeout(timeout, &mut rx).await {
            Ok(result) => result.map_err(|_| "check crashed".into()),
            Err(_) => {
                stuck().insert(name.to_owned(), rx);
                Err(format!("timed out after {timeout:?}"))
            }
        }
    }
}

pub(super) async fn blocking(
    name: &str,
    timeout: Duration,
    work: impl FnOnce() -> Outcome + Send + 'static,
) -> Outcome {
    static CHECKS: Guard<Outcome> = Guard::new();
    CHECKS
        .run(name, timeout, work)
        .await
        .unwrap_or_else(unhealthy)
}

pub async fn disk(name: &str, cfg: &Disk, timeout: Duration) -> Outcome {
    let cfg = cfg.clone();
    blocking(name, timeout, move || match blocks(&cfg.path) {
        Ok((total, available)) => judge_disk(&cfg, total, available),
        Err(e) => unhealthy(format!("{}: {e}", cfg.path)),
    })
    .await
}

/// Total blocks, and those available to unprivileged users.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // The width differs between targets.
fn blocks(path: &str) -> std::io::Result<(u64, u64)> {
    let stat = nix::sys::statvfs::statvfs(path)?;
    Ok((stat.blocks() as u64, stat.blocks_available() as u64))
}

#[cfg(not(unix))]
fn blocks(_: &str) -> std::io::Result<(u64, u64)> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Total bytes, and those available to unprivileged users.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // The width differs between targets.
pub(crate) fn space(path: &str) -> std::io::Result<(u64, u64)> {
    let stat = nix::sys::statvfs::statvfs(path)?;
    let bytes = |blocks: u64| blocks.saturating_mul(stat.fragment_size() as u64);
    Ok((
        bytes(stat.blocks() as u64),
        bytes(stat.blocks_available() as u64),
    ))
}

#[cfg(not(unix))]
pub(crate) fn space(_: &str) -> std::io::Result<(u64, u64)> {
    Err(std::io::ErrorKind::Unsupported.into())
}

fn judge_disk(cfg: &Disk, total: u64, available: u64) -> Outcome {
    if total == 0 {
        return unhealthy("filesystem reports zero size");
    }
    let used = (total as f64 - available as f64) / total as f64 * 100.0;
    let detail = format!(
        "{} used {used:.1}%, threshold {:.1}%",
        cfg.path, cfg.max_used_percent
    );
    outcome(used <= cfg.max_used_percent, detail, Some(used))
}

pub(crate) fn read_proc(path: &str) -> Result<String, String> {
    fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))
}

pub fn memory(cfg: &Memory) -> Outcome {
    match read_proc("/proc/meminfo").and_then(|text| available_kb(&text)) {
        Ok(kb) => {
            let mb = kb / 1024;
            let detail = format!(
                "available memory {mb}MB, minimum {}MB",
                cfg.min_available_mb
            );
            outcome(mb >= cfg.min_available_mb, detail, Some(mb as f64))
        }
        Err(e) => unhealthy(e),
    }
}

fn available_kb(meminfo: &str) -> Result<u64, String> {
    meminfo_kb(meminfo, "MemAvailable")
}

pub(crate) fn meminfo_kb(meminfo: &str, field: &str) -> Result<u64, String> {
    meminfo
        .lines()
        .find_map(|line| line.strip_prefix(field)?.strip_prefix(':'))
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
        .ok_or_else(|| format!("{field} not found in /proc/meminfo"))
}

pub fn load(cfg: &Load) -> Outcome {
    match read_proc("/proc/loadavg").and_then(|text| load_1m(&text)) {
        Ok(load) => {
            let detail = format!("1m load {load:.2}, threshold {:.2}", cfg.max_load_1);
            outcome(load <= cfg.max_load_1, detail, Some(load))
        }
        Err(e) => unhealthy(e),
    }
}

fn load_1m(loadavg: &str) -> Result<f64, String> {
    let first = loadavg
        .split_whitespace()
        .next()
        .ok_or("empty /proc/loadavg")?;
    first
        .parse()
        .map_err(|_| format!("unexpected /proc/loadavg value {first:?}"))
}

pub async fn process(name: &str, cfg: &Process, timeout: Duration) -> Outcome {
    let cfg = cfg.clone();
    // Reading another process's command line can block when that process is stuck.
    blocking(name, timeout, move || match count_processes(&cfg) {
        Ok(count) => {
            let what = if cfg.cmdline.is_empty() {
                &cfg.process
            } else {
                &cfg.cmdline
            };
            outcome(
                count >= cfg.min_count,
                format!("{what}: {count} running, minimum {}", cfg.min_count),
                Some(count.into()),
            )
        }
        Err(e) => unhealthy(format!("/proc: {e}")),
    })
    .await
}

fn count_processes(cfg: &Process) -> std::io::Result<u32> {
    let own = std::process::id();
    let mut count = 0;
    for entry in fs::read_dir("/proc")? {
        let Ok(entry) = entry else { continue };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == own {
            continue;
        }
        // A process may exit at any point during the scan.
        let read = |file| fs::read(entry.path().join(file));
        let (Ok(stat), Ok(comm), Ok(cmdline)) = (read("stat"), read("comm"), read("cmdline"))
        else {
            continue;
        };
        if !is_zombie(&stat) && matches(cfg, comm.trim_ascii_end(), &cmdline) {
            count += 1;
        }
    }
    Ok(count)
}

/// The state follows the name, which is in parentheses and may itself contain any character.
fn is_zombie(stat: &[u8]) -> bool {
    let state = stat
        .iter()
        .rposition(|&b| b == b')')
        .and_then(|end| stat.get(end + 2));
    matches!(state, Some(b'Z' | b'X'))
}

fn matches(cfg: &Process, comm: &[u8], cmdline: &[u8]) -> bool {
    if !cfg.cmdline.is_empty() {
        let args: Vec<_> = cmdline
            .split(|&b| b == 0)
            .map(String::from_utf8_lossy)
            .collect();
        return args.join(" ").contains(&cfg.cmdline);
    }
    /// The kernel keeps this many bytes of the name.
    const COMM_LEN: usize = 15;
    let name = cfg.process.as_bytes();
    let argv0 = cmdline.split(|&b| b == 0).next().unwrap_or_default();
    let base = argv0.rsplit(|&b| b == b'/').next().unwrap_or_default();
    if base == name {
        return true;
    }
    if name.len() <= COMM_LEN {
        return comm == name;
    }
    // Two long names can share a truncated one; argv[0] tells them apart when it has the full name.
    comm == &name[..COMM_LEN] && !base.starts_with(comm)
}

pub async fn smart(cfg: &Smart, timeout: Duration) -> Outcome {
    let out = exec::run("smartctl", &["-H", "-A", "-j", &cfg.device], timeout).await;
    if out.code.is_none() {
        let hint = if out.error == exec::not_installed("smartctl") {
            " (install smartmontools)"
        } else {
            ""
        };
        return unhealthy(format!("{}: {}{hint}", cfg.device, out.error));
    }
    // The exit code is a bitmask that is also set for old, harmless log entries, so only the report counts.
    judge_smart(&cfg.device, &out.text)
}

fn judge_smart(device: &str, output: &str) -> Outcome {
    let json = output
        .find('{')
        .zip(output.rfind('}'))
        .and_then(|(start, end)| output.get(start..=end));
    let Some(report) = json.and_then(|json| serde_json::from_str::<Value>(json).ok()) else {
        return unhealthy(format!(
            "{device}: no JSON from smartctl (version 7 or later is needed): {}",
            first_line(output)
        ));
    };
    let temperature = report["temperature"]["current"].as_f64();
    let Some(passed) = report["smart_status"]["passed"].as_bool() else {
        let messages = report["smartctl"]["messages"]
            .as_array()
            .into_iter()
            .flatten();
        let reason = messages
            .filter_map(|m| m["string"].as_str())
            .collect::<Vec<_>>()
            .join("; ");
        let reason = if reason.is_empty() {
            "no SMART health status reported"
        } else {
            &reason
        };
        let hint = if reason.contains("Permission denied") {
            " (smartctl needs root)"
        } else {
            ""
        };
        return outcome(false, format!("{device}: {reason}{hint}"), temperature);
    };
    let verdict = if passed {
        "passed"
    } else {
        "FAILED: the drive predicts its own failure"
    };
    let degrees = temperature.map(|t| format!(", {t}°C")).unwrap_or_default();
    outcome(
        passed,
        format!("{device} SMART health {verdict}{degrees}"),
        temperature,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn judges_disk() {
        let cfg = Disk {
            path: "/".into(),
            max_used_percent: 90.0,
            forecast_days: 0,
        };
        let out = judge_disk(&cfg, 1000, 100);
        assert_eq!(
            (out.healthy, out.detail.as_str()),
            (true, "/ used 90.0%, threshold 90.0%")
        );
        assert!(!judge_disk(&cfg, 1000, 99).healthy);
        assert_eq!(
            judge_disk(&cfg, 0, 0).detail,
            "filesystem reports zero size"
        );
    }

    #[test]
    fn parses_proc_files() {
        assert_eq!(
            available_kb("MemTotal:  8000 kB\nMemAvailable:    2048 kB\n"),
            Ok(2048)
        );
        assert!(available_kb("MemTotal: 8000 kB\n").is_err());
        assert!(available_kb("MemAvailable: x kB\n").is_err());
        assert_eq!(load_1m("0.52 0.58 0.59 1/467 12345\n"), Ok(0.52));
        assert!(load_1m("").is_err());
        assert!(load_1m("x 1").is_err());
    }

    #[test]
    fn detects_zombies() {
        assert!(is_zombie(b"12 (a) R) b) Z 1 2"));
        assert!(!is_zombie(b"12 (Z) S 1 2"));
        assert!(!is_zombie(b""));
    }

    #[test]
    fn matches_processes() {
        let by_name = |process: &str| Process {
            process: process.into(),
            cmdline: String::new(),
            min_count: 1,
        };
        assert!(matches(
            &by_name("nginx"),
            b"nginx",
            b"nginx: master process\0"
        ));
        assert!(matches(
            &by_name("java-app"),
            b"java",
            b"/opt/java-app\0-x\0"
        ));
        assert!(matches(&by_name("kworker"), b"kworker", b""));
        assert!(!matches(&by_name("ngin"), b"nginx", b"/usr/sbin/nginx\0"));
        // "my-application-" is what the kernel keeps of both names.
        let server = by_name("my-application-server");
        assert!(matches(&server, b"my-application-", b"python3\0x.py\0"));
        assert!(matches(
            &server,
            b"my-application-",
            b"/bin/my-application-server\0"
        ));
        assert!(!matches(
            &server,
            b"my-application-",
            b"/bin/my-application-worker\0"
        ));

        let by_line = Process {
            process: String::new(),
            cmdline: "python3 worker.py".into(),
            min_count: 1,
        };
        assert!(matches(
            &by_line,
            b"python3",
            b"/usr/bin/python3\0worker.py\0--fast\0"
        ));
        assert!(!matches(
            &by_line,
            b"python3",
            b"/usr/bin/python3\0other.py\0"
        ));
    }

    #[test]
    fn reads_smart_reports() {
        let out = judge_smart(
            "/dev/sda",
            r#"{"smart_status":{"passed":true},"temperature":{"current":34}}"#,
        );
        assert_eq!((out.healthy, out.metric), (true, Some(34.0)));
        assert_eq!(out.detail, "/dev/sda SMART health passed, 34°C");
        assert!(!judge_smart("/dev/sda", r#"{"smart_status":{"passed":false}}"#).healthy);

        let denied = r#"{"smartctl":{"messages":[{"string":"Smartctl open device: /dev/sda failed: Permission denied","severity":"error"}],"exit_status":2}}"#;
        let out = judge_smart("/dev/sda", denied);
        assert!(
            !out.healthy && out.detail.ends_with("(smartctl needs root)"),
            "{}",
            out.detail
        );
        assert!(
            judge_smart("/dev/sda", "} bad {")
                .detail
                .contains("no JSON")
        );
    }

    #[tokio::test]
    async fn a_stuck_check_does_not_pile_up_threads() {
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let work = move || {
            let _ = wait.recv();
            unhealthy("old")
        };
        let short = Duration::from_millis(50);
        assert!(
            blocking("stuck", short, work)
                .await
                .detail
                .starts_with("timed out")
        );
        assert!(
            blocking("stuck", short, || panic!("second thread started"))
                .await
                .detail
                .starts_with("timed out")
        );
        drop(release);
        assert_eq!(
            blocking("stuck", Duration::from_secs(5), || unhealthy("new"))
                .await
                .metric,
            None
        );
        assert_eq!(
            blocking("stuck", Duration::from_secs(5), || unhealthy("new"))
                .await
                .detail,
            "new"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn runs_on_this_machine() {
        let timeout = Duration::from_secs(10);
        let out = disk(
            "d",
            &Disk {
                path: "/".into(),
                max_used_percent: 100.0,
                forecast_days: 0,
            },
            timeout,
        )
        .await;
        assert!(out.healthy, "{}", out.detail);
        assert!(
            memory(&Memory {
                min_available_mb: 1
            })
            .healthy
        );
        assert!(load(&Load { max_load_1: 1e6 }).healthy);

        let mut child = std::process::Command::new("sleep")
            .arg("61.25")
            .spawn()
            .unwrap();
        let cfg = Process {
            process: String::new(),
            cmdline: "sleep 61.25".into(),
            min_count: 1,
        };
        // Linux can show a new process without its command line for a moment.
        let mut out = process("p", &cfg, timeout).await;
        for _ in 0..100 {
            if out.healthy {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
            out = process("p", &cfg, timeout).await;
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(out.healthy, "{}", out.detail);
        assert_eq!(process("p", &cfg, timeout).await.metric, Some(0.0));
    }
}
