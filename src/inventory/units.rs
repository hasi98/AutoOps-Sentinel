//! Services and timers, both from one call of `systemctl show`.
use super::{
    jobs::{Job, UNKNOWN},
    watch::{Offer, Watch, Watches},
};
use crate::{
    discover::{clean, is_plumbing, one_time, own_unit, starts_itself},
    exec,
};
use chrono::{Local, NaiveDateTime, TimeZone, Utc};
use serde::Serialize;
use std::{collections::HashSet, time::Duration};

const LIST_TIMEOUT: Duration = Duration::from_secs(5);
const SHOW_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_UNITS: usize = 1000;
const MAX_OUTPUT: usize = 2 * 1024 * 1024;
/// `ExecStart` holds full commands: only the path of the program may leave this file.
const PROPERTIES: &str = "Id,Description,LoadState,ActiveState,SubState,UnitFileState,FragmentPath,\
Type,RemainAfterExit,ActiveEnterTimestampMonotonic,InactiveEnterTimestampMonotonic,MemoryCurrent,\
User,ExecStart,Unit,TimersCalendar,TimersMonotonic,NextElapseUSecRealtime,NextElapseUSecMonotonic,\
LastTriggerUSec";

#[derive(Debug, Serialize)]
pub struct Service {
    name: String,
    description: String,
    state: &'static str,
    enabled: bool,
    system: bool,
    since: Option<i64>,
    memory_mb: Option<u64>,
    #[serde(flatten)]
    watch: Watch,
}

/// `boot` is when this server started, in unix seconds. An error is for the user to read.
pub async fn collect(
    boot: Option<i64>,
    watches: &Watches<'_>,
) -> Result<(Vec<Service>, Vec<Job>), String> {
    let list = [
        "list-unit-files",
        "--type=service",
        "--state=enabled,enabled-runtime",
        "--no-legend",
        "--no-pager",
        "--full",
    ];
    let files = exec::run_capped("systemctl", &list, MAX_OUTPUT, LIST_TIMEOUT).await;
    if files.error == exec::not_installed("systemctl") {
        return Err("This system does not use systemd, so services can't be listed.".into());
    }
    let mut args = vec!["show", "--all", "--no-pager", "-p", PROPERTIES, "--"];
    // Patterns only match what is loaded, which leaves out an enabled service that isn't.
    args.extend(["*.service", "*.timer"]);
    args.extend(enabled_files(&files.text));
    let out = exec::run_capped("systemctl", &args, MAX_OUTPUT, SHOW_TIMEOUT).await;
    let (services, jobs) = read(&out.text, boot, watches);
    if services.is_empty() {
        return Err("systemd did not answer, so services and timers can't be listed.".into());
    }
    Ok((services, jobs))
}

/// Templates such as getty@.service are left out: only their copies can run.
fn enabled_files(list: &str) -> impl Iterator<Item = &str> {
    list.lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|unit| unit.ends_with(".service") && !unit.contains("@."))
        .take(MAX_UNITS)
}

/// The "Key=value" lines of one unit.
#[derive(Clone, Copy)]
struct Unit<'a>(&'a str);

impl<'a> Unit<'a> {
    /// Some properties come once for each of their entries.
    fn all(self, key: &str) -> impl Iterator<Item = &'a str> {
        self.0
            .lines()
            .filter_map(move |line| line.strip_prefix(key)?.strip_prefix('='))
    }

    fn get(self, key: &str) -> &'a str {
        self.all(key).next().unwrap_or_default()
    }

    /// Microseconds since boot, as unix seconds.
    fn since_boot(self, key: &str, boot: Option<i64>) -> Option<i64> {
        let time = self.get(key).parse::<i64>().ok().filter(|time| *time > 0)?;
        Some(boot? + time / 1_000_000)
    }
}

