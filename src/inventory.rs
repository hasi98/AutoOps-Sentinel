//! What runs on this server and how busy it is, for the "This server" page.
//!
//! Collected only while somebody looks. The one thing that goes on by itself is a light sample
//! for the graphs, see `history`.
mod containers;
mod cron;
mod history;
mod jobs;
mod ports;
mod programs;
mod units;
mod usage;
mod watch;

pub use history::{Point, history, keep_history};
pub use watch::{Watch, Watches};

use crate::{
    checks::system::{Guard, read_proc},
    model::now,
};
use anyhow::Result;
use serde::Serialize;
use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};
use tokio::{
    sync::Mutex,
    time::{Instant, sleep},
};

/// How long data from /proc is good for.
const QUICK: Duration = Duration::from_secs(3);
/// How long data from programs such as systemctl is good for.
const SLOW: Duration = Duration::from_secs(20);
/// Everything is dropped when nobody has asked for this long. An older reading is also too old to
/// measure processor use from.
const FORGET: Duration = Duration::from_secs(60);
/// Between two readings of counters when there is no earlier one.
const SAMPLE: Duration = Duration::from_secs(1);
const TIMEOUT: Duration = Duration::from_secs(5);

/// The end of a note about something that only works on Linux.
const POOR: &str = "can't be read on this system.";

/// By part of the page: in plain English, why it is missing or incomplete.
type Notes = BTreeMap<&'static str, String>;

fn one_decimal(n: f64) -> f64 {
    (n * 10.0).round() / 10.0
}

#[derive(Serialize)]
struct Inventory<'a> {
    collected_at: i64,
    host: &'a str,
    #[serde(flatten)]
    about: &'a About,
    notes: BTreeMap<&'a str, &'a str>,
    usage: &'a usage::Usage,
    services: &'a [units::Service],
    jobs: &'a [jobs::Job],
    programs: &'a [programs::Program],
    containers: &'a [containers::Container],
    ports: &'a [ports::Port],
}

#[derive(Serialize)]
struct About {
    os: Option<String>,
    kernel: Option<String>,
    uptime: Option<i64>,
}

struct QuickPart {
    at: Instant,
    time: i64,
    about: About,
    notes: Notes,
    usage: usage::Usage,
    programs: Vec<programs::Program>,
    ports: Vec<ports::Port>,
}

struct SlowPart {
    at: Instant,
    notes: Notes,
    services: Vec<units::Service>,
    jobs: Vec<jobs::Job>,
    containers: Vec<containers::Container>,
}

/// Counters at one moment, to measure from.
struct Reading {
    counters: usage::Counters,
    ticks: Option<programs::Ticks>,
}

#[derive(Default)]
struct State {
    quick: Option<QuickPart>,
    slow: Option<SlowPart>,
    before: Option<Reading>,
    /// When somebody last asked. None when there is nothing to forget.
    used: Option<Instant>,
}

pub struct Collector {
    host: String,
    /// Held while collecting, so that happens only once at a time.
    state: Arc<Mutex<State>>,
}

impl Collector {
    pub fn new(host: String) -> Self {
        Self {
            host,
            state: Arc::default(),
        }
    }

    /// The inventory as JSON, collected again where the last one is too old.
    pub async fn json(&self, watches: &Watches<'_>) -> Result<Vec<u8>> {
        let mut state = self.state.lock().await;
        let State {
            quick,
            slow,
            before,
            used,
        } = &mut *state;
        // First, in case the one who asked leaves in the middle.
        if used.replace(Instant::now()).is_none() {
            forget_unused(&self.state);
        }
        tokio::join!(
            async {
                if quick.as_ref().is_none_or(|part| part.at.elapsed() > QUICK) {
                    *quick = Some(collect_quick(before, watches).await);
                }
            },
            async {
                if slow.as_ref().is_none_or(|part| part.at.elapsed() > SLOW) {
                    *slow = Some(collect_slow(watches).await);
                }
            }
        );
        *used = Some(Instant::now());
        let (Some(quick), Some(slow)) = (quick, slow) else {
            anyhow::bail!("nothing was collected");
        };
        let notes = quick.notes.iter().chain(&slow.notes);
        Ok(serde_json::to_vec(&Inventory {
            collected_at: quick.time,
            host: &self.host,
            about: &quick.about,
            notes: notes.map(|(part, note)| (*part, note.as_str())).collect(),
            usage: &quick.usage,
            services: &slow.services,
            jobs: &slow.jobs,
            programs: &quick.programs,
            containers: &slow.containers,
            ports: &quick.ports,
        })?)
    }
}

/// Frees the memory once nobody looks at the page any more.
fn forget_unused(state: &Arc<Mutex<State>>) {
    let state = Arc::downgrade(state);
    tokio::spawn(async move {
        loop {
            sleep(FORGET).await;
            let Some(state) = state.upgrade() else {
                return;
            };
            let mut state = state.lock().await;
            if state.used.is_none_or(|at| at.elapsed() >= FORGET) {
                *state = State::default();
                return;
            }
        }
    });
}

type Scan = (usage::Counters, Option<Vec<programs::Process>>);

async fn scan() -> Result<Scan, String> {
    static PROCESSES: Guard<Scan> = Guard::new();
    let work = || (usage::Counters::read(), programs::scan().ok());
    PROCESSES.run("processes", TIMEOUT, work).await
}

fn reading((counters, processes): &Scan) -> Reading {
    Reading {
        counters: counters.clone(),
        ticks: processes.as_deref().map(programs::ticks),
    }
}

