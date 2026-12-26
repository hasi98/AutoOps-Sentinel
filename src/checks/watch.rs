//! Log lines, failed sign-ins and changed files.
use super::{first_line, outcome, system::blocking, unhealthy};
use crate::{
    config::*,
    exec,
    model::{Outcome, now},
    store::Store,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::{Error, ErrorKind, Read, Result, Seek, SeekFrom},
    time::Duration,
};

/// The most log text looked at in one run. Of anything longer, the newest part is read.
const MAX_READ: usize = 8 * 1024 * 1024;
/// Larger files are refused rather than read on every run.
const MAX_HASHED: u64 = 1024 * 1024 * 1024;

/// Store key of a file check's accepted hash. The engine deletes it on reset.
pub fn file_key(check: &str) -> String {
    format!("file:{check}")
}

pub async fn log(name: &str, c: &Log, store: &Store, timeout: Duration) -> Outcome {
    let pattern = match Regex::new(&c.pattern) {
        Ok(pattern) => pattern,
        Err(e) => return unhealthy(format!("invalid pattern: {e}")),
    };
    if !c.service.is_empty() {
        let unit = format!("--unit={}", c.service);
        return match journal(&[&unit, "--output=cat"], c.within.as_secs(), timeout).await {
            Ok((text, cut)) => {
                let (count, latest) = matches(&pattern, journal_lines(&text));
                judge_log(c, count, &latest, cut)
            }
            Err(e) => unhealthy(e),
        };
    }
    let (key, c, store) = (format!("log:{name}"), c.clone(), store.clone());
    blocking(name, timeout, move || {
        file_log(&key, &c, &pattern, &store, now())
    })
    .await
}

/// `incomplete` means that part of the log was too long to read.
fn judge_log(c: &Log, count: u64, latest: &str, incomplete: bool) -> Outcome {
    let source = if c.service.is_empty() {
        &c.file
    } else {
        &c.service
    };
    let healthy = count <= u64::from(c.max_matches);
    let mut detail = format!(
        "{source}: {}{count} matching {} in the last {}, maximum {}",
        if incomplete { "at least " } else { "" },
        if count == 1 { "line" } else { "lines" },
        period(c.within.as_secs()),
        c.max_matches,
    );
    if !latest.is_empty() {
        detail += &format!("; latest: {latest}");
    }
    outcome(healthy, detail, Some(count as f64))
}

/// How many lines match, and the last of them, shortened.
fn matches<'a>(pattern: &Regex, lines: impl Iterator<Item = &'a str>) -> (u64, String) {
    let mut count = 0;
    let mut latest = "";
    for line in lines.filter(|line| pattern.is_match(line)) {
        count += 1;
        latest = line;
    }
    (count, shorten(latest))
}

fn shorten(line: &str) -> String {
    const SHOWN: usize = 200;
    let mut chars = line
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c });
    let mut short: String = chars.by_ref().take(SHOWN).collect();
    if chars.next().is_some() {
        short += "...";
    }
    short
}

fn period(secs: i64) -> String {
    let (n, unit) = match secs {
        s if s % 3600 == 0 => (s / 3600, "hour"),
        s if s % 60 == 0 => (s / 60, "minute"),
        s => (s, "second"),
    };
    if n == 1 {
        unit.into()
    } else {
        format!("{n} {unit}s")
    }
}

/// What a log check on a file remembers. Lines count from when they were read, because plain logs
/// have no time stamp that can be relied on.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Followed {
    file: String,
    pattern: String,
    position: Position,
    /// When matching lines were read, and how many.
    hits: Vec<(i64, u64)>,
    latest: String,
    /// When part of the file was last skipped for being too long.
    skipped: Option<i64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Position {
    inode: u64,
    offset: u64,
    /// Hash of the text just before `offset`. It gives away a file that was emptied and has grown
    /// past `offset` again, or a new file that got the old one's inode number.
    before: String,
}