fn read(show: &str, boot: Option<i64>, watches: &Watches) -> (Vec<Service>, Vec<Job>) {
    let mut seen = HashSet::new();
    let units: Vec<Unit> = show
        .split("\n\n")
        .map(|block| Unit(block.trim_start()))
        .filter(|unit| unit.get("LoadState") == "loaded" && seen.insert(unit.get("Id")))
        .collect();
    let mut services: Vec<_> = units
        .iter()
        .filter_map(|unit| service(*unit, boot, watches))
        .collect();
    let mut jobs: Vec<_> = units
        .iter()
        .filter_map(|unit| timer(*unit, &units, boot, watches))
        .collect();
    services.sort_by(|a, b| a.name.cmp(&b.name));
    jobs.sort_by(|a, b| a.name.cmp(&b.name));
    (services, jobs)
}

fn service(unit: Unit, boot: Option<i64>, watches: &Watches) -> Option<Service> {
    let name = unit.get("Id").strip_suffix(".service")?;
    let own = own_unit(unit.get("FragmentPath"));
    let enabled = starts_itself(name, unit.get("UnitFileState"));
    let ended = unit.since_boot("InactiveEnterTimestampMonotonic", boot);
    let kind = unit.get("Type");
    let state = state(unit, kind == "oneshot" && ended.is_some());
    // Loaded only because another unit mentions it.
    if name.is_empty() || state == "stopped" && !own && !enabled && ended.is_none() {
        return None;
    }
    let system = is_plumbing(name, own);
    let offer = if name.starts_with("autoops")
        || one_time(kind, unit.get("RemainAfterExit"))
        || matches!(state, "stopped" | "finished") && !enabled
    {
        Offer::No
    } else if system {
        Offer::AlertOnly
    } else {
        Offer::Fix
    };
    let active = matches!(unit.get("ActiveState"), "active" | "reloading");
    Some(Service {
        name: clean(name),
        description: clean(unit.get("Description")),
        state,
        enabled,
        system,
        since: if active {
            unit.since_boot("ActiveEnterTimestampMonotonic", boot)
        } else {
            ended
        },
        // "[not set]", or the largest number there is, when it is not measured.
        memory_mb: (unit.get("MemoryCurrent").parse::<u64>().ok())
            .filter(|bytes| *bytes < 1 << 60)
            .map(|bytes| bytes >> 20),
        watch: watches.service(name, offer),
    })
}

/// `ran` means that it is made to run once and end, and did so.
fn state(unit: Unit, ran: bool) -> &'static str {
    match (unit.get("ActiveState"), unit.get("SubState")) {
        ("failed", _) => "failed",
        // It keeps crashing, and systemd keeps starting it.
        ("activating", "auto-restart") => "failed",
        ("active", "exited") => "finished",
        ("inactive", _) if ran => "finished",
        ("inactive" | "", _) => "stopped",
        _ => "running",
    }
}

fn timer(unit: Unit, units: &[Unit], boot: Option<i64>, watches: &Watches) -> Option<Job> {
    let id = unit.get("Id");
    let name = id.strip_suffix(".timer").filter(|name| !name.is_empty())?;
    if unit.get("ActiveState") != "active" {
        return None;
    }
    let starts = match unit.get("Unit") {
        "" => format!("{name}.service"),
        unit => unit.to_owned(),
    };
    let service = units.iter().find(|unit| unit.get("Id") == starts);
    let user = service.map_or("", |service| service.get("User"));
    let calendar: Vec<_> = (unit.all("TimersCalendar"))
        .filter_map(|text| setting(text, "OnCalendar="))
        .collect();
    let intervals: Vec<_> = (unit.all("TimersMonotonic"))
        .filter_map(|text| setting(text, "On"))
        .collect();
    let period = match (calendar.as_slice(), intervals.as_slice()) {
        ([one], []) => calendar_period(one),
        ([], list) => list.iter().find_map(|text| {
            let time = text
                .strip_prefix("UnitActiveUSec=")
                .or_else(|| text.strip_prefix("UnitInactiveUSec="))?;
            span(time)
        }),
        _ => None,
    };
    let schedule: Vec<String> = (calendar.iter().map(|text| text.to_string()))
        // The settings themselves are written with "Sec".
        .chain((intervals.iter()).map(|text| format!("On{}", text.replacen("USec=", "Sec=", 1))))
        .collect();
    let next = [
        timestamp(unit.get("NextElapseUSecRealtime")),
        span(unit.get("NextElapseUSecMonotonic"))
            .filter(|secs| *secs > 0)
            .zip(boot)
            .map(|(secs, boot)| boot + secs),
    ];
    let mut job = Job {
        name: clean(name),
        source: "timer",
        schedule: clean(&schedule.join(", ")),
        user: clean(if user.is_empty() { "root" } else { user }),
        next: next.into_iter().flatten().min(),
        last: timestamp(unit.get("LastTriggerUSec")),
        runs: service.map_or(UNKNOWN.into(), |service| started(service.get("ExecStart"))),
        period,
        watch: Watch::default(),
    };
    job.watch(watches);
    Some(job)
}

