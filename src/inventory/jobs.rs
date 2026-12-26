//! Scheduled jobs. The timers of systemd come from `units`; this finds cron's.
use super::{
    cron::{self, Line},
    watch::{Watch, Watches},
};
use crate::discover::clean;
use chrono::{DateTime, Local};
use serde::Serialize;
use std::{
    collections::HashMap,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

/// Shown when it is not certain which program a job runs.
pub const UNKNOWN: &str = "a command";
const MAX_FILE: u64 = 256 * 1024;
const MAX_FILES: usize = 200;
const MAX_JOBS: usize = 500;
const DAY: i64 = 86_400;
/// Folders whose programs all run at the same time.
const FOLDERS: [(&str, &str, i64); 4] = [
    ("cron.hourly", "hourly", 3600),
    ("cron.daily", "daily", DAY),
    ("cron.weekly", "weekly", 7 * DAY),
    ("cron.monthly", "monthly", 31 * DAY),
];

#[derive(Debug, Serialize)]
pub struct Job {
    pub name: String,
    pub source: &'static str,
    pub schedule: String,
    pub user: String,
    pub next: Option<i64>,
    pub last: Option<i64>,
    pub runs: String,
    /// The longest usual time between two runs, in seconds. None when a heartbeat is no use.
    #[serde(skip)]
    pub period: Option<i64>,
    #[serde(flatten)]
    pub watch: Watch,
}

impl Job {
    pub fn watch(&mut self, watches: &Watches) {
        self.watch = watches.job(&self.name, self.period.and_then(every).as_deref());
    }
}

/// How "add heartbeat" takes a length of time. None when it is too short or too long to be useful.
fn every(seconds: i64) -> Option<String> {
    match seconds {
        60.. if seconds > 366 * DAY => None,
        60.. if seconds % DAY == 0 => Some(format!("{}d", seconds / DAY)),
        60.. if seconds % 3600 == 0 => Some(format!("{}h", seconds / 3600)),
        60.. => Some(format!("{}m", (seconds + 59) / 60)),
        _ => None,
    }
}

/// Every cron job under `root`, which is "/" except in tests, and a note about any left out.
pub fn cron_jobs(root: &Path, now: DateTime<Local>) -> (Vec<Job>, Option<String>) {
    let etc = root.join("etc");
    let users = read(&etc.join("passwd"), true).unwrap_or_default();
    let users: Vec<&str> = users
        .lines()
        .filter_map(|line| line.split(':').next())
        .collect();
    let known = |user: &str| users.is_empty() && is_user(user) || users.contains(&user);
    let mut found = Found {
        now,
        jobs: vec![],
        skipped: 0,
        unread: 0,
        folders: HashMap::new(),
    };

    let debian = etc.join("debian_version").exists();
    // Where Debian's cron and run-parts look, a name with a dot is ignored.
    let ignored = |name: &str| {
        let leftover = [".rpmsave", ".rpmnew", ".rpmorig", ".swp"];
        name.starts_with('.')
            || name.ends_with('~')
            || leftover.iter().any(|end| name.ends_with(end))
            || debian && name.contains('.')
    };
    found.table(&etc.join("crontab"), None, true, &known);
    for (name, path) in files(&etc.join("cron.d")) {
        if !ignored(&name) {
            found.table(&path, Some(&name), true, &known);
        }
    }
    let spool = root.join("var/spool/cron");
    for dir in [spool.join("crontabs"), spool] {
        for (user, path) in files(&dir) {
            if is_user(&user) {
                found.own_table(&path, &user);
            }
        }
    }
    // Then anacron runs these three, at no fixed time.
    let anacron = root.join("usr/sbin/anacron").exists();
    for (folder, schedule, period) in FOLDERS {
        let line = found.folders.remove(folder);
        let next = line.filter(|_| !anacron || folder == "cron.hourly");
        for (name, path) in files(&etc.join(folder)) {
            if ignored(&name) || !is_program(&path) {
                continue;
            }
            found.jobs.push(Job {
                name: clean(cron::stem(&name)),
                source: "cron",
                schedule: schedule.into(),
                user: "root".into(),
                next: next.flatten(),
                last: None,
                runs: clean(&name),
                period: Some(period),
                watch: Watch::default(),
            });
        }
    }
    let note = found.note();
    let mut jobs = found.jobs;
    jobs.truncate(MAX_JOBS);
    (jobs, note)
}

struct Found {
    now: DateTime<Local>,
    jobs: Vec<Job>,
    /// Lines that make no sense.
    skipped: usize,
    /// Files that could not be read.
    unread: usize,
    /// When the line that starts everything in a folder runs next.
    folders: HashMap<&'static str, Option<i64>>,
}

impl Found {
    fn note(&self) -> Option<String> {
        let mut parts = vec![];
        match self.unread {
            0 => {}
            1 => parts.push("One cron file could not be read.".to_owned()),
            n => parts.push(format!("{n} cron files could not be read.")),
        }
        match self.skipped {
            0 => {}
            1 => parts.push("One line in a cron file is not valid and was left out.".to_owned()),
            n => parts.push(format!(
                "{n} lines in cron files are not valid and were left out."
            )),
        }
        if self.jobs.len() > MAX_JOBS {
            parts.push(format!("Only the first {MAX_JOBS} cron jobs are shown."));
        }
        (!parts.is_empty()).then(|| parts.join(" "))
    }

    fn next(&self, line: &Line) -> Option<i64> {
        let times = line.times.as_ref().filter(|_| !line.other_zone)?;
        times.next(&self.now)
    }

    /// `file` names the jobs in it, as those in /etc/cron.d belong to one thing.
    fn table(
        &mut self,
        path: &Path,
        file: Option<&str>,
        user_column: bool,
        known: &dyn Fn(&str) -> bool,
    ) {
        let text = match read(path, true) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(_) => {
                self.unread += 1;
                return;
            }
        };
        let mut table = cron::parse(&text, user_column, known);
        self.skipped += table.skipped;
        table.lines.retain(|line| {
            let Some((folder, ..)) = FOLDERS.iter().find(|(folder, ..)| {
                line.command.contains("run-parts")
                    && line.command.contains(&format!("/etc/{folder}"))
            }) else {
                return true;
            };
            // What is in the folder is listed instead.
            let next = self.next(line);
            self.folders.insert(folder, next);
            false
        });
        let single = table.lines.len() == 1;
        for line in table.lines {
            let job = self.job(&line, file.map(|file| (file, single)));
            self.jobs.push(job);
        }
    }

    /// A crontab that a user made, named after them.
    fn own_table(&mut self, path: &Path, user: &str) {
        let Ok(text) = read(path, false) else {
            self.unread += 1;
            return;
        };
        let table = cron::parse(&text, false, &|_| true);
        self.skipped += table.skipped;
        for line in table.lines {
            let mut job = self.job(&line, None);
            job.user = clean(user);
            self.jobs.push(job);
        }
    }

    fn job(&self, line: &Line, file: Option<(&str, bool)>) -> Job {
        let program = cron::program(&line.command);
        let short = program.as_deref().map(cron::stem);
        let name = match (file, short) {
            (Some((file, true)), _) | (Some((file, _)), None) => file,
            (_, Some(short)) => short,
            (None, None) => "cron-job",
        };
        Job {
            name: clean(name),
            source: "cron",
            schedule: line.schedule.clone(),
            user: clean(line.user.as_deref().unwrap_or("root")),
            next: self.next(line),
            last: None,
            period: (line.times.as_ref()).and_then(|times| times.period(self.now.naive_local())),
            runs: program.unwrap_or(UNKNOWN.into()),
            watch: Watch::default(),
        }
    }
}