fn file_log(key: &str, c: &Log, pattern: &Regex, store: &Store, now: i64) -> Outcome {
    let saved = match store.setting(key) {
        Ok(saved) => saved,
        Err(e) => return unhealthy(format!("cannot read the saved position: {e:#}")),
    };
    let saved = saved
        .and_then(|json| serde_json::from_str::<Followed>(&json).ok())
        .filter(|saved| saved.file == c.file && saved.pattern == c.pattern);
    let first_run = saved.is_none();
    let mut followed = saved.unwrap_or_else(|| Followed {
        file: c.file.clone(),
        pattern: c.pattern.clone(),
        ..Followed::default()
    });
    let result = if first_run {
        followed.start_at_end()
    } else {
        followed.advance(pattern, now)
    };
    // A file that does not exist yet is read from its beginning once it appears.
    let missing_at_first =
        first_run && matches!(&result, Err(e) if e.kind() == ErrorKind::NotFound);
    let since = now - c.within.as_secs();
    followed.forget(since, now);
    if result.is_ok() || missing_at_first {
        let saved = serde_json::to_string(&followed)
            .map_err(anyhow::Error::from)
            .and_then(|json| store.set_setting(key, Some(&json)));
        if let Err(e) = saved {
            return unhealthy(format!("cannot save the position: {e:#}"));
        }
    }
    if let Err(e) = result {
        return unhealthy(format!("cannot read {}: {e}", c.file));
    }
    let count = followed.hits.iter().map(|(_, count)| count).sum();
    judge_log(c, count, &followed.latest, followed.skipped.is_some())
}

impl Followed {
    fn start_at_end(&mut self) -> Result<()> {
        let mut file = open_regular(&self.file)?;
        let end = file.metadata()?.len();
        self.position = Position::at(&mut file, end)?;
        Ok(())
    }

    /// Reads what was added since the last run.
    fn advance(&mut self, pattern: &Regex, now: i64) -> Result<()> {
        let mut file = open_regular(&self.file)?;
        let same = inode(&file.metadata()?) == self.position.inode;
        if !(same && self.position.fits(&mut file)?) {
            // Rotation keeps the old text, with lines this check may not have seen, as "<file>.1".
            if let Ok(mut old) = open_regular(&format!("{}.1", self.file)) {
                let same = inode(&old.metadata()?) == self.position.inode;
                if (same || self.position.offset > 0) && self.position.fits(&mut old)? {
                    self.read(&mut old, pattern, now, true)?;
                }
            }
            self.position = Position::default();
        }
        self.read(&mut file, pattern, now, false)
    }

    /// Counts the lines from the saved position on. A last line without an end is still being
    /// written and is left for the next run, unless the file is `finished`.
    fn read(
        &mut self,
        file: &mut fs::File,
        pattern: &Regex,
        now: i64,
        finished: bool,
    ) -> Result<()> {
        let newest = file.metadata()?.len().saturating_sub(MAX_READ as u64);
        let skip = newest > self.position.offset;
        let start = self.position.offset.max(newest);
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        file.by_ref()
            .take(MAX_READ as u64)
            .read_to_end(&mut bytes)?;

        let mut from = 0;
        if skip {
            self.skipped = Some(now);
            // The first line was probably cut.
            from = line_end(bytes.iter().position(|b| *b == b'\n')).unwrap_or(bytes.len());
        }
        let endless = from == 0 && bytes.len() == MAX_READ;
        let to = match line_end(bytes.iter().rposition(|b| *b == b'\n')) {
            _ if finished => bytes.len(),
            Some(end) => end.max(from),
            None if endless => bytes.len(),
            None => from,
        };
        let text = String::from_utf8_lossy(&bytes[from..to]);
        let (count, latest) = matches(pattern, text.lines());
        if count > 0 {
            self.add(now, count);
            self.latest = latest;
        }
        self.position = Position::at(file, start + to as u64)?;
        Ok(())
    }

    fn add(&mut self, now: i64, count: u64) {
        match self.hits.last_mut() {
            Some((time, earlier)) if *time == now => *earlier += count,
            _ => self.hits.push((now, count)),
        }
    }