/// The value of one of the settings in "{ OnCalendar=daily ; next_elapse=... }".
fn setting<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let text = text.trim_start_matches('{').trim_start();
    let value = text.strip_prefix(key)?;
    Some(value.split(" ;").next().unwrap_or(value).trim())
}

/// The program in "{ path=/usr/bin/x ; argv[]=/usr/bin/x --token ... }".
fn started(exec_start: &str) -> String {
    let path = setting(exec_start, "path=").unwrap_or_default();
    // Also says that it does not know for a shell and such, which run something else.
    super::cron::program(path).unwrap_or(UNKNOWN.into())
}

/// How often a simple calendar setting comes round, such as "Mon *-*-* 06:00:00".
fn calendar_period(calendar: &str) -> Option<i64> {
    const DAY: i64 = 86_400;
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let mut words: Vec<&str> = calendar.split(' ').collect();
    let weekly = words[0].len() == 3 && words[0].bytes().all(|b| b.is_ascii_alphabetic());
    if weekly {
        words.remove(0);
    }
    let &[date, time] = words.as_slice() else {
        return None;
    };
    let (hour, rest) = time.split_once(':')?;
    if !rest.split(':').all(digits) {
        return None;
    }
    match (date, hour) {
        ("*-*-*", "*") if !weekly => Some(3600),
        ("*-*-*", hour) if digits(hour) => Some(if weekly { 7 * DAY } else { DAY }),
        (date, hour) if digits(hour) && !weekly => {
            digits(date.strip_prefix("*-*-")?).then_some(31 * DAY)
        }
        _ => None,
    }
}

/// Seconds in a length of time such as "1d 2h 3min 4.5s".
fn span(text: &str) -> Option<i64> {
    let mut total = 0.0;
    for word in text.split_whitespace() {
        let unit = word.find(|c: char| c.is_ascii_alphabetic())?;
        let (number, unit) = word.split_at(unit);
        let seconds = match unit {
            "us" => 1e-6,
            "ms" => 1e-3,
            "s" => 1.0,
            "min" => 60.0,
            "h" => 3600.0,
            "d" => 86_400.0,
            "w" => 7.0 * 86_400.0,
            "month" | "months" => 30.44 * 86_400.0,
            "y" | "year" | "years" => 365.25 * 86_400.0,
            _ => return None,
        };
        total += number.parse::<f64>().ok()? * seconds;
    }
    (!text.trim().is_empty() && total < 1e11).then_some(total as i64)
}