async fn collect_quick(before: &mut Option<Reading>, watches: &Watches<'_>) -> QuickPart {
    let mut notes = Notes::new();
    if before
        .as_ref()
        .is_none_or(|before| before.counters.at.elapsed() > FORGET)
    {
        *before = scan().await.ok().as_ref().map(reading);
        // Without /proc a second reading is no better.
        if before.as_ref().is_some_and(|before| before.ticks.is_some()) {
            sleep(SAMPLE).await;
        }
    }
    let (now_scan, ports) = tokio::join!(scan(), listening_ports(watches, &mut notes));
    let mut programs = vec![];
    let usage = match now_scan {
        Ok(scan) => {
            let next = reading(&scan);
            let (counters, processes) = scan;
            let old = before.as_ref();
            let usage =
                usage::usage(old.map(|old| &old.counters), &counters, watches, &mut notes).await;
            match processes {
                Some(processes) => {
                    let ticks = old.and_then(|old| {
                        let elapsed = counters.at - old.counters.at;
                        Some((old.ticks.as_ref()?, elapsed))
                    });
                    programs = programs::group(processes, ticks, &programs::users());
                }
                None => {
                    notes.insert("programs", format!("Running programs {POOR}"));
                }
            }
            *before = Some(next);
            usage
        }
        Err(_) => {
            notes.insert(
                "programs",
                "Listing the running programs took too long.".into(),
            );
            usage::usage(None, &usage::Counters::read(), watches, &mut notes).await
        }
    };
    QuickPart {
        time: now(),
        about: about(),
        notes,
        usage,
        programs,
        ports,
        at: Instant::now(),
    }
}

async fn listening_ports(watches: &Watches<'_>, notes: &mut Notes) -> Vec<ports::Port> {
    static PORTS: Guard<std::io::Result<Vec<ports::Port>>> = Guard::new();
    let mut ports = match PORTS.run("ports", TIMEOUT, ports::scan).await {
        Ok(Ok(ports)) => ports,
        Ok(Err(_)) => {
            notes.insert("ports", format!("Open ports {POOR}"));
            return vec![];
        }
        Err(_) => {
            notes.insert("ports", "Listing the open ports took too long.".into());
            return vec![];
        }
    };
    for port in &mut ports {
        port.watch = watches.port(port.addr(), port.is_tcp());
    }
    ports
}

async fn collect_slow(watches: &Watches<'_>) -> SlowPart {
    let mut notes = Notes::new();
    let boot = uptime().map(|uptime| now() - uptime);
    let (units, (cron, cron_note), (containers, containers_note)) = tokio::join!(
        units::collect(boot, watches),
        cron_jobs(watches),
        containers::collect(watches)
    );
    let mut job_notes = vec![];
    let (services, mut jobs) = units.unwrap_or_else(|note| {
        notes.insert("services", note);
        job_notes.push("Timers of systemd are missing.".to_owned());
        (vec![], vec![])
    });
    jobs.extend(cron);
    job_notes.extend(cron_note);
    if !job_notes.is_empty() {
        notes.insert("jobs", job_notes.join(" "));
    }
    if let Some(note) = containers_note {
        notes.insert("containers", note);
    }
    SlowPart {
        notes,
        services,
        jobs,
        containers,
        at: Instant::now(),
    }
}

async fn cron_jobs(watches: &Watches<'_>) -> (Vec<jobs::Job>, Option<String>) {
    static CRON: Guard<(Vec<jobs::Job>, Option<String>)> = Guard::new();
    let work = || jobs::cron_jobs(Path::new("/"), chrono::Local::now());
    match CRON.run("cron", TIMEOUT, work).await {
        Ok((mut jobs, note)) => {
            for job in &mut jobs {
                job.watch(watches);
            }
            (jobs, note)
        }
        Err(_) => (vec![], Some("Reading the cron files took too long.".into())),
    }
}

fn uptime() -> Option<i64> {
    let text = read_proc("/proc/uptime").ok()?;
    let seconds: f64 = text.split_whitespace().next()?.parse().ok()?;
    Some(seconds as i64)
}

fn about() -> About {
    let kernel = read_proc("/proc/sys/kernel/osrelease").ok();
    let os = jobs::read(Path::new("/etc/os-release"), true);
    About {
        os: os.ok().and_then(|text| os_name(&text)),
        kernel: kernel.map(|text| crate::discover::clean(&text)),
        uptime: uptime(),
    }
}

fn os_name(os_release: &str) -> Option<String> {
    let name = os_release
        .lines()
        .find_map(|line| line.strip_prefix("PRETTY_NAME="))?;
    let name = crate::discover::clean(name.trim().trim_matches(['"', '\'']));
    (!name.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_name_of_the_system() {
        let text = "NAME=\"Ubuntu\"\nPRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\nVERSION_ID=\"24.04\"\n";
        assert_eq!(os_name(text).as_deref(), Some("Ubuntu 24.04.1 LTS"));
        assert_eq!(os_name("NAME=x\n"), None);
    }

    #[tokio::test]
    async fn collects_once_for_two_who_ask() {
        let collector = Arc::new(Collector::new("web".into()));
        let ask = || {
            let collector = collector.clone();
            async move {
                let watches = Watches {
                    checks: &[],
                    config: Path::new(""),
                };
                collector.json(&watches).await.unwrap()
            }
        };
        let (a, b) = tokio::join!(ask(), ask());
        assert_eq!(a, b);
        assert!(collector.state.lock().await.slow.is_some());
    }
}