    /// Drops what was seen at or before `since`.
    fn forget(&mut self, since: i64, now: i64) {
        // After the clock was set back, a time in the future would stay for too long.
        for (time, _) in &mut self.hits {
            *time = (*time).min(now);
        }
        self.hits.retain(|(time, _)| *time > since);
        if self.hits.is_empty() {
            self.latest.clear();
        }
        self.skipped = self
            .skipped
            .map(|time| time.min(now))
            .filter(|time| *time > since);
        // Keeps the list short for long periods and frequent runs.
        const MAX_HITS: usize = 1000;
        if self.hits.len() > MAX_HITS {
            self.hits = self
                .hits
                .chunks(2)
                .map(|pair| (pair[0].0, pair.iter().map(|(_, count)| count).sum()))
                .collect();
        }
    }
}

fn line_end(newline: Option<usize>) -> Option<usize> {
    newline.map(|at| at + 1)
}

impl Position {
    fn at(file: &mut fs::File, offset: u64) -> Result<Self> {
        Ok(Self {
            inode: inode(&file.metadata()?),
            offset,
            before: hash_before(file, offset)?,
        })
    }

    /// Whether the file still holds the text that was read before.
    fn fits(&self, file: &mut fs::File) -> Result<bool> {
        Ok(file.metadata()?.len() >= self.offset && hash_before(file, self.offset)? == self.before)
    }
}

fn hash_before(file: &mut fs::File, offset: u64) -> Result<String> {
    let len = offset.min(256);
    file.seek(SeekFrom::Start(offset - len))?;
    let mut bytes = Vec::new();
    file.by_ref().take(len).read_to_end(&mut bytes)?;
    Ok(format!("{:x}", Sha256::digest(&bytes)))
}

#[cfg(unix)]
fn inode(meta: &fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::ino(meta)
}

#[cfg(not(unix))]
fn inode(_: &fs::Metadata) -> u64 {
    0
}

/// Pipes and devices are refused: opening or reading them may block or change something.
fn open_regular(path: &str) -> Result<fs::File> {
    let regular = |meta: fs::Metadata| {
        if meta.is_file() {
            Ok(())
        } else {
            Err(Error::new(ErrorKind::InvalidInput, "not a regular file"))
        }
    };
    regular(fs::metadata(path)?)?;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    // The path may have been replaced by a pipe since the line above.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        nix::fcntl::OFlag::O_NONBLOCK.bits(),
    );
    let file = options.open(path)?;
    regular(file.metadata()?)?;
    Ok(file)
}

/// The journal of the last `within` seconds, and whether its beginning was cut for being too long.
async fn journal(
    args: &[&str],
    within: i64,
    timeout: Duration,
) -> std::result::Result<(String, bool), String> {
    let since = format!("--since=@{}", now() - within);
    let mut all = vec!["--no-pager", &since];
    all.extend(args);
    let out = exec::run_capped("journalctl", &all, MAX_READ, timeout).await;
    if let Some(problem) = journal_problem(&out) {
        return Err(problem);
    }
    // The cut may fall a few bytes later to keep a character whole.
    let cut = out.text.len() + 4 > MAX_READ;
    Ok((out.text, cut))
}

fn journal_problem(out: &exec::Output) -> Option<String> {
    if out.error == exec::not_installed("journalctl") {
        return Some("journalctl is not installed; this check needs systemd's journal".into());
    }
    // Without the right to read it, journalctl may still succeed and show nothing.
    let first = out.text.lines().next().unwrap_or_default();
    if first.starts_with("Hint: You are currently not seeing messages from other users")
        || first.starts_with("No journal files were opened due to insufficient permissions")
    {
        return Some(
            "no permission to read the journal; run as root or join the group systemd-journal"
                .into(),
        );
    }
    if first == "No journal files were found." {
        return Some("this server keeps no systemd journal".into());
    }
    (!out.ok()).then(|| {
        // After a timeout the text is only what was read so far.
        let reason = match first_line(&out.text) {
            line if line.is_empty() || out.code.is_none() => out.error.clone(),
            line => line,
        };
        format!("cannot read the journal: {reason}")
    })
}

/// Leaves out journalctl's own remarks, such as "-- No entries --" and "-- Boot 1a2b --".
fn journal_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .filter(|line| !(line.starts_with("-- ") && line.ends_with(" --")))
}

