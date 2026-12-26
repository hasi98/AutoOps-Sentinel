//! Running programs, from /proc. Never reads a command line or environment: they hold secrets.
use super::{jobs, one_decimal};
use crate::discover::clean;
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap},
    fs, io,
    path::Path,
    time::Duration,
};

const MAX_PROGRAMS: usize = 50;
/// Clock ticks in a second, for programs. The same on every common kind of machine.
const TICKS: f64 = 100.0;

#[derive(Debug, Serialize)]
pub struct Program {
    name: String,
    count: u32,
    user: String,
    cpu: Option<f64>,
    memory_mb: u64,
}

#[derive(Debug, PartialEq)]
pub struct Process {
    pid: u32,
    /// Together with `pid` this names one process: numbers are used again.
    started: u64,
    ticks: u64,
    name: String,
    uid: u32,
    memory: Memory,
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Memory {
    private_kb: u64,
    file_kb: u64,
    shared_kb: u64,
}

/// Processor time used by each process so far.
pub type Ticks = HashMap<(u32, u64), u64>;

pub fn ticks(processes: &[Process]) -> Ticks {
    let each = processes.iter().map(|p| ((p.pid, p.started), p.ticks));
    each.collect()
}

/// The numbers in /proc that are processes.
pub fn pids() -> io::Result<impl Iterator<Item = u32>> {
    let entries = fs::read_dir("/proc")?;
    Ok(entries.filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok()))
}

/// Everything that runs, without the kernel's own threads.
pub fn scan() -> io::Result<Vec<Process>> {
    let found = pids()?.filter_map(|pid| {
        // It may end at any point in between.
        let read = |file: &str| fs::read(format!("/proc/{pid}/{file}")).ok();
        let stat = read("stat")?;
        let mut process = parse_stat(pid, &String::from_utf8_lossy(&stat))?;
        let status = read("status")?;
        (process.uid, process.memory) = parse_status(&String::from_utf8_lossy(&status))?;
        Some(process)
    });
    Ok(found.collect())
}

/// None for the kernel's threads, and for processes that have ended.
fn parse_stat(pid: u32, stat: &str) -> Option<Process> {
    /// Marks a thread of the kernel.
    const PF_KTHREAD: u64 = 0x0020_0000;
    // The name is in parentheses, and may contain any character itself.
    let (start, end) = (stat.find('(')?, stat.rfind(')')?);
    let name = stat.get(start + 1..end)?;
    let fields: Vec<&str> = stat[end + 1..].split_whitespace().collect();
    let number = |at: usize| fields.get(at)?.parse::<u64>().ok();
    if matches!(*fields.first()?, "Z" | "X") || number(6)? & PF_KTHREAD != 0 {
        return None;
    }
    Some(Process {
        pid,
        started: number(19)?,
        ticks: number(11)? + number(12)?,
        name: clean(name),
        uid: 0,
        memory: Memory::default(),
    })
}

fn parse_status(status: &str) -> Option<(u32, Memory)> {
    let field = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
    };
    let kb = |name| field(name)?.split_whitespace().next()?.parse::<u64>().ok();
    // The second is the user it acts as.
    let uid = field("Uid")?.split_whitespace().nth(1)?.parse().ok()?;
    let memory = match kb("RssAnon") {
        Some(private_kb) => Memory {
            private_kb,
            file_kb: kb("RssFile").unwrap_or(0),
            shared_kb: kb("RssShmem").unwrap_or(0),
        },
        // Before Linux 4.5 there is only the sum.
        None => Memory {
            private_kb: kb("VmRSS").unwrap_or(0),
            ..Memory::default()
        },
    };
    Some((uid, memory))
}

/// Names of the users in /etc/passwd.
pub fn users() -> HashMap<u32, String> {
    parse_users(&jobs::read(Path::new("/etc/passwd"), true).unwrap_or_default())
}

fn parse_users(passwd: &str) -> HashMap<u32, String> {
    let user = |line: &str| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        Some((fields.nth(1)?.parse().ok()?, clean(name)))
    };
    passwd.lines().filter_map(user).collect()
}