fn is_user(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-.$@".contains(c))
}

/// Names and paths in a folder, sorted, without its folders. Empty when it is not there.
fn files(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| !entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry.path())))
        .take(MAX_FILES)
        .collect();
    files.sort();
    files
}

/// Reads a regular file, up to a limit. Never waits on a pipe or a device.
/// Without `links`, a symbolic link is refused.
pub fn read(path: &Path, links: bool) -> io::Result<String> {
    if !links && fs::symlink_metadata(path)?.is_symlink() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        nix::fcntl::OFlag::O_NONBLOCK.bits(),
    );
    let file = options.open(path)?;
    // Asked of the open file, which can't be swapped for another any more.
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut bytes = vec![];
    file.take(MAX_FILE).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// run-parts skips files that may not be executed.
fn is_program(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    let runs = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0;
    #[cfg(not(unix))]
    let runs = true;
    meta.is_file() && runs
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        #[cfg(unix)]
        if text.starts_with("#!") {
            let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
            fs::set_permissions(&path, mode).unwrap();
        }
    }

    #[test]
    fn finds_cron_jobs_without_their_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "etc/passwd",
            "root:x:0:0::/root:/bin/sh\nalice:x:1000:1000::/home/alice:/bin/sh\n",
        );
        write(root, "etc/debian_version", "13\n");
        write(
            root,
            "etc/crontab",
            "SHELL=/bin/sh\n17 * * * * root cd / && run-parts --report /etc/cron.hourly\n\
             25 6 * * * root test -x /usr/sbin/anacron || { cd / && run-parts --report /etc/cron.daily; }\n\
             0 4 * * * root DB_PASS=SECRET /opt/dump.sh --password SECRET\n\
             0 5 * * * /opt/dump.sh SECRET\n",
        );
        write(
            root,
            "etc/cron.d/certbot",
            "0 */12 * * * root test -x /usr/bin/certbot && certbot -q renew\n",
        );
        write(
            root,
            "etc/cron.d/two",
            "1 1 * * * alice /opt/one.sh\n2 2 * * * alice $(echo SECRET)\n",
        );
        write(root, "etc/cron.d/old.bak", "0 4 * * * root /opt/ignored\n");
        write(root, "etc/cron.d/.placeholder", "# nothing\n");
        write(root, "etc/cron.daily/logrotate", "#!/bin/sh\nSECRET\n");
        write(
            root,
            "var/spool/cron/crontabs/alice",
            "@weekly curl https://example.com/SECRET\n",
        );
        fs::create_dir_all(root.join("etc/cron.d/folder")).unwrap();

        let now = Local.with_ymd_and_hms(2026, 1, 15, 10, 30, 0).unwrap();
        let (mut jobs, note) = cron_jobs(root, now);
        let watches = Watches {
            checks: &[],
            config: Path::new(""),
        };
        for job in &mut jobs {
            job.watch(&watches);
        }
        let seen: Vec<_> = jobs
            .iter()
            .map(|j| (&*j.name, &*j.schedule, &*j.user, &*j.runs))
            .collect();
        assert_eq!(
            seen,
            [
                ("dump", "0 4 * * *", "root", "dump.sh"),
                ("certbot", "0 */12 * * *", "root", "certbot"),
                ("one", "1 1 * * *", "alice", "one.sh"),
                ("two", "2 2 * * *", "alice", UNKNOWN),
                ("curl", "@weekly", "alice", "curl"),
                ("logrotate", "daily", "root", "logrotate"),
            ]
        );
        assert_eq!(
            note.unwrap(),
            "One line in a cron file is not valid and was left out."
        );
        let at = |day, hour, minute| {
            let time = Local.with_ymd_and_hms(2026, 1, day, hour, minute, 0);
            time.unwrap().timestamp()
        };
        assert_eq!(jobs[0].next, Some(at(16, 4, 0)));
        // From the line in /etc/crontab that starts everything in the folder.
        assert_eq!(jobs[5].next, Some(at(16, 6, 25)));
        assert_eq!(
            jobs[1].watch.add.as_deref(),
            Some("sudo autoops-sentinel add heartbeat certbot 12h")
        );
        assert!(!serde_json::to_string(&jobs).unwrap().contains("SECRET"));

        // Anacron runs them when it likes.
        write(root, "usr/sbin/anacron", "");
        assert_eq!(cron_jobs(root, now).0[5].next, None);
    }

    #[test]
    fn a_server_without_cron_has_no_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let (jobs, note) = cron_jobs(dir.path(), Local::now());
        assert!(jobs.is_empty() && note.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn never_reads_what_is_not_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("pipe");
        nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRUSR).unwrap();
        assert!(read(&pipe, true).is_err());
        assert!(read(dir.path(), true).is_err());
        let (file, link) = (dir.path().join("file"), dir.path().join("link"));
        fs::write(&file, "x").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert_eq!(read(&link, true).unwrap(), "x");
        assert!(read(&link, false).is_err());
    }

    #[test]
    fn writes_lengths_of_time() {
        let texts: Vec<_> = [30, 60, 90, 3600, DAY, 3 * DAY, 400 * DAY]
            .into_iter()
            .map(|seconds| every(seconds).unwrap_or_default())
            .collect();
        assert_eq!(texts, ["", "1m", "2m", "1h", "1d", "3d", ""]);
    }
}