pub async fn login(c: &Login, timeout: Duration) -> Outcome {
    // The last two match the units of servers that start one per connection.
    let args = [
        "--unit=ssh.service",
        "--unit=sshd.service",
        "--unit=ssh@*.service",
        "--unit=sshd@*.service",
        "--output=short-unix",
    ];
    match journal(&args, c.within.as_secs(), timeout).await {
        Ok((text, cut)) => judge_login(c, &failed_logins(journal_lines(&text)), cut),
        Err(e) => unhealthy(e),
    }
}

fn judge_login(c: &Login, failures: &BTreeMap<String, u64>, incomplete: bool) -> Outcome {
    let total: u64 = failures.values().sum();
    let mut detail = format!(
        "{}{total} failed SSH {} in the last {}, maximum {}",
        if incomplete { "at least " } else { "" },
        if total == 1 { "sign-in" } else { "sign-ins" },
        period(c.within.as_secs()),
        c.max_failures,
    );
    if let Some((address, count)) = failures.iter().max_by_key(|(_, count)| **count) {
        detail += &format!("; most from {address} ({count})");
    }
    outcome(
        total <= u64::from(c.max_failures),
        detail,
        Some(total as f64),
    )
}

/// What one SSH connection did. sshd reports a single failure in several lines.
#[derive(Default)]
struct Connection {
    address: String,
    passwords: u64,
    /// The next two describe the same attempts: one line from PAM, one from sshd.
    pam: u64,
    keyboard: u64,
    /// Gave up or was turned away, perhaps before a password was tried.
    refused: bool,
    accepted: bool,
}

impl Connection {
    fn failures(&self) -> u64 {
        match self.passwords + self.pam.max(self.keyboard) {
            // Offering a few keys before the right one is not a failure.
            0 => u64::from(self.refused && !self.accepted),
            attempts => attempts,
        }
    }
}

/// Failed attempts per source address.
fn failed_logins<'a>(lines: impl Iterator<Item = &'a str>) -> BTreeMap<String, u64> {
    const REFUSED: [&str; 11] = [
        "Invalid user ",
        "Failed ",
        "error: maximum authentication attempts exceeded ",
        "Disconnecting invalid user ",
        "Disconnecting authenticating user ",
        "Connection closed by invalid user ",
        "Connection closed by authenticating user ",
        "Connection reset by invalid user ",
        "Connection reset by authenticating user ",
        "Disconnected from invalid user ",
        "Disconnected from authenticating user ",
    ];
    // Every line of a connection carries the same process id.
    let mut connections: HashMap<&str, Connection> = HashMap::new();
    for (process, message) in lines.filter_map(sshd_message) {
        let mut seen = Connection::default();
        if message.starts_with("Failed password for ") {
            seen.passwords = 1;
        } else if message.starts_with("Failed keyboard-interactive") {
            seen.keyboard = 1;
        } else if message.starts_with("error: PAM: ") && message.contains(" from ") {
            seen.pam = 1;
        } else if message.starts_with("Accepted ") {
            seen.accepted = true;
        } else if REFUSED.iter().any(|start| message.starts_with(start))
            || (message.starts_with("User ") && message.contains(" not allowed because "))
        {
            seen.refused = true;
        } else {
            continue;
        }
        let connection = connections.entry(process).or_default();
        connection.passwords += seen.passwords;
        connection.keyboard += seen.keyboard;
        connection.pam += seen.pam;
        connection.accepted |= seen.accepted;
        connection.refused |= seen.refused;
        // PAM may give a host name instead.
        if connection.address.is_empty() || seen.pam == 0 {
            connection.address = source_address(message).unwrap_or_default().into();
        }
    }
    let mut failures = BTreeMap::new();
    for connection in connections.into_values() {
        let count = connection.failures();
        if count > 0 {
            let address = match connection.address {
                address if address.is_empty() => "an unknown address".into(),
                address => address,
            };
            *failures.entry(address).or_default() += count;
        }
    }
    failures
}

/// Process id and message of a line like "1700000000.123456 host sshd[42]: message".
fn sshd_message(line: &str) -> Option<(&str, &str)> {
    let (source, message) = line.splitn(3, ' ').nth(2)?.split_once(": ")?;
    let (program, process) = source.strip_suffix(']')?.split_once('[')?;
    matches!(program, "sshd" | "sshd-session" | "sshd-auth").then_some((process, message))
}