/// Reads "Tue 2026-01-06 06:00:00 CET", in this server's time zone. Newer versions of systemd
/// could print a plain number, but older ones are common.
fn timestamp(text: &str) -> Option<i64> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let at = words
        .iter()
        .position(|word| word.starts_with(|c: char| c.is_ascii_digit()))?;
    let time = format!("{} {}", words[at], words.get(at + 1)?);
    let time = NaiveDateTime::parse_from_str(&time, "%Y-%m-%d %H:%M:%S%.f").ok()?;
    if words.get(at + 2) == Some(&"UTC") {
        return Some(Utc.from_utc_datetime(&time).timestamp());
    }
    Some(Local.from_local_datetime(&time).earliest()?.timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::path::Path;

    const SHOW: &str = "\
Type=notify
RemainAfterExit=no
ExecStart={ path=/usr/sbin/nginx ; argv[]=/usr/sbin/nginx -g SECRET ; ignore_errors=no ; start_time=[n/a] ; stop_time=[n/a] ; pid=0 ; code=(null) ; status=0/0 }
User=
MemoryCurrent=10485760
Id=nginx.service
Description=A web server = fast
LoadState=loaded
ActiveState=active
SubState=running
FragmentPath=/usr/lib/systemd/system/nginx.service
UnitFileState=enabled
ActiveEnterTimestampMonotonic=5000000
InactiveEnterTimestampMonotonic=0

Type=oneshot
RemainAfterExit=no
ExecStart={ path=/opt/backup.sh ; argv[]=/opt/backup.sh --password SECRET ; ignore_errors=no }
User=backup
MemoryCurrent=[not set]
Id=my-backup.service
Description=Backs up
LoadState=loaded
ActiveState=inactive
SubState=dead
FragmentPath=/etc/systemd/system/my-backup.service
UnitFileState=static
ActiveEnterTimestampMonotonic=0
InactiveEnterTimestampMonotonic=60000000

Type=oneshot
RemainAfterExit=yes
MemoryCurrent=18446744073709551615
Id=apparmor.service
Description=Load AppArmor profiles
LoadState=loaded
ActiveState=active
SubState=exited
FragmentPath=/usr/lib/systemd/system/apparmor.service
UnitFileState=enabled

Type=simple
Id=crashing.service
Description=
LoadState=loaded
ActiveState=activating
SubState=auto-restart
FragmentPath=/etc/systemd/system/crashing.service
UnitFileState=enabled

Id=missing.service
LoadState=not-found
ActiveState=inactive

Type=simple
Id=rescue.service
LoadState=loaded
ActiveState=inactive
SubState=dead
FragmentPath=/usr/lib/systemd/system/rescue.service
UnitFileState=static
InactiveEnterTimestampMonotonic=0

Type=simple
Id=mysql.service
LoadState=loaded
ActiveState=failed
SubState=failed
FragmentPath=/usr/lib/systemd/system/mysql.service
UnitFileState=enabled
InactiveEnterTimestampMonotonic=70000000

Unit=my-backup.service
TimersCalendar={ OnCalendar=*-*-* 03:00:00 ; next_elapse=Fri 2026-01-16 03:00:00 UTC }
NextElapseUSecRealtime=Fri 2026-01-16 03:00:00 UTC
NextElapseUSecMonotonic=0
LastTriggerUSec=Thu 2026-01-15 03:00:01 UTC
Id=my-backup.timer
LoadState=loaded
ActiveState=active
FragmentPath=/etc/systemd/system/my-backup.timer
UnitFileState=enabled

Unit=systemd-tmpfiles-clean.service
TimersMonotonic={ OnBootUSec=15min ; next_elapse=15min }
TimersMonotonic={ OnUnitActiveUSec=1d ; next_elapse=1d 15min }
NextElapseUSecRealtime=
NextElapseUSecMonotonic=1d 15min 2.5s
LastTriggerUSec=n/a
Id=systemd-tmpfiles-clean.timer
LoadState=loaded
ActiveState=active
FragmentPath=/usr/lib/systemd/system/systemd-tmpfiles-clean.timer

Id=nginx.service
LoadState=loaded
ActiveState=active
";

    fn units(config: &str) -> (Vec<Service>, Vec<Job>) {
        let checks = Config::parse(config).unwrap().checks();
        let watches = Watches {
            checks: &checks,
            config: Path::new(""),
        };
        read(SHOW, Some(1_000_000), &watches)
    }

    #[test]
    fn reads_services() {
        let (services, _) = units(r#"{"systemd_checks":[{"name":"db","service":"mysql"}]}"#);
        let seen: Vec<_> = services
            .iter()
            .map(|s| (s.name.as_str(), s.state, s.enabled, s.system, s.since))
            .collect();
        assert_eq!(
            seen,
            [
                ("apparmor", "finished", true, true, None),
                ("crashing", "failed", true, false, None),
                ("my-backup", "finished", false, false, Some(1_000_060)),
                ("mysql", "failed", true, false, Some(1_000_070)),
                ("nginx", "running", true, false, Some(1_000_005)),
            ]
        );
        assert_eq!(services[4].description, "A web server = fast");
        assert_eq!(services[4].memory_mb, Some(10));
        assert_eq!(services[0].memory_mb, None);
        assert_eq!(services[3].watch.watched, ["db"]);
        let add = |i: usize| services[i].watch.add.as_deref();
        assert_eq!(add(4), Some("sudo autoops-sentinel add service nginx"));
        assert_eq!(
            add(0),
            Some("sudo autoops-sentinel add service apparmor --alert-only")
        );
        // It runs and ends, so a service check would always fail.
        assert_eq!((add(2), add(3)), (None, None));
    }

    #[test]
    fn reads_timers() {
        let (services, jobs) = units("{}");
        assert_eq!(jobs.len(), 2);
        let backup = &jobs[0];
        assert_eq!(
            (
                &*backup.name,
                &*backup.schedule,
                &*backup.user,
                &*backup.runs
            ),
            ("my-backup", "*-*-* 03:00:00", "backup", "backup.sh")
        );
        assert_eq!(
            (backup.next, backup.last),
            (Some(1_768_532_400), Some(1_768_446_001))
        );
        assert_eq!(
            backup.watch.add.as_deref(),
            Some("sudo autoops-sentinel add heartbeat my-backup 1d")
        );
        let clean = &jobs[1];
        assert_eq!(clean.schedule, "OnBootSec=15min, OnUnitActiveSec=1d");
        assert_eq!(clean.next, Some(1_000_000 + 86_400 + 902));
        assert_eq!((clean.last, &*clean.runs), (None, UNKNOWN));
        assert_eq!(
            clean.watch.add.as_deref(),
            Some("sudo autoops-sentinel add heartbeat systemd-tmpfiles-clean 1d")
        );

        let json = serde_json::to_string(&(&services, &jobs)).unwrap();
        assert!(!json.contains("SECRET"), "{json}");
    }

    #[test]
    fn copes_with_nonsense() {
        let none = |show| {
            let watches = Watches {
                checks: &[],
                config: Path::new(""),
            };
            let (services, jobs) = read(show, None, &watches);
            services.is_empty() && jobs.is_empty()
        };
        assert!(none(""));
        assert!(none(
            "System has not been booted with systemd as init system"
        ));
        let list = "a.service enabled enabled\ngetty@.service enabled enabled\nx.timer enabled\n\n2 unit files listed.\n";
        assert_eq!(enabled_files(list).collect::<Vec<_>>(), ["a.service"]);
    }

    #[test]
    fn reads_times() {
        assert_eq!(span("1h 30min 5s"), Some(5405));
        assert_eq!(span("infinity"), None);
        assert_eq!(span(""), None);
        assert_eq!(timestamp("n/a"), None);
        assert_eq!(timestamp("2026-01-15"), None);
        assert!(timestamp("Thu 2026-01-15 03:00:01 XYZ").is_some());
        for (calendar, days) in [
            ("*-*-* 06:00:00", Some(1)),
            ("Mon *-*-* 00:00:00", Some(7)),
            ("*-*-01 00:00:00", Some(31)),
            ("*-*-* 06,18:00:00", None),
            ("Mon..Fri *-*-* 06:00:00", None),
            ("*-01-01 00:00:00", None),
            ("*:0/5", None),
        ] {
            let period = calendar_period(calendar);
            assert_eq!(period, days.map(|n: i64| n * 86_400), "{calendar}");
        }
        assert_eq!(calendar_period("*-*-* *:00:00"), Some(3600));
    }
}