/// Adds up processes with the same name and user, busiest first.
///
/// Memory is what each one has for itself, added up, plus once the largest part that is shared:
/// program code, and memory such as the cache of a database. Adding up those parts too would
/// count them again for every worker of a web server or database.
pub fn group(
    processes: Vec<Process>,
    before: Option<(&Ticks, Duration)>,
    users: &HashMap<u32, String>,
) -> Vec<Program> {
    #[derive(Default)]
    struct Group {
        count: u32,
        ticks: u64,
        memory: Memory,
    }
    let mut groups = BTreeMap::<(String, u32), Group>::new();
    for process in processes {
        // One that is not in the earlier reading started after it.
        let old = before.and_then(|(ticks, _)| ticks.get(&(process.pid, process.started)));
        let group = groups.entry((process.name, process.uid)).or_default();
        group.count += 1;
        group.ticks += process.ticks.saturating_sub(old.copied().unwrap_or(0));
        let (sum, one) = (&mut group.memory, process.memory);
        sum.private_kb += one.private_kb;
        sum.file_kb = sum.file_kb.max(one.file_kb);
        sum.shared_kb = sum.shared_kb.max(one.shared_kb);
    }
    let mut programs: Vec<_> = groups
        .into_iter()
        .map(|((name, uid), group)| {
            let memory = group.memory;
            Program {
                name,
                count: group.count,
                user: users.get(&uid).cloned().unwrap_or_else(|| uid.to_string()),
                cpu: before.map(|(_, elapsed)| {
                    let seconds = elapsed.as_secs_f64().max(0.01);
                    one_decimal(group.ticks as f64 / TICKS / seconds * 100.0)
                }),
                memory_mb: (memory.private_kb + memory.file_kb + memory.shared_kb) / 1024,
            }
        })
        .collect();
    programs.sort_by(|a, b| {
        let cpu = |p: &Program| p.cpu.unwrap_or(0.0);
        (cpu(b).total_cmp(&cpu(a))).then(b.memory_mb.cmp(&a.memory_mb))
    });
    programs.truncate(MAX_PROGRAMS);
    programs
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAT: &str = "42 (php) fpm: x) S 1 42 42 0 -1 4194560 5000 0 10 0 150 50 0 0 20 0 3 0 9000 1000000 2500 18446744073709551615 1 1 0 0 0 0 0 4096 0 0 0 0 17 1 0 0 0 0 0";
    const STATUS: &str = "Name:\tphp-fpm\nUmask:\t0022\nState:\tS (sleeping)\nUid:\t0\t33\t33\t33\nVmRSS:\t  30720 kB\nRssAnon:\t   10240 kB\nRssFile:\t   15360 kB\nRssShmem:\t    5120 kB\n";

    #[test]
    fn reads_a_process() {
        let process = parse_stat(42, STAT).unwrap();
        assert_eq!(
            (&*process.name, process.ticks, process.started),
            ("php) fpm: x", 200, 9000)
        );
        let (uid, memory) = parse_status(STATUS).unwrap();
        assert_eq!((uid, memory.private_kb, memory.file_kb), (33, 10240, 15360));
        let (_, old) = parse_status("Uid:\t0\t0\t0\t0\nVmRSS:\t 99 kB\n").unwrap();
        assert_eq!(old.private_kb, 99);

        let kernel = STAT.replace("4194560", "69238880");
        assert_eq!(parse_stat(2, &kernel), None);
        assert_eq!(parse_stat(2, &STAT.replace(") S ", ") Z ")), None);
        assert_eq!(parse_stat(2, "42 (x"), None);
        assert_eq!(parse_stat(2, ")("), None);
        assert_eq!(parse_stat(2, ""), None);
    }

    #[test]
    fn groups_by_name_and_user() {
        let process = |pid, name: &str, uid, ticks| Process {
            pid,
            started: 1,
            ticks,
            name: name.into(),
            uid,
            memory: Memory {
                private_kb: 1024,
                file_kb: 2048,
                shared_kb: 4096,
            },
        };
        let list = || {
            vec![
                process(1, "idle", 0, 500),
                process(2, "worker", 33, 300),
                process(3, "worker", 33, 100),
                process(4, "worker", 99, 0),
            ]
        };
        // The process 3 is new, though an older one had its number.
        let before = Ticks::from([((1, 1), 500), ((2, 1), 200), ((3, 0), 7)]);
        let users = parse_users("root:x:0:0:root:/root:/bin/bash\nwww-data:x:33:33::/:/x\nbad\n");
        let programs = group(list(), Some((&before, Duration::from_secs(2))), &users);
        let seen: Vec<_> = programs
            .iter()
            .map(|p| (&*p.name, &*p.user, p.count, p.cpu, p.memory_mb))
            .collect();
        assert_eq!(
            seen,
            [
                ("worker", "www-data", 2, Some(100.0), 8),
                ("idle", "root", 1, Some(0.0), 7),
                ("worker", "99", 1, Some(0.0), 7),
            ]
        );
        assert_eq!(group(list(), None, &users)[0].cpu, None);
        let many = (0..80).map(|n| process(n, &n.to_string(), 0, 0)).collect();
        assert_eq!(group(many, None, &users).len(), MAX_PROGRAMS);
    }
}