/// Searches from the end, since the user name before it is chosen by whoever connects.
fn source_address(message: &str) -> Option<&str> {
    match message.rsplit_once(" port ") {
        Some((before, _)) => before.rsplit(' ').next(),
        None => message.rsplit_once(" from ")?.1.split(' ').next(),
    }
}

/// What a file check remembers until it is reset.
#[derive(Debug, Serialize, Deserialize)]
struct Accepted {
    path: String,
    sha256: String,
    /// When the file was first seen to differ or be missing.
    changed: Option<i64>,
}

pub async fn file(name: &str, c: &File, store: &Store, timeout: Duration) -> Outcome {
    let (check, path, store) = (name.to_owned(), c.path.clone(), store.clone());
    blocking(name, timeout, move || {
        compare_file(&check, &path, &store, now())
            .unwrap_or_else(|e| unhealthy(format!("cannot use the saved hash: {e:#}")))
    })
    .await
}

fn compare_file(check: &str, path: &str, store: &Store, now: i64) -> anyhow::Result<Outcome> {
    let key = file_key(check);
    let save =
        |accepted: &Accepted| store.set_setting(&key, Some(&serde_json::to_string(accepted)?));
    let found = match hash_file(path) {
        Ok(found) => Some(found),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Ok(unhealthy(format!("cannot read {path}: {e}"))),
    };
    let accepted: Option<Accepted> = match store.setting(&key)? {
        Some(json) => Some(serde_json::from_str(&json)?),
        None => None,
    };
    let Some(mut accepted) = accepted.filter(|accepted| accepted.path == path) else {
        let Some((sha256, _)) = found else {
            return Ok(unhealthy(format!("{path} does not exist")));
        };
        save(&Accepted {
            path: path.into(),
            sha256,
            changed: None,
        })?;
        return Ok(outcome(
            true,
            format!("{path} recorded; later changes will be reported"),
            None,
        ));
    };

    if matches!(&found, Some((sha256, _)) if *sha256 == accepted.sha256) {
        if accepted.changed.take().is_some() {
            save(&accepted)?;
        }
        return Ok(outcome(true, format!("{path} is unchanged"), None));
    }
    let noticed = match accepted.changed {
        Some(time) => time,
        None => {
            accepted.changed = Some(now);
            save(&accepted)?;
            now
        }
    };
    let noticed = utc(noticed);
    let reset = format!("autoops-sentinel reset {}", quoted(check));
    Ok(unhealthy(match found {
        Some((_, modified)) => {
            let modified = modified
                .map(|time| format!(", last modified {}", utc(time)))
                .unwrap_or_default();
            format!("{path} changed (noticed {noticed}{modified}); if that is fine, run: {reset}")
        }
        None => format!(
            "{path} is missing (noticed {noticed}); put it back, or to accept a new file there, run: {reset}"
        ),
    }))
}

/// SHA-256 of the content, and when the file says it was last modified.
fn hash_file(path: &str) -> Result<(String, Option<i64>)> {
    let too_large = || {
        Error::new(
            ErrorKind::FileTooLarge,
            "larger than 1 GiB, which is too large for this check",
        )
    };
    let mut file = open_regular(path)?;
    let meta = file.metadata()?;
    if meta.len() > MAX_HASHED {
        return Err(too_large());
    }
    let mut hash = Sha256::new();
    // The file may still be growing.
    if std::io::copy(&mut file.by_ref().take(MAX_HASHED + 1), &mut hash)? > MAX_HASHED {
        return Err(too_large());
    }
    let modified = meta
        .modified()
        .ok()
        .map(|time| chrono::DateTime::<chrono::Utc>::from(time).timestamp());
    Ok((format!("{:x}", hash.finalize()), modified))
}

fn utc(time: i64) -> String {
    chrono::DateTime::from_timestamp(time, 0)
        .map(|time| time.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_default()
}

/// The name as it must be typed in a shell.
fn quoted(name: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_.:/@".contains(c);
    if name.chars().all(plain) {
        name.into()
    } else {
        format!("'{}'", name.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::duration::GoDuration;
    use std::{io::Write, path::PathBuf};

    struct Fixture {
        _dir: tempfile::TempDir,
        path: PathBuf,
        store: Store,
        check: Log,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("app.log");
            let check = Log {
                file: path.to_str().unwrap().into(),
                service: String::new(),
                pattern: "ERROR".into(),
                max_matches: 1,
                within: GoDuration::secs(300),
            };
            Self {
                _dir: dir,
                path,
                store: Store::in_memory().unwrap(),
                check,
            }
        }

        fn append(&self, text: &str) {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .unwrap();
            file.write_all(text.as_bytes()).unwrap();
        }

        fn run(&self, now: i64) -> Outcome {
            let pattern = Regex::new(&self.check.pattern).unwrap();
            file_log("log:x", &self.check, &pattern, &self.store, now)
        }

        fn count(&self, now: i64) -> f64 {
            let out = self.run(now);
            out.metric.unwrap_or_else(|| panic!("{}", out.detail))
        }
    }

    #[test]
    fn counts_new_lines_until_they_are_too_old() {
        let f = Fixture::new();
        f.append("ERROR old\n");
        assert_eq!(f.count(1000), 0.0);
        f.append("ERROR one\nfine\n");
        assert_eq!(f.count(1010), 1.0);
        f.append("ERROR two\r\n");
        let out = f.run(1020);
        assert_eq!((out.healthy, out.metric), (false, Some(2.0)));
        assert!(
            out.detail.ends_with(
                "app.log: 2 matching lines in the last 5 minutes, maximum 1; latest: ERROR two"
            ),
            "{}",
            out.detail
        );
        assert_eq!(f.count(1309), 2.0);
        assert_eq!(f.count(1310), 1.0);
        let out = f.run(1320);
        assert_eq!((out.healthy, out.metric), (true, Some(0.0)));
        assert!(!out.detail.contains("latest"));
    }

    #[test]
    fn waits_for_the_end_of_a_line() {
        let f = Fixture::new();
        f.append("");
        f.run(1000);
        f.append("ERR");
        assert_eq!(f.count(1001), 0.0);
        f.append("OR split\nERROR next");
        assert_eq!(f.count(1002), 1.0);
        f.append("\n");
        assert_eq!(f.count(1003), 2.0);
    }

    #[test]
    fn handles_rotation_and_truncation() {
        let f = Fixture::new();
        f.append("start\n");
        f.run(1000);
        // Lines written just before the rename are found in the rotated file.
        f.append("ERROR before\n");
        fs::rename(&f.path, format!("{}.1", f.check.file)).unwrap();
        f.append("ERROR after\n");
        assert_eq!(f.count(1001), 2.0);
        // Emptied in place, then grown past the old position.
        fs::write(&f.path, "ERROR 1\nERROR 2\nERROR 3\n").unwrap();
        assert_eq!(f.count(1002), 5.0);
        // Emptied and shorter than before.
        fs::write(&f.path, "ERROR 4\n").unwrap();
        assert_eq!(f.count(1003), 6.0);
        assert_eq!(f.count(1004), 6.0);
    }

    #[test]
    fn missing_file_is_read_from_the_start_once_it_appears() {
        let f = Fixture::new();
        let out = f.run(1000);
        assert_eq!((out.healthy, out.metric), (false, None));
        f.append("ERROR first\n");
        assert_eq!(f.count(1001), 1.0);
    }

    #[test]
    fn new_pattern_starts_afresh() {
        let mut f = Fixture::new();
        f.append("");
        f.run(1000);
        f.append("ERROR\nWARN\n");
        assert_eq!(f.count(1001), 1.0);
        f.check.pattern = "WARN".into();
        assert_eq!(f.count(1002), 0.0);
        f.append("WARN\n");
        assert_eq!(f.count(1003), 1.0);
    }

    #[test]
    fn big_jumps_read_only_the_end() {
        let f = Fixture::new();
        f.append("");
        f.run(1000);
        f.append("ERROR skipped\n");
        f.append(&"x".repeat(MAX_READ));
        f.append("\nERROR seen\n");
        let out = f.run(1001);
        assert_eq!(out.metric, Some(1.0));
        assert!(out.detail.contains("at least 1 matching line "));
        assert!(!f.run(1400).detail.contains("at least"));
    }

    #[test]
    fn remembers_a_bounded_number_of_times() {
        let mut followed = Followed::default();
        for time in 1..=5000 {
            followed.add(time, 1);
            followed.forget(0, time);
        }
        assert!(followed.hits.len() <= 1000);
        assert_eq!(followed.hits.iter().map(|(_, n)| n).sum::<u64>(), 5000);
        // The clock went back.
        followed.forget(-10, 5);
        assert!(followed.hits.iter().all(|(time, _)| *time <= 5));
    }

    #[test]
    fn refuses_directories() {
        let dir = tempfile::tempdir().unwrap();
        assert!(open_regular(dir.path().to_str().unwrap()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_pipes_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pipe");
        let made = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap();
        assert!(made.success());
        assert!(open_regular(path.to_str().unwrap()).is_err());
        assert!(open_regular("/dev/null").is_err());
    }

    #[test]
    fn shortens_lines() {
        assert_eq!(shorten(" a\tb\u{1b}[0m "), "a b [0m");
        let long = shorten(&"é".repeat(500));
        assert_eq!(long.chars().count(), 203);
        assert!(long.ends_with("é..."));
        assert_eq!(period(300), "5 minutes");
        assert_eq!(period(3600), "hour");
        assert_eq!(period(90), "90 seconds");
    }

    fn output(code: Option<i32>, text: &str, error: &str) -> exec::Output {
        exec::Output {
            code,
            text: text.into(),
            error: error.into(),
        }
    }

    #[test]
    fn explains_an_unreadable_journal() {
        let problem = |code, text, error| journal_problem(&output(code, text, error));
        assert_eq!(problem(Some(0), "-- No entries --\n", ""), None);
        assert_eq!(problem(Some(0), "", ""), None);
        for (text, code) in [
            (
                "Hint: You are currently not seeing messages from other users and the system.\n      Users in groups 'adm', 'systemd-journal' can see all messages.\n      Pass -q to turn off this notice.\n-- No entries --\n",
                0,
            ),
            (
                "No journal files were opened due to insufficient permissions.\n",
                1,
            ),
        ] {
            let found = problem(Some(code), text, "").unwrap();
            assert!(found.starts_with("no permission"), "{found}");
        }
        assert!(
            problem(
                Some(0),
                "No journal files were found.\n-- No entries --\n",
                ""
            )
            .unwrap()
            .contains("no systemd journal")
        );
        assert!(
            problem(None, "", "journalctl is not installed")
                .unwrap()
                .contains("systemd")
        );
        assert_eq!(
            problem(None, "some line\n", "timed out after 20s").unwrap(),
            "cannot read the journal: timed out after 20s"
        );
    }

    #[test]
    fn counts_service_log_without_remarks() {
        let text = "-- Boot 1a2b --\nERROR a\nfine\nERROR b\n-- No entries --\n";
        let pattern = Regex::new("ERROR|entries|Boot").unwrap();
        assert_eq!(
            matches(&pattern, journal_lines(text)),
            (2, "ERROR b".into())
        );
    }

    fn sshd(lines: &[(u32, &str)]) -> BTreeMap<String, u64> {
        let lines: Vec<String> = lines
            .iter()
            .map(|(pid, message)| format!("1700000000.123456 web sshd-session[{pid}]: {message}"))
            .collect();
        failed_logins(lines.iter().map(String::as_str))
    }

    #[test]
    fn counts_each_failed_sign_in_once() {
        let found = sshd(&[
            // One attempt with an unknown name.
            (1, "Invalid user bob from 192.0.2.1 port 5001"),
            (1, "pam_unix(sshd:auth): check pass; user unknown"),
            (
                1,
                "pam_unix(sshd:auth): authentication failure; logname= uid=0 euid=0 tty=ssh ruser= rhost=192.0.2.1",
            ),
            (
                1,
                "Failed password for invalid user bob from 192.0.2.1 port 5001 ssh2",
            ),
            (
                1,
                "Received disconnect from 192.0.2.1 port 5001:11: Bye Bye [preauth]",
            ),
            (
                1,
                "Disconnected from invalid user bob 192.0.2.1 port 5001 [preauth]",
            ),
            // Two wrong passwords, then the right one.
            (2, "Failed password for root from 192.0.2.2 port 5002 ssh2"),
            (2, "Failed password for root from 192.0.2.2 port 5002 ssh2"),
            (
                2,
                "Accepted password for root from 192.0.2.2 port 5002 ssh2",
            ),
            // No password tried.
            (
                3,
                "Connection closed by authenticating user root 192.0.2.1 port 5003 [preauth]",
            ),
            // PAM and sshd both report the one attempt.
            (
                4,
                "error: PAM: Authentication failure for root from host.example.com",
            ),
            (
                4,
                "Failed keyboard-interactive/pam for root from 192.0.2.1 port 5004 ssh2",
            ),
            // Keys that did not fit before one that did.
            (
                5,
                "Failed publickey for admin from 192.0.2.5 port 5005 ssh2: RSA SHA256:abc",
            ),
            (
                5,
                "Accepted publickey for admin from 192.0.2.5 port 5005 ssh2: ED25519 SHA256:def",
            ),
            // A port scan.
            (6, "Connection closed by 192.0.2.6 port 5006 [preauth]"),
        ]);
        let expected = [("192.0.2.1", 3), ("192.0.2.2", 2)];
        assert_eq!(found, expected.map(|(ip, n)| (ip.to_owned(), n)).into());
    }

    #[test]
    fn user_names_cannot_forge_the_address() {
        let found = sshd(&[(
            1,
            "Invalid user a from 198.51.100.1 port 1 from 192.0.2.1 port 5001",
        )]);
        assert_eq!(found.keys().collect::<Vec<_>>(), ["192.0.2.1"]);
        let other = "1700000000.1 web cron[1]: Failed password for root from 192.0.2.1 port 1 ssh2";
        assert!(failed_logins([other].into_iter()).is_empty());
    }

    #[test]
    fn judges_logins() {
        let check = Login {
            max_failures: 2,
            within: GoDuration::secs(300),
        };
        let failures = [("192.0.2.1".to_owned(), 1), ("192.0.2.2".to_owned(), 2)].into();
        let out = judge_login(&check, &failures, false);
        assert_eq!((out.healthy, out.metric), (false, Some(3.0)));
        assert_eq!(
            out.detail,
            "3 failed SSH sign-ins in the last 5 minutes, maximum 2; most from 192.0.2.2 (2)"
        );
        let out = judge_login(&check, &BTreeMap::new(), false);
        assert_eq!((out.healthy, out.metric), (true, Some(0.0)));
    }

    #[test]
    fn reports_a_changed_file_until_reset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts");
        let path = path.to_str().unwrap();
        let store = Store::in_memory().unwrap();
        let run = |path: &str, now| compare_file("my hosts", path, &store, now).unwrap();

        assert!(!run(path, 0).healthy);
        fs::write(path, "one").unwrap();
        assert!(run(path, 0).healthy);
        assert!(run(path, 60).healthy);

        fs::write(path, "two").unwrap();
        for now in [120, 180] {
            let out = run(path, now);
            assert!(!out.healthy);
            assert!(
                out.detail
                    .contains("changed (noticed 1970-01-01 00:02 UTC, last modified 20"),
                "{}",
                out.detail
            );
            assert!(out.detail.ends_with("autoops-sentinel reset 'my hosts'"));
        }
        fs::write(path, "one").unwrap();
        assert!(run(path, 240).healthy);

        fs::remove_file(path).unwrap();
        let out = run(path, 300);
        assert!(
            !out.healthy
                && out
                    .detail
                    .contains("missing (noticed 1970-01-01 00:05 UTC)")
        );

        fs::write(path, "two").unwrap();
        assert!(!run(path, 360).healthy);
        store.set_setting(&file_key("my hosts"), None).unwrap();
        assert!(run(path, 420).healthy);

        // Another path starts afresh.
        let other = dir.path().join("other");
        fs::write(&other, "three").unwrap();
        assert!(run(other.to_str().unwrap(), 480).healthy);
    }

    #[test]
    fn hashes_the_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("abc");
        fs::write(&path, "abc").unwrap();
        assert_eq!(
            hash_file(path.to_str().unwrap()).unwrap().0,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
