//! Changes the config file from the command line, keeping it valid.
use crate::{
    config::{Builtin, Check, Common, Config, DatabaseEngine, Kind, Step},
    duration::GoDuration,
    exec, remediate,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

mod channel;
pub(crate) mod file;

use file::{Map, quote};
pub use file::{change, load};

const DEFAULT_CONFIG: &str = "/etc/autoops-sentinel/config.json";
const RELOADS: &str = "A running agent picks this up by itself within a few seconds.";

/// Names of the kind, how to write it, and what it does.
const KINDS: &[(&[&str], &str, &str)] = &[
    (
        &["service", "systemd"],
        "service <name>",
        "a system service, such as nginx. Restarts it when it stops",
    ),
    (
        &["container"],
        "container <name>",
        "a Docker or Podman container. Restarts it when it stops",
    ),
    (
        &["website", "http"],
        "website <address>",
        "a web page answers, such as https://example.com",
    ),
    (
        &["cert", "tls"],
        "cert <host>[:port]",
        "a certificate is valid for 14 more days (--min-days-left)",
    ),
    (
        &["port", "tcp"],
        "port <host:port>",
        "a program accepts connections, such as 127.0.0.1:5432",
    ),
    (
        &["database", "db"],
        "database <postgres|mysql|redis> [host[:port]]",
        "a database answers. Needs no password",
    ),
    (
        &["ping"],
        "ping <host> [max ms]",
        "another machine answers, optionally fast enough",
    ),
    (
        &["dns"],
        "dns <host> [expected address...]",
        "a name can be looked up",
    ),
    (
        &["disk"],
        "disk [folder] [percent]",
        "disk space. Default: / and 90",
    ),
    (
        &["inode"],
        "inode [folder] [percent]",
        "room for more files. Default: / and 90",
    ),
    (
        &["smart"],
        "smart <device>",
        "disk health, such as /dev/sda. Needs smartmontools",
    ),
    (
        &["memory"],
        "memory [min free MB]",
        "available memory. Default: 256",
    ),
    (&["swap"], "swap [percent]", "swap in use. Default: 80"),
    (&["cpu"], "cpu [percent]", "processor use. Default: 90"),
    (
        &["load"],
        "load [max]",
        "programs waiting to run. Default: twice the processor cores",
    ),
    (
        &["network"],
        "network <interface> [max Mbit/s]",
        "traffic, such as on eth0",
    ),
    (
        &["temperature"],
        "temperature [max degrees C]",
        "the hottest sensor. Default: 85",
    ),
    (&["gpu"], "gpu [max degrees C]", "NVIDIA cards. Default: 85"),
    (
        &["process"],
        "process <name> [min count]",
        "a program is running",
    ),
    (
        &["heartbeat"],
        "heartbeat <job> <every>",
        "a job reports in on time, such as: backup 24h",
    ),
    (
        &["command"],
        "command <\"command\">",
        "a command of yours succeeds. It runs as root",
    ),
    (
        &["log"],
        "log <service|file> <pattern> [max matches]",
        "a log has too many matching lines in 5 minutes. Default: 0",
    ),
    (
        &["login"],
        "login [max failures]",
        "failed SSH sign-ins in 5 minutes. Default: 10",
    ),
    (&["file"], "file <path>", "a file has not changed"),
];

const ADD_HELP: &str = "
Options:
  --name <name>       choose the name (otherwise one is made for you)
  --alert-only        only tell me, don't try to fix it
  --severity <level>  info, warning or critical
  --<setting> <value> any other setting of the check, such as --fail-threshold 3

Examples:
  sudo autoops-sentinel add service nginx
  sudo autoops-sentinel add disk / 90
  sudo autoops-sentinel add heartbeat backup 24h
";

const REMOVE_HELP: &str = "\
Usage: autoops-sentinel remove <check>

Stops watching something. See the names with: autoops-sentinel status
Its past results and the log of its fixes stay.
";

const SET_HELP: &str = "\
Usage: autoops-sentinel set <check> <setting> <value>
       autoops-sentinel set settings <setting> <value>

Without a value it shows the current one; without a setting it shows them all.
The value \"default\" goes back to the default.

Examples for a check:
  set nginx max_attempts 5             try the fix 5 times before giving up
  set nginx severity warning
  set nginx depends_on network,disk    several values: separate them with commas
  set nginx remediation systemctl restart nginx
  set nginx name web-server

Examples for the agent:
  set settings interval 1m             how often everything is checked
  set settings web.enabled true        the dashboard
  set settings quiet_hours 22:00-07:00 hold back all but critical alerts at night
  set settings summary 08:00           one message a day
  set settings watchdog                an outside service that notices when this server is down
  set settings hub https://hub.example.com   report to another AutoOps
  set settings webhook_url             send alerts to your own web address
  set settings quiet_hours off         also for summary, watchdog, hub and webhook_url

Passwords, tokens and secret addresses are asked for, never typed in the command.
";

pub async fn run(config: &Path, words: &[&str]) -> Result<()> {
    let rest = &words[1..];
    let help = wants_help(rest) || rest.is_empty();
    match words[0] {
        "channel" if help => channel::help(config),
        "channel" => channel::run(config, rest).await,
        "add" if help => {
            print!("{}", add_help(rest));
            Ok(())
        }
        "add" => add(config, rest).await,
        "remove" if help => {
            print!("{REMOVE_HELP}");
            Ok(())
        }
        "remove" => remove(config, rest),
        "set" if help => {
            print!("{SET_HELP}");
            Ok(())
        }
        "set" => set(config, rest),
        other => bail!("unknown command {other:?}"),
    }
}

/// "help" as the first or second word, or as a flag anywhere.
pub(crate) fn wants_help(words: &[&str]) -> bool {
    words.iter().take(2).any(|word| *word == "help")
        || words
            .iter()
            .take_while(|word| **word != "--")
            .any(|word| matches!(*word, "--help" | "-help" | "-h"))
}

/// The command to type, naming the config file when it isn't the usual one.
pub(crate) fn command(config: &Path, words: &str) -> String {
    if config == Path::new(DEFAULT_CONFIG) {
        format!("sudo autoops-sentinel {words}")
    } else {
        let config = quote(&config.display().to_string());
        format!("sudo autoops-sentinel -config {config} {words}")
    }
}

pub(crate) fn saved_note(config: &Path, saved: &file::Saved) -> String {
    let path = config.display();
    if saved.created {
        format!("Created the config file {path}. {RELOADS}")
    } else {
        let backup = file::backup_path(config);
        format!(
            "Saved in {path} (the version before is in {}). {RELOADS}",
            backup.display()
        )
    }
}

// ---- add ----

fn add_help(words: &[&str]) -> String {
    let wanted = words.iter().find_map(|word| kind(word));
    let mut out = String::from("Usage: autoops-sentinel add <what> [options]\n\n");
    for (names, usage, about) in KINDS {
        if wanted.is_none_or(|wanted| wanted == names[0]) {
            out += &format!("  {usage}\n      {about}\n");
        }
    }
    out + ADD_HELP
}

/// The main name of a kind, also for its config section ("disk_checks") or an "s" at the end.
fn kind(word: &str) -> Option<&'static str> {
    let word = word.to_lowercase();
    let singular = word.strip_suffix('s').unwrap_or(&word);
    KINDS
        .iter()
        .find(|(names, ..)| names.contains(&word.as_str()) || names.contains(&singular))
        .map(|(names, ..)| names[0])
}

/// A check to add.
#[derive(Debug, Clone)]
pub struct New {
    /// Its section in the config file, such as "disk_checks".
    pub list: &'static str,
    /// What is written there, including a name that may still change to stay unique.
    pub body: Map,
}

impl New {
    fn named(list: &'static str, name: &str, spec: Value) -> Self {
        let mut body = Map::new();
        body.insert("name".into(), clean_name(name).into());
        if let Value::Object(spec) = spec {
            body.extend(spec);
        }
        Self { list, body }
    }

    pub fn check(&self) -> Result<(Common, Kind)> {
        let cfg = Config::parse(&json!({ self.list: [self.body] }).to_string())?;
        cfg.checks().pop().context("no check")
    }
}

/// Names become part of web addresses and command lines, so generated ones stay simple.
fn clean_name(raw: &str) -> String {
    let mut name = String::new();
    for c in raw.chars().take(60) {
        if c.is_alphanumeric() || matches!(c, '.' | '_') {
            name.extend(c.to_lowercase());
        } else if !name.ends_with('-') {
            name.push('-');
        }
    }
    let name = name.trim_matches(['-', '.']);
    if name.is_empty() { "check" } else { name }.to_owned()
}

/// Splits "host", "host:port", "[::1]:port" or a bare "port".
fn host_port(raw: &str) -> Result<(String, Option<u16>)> {
    let port = |raw: &str| match raw.parse::<u16>() {
        Ok(port) if port > 0 => Ok(port),
        _ => bail!("{raw:?} is not a port number (1 to 65535)"),
    };
    if raw.parse::<u32>().is_ok() {
        return Ok(("127.0.0.1".into(), Some(port(raw)?)));
    }
    if raw.parse::<std::net::Ipv6Addr>().is_ok() {
        return Ok((raw.into(), None));
    }
    let (host, number) = match raw.rsplit_once(':') {
        Some((host, number)) => (host, Some(port(number)?)),
        None => (raw, None),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    ensure!(
        !host.is_empty() && !host.starts_with('-') && !host.contains(['/', ' ']),
        "{raw:?} is not a host name or address"
    );
    Ok((host.into(), number))
}

/// A positive number, with or without its unit.
fn number(raw: &str) -> Result<Value> {
    let digits = raw.trim_end_matches(|c: char| c.is_alphabetic() || matches!(c, '%' | '/' | '°'));
    match digits.parse::<f64>() {
        Ok(n) if n.is_finite() && n > 0.0 => Ok(plain_number(n)),
        _ => bail!("{raw:?} is not a number above 0"),
    }
}

fn plain_number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        json!(n as i64)
    } else {
        json!(n)
    }
}

fn percent(raw: &str) -> Result<Value> {
    let value = number(raw)?;
    ensure!(
        value.as_f64().is_some_and(|n| n <= 100.0),
        "{raw:?} is not a percentage: use a number from 1 to 100"
    );
    Ok(value)
}

/// Also accepts days ("1d") and weeks ("1w"), which the config file does not.
fn duration(raw: &str) -> Result<GoDuration> {
    let days = |suffix: char, count: i64| {
        let n: i64 = raw.strip_suffix(suffix)?.parse().ok()?;
        n.checked_mul(count * 86400)
            .filter(|secs| *secs < 10 * 365 * 86400)
            .map(GoDuration::secs)
    };
    if let Some(duration) = days('d', 1).or_else(|| days('w', 7)) {
        return Ok(duration);
    }
    raw.parse().ok().with_context(|| {
        format!("{raw:?} is not a length of time. Write it like 30s, 5m, 24h or 7d")
    })
}

/// "24h" instead of "24h0m0s".
fn short(duration: GoDuration) -> String {
    let text = duration.to_string();
    let text = text
        .strip_suffix("m0s")
        .map_or(text.clone(), |t| format!("{t}m"));
    match text.strip_suffix("h0m") {
        Some(hours) => format!("{hours}h"),
        None => text,
    }
}

/// Builds a check from what the user (or `discover`) names. Limits that jump around get a high
/// `fail_threshold`, so a short peak alerts nobody.
pub fn build(what: &str, args: &[&str]) -> Result<New> {
    let Some(what) = kind(what) else {
        bail!(
            "{what:?} is not something I can watch. See the list with: autoops-sentinel add help"
        );
    };
    let (_, usage, _) = KINDS
        .iter()
        .find(|(names, ..)| names[0] == what)
        .context("unknown kind")?;
    let usage = || format!("write it like this: autoops-sentinel add {usage}");
    let arg = |i: usize| args.get(i).copied();
    let need = |i: usize| arg(i).filter(|a| !a.is_empty()).with_context(usage);
    let most = match what {
        "dns" => usize::MAX,
        "log" => 3,
        "service" | "container" | "website" | "cert" | "port" | "smart" | "command" | "file"
        | "memory" | "swap" | "cpu" | "load" | "temperature" | "gpu" | "login" => 1,
        _ => 2,
    };
    ensure!(args.len() <= most, usage());

    Ok(match what {
        "service" => {
            let service = need(0)?;
            ensure!(!service.starts_with('-'), usage());
            New::named(
                "systemd_checks",
                service.strip_suffix(".service").unwrap_or(service),
                json!({
                    "service": service,
                    "remediation": [{"action": "restart_service", "service": service}],
                    "alert_on_remediate": true,
                }),
            )
        }
        "container" => {
            let container = need(0)?;
            ensure!(!container.starts_with('-'), usage());
            New::named(
                "container_checks",
                container,
                json!({
                    "container": container,
                    "remediation": [{"action": "restart_container", "container": container}],
                    "alert_on_remediate": true,
                }),
            )
        }
        "website" => {
            let raw = need(0)?;
            let raw = if raw.contains("://") {
                raw.to_owned()
            } else {
                format!("https://{raw}")
            };
            let url = reqwest::Url::parse(&raw)
                .ok()
                .filter(|url| url.has_host() && url.scheme().starts_with("http"))
                .with_context(|| format!("{raw:?} is not a web address"))?;
            let host = url.host_str().unwrap_or_default();
            let name = match url.port() {
                Some(port) if is_local(host) => format!("web-{port}"),
                None if is_local(host) => "web".into(),
                Some(port) => format!("{host}-{port}"),
                None => host.into(),
            };
            New::named(
                "http_checks",
                &name,
                json!({"url": raw, "fail_threshold": 2}),
            )
        }
        "cert" => {
            let raw = need(0)?;
            let raw = raw.strip_prefix("https://").unwrap_or(raw);
            let (host, port) = host_port(raw.trim_end_matches('/'))?;
            let mut spec = json!({"host": host, "severity": "warning"});
            if let Some(port) = port.filter(|port| *port != 443) {
                spec["port"] = json!(port);
            }
            New::named("tls_checks", &format!("{host}-certificate"), spec)
        }
        "port" => {
            let (host, port) = host_port(need(0)?)?;
            let port = port.with_context(usage)?;
            let name = if is_local(&host) {
                format!("port-{port}")
            } else {
                format!("{host}-{port}")
            };
            New::named(
                "tcp_checks",
                &name,
                json!({"host": host, "port": port, "fail_threshold": 2}),
            )
        }
        "database" => {
            let engine = match need(0)?.to_lowercase().as_str() {
                "postgres" | "postgresql" => "postgres",
                "mysql" | "mariadb" => "mysql",
                "redis" | "valkey" => "redis",
                other => bail!("{other:?} is not supported here: use postgres, mysql or redis"),
            };
            let mut spec = json!({"engine": engine, "fail_threshold": 2});
            let mut name = engine.to_owned();
            if let Some(raw) = arg(1) {
                let (host, port) = host_port(raw)?;
                if !is_local(&host) {
                    name = format!("{engine}-{host}");
                }
                spec["host"] = json!(host);
                if let Some(port) = port {
                    spec["port"] = json!(port);
                }
            }
            New::named("database_checks", &name, spec)
        }
        "ping" => {
            let (host, port) = host_port(need(0)?)?;
            ensure!(port.is_none(), "ping needs a host without a port");
            let mut spec = json!({"host": host, "fail_threshold": 3});
            if let Some(ms) = arg(1) {
                spec["max_ms"] = number(ms)?;
            }
            New::named("ping_checks", &format!("ping-{host}"), spec)
        }
        "dns" => {
            let host = need(0)?;
            let mut spec = json!({"host": host, "fail_threshold": 2});
            if args.len() > 1 {
                spec["expect"] = json!(args[1..]);
            }
            New::named("dns_checks", &format!("dns-{host}"), spec)
        }
        "disk" | "inode" => {
            let path = arg(0).unwrap_or("/");
            ensure!(
                path.starts_with('/'),
                "{path:?} must be a full path, such as / or /home"
            );
            let place = if path == "/" { "root" } else { path };
            let list = if what == "disk" {
                "disk_checks"
            } else {
                "inode_checks"
            };
            New::named(
                list,
                &format!("{what}-{}", place.trim_matches('/')),
                json!({
                    "path": path, "max_used_percent": percent(arg(1).unwrap_or("90"))?,
                    "severity": "warning", "fail_threshold": 2,
                }),
            )
        }
        "smart" => {
            let device = need(0)?;
            let name = device.trim_start_matches("/dev/");
            New::named(
                "smart_checks",
                &format!("health-{name}"),
                json!({ "device": device }),
            )
        }
        "memory" => New::named(
            "memory_checks",
            "memory",
            json!({"min_available_mb": number(arg(0).unwrap_or("256"))?, "fail_threshold": 3}),
        ),
        "swap" | "cpu" => New::named(
            if what == "cpu" {
                "cpu_checks"
            } else {
                "swap_checks"
            },
            what,
            json!({
                "max_used_percent": percent(arg(0).unwrap_or(if what == "cpu" { "90" } else { "80" }))?,
                "severity": "warning", "fail_threshold": 10,
            }),
        ),
        "load" => {
            let cores = std::thread::available_parallelism().map_or(1, usize::from);
            let max = arg(0).map_or_else(|| Ok(json!(cores * 2)), number)?;
            New::named(
                "load_checks",
                "load",
                json!({"max_load_1": max, "severity": "warning", "fail_threshold": 10}),
            )
        }
        "network" => {
            let interface = need(0)?;
            let mut spec =
                json!({"interface": interface, "severity": "warning", "fail_threshold": 10});
            if let Some(max) = arg(1) {
                spec["max_rx_mbps"] = number(max)?;
                spec["max_tx_mbps"] = number(max)?;
            }
            New::named("network_checks", &format!("network-{interface}"), spec)
        }
        "temperature" | "gpu" => New::named(
            if what == "gpu" {
                "gpu_checks"
            } else {
                "temperature_checks"
            },
            what,
            json!({
                "max_celsius": number(arg(0).unwrap_or("85"))?,
                "severity": "warning", "fail_threshold": 3,
            }),
        ),
        "process" => {
            // Without a name, --cmdline says what to look for.
            let mut spec = json!({"process": arg(0).unwrap_or_default(), "fail_threshold": 2});
            if let Some(count) = arg(1) {
                spec["min_count"] = number(count)?;
            }
            New::named(
                "process_checks",
                &format!("process-{}", arg(0).unwrap_or("command")),
                spec,
            )
        }
        "heartbeat" => {
            let (name, period) = (need(0)?, duration(need(1)?)?);
            ensure!(
                period >= GoDuration::secs(60),
                "the time between reports must be at least 1m"
            );
            let grace = GoDuration::secs((period.as_secs() / 12).max(60));
            New::named(
                "heartbeat_checks",
                name,
                json!({
                    "token": format!("{:032x}", rand::random::<u128>()),
                    "period": short(period), "grace": short(grace),
                }),
            )
        }
        "command" => {
            let command = need(0)?;
            let first = command.split_whitespace().next().unwrap_or_default();
            let name = first.rsplit('/').next().unwrap_or(first);
            New::named(
                "command_checks",
                &format!("command-{name}"),
                json!({ "command": command }),
            )
        }
        "log" => {
            let (source, pattern) = (need(0)?, need(1)?);
            if let Err(e) = regex::Regex::new(pattern) {
                bail!("the pattern is not a valid regular expression: {e}");
            }
            let key = if source.contains('/') {
                "file"
            } else {
                "service"
            };
            let short = source.rsplit('/').next().unwrap_or(source);
            let short = short.strip_suffix(".service").unwrap_or(short);
            let mut spec = json!({key: source, "pattern": pattern, "severity": "warning"});
            if let Some(max) = arg(2) {
                spec["max_matches"] = match max.parse::<u32>() {
                    Ok(max) => json!(max),
                    Err(_) => bail!("{max:?} is not a whole number"),
                };
            }
            New::named("log_checks", &format!("log-{short}"), spec)
        }
        "login" => New::named(
            "login_checks",
            "ssh-logins",
            json!({"max_failures": number(arg(0).unwrap_or("10"))?, "severity": "warning"}),
        ),
        "file" => {
            let path = need(0)?;
            ensure!(path.starts_with('/'), "{path:?} must be a full path");
            New::named(
                "file_checks",
                &format!("file-{}", path.trim_matches('/')),
                json!({"path": path, "severity": "warning"}),
            )
        }
        _ => bail!("{what:?} can't be added"),
    })
}

/// What `add` was asked for.
struct Wanted {
    args: Vec<String>,
    /// Setting names and values, in order.
    settings: Vec<(String, String)>,
    name: Option<String>,
    alert_only: bool,
}

fn parse_add(words: &[&str]) -> Result<Wanted> {
    let mut wanted = Wanted {
        args: vec![],
        settings: vec![],
        name: None,
        alert_only: false,
    };
    let mut words = words.iter();
    while let Some(word) = words.next() {
        if *word == "--" {
            wanted.args.extend(words.by_ref().map(|w| w.to_string()));
            break;
        }
        let flag = word
            .strip_prefix('-')
            .map(|w| w.strip_prefix('-').unwrap_or(w))
            .filter(|w| w.starts_with(|c: char| c.is_ascii_alphabetic()));
        let Some(flag) = flag else {
            wanted.args.push(word.to_string());
            continue;
        };
        let (key, value) = match flag.split_once('=') {
            Some((key, value)) => (key, Some(value)),
            None => (flag, None),
        };
        let key = key.replace('-', "_").to_lowercase();
        if key == "alert_only" && value.is_none() {
            wanted.alert_only = true;
            continue;
        }
        let value = match value.or_else(|| words.next().copied()) {
            Some(value) => value.to_owned(),
            None => bail!("--{} needs a value after it", key.replace('_', "-")),
        };
        if key == "name" {
            wanted.name = Some(value);
        } else {
            wanted.settings.push((key, value));
        }
    }
    Ok(wanted)
}

fn plan(words: &[&str]) -> Result<(New, bool)> {
    let wanted = parse_add(words)?;
    let args: Vec<&str> = wanted.args.iter().map(String::as_str).collect();
    let Some((what, args)) = args.split_first() else {
        bail!("say what to add, such as: add service nginx. See: add help");
    };
    let mut new = build(what, args)?;
    if wanted.alert_only {
        for key in ["remediation", "alert_on_remediate"] {
            new.body.shift_remove(key);
        }
    }
    let sample = sample(new.list)?;
    for (key, value) in &wanted.settings {
        match typed(&sample, key, value)? {
            Some(value) => file::put(&mut new.body, key, value),
            None => _ = file::take(&mut new.body, key),
        }
    }
    let named = wanted.name.is_some();
    if let Some(name) = wanted.name {
        new.body.insert("name".into(), name.into());
    }
    new.check()?;
    Ok((new, named))
}

async fn add(config: &Path, words: &[&str]) -> Result<()> {
    let (new, named) = plan(words)?;
    let (name, saved) = file::change(config, true, |root| insert(root, &new, named))?;
    let (common, kind) = new.check()?;
    println!("Added the check {name:?}: {}.", describe(&common, &kind));
    println!("{}", saved_note(config, &saved));
    if let Some(problem) = missing(&kind).await {
        println!("\nNote: {problem}, so this check will fail for now.");
    }
    if let Kind::Heartbeat(heartbeat) = &kind {
        println!("{}", heartbeat_note(config, &load(config)?, heartbeat));
        warn_if_shared(config);
    }
    println!(
        "\nTo undo this: {}",
        command(config, &format!("remove {}", quote(&name)))
    );
    Ok(())
}

/// Puts the check in the config and returns its final name.
/// A name the user chose is kept as is, and allows a second check of the same thing.
pub fn insert(root: &mut Map, new: &New, named: bool) -> Result<String> {
    let wanted = new.body["name"].as_str().unwrap_or_default().to_owned();
    let names = names(root);
    if named {
        ensure!(
            !names.contains(&wanted),
            "there is already a check named {wanted:?}"
        );
    } else if let Ok(cfg) = Config::parse(&Value::Object(root.clone()).to_string()) {
        let (_, kind) = new.check()?;
        let twin = cfg
            .checks()
            .into_iter()
            .find(|(_, other)| same_target(&kind, other));
        if let Some((common, _)) = twin {
            bail!(
                "this is already watched by the check {:?}. Change it with: set {} ... (see: set help). To add a second one, choose a name with --name",
                common.name,
                quote(&common.name)
            );
        }
    }
    let mut name = wanted.clone();
    let mut number = 1;
    while names.contains(&name) {
        number += 1;
        name = format!("{wanted}-{number}");
    }
    let mut body = new.body.clone();
    body.insert("name".into(), name.clone().into());
    if file::get(root, new.list).is_none() {
        file::put(root, new.list, json!([]));
    }
    file::get_mut(root, new.list)
        .and_then(Value::as_array_mut)
        .with_context(|| format!("{} in the config file must be written as [ ... ]", new.list))?
        .push(Value::Object(body));
    Ok(name)
}

/// Every address of this machine that means "this machine".
pub(crate) fn is_local(host: &str) -> bool {
    matches!(
        host.trim_matches(['[', ']']),
        "localhost" | "127.0.0.1" | "::1" | "0.0.0.0" | "::"
    )
}

/// Both checks watch the same thing, whatever their limits are.
pub fn same_target(a: &Kind, b: &Kind) -> bool {
    let host = |a: &str, b: &str| a.eq_ignore_ascii_case(b) || (is_local(a) && is_local(b));
    let path = |a: &str, b: &str| a.trim_end_matches('/') == b.trim_end_matches('/');
    let unit = |s: &str| s.strip_suffix(".service").unwrap_or(s).to_owned();
    match (a, b) {
        (Kind::Memory(_), Kind::Memory(_))
        | (Kind::Load(_), Kind::Load(_))
        | (Kind::Cpu(_), Kind::Cpu(_))
        | (Kind::Swap(_), Kind::Swap(_))
        | (Kind::Gpu(_), Kind::Gpu(_))
        | (Kind::Login(_), Kind::Login(_)) => true,
        (Kind::Disk(a), Kind::Disk(b)) => path(&a.path, &b.path),
        (Kind::Inode(a), Kind::Inode(b)) => path(&a.path, &b.path),
        (Kind::File(a), Kind::File(b)) => path(&a.path, &b.path),
        (Kind::Temperature(a), Kind::Temperature(b)) => a.sensor == b.sensor,
        (Kind::Systemd(a), Kind::Systemd(b)) => unit(&a.service) == unit(&b.service),
        (Kind::Container(a), Kind::Container(b)) => a.container == b.container,
        (Kind::Process(a), Kind::Process(b)) => a.process == b.process && a.cmdline == b.cmdline,
        (Kind::Smart(a), Kind::Smart(b)) => a.device == b.device,
        (Kind::Network(a), Kind::Network(b)) => a.interface == b.interface,
        (Kind::Ping(a), Kind::Ping(b)) => host(&a.host, &b.host),
        (Kind::Dns(a), Kind::Dns(b)) => host(&a.host, &b.host),
        (Kind::Tcp(a), Kind::Tcp(b)) => host(&a.host, &b.host) && a.port == b.port,
        (Kind::Tls(a), Kind::Tls(b)) => host(&a.host, &b.host) && a.port == b.port,
        (Kind::Database(a), Kind::Database(b)) => {
            let port = |port: u16, engine| match (port, engine) {
                (0, DatabaseEngine::Postgres) => 5432,
                (0, DatabaseEngine::Mysql) => 3306,
                (0, DatabaseEngine::Redis) => 6379,
                (port, _) => port,
            };
            a.engine == b.engine
                && host(&a.host, &b.host)
                && port(a.port, a.engine) == port(b.port, b.engine)
        }
        (Kind::Http(a), Kind::Http(b)) => path(&a.url, &b.url),
        _ => false,
    }
}

fn fix(step: &Step) -> String {
    match step {
        Step::Builtin(Builtin::RestartService { service }) => format!("restart {service}"),
        Step::Builtin(Builtin::RestartContainer { container }) => format!("restart {container}"),
        other => remediate::describe(other),
    }
}

/// One line for the user: what is watched, and what happens when it fails.
pub fn describe(common: &Common, kind: &Kind) -> String {
    let watched = match kind {
        Kind::Disk(c) => format!(
            "alerts when {} is over {}% full",
            c.path, c.max_used_percent
        ),
        Kind::Inode(c) => format!(
            "alerts when {} has used over {}% of its room for files",
            c.path, c.max_used_percent
        ),
        Kind::Memory(c) => format!(
            "alerts when less than {} MB of memory is available",
            c.min_available_mb
        ),
        Kind::Load(c) => format!("alerts when the 1-minute load stays over {}", c.max_load_1),
        Kind::Cpu(c) => format!(
            "alerts when the processor stays over {}%",
            c.max_used_percent
        ),
        Kind::Swap(c) => format!("alerts when swap stays over {}%", c.max_used_percent),
        Kind::Systemd(c) => format!("watches the service {}", c.service),
        Kind::Container(c) => format!("watches the container {}", c.container),
        Kind::Http(c) => format!("checks that {} answers", c.url),
        Kind::Tcp(c) => format!("checks that {} port {} answers", c.host, c.port),
        Kind::Tls(c) => format!(
            "alerts when the certificate of {} has under {} days left",
            c.host, c.min_days_left
        ),
        Kind::Process(c) => format!("checks that {}{} is running", c.process, c.cmdline),
        Kind::Smart(c) => format!("watches the health of the disk {}", c.device),
        Kind::Heartbeat(c) => format!(
            "alerts when the job has not reported for {}, with {} to spare",
            short(c.period),
            short(c.grace)
        ),
        Kind::Command(c) => format!("alerts when this command fails: {}", c.command),
        Kind::Network(c) => format!("alerts when traffic on {} stays too high", c.interface),
        Kind::Temperature(c) => format!("alerts when a sensor is over {} °C", c.max_celsius),
        Kind::Gpu(_) => "alerts when the graphics card is over its limits".into(),
        Kind::Ping(c) => format!("checks that {} answers to ping", c.host),
        Kind::Dns(c) => format!("checks that the name {} can be looked up", c.host),
        Kind::Database(c) => format!(
            "checks that the {} database on {} answers",
            format!("{:?}", c.engine).to_lowercase(),
            c.host
        ),
        Kind::Log(c) => format!(
            "alerts when {}{} logs more than {} lines matching {:?} within {}",
            c.file,
            c.service,
            c.max_matches,
            c.pattern,
            short(c.within)
        ),
        Kind::Login(c) => format!(
            "alerts on more than {} failed SSH sign-ins within {}",
            c.max_failures,
            short(c.within)
        ),
        Kind::File(c) => format!("alerts when {} changes", c.path),
    };
    let fixes: Vec<_> = common.remediation.iter().map(fix).collect();
    if fixes.is_empty() {
        return format!("{watched} (alert only)");
    }
    let tries = match common.max_attempts {
        0 => "as often as needed".into(),
        1 => "once".into(),
        n => format!("up to {n} times"),
    };
    format!("{watched}. To fix it: {}, {tries}", fixes.join(", then "))
}

/// Why the check can't work yet. Only a hint, since the thing may be set up later.
async fn missing(kind: &Kind) -> Option<String> {
    let no_file = |path: &str| {
        (cfg!(unix) && !path.is_empty() && !Path::new(path).exists())
            .then(|| format!("{path} does not exist on this server"))
    };
    let service = match kind {
        Kind::Systemd(c) => &c.service,
        Kind::Log(c) if !c.service.is_empty() => &c.service,
        Kind::Log(c) => return no_file(&c.file),
        Kind::Disk(c) => return no_file(&c.path),
        Kind::Inode(c) => return no_file(&c.path),
        Kind::File(c) => return no_file(&c.path),
        Kind::Smart(c) => return no_file(&c.device),
        _ => return None,
    };
    let args = ["show", "-p", "LoadState", "--value", "--", service];
    let out = exec::run("systemctl", &args, Duration::from_secs(5)).await;
    (out.ok() && out.text.trim() == "not-found")
        .then(|| format!("this server has no service named {service}"))
}

fn heartbeat_note(config: &Path, cfg: &Config, heartbeat: &crate::config::Heartbeat) -> String {
    let mut note = format!(
        "\nPut this line at the end of the job, so that it runs only when the job worked:\n  curl -fsS -m 10 {}/ping/{}",
        local_url(&cfg.web.listen),
        heartbeat.token
    );
    if !cfg.web.enabled {
        note += &format!(
            "\nJobs report to the dashboard, which is off. Turn it on with:\n  {}",
            command(config, "set settings web.enabled true")
        );
    }
    note
}

/// Where a program on this server reaches the dashboard.
pub(crate) fn local_url(listen: &str) -> String {
    match listen.parse::<std::net::SocketAddr>() {
        Ok(addr) if addr.ip().is_unspecified() => format!("http://127.0.0.1:{}", addr.port()),
        Ok(addr) => format!("http://{addr}"),
        Err(_) => "http://127.0.0.1:8080".into(),
    }
}

fn warn_if_shared(config: &Path) {
    if file::is_shared(config) {
        println!(
            "\nThe config file now holds a secret, but other users of this server can read it. Fix that with:\n  sudo chmod 600 {}",
            quote(&config.display().to_string())
        );
    }
}

// ---- remove ----

fn remove(config: &Path, words: &[&str]) -> Result<()> {
    let [name] = words else {
        bail!("name one check, such as: remove nginx. A name with spaces needs quotes");
    };
    let (notes, saved) = file::change(config, false, |root| remove_check(root, name))?;
    println!("Removed the check {name:?}.");
    notes.iter().for_each(|note| println!("{note}"));
    println!("{}", saved_note(config, &saved));
    Ok(())
}

fn is_list(key: &str) -> bool {
    key.to_lowercase().ends_with("_checks")
}

fn checks(root: &Map) -> impl Iterator<Item = &Map> {
    root.iter()
        .filter(|(key, _)| is_list(key))
        .filter_map(|(_, list)| list.as_array())
        .flatten()
        .filter_map(Value::as_object)
}

fn name_of(check: &Map) -> &str {
    file::get(check, "name")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn names(root: &Map) -> Vec<String> {
    checks(root)
        .map(|check| name_of(check).to_owned())
        .collect()
}

fn known(root: &Map, name: &str) -> Result<()> {
    let names = names(root);
    if names.iter().any(|n| n == name) {
        return Ok(());
    }
    if names.is_empty() {
        bail!("there are no checks yet. Add one with: autoops-sentinel add help");
    }
    bail!(
        "there is no check named {name:?}. The checks are: {}",
        names.join(", ")
    )
}

/// Removes the check and every mention of it. Returns what else changed.
fn remove_check(root: &mut Map, name: &str) -> Result<Vec<String>> {
    known(root, name)?;
    let dependents: Vec<_> = checks(root)
        .filter(|check| name_of(check) != name)
        .filter(|check| {
            file::get(check, "depends_on")
                .and_then(Value::as_array)
                .is_some_and(|others| others.iter().any(|other| other == name))
        })
        .map(name_of)
        .collect();
    ensure!(
        dependents.is_empty(),
        "other checks depend on {name:?}: {}. Remove them first, or change what they depend on, such as: set {} depends_on none",
        dependents.join(", "),
        quote(dependents[0])
    );
    for (_, list) in root.iter_mut().filter(|(key, _)| is_list(key)) {
        if let Some(list) = list.as_array_mut() {
            list.retain(|check| check.as_object().is_none_or(|c| name_of(c) != name));
        }
    }

    let mut notes = vec![];
    if let Some(windows) = file::get_mut(root, "maintenance").and_then(Value::as_array_mut) {
        windows.retain_mut(|window| {
            let Some(window) = window.as_object_mut() else {
                return true;
            };
            let Some(names) = file::get_mut(window, "checks").and_then(Value::as_array_mut) else {
                return true;
            };
            let before = names.len();
            names.retain(|n| n != name);
            // An empty list would mean every check.
            let keep = before == 0 || !names.is_empty();
            if !keep {
                let window = name_of(window);
                notes.push(format!(
                    "Also removed the maintenance window {window:?}, which was only for this check."
                ));
            }
            keep
        });
    }
    if let Some(shown) = status_page_checks(root) {
        shown.retain(|n| n != name);
    }
    Ok(notes)
}

fn status_page_checks(root: &mut Map) -> Option<&mut Vec<Value>> {
    let web = file::get_mut(root, "web")?.as_object_mut()?;
    let page = file::get_mut(web, "status_page")?.as_object_mut()?;
    file::get_mut(page, "checks")?.as_array_mut()
}

/// Changes a check's name everywhere it is mentioned.
fn rename(root: &mut Map, old: &str, new: &str) -> Result<()> {
    ensure!(!new.is_empty(), "the new name is empty");
    ensure!(
        old == new || !names(root).iter().any(|n| n == new),
        "there is already a check named {new:?}"
    );
    let swap = |list: &mut Vec<Value>| {
        for item in list.iter_mut().filter(|item| *item == old) {
            *item = new.into();
        }
    };
    for (_, list) in root.iter_mut().filter(|(key, _)| is_list(key)) {
        for check in list.as_array_mut().into_iter().flatten() {
            let Some(check) = check.as_object_mut() else {
                continue;
            };
            if name_of(check) == old {
                file::put(check, "name", new.into());
            }
            if let Some(others) = file::get_mut(check, "depends_on").and_then(Value::as_array_mut) {
                swap(others);
            }
        }
    }
    for window in file::get_mut(root, "maintenance")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object_mut)
    {
        if let Some(names) = file::get_mut(window, "checks").and_then(Value::as_array_mut) {
            swap(names);
        }
    }
    if let Some(shown) = status_page_checks(root) {
        swap(shown);
    }
    Ok(())
}

// ---- set ----

/// A check of this kind with every setting filled in, to learn the names and types of settings.
fn sample(list: &str) -> Result<Value> {
    let spec = match list {
        "disk_checks" | "inode_checks" => json!({"path": "/", "max_used_percent": 1.0}),
        "memory_checks" => json!({"min_available_mb": 1}),
        "load_checks" => json!({"max_load_1": 1.0}),
        "systemd_checks" => json!({"service": "x"}),
        "http_checks" => json!({"url": "http://x"}),
        "tcp_checks" => json!({"host": "x", "port": 1}),
        "tls_checks" | "ping_checks" | "dns_checks" => json!({"host": "x"}),
        "process_checks" => json!({"process": "x"}),
        "container_checks" => json!({"container": "x"}),
        "smart_checks" => json!({"device": "/dev/x"}),
        "heartbeat_checks" => json!({"token": "0123456789abcdef", "period": "1h"}),
        "command_checks" => json!({"command": "x"}),
        "cpu_checks" | "swap_checks" => json!({"max_used_percent": 1.0}),
        "network_checks" => json!({"interface": "x", "max_rx_mbps": 1.0}),
        "temperature_checks" | "gpu_checks" => json!({"max_celsius": 1.0}),
        "database_checks" => json!({"engine": "redis"}),
        "log_checks" => json!({"file": "x", "pattern": "x"}),
        "login_checks" => json!({"max_failures": 1}),
        "file_checks" => json!({"path": "x"}),
        _ => bail!("{list} is not a list of checks"),
    };
    let mut body = json!({"name": "x"});
    merge(&mut body, spec);
    shown(&Config::parse(&json!({ list: [body] }).to_string())?, "x")
}

fn merge(target: &mut Value, other: Value) {
    if let (Value::Object(target), Value::Object(other)) = (target, other) {
        target.extend(other);
    }
}

/// A check with its defaults filled in and without secrets.
fn shown(cfg: &Config, name: &str) -> Result<Value> {
    fn find<K: serde::Serialize>(list: &[Check<K>], name: &str) -> Option<Value> {
        let check = list.iter().find(|check| check.common.name == name)?;
        serde_json::to_value(check).ok()
    }
    macro_rules! any {
        ($($list:ident),*) => { None$(.or_else(|| find(&cfg.$list, name)))* };
    }
    any!(
        disk_checks,
        memory_checks,
        load_checks,
        systemd_checks,
        http_checks,
        tcp_checks,
        tls_checks,
        process_checks,
        container_checks,
        smart_checks,
        heartbeat_checks,
        command_checks,
        cpu_checks,
        swap_checks,
        inode_checks,
        network_checks,
        temperature_checks,
        gpu_checks,
        ping_checks,
        dns_checks,
        database_checks,
        log_checks,
        login_checks,
        file_checks
    )
    .with_context(|| format!("there is no check named {name:?}"))
}

/// The value in the type the setting has in `sample`. None means: back to the default.
fn typed(sample: &Value, key: &str, raw: &str) -> Result<Option<Value>> {
    let Some(old) = sample.get(key) else {
        if matches!(
            key,
            "token" | "bot_token" | "password" | "topic" | "routing_key"
        ) {
            bail!("{key} is a secret, so it can't be typed in a command");
        }
        let names: Vec<_> = sample
            .as_object()
            .into_iter()
            .flat_map(|map| map.keys())
            .map(String::as_str)
            .collect();
        bail!(
            "there is no setting named {key:?} here. The settings are: {}",
            names.join(", ")
        );
    };
    if raw == "default" {
        return Ok(None);
    }
    let not_a_number = || format!("{key} must be a number, not {raw:?}");
    Ok(Some(match old {
        Value::Bool(_) => match raw.to_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => json!(true),
            "false" | "no" | "off" | "0" => json!(false),
            _ => bail!("{key} must be true or false, not {raw:?}"),
        },
        // Settings that are optional numbers have no value in the sample.
        Value::Null if matches!(raw, "none" | "off") => return Ok(None),
        Value::Number(_) | Value::Null => {
            let digits = raw.trim_end_matches('%');
            let n: f64 = digits.parse().ok().with_context(not_a_number)?;
            ensure!(n.is_finite(), not_a_number());
            plain_number(n)
        }
        Value::String(old) if old.parse::<GoDuration>().is_ok() => json!(short(duration(raw)?)),
        Value::String(_) if key == "severity" || key == "allow" => json!(raw.to_lowercase()),
        Value::String(_) => json!(raw),
        Value::Array(_) => list(key, raw)?,
        Value::Object(_) => bail!("{key} is a group of settings: name one of them"),
    }))
}

fn list(key: &str, raw: &str) -> Result<Value> {
    if matches!(raw, "" | "none" | "off") {
        return Ok(json!([]));
    }
    let as_json = || {
        serde_json::from_str::<Value>(raw)
            .ok()
            .with_context(|| format!("the value of {key} looks like JSON but has a mistake in it"))
    };
    if raw.starts_with('[') {
        return as_json();
    }
    if raw.starts_with('{') {
        return Ok(json!([as_json()?]));
    }
    // A command may contain commas, so it is never split.
    if matches!(key, "remediation" | "escalation") {
        return Ok(json!([raw]));
    }
    let numbers = matches!(key, "expect_status" | "allowed_users");
    raw.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(|item| match item.parse::<i64>() {
            Ok(n) if numbers => Ok(json!(n)),
            _ if numbers => bail!("{key} must be numbers, not {item:?}"),
            _ => Ok(json!(item)),
        })
        .collect()
}

fn set(config: &Path, words: &[&str]) -> Result<()> {
    let words: Vec<&str> = words.iter().copied().filter(|w| *w != "--").collect();
    let (target, words) = words.split_first().context("see: set help")?;
    // Settings may be named the way flags are: fail-threshold.
    let key = words
        .first()
        .map(|key| key.trim_start_matches('-').replace('-', "_").to_lowercase());
    let value = words.get(1..).unwrap_or_default().join(" ");
    if *target == "settings" {
        return set_setting(config, key.as_deref(), &value);
    }
    let Some(key) = key else {
        return show_settings(&shown(&checked(config, target)?, target)?, "");
    };
    if words.len() < 2 {
        return show_settings(&shown(&checked(config, target)?, target)?, &key);
    }

    let (_, saved) = file::change(config, false, |root| set_check(root, target, &key, &value))?;
    if !saved.changed {
        println!("Nothing to change: {key} of {target:?} already has that value.");
        return Ok(());
    }
    if key == "name" {
        println!(
            "Renamed the check {target:?} to {value:?}. Its history up to now stays under the old name."
        );
    } else {
        let now = shown(&load(config)?, target)?;
        println!("Changed {target:?}: {key} is now {}.", plain(&now[&key]));
    }
    println!("{}", saved_note(config, &saved));
    Ok(())
}

/// Loads the config, listing the checks when `name` isn't one.
fn checked(config: &Path, name: &str) -> Result<Config> {
    let cfg = load(config)?;
    let names: Vec<_> = cfg.checks().into_iter().map(|(c, _)| c.name).collect();
    ensure!(
        names.iter().any(|n| n == name),
        "there is no check named {name:?}. The checks are: {}",
        names.join(", ")
    );
    Ok(cfg)
}

fn set_check(root: &mut Map, name: &str, key: &str, raw: &str) -> Result<()> {
    known(root, name)?;
    if key == "name" {
        return rename(root, name, raw);
    }
    for (list, checks) in root.iter_mut().filter(|(key, _)| is_list(key)) {
        let check = checks
            .as_array_mut()
            .into_iter()
            .flatten()
            .filter_map(Value::as_object_mut)
            .find(|check| name_of(check) == name);
        if let Some(check) = check {
            match typed(&sample(&list.to_lowercase())?, key, raw)? {
                Some(value) => file::put(check, key, value),
                None => _ = file::take(check, key),
            }
            return Ok(());
        }
    }
    bail!("there is no check named {name:?}")
}

fn plain(value: &Value) -> String {
    match value {
        Value::Null => "not set".into(),
        Value::String(text) if text.is_empty() => "empty".into(),
        Value::String(text) => text.clone(),
        Value::Array(items) if items.is_empty() => "none".into(),
        other => other.to_string(),
    }
}

fn show_settings(settings: &Value, key: &str) -> Result<()> {
    if key.is_empty() {
        for (key, value) in settings.as_object().into_iter().flatten() {
            println!("{key}: {}", plain(value));
        }
        return Ok(());
    }
    let value = key
        .split('.')
        .try_fold(settings, |value, part| value.get(part))
        .with_context(|| format!("there is no setting named {key:?}, or it is a secret"))?;
    println!("{key}: {}", plain(value));
    Ok(())
}

/// The settings of the agent without the lists of checks and without secrets.
fn agent_settings(cfg: &Config) -> Result<Value> {
    let mut all = serde_json::to_value(cfg)?;
    if let Some(all) = all.as_object_mut() {
        all.retain(|key, _| !is_list(key));
    }
    Ok(all)
}

fn settings_sample() -> Result<Value> {
    let hook = json!({"url": "x"});
    agent_settings(&Config::parse(
        &json!({
            "quiet_hours": {"start": "22:00", "end": "07:00"}, "summary": {"time": "08:00"},
            "watchdog": {"url": "http://x"}, "hub": {"url": "http://x", "token": "x"},
            "channels": {
                "slack": hook, "discord": hook, "telegram": {"bot_token": "x", "chat_id": "x"},
                "ntfy": {"topic": "x"}, "pagerduty": {"routing_key": "x"},
                "email": {"smtp_host": "x", "smtp_port": 1, "from": "x", "to": ["x"]},
            },
        })
        .to_string(),
    )?)
}

/// Sections that need several values at once, or a secret.
const SPECIAL: [&str; 5] = ["quiet_hours", "summary", "watchdog", "hub", "webhook_url"];

fn set_setting(config: &Path, key: Option<&str>, value: &str) -> Result<()> {
    let key = key.unwrap_or_default();
    let secret = matches!(key, "watchdog" | "webhook_url");
    if value.is_empty() && !secret {
        return show_settings(&agent_settings(&load(config)?)?, key);
    }
    let (_, saved) = if SPECIAL.contains(&key) {
        let value = special(key, value)?;
        file::change(config, true, |root| {
            put_special(root, key, value);
            Ok(())
        })?
    } else {
        file::change(config, true, |root| set_path(root, key, value))?
    };
    if !saved.changed {
        println!("Nothing to change: {key} already has that value.");
        return Ok(());
    }
    if secret || key == "hub" || SPECIAL.contains(&key) && matches!(value, "off" | "none") {
        println!("Saved {key}.");
    } else {
        println!("Changed {key} to {value}.");
    }
    println!("{}", saved_note(config, &saved));
    if key.starts_with("web.") || key == "state_dir" {
        println!(
            "If you don't see the change after a minute, restart the agent: sudo systemctl restart autoops-sentinel"
        );
    }
    if key == "web.listen" && !value.starts_with("127.") && !value.starts_with("[::1]") {
        println!(
            "\nCareful: other computers may now reach the dashboard, and it does not encrypt what you type. Use an SSH tunnel or an HTTPS reverse proxy instead."
        );
    }
    if secret || key == "hub" {
        warn_if_shared(config);
    }
    Ok(())
}

/// The value of a special section, asking for secrets. None turns it off.
fn special(key: &str, value: &str) -> Result<Option<Value>> {
    if matches!(value, "off" | "none" | "default") {
        return Ok(None);
    }
    let address = |raw: String| {
        ensure!(
            raw.starts_with("https://") || raw.starts_with("http://"),
            "a web address starts with https://"
        );
        Ok(raw)
    };
    Ok(Some(match key {
        "quiet_hours" => quiet_hours(value)?,
        "summary" => json!({"time": clock(value)?}),
        "hub" => {
            let url = address(value.into())?;
            println!(
                "On the hub, run this to get a token for this server: autoops-sentinel server add <name>"
            );
            json!({"url": url, "token": channel::secret("Token (it stays invisible while you paste it)")?})
        }
        _ => {
            ensure!(
                value.is_empty(),
                "the address is a secret, so don't type it in the command. Run: set settings {key}"
            );
            let url = address(channel::secret(
                "Address (it stays invisible while you paste it)",
            )?)?;
            if key == "watchdog" {
                json!({ "url": url })
            } else {
                json!(url)
            }
        }
    }))
}

fn put_special(root: &mut Map, key: &str, value: Option<Value>) {
    match value {
        None => _ = file::take(root, key),
        // Settings such as watchdog.interval stay.
        Some(Value::Object(new)) => match file::get_mut(root, key).and_then(Value::as_object_mut) {
            Some(old) => new.into_iter().for_each(|(k, v)| file::put(old, &k, v)),
            None => file::put(root, key, new.into()),
        },
        Some(value) => file::put(root, key, value),
    }
}

fn clock(raw: &str) -> Result<String> {
    let time = chrono::NaiveTime::parse_from_str(raw.trim(), "%H:%M")
        .ok()
        .with_context(|| format!("{raw:?} is not a time. Write it like 08:00 or 22:30"))?;
    Ok(time.format("%H:%M").to_string())
}

fn quiet_hours(raw: &str) -> Result<Value> {
    let (start, end) = raw
        .split_once('-')
        .context("write quiet hours like 22:00-07:00")?;
    Ok(json!({"start": clock(start)?, "end": clock(end)?}))
}

/// Sets something like "web.enabled".
fn set_path(root: &mut Map, key: &str, raw: &str) -> Result<()> {
    ensure!(
        !is_list(key),
        "checks are changed with: add, remove, and set <check>"
    );
    let parts: Vec<&str> = key.split('.').collect();
    let (last, sections) = parts.split_last().context("name a setting")?;
    let mut sample = &settings_sample()?;
    for section in sections {
        sample = match sample.get(section) {
            Some(inner) if inner.is_object() => inner,
            _ => bail!("there is no setting named {key:?}. See them all with: set settings"),
        };
    }
    let value = typed(sample, last, raw)?;

    // Half a section would not work, so these are set up as a whole first.
    let whole = match sections {
        ["channels", channel] => Some((format!("channel {channel}"), 2)),
        [name] if SPECIAL.contains(name) => Some((format!("set settings {name}"), 1)),
        _ => None,
    };
    if let Some((how, depth)) = whole {
        let mut at = Some(&*root);
        for section in &sections[..depth] {
            at = at
                .and_then(|map| file::get(map, section))
                .and_then(Value::as_object);
        }
        ensure!(
            at.is_some(),
            "{} is not set up yet. First run: {how} (see: set help)",
            sections.join(".")
        );
    }

    let mut target = root;
    for section in sections {
        target = file::section(target, section)?;
    }
    match value {
        Some(value) => file::put(target, last, value),
        None => _ = file::take(target, last),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(value: Value) -> Map {
        value.as_object().unwrap().clone()
    }

    fn valid(root: &Map) -> Config {
        Config::parse(&Value::Object(root.clone()).to_string()).unwrap()
    }

    fn planned(line: &str) -> Result<Map> {
        let words: Vec<&str> = line.split(' ').collect();
        plan(&words).map(|(new, _)| new.body)
    }

    #[test]
    fn every_kind_builds_a_valid_check() {
        for line in [
            "service nginx",
            "container web",
            "website https://example.com",
            "cert example.com",
            "port 127.0.0.1:5432",
            "database postgres",
            "database redis 10.0.0.5:6380",
            "ping example.com 200ms",
            "dns example.com 192.0.2.1 2001:db8::1",
            "disk",
            "disk /home 85%",
            "inode",
            "smart /dev/sda",
            "memory",
            "swap",
            "cpu 90",
            "load",
            "network eth0 800",
            "network eth0 --max-tx-mbps 100",
            "temperature",
            "gpu",
            "process cron 2",
            "process --cmdline worker.py",
            "heartbeat backup 24h",
            "command true",
            "log nginx error 5",
            "log /var/log/x.log error",
            "login",
            "file /etc/passwd",
        ] {
            assert!(planned(line).is_ok(), "{line}: {:?}", planned(line));
            let kind = kind(line.split(' ').next().unwrap()).unwrap();
            assert!(KINDS.iter().any(|(names, ..)| names[0] == kind));
        }
        for line in [
            "nope x",
            "service",
            "service a b",
            "website ftp://x",
            "port 127.0.0.1",
            "port 70000",
            "disk home",
            "disk / 150",
            "disk / lots",
            "network eth0",
            "process",
            "heartbeat backup",
            "heartbeat backup 5",
            "log nginx (",
            "service nginx --nope 1",
            "service nginx --name",
            "service nginx --severity urgent",
            "smart sda",
        ] {
            assert!(planned(line).is_err(), "{line}");
        }
    }

    #[test]
    fn samples_cover_every_kind() {
        for (names, ..) in KINDS {
            let args: &[&str] = match names[0] {
                "heartbeat" => &["x", "1h"],
                "log" => &["x", "x"],
                "file" | "disk" | "inode" => &["/x"],
                "smart" => &["/dev/x"],
                "port" => &["1"],
                "database" => &["redis"],
                "memory" | "swap" | "cpu" | "load" | "gpu" | "temperature" | "login" => &["1"],
                _ => &["x"],
            };
            let new = build(names[0], args).unwrap();
            let sample = sample(new.list).unwrap();
            for key in new.body.keys().filter(|key| *key != "token") {
                assert!(sample.get(key).is_some(), "{}: {key}", names[0]);
            }
        }
    }

    #[test]
    fn a_service_is_restarted_unless_alert_only() {
        let body = planned("service nginx.service").unwrap();
        assert_eq!(
            Value::Object(body),
            json!({"name": "nginx", "service": "nginx.service",
                "remediation": [{"action": "restart_service", "service": "nginx.service"}],
                "alert_on_remediate": true})
        );
        let body = planned("service nginx --alert-only --severity=Warning --fail-threshold 3");
        assert_eq!(
            Value::Object(body.unwrap()),
            json!({"name": "nginx", "service": "nginx", "severity": "warning", "fail_threshold": 3})
        );
    }

    #[test]
    fn heartbeat_tokens_are_long_and_differ() {
        let token = |body: Map| body["token"].as_str().unwrap().to_owned();
        let body = planned("heartbeat backup 1d").unwrap();
        assert_eq!(
            (&body["period"], &body["grace"]),
            (&json!("24h"), &json!("2h"))
        );
        let (a, b) = (token(body), token(planned("heartbeat backup 1d").unwrap()));
        assert!(a.len() == 32 && a != b);
    }

    #[test]
    fn inserts_with_unique_names_and_no_duplicates() {
        let mut root = object(json!({"Systemd_Checks": [{"Name": "nginx", "service": "x"}]}));
        let new = build("service", &["nginx"]).unwrap();
        assert_eq!(insert(&mut root, &new, false).unwrap(), "nginx-2");
        let error = insert(&mut root, &new, false).unwrap_err().to_string();
        assert!(
            error.contains("already watched by the check \"nginx-2\""),
            "{error}"
        );
        assert!(insert(&mut root, &new, true).is_err());
        let disk = build("disk", &[]).unwrap();
        assert_eq!(insert(&mut root, &disk, false).unwrap(), "disk-root");
        let cfg = valid(&root);
        assert_eq!((cfg.systemd_checks.len(), cfg.disk_checks.len()), (2, 1));
        assert!(root.contains_key("Systemd_Checks") && !root.contains_key("systemd_checks"));
    }

    #[test]
    fn same_targets() {
        let kind = |what: &str, arg: &str| build(what, &[arg]).unwrap().check().unwrap().1;
        for (what, a, b, same) in [
            ("service", "nginx", "nginx.service", true),
            ("service", "nginx", "apache2", false),
            ("port", "localhost:80", "127.0.0.1:80", true),
            ("port", "80", "81", false),
            (
                "website",
                "https://example.com",
                "https://example.com/",
                true,
            ),
            ("disk", "/home", "/home/", true),
            ("disk", "/", "/home", false),
        ] {
            assert_eq!(same_target(&kind(what, a), &kind(what, b)), same, "{a} {b}");
        }
        let default = kind("database", "postgres");
        let explicit = build("database", &["postgres", "localhost:5432"]).unwrap();
        assert!(same_target(&default, &explicit.check().unwrap().1));
    }

    fn connected() -> Map {
        object(json!({
            "load_checks": [{"name": "a", "max_load_1": 1}, {"name": "b", "max_load_1": 1, "Depends_On": ["a"]}],
            "maintenance": [
                {"name": "only b", "start": "01:00", "end": "02:00", "checks": ["b"]},
                {"name": "both", "start": "01:00", "end": "02:00", "checks": ["a", "b"]},
                {"name": "all", "start": "01:00", "end": "02:00"},
            ],
            "web": {"status_page": {"checks": ["a", "b"]}},
        }))
    }

    #[test]
    fn removes_a_check_and_its_mentions() {
        let mut root = connected();
        let error = remove_check(&mut root, "a").unwrap_err().to_string();
        assert!(error.contains("depend on \"a\": b."), "{error}");
        assert!(
            remove_check(&mut root, "zzz")
                .unwrap_err()
                .to_string()
                .contains("a, b")
        );
        assert_eq!(remove_check(&mut root, "b").unwrap().len(), 1);
        let cfg = valid(&root);
        assert_eq!(cfg.load_checks.len(), 1);
        let windows: Vec<_> = cfg.maintenance.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(windows, ["both", "all"]);
        assert_eq!(cfg.web.status_page.checks, ["a"]);
        assert!(remove_check(&mut root, "a").unwrap().len() == 1);
    }

    #[test]
    fn renames_everywhere() {
        let mut root = connected();
        assert!(set_check(&mut root, "a", "name", "b").is_err());
        set_check(&mut root, "a", "name", "new").unwrap();
        let cfg = valid(&root);
        assert_eq!(cfg.load_checks[1].common.depends_on, ["new"]);
        assert_eq!(cfg.maintenance[1].checks, ["new", "b"]);
        assert_eq!(cfg.web.status_page.checks, ["new", "b"]);
    }

    #[test]
    fn sets_check_values_in_the_right_type() {
        let mut root = object(json!({
            "http_checks": [{"name": "w", "url": "http://x"}],
            "ping_checks": [{"name": "p", "host": "x"}],
            "heartbeat_checks": [{"name": "h", "token": "0123456789abcdef", "period": "1h"}],
        }));
        for (check, key, raw) in [
            ("w", "expect_status", "200, 301"),
            ("w", "contains", "42"),
            ("w", "timeout", "5s"),
            ("w", "alert_on_remediate", "yes"),
            ("w", "remediation", "echo a, b"),
            ("w", "depends_on", "p,h"),
            ("p", "max_ms", "12.5"),
            ("p", "escalation", r#"{"steps": ["true"]}"#),
            ("h", "period", "1w"),
        ] {
            set_check(&mut root, check, key, raw).unwrap();
        }
        let cfg = valid(&root);
        let web = &cfg.http_checks[0];
        assert_eq!(
            (&web.spec.expect_status[..], &web.spec.contains[..]),
            (&[200, 301][..], "42")
        );
        assert_eq!(web.common.remediation.len(), 1);
        assert_eq!(web.common.depends_on, ["p", "h"]);
        assert_eq!(cfg.ping_checks[0].spec.max_ms, Some(12.5));
        assert_eq!(
            cfg.heartbeat_checks[0].spec.period,
            GoDuration::secs(7 * 86400)
        );

        set_check(&mut root, "p", "max_ms", "none").unwrap();
        set_check(&mut root, "w", "depends_on", "none").unwrap();
        set_check(&mut root, "w", "timeout", "default").unwrap();
        assert_eq!(valid(&root).ping_checks[0].spec.max_ms, None);
        for (check, key, raw) in [
            ("w", "nope", "1"),
            ("w", "fail_threshold", "many"),
            ("w", "alert_on_remediate", "maybe"),
            ("w", "timeout", "5"),
            ("h", "token", "new-token-0123456789"),
            ("x", "severity", "info"),
        ] {
            assert!(set_check(&mut root, check, key, raw).is_err(), "{key}");
        }
    }

    #[test]
    fn sets_agent_settings() {
        let mut root = Map::new();
        for (key, raw) in [
            ("interval", "1m"),
            ("web.enabled", "on"),
            ("web.status_page.title", "My server"),
            ("history_days", "60"),
        ] {
            set_path(&mut root, key, raw).unwrap();
        }
        put_special(
            &mut root,
            "quiet_hours",
            special("quiet_hours", "22:00-7:00").unwrap(),
        );
        put_special(&mut root, "summary", special("summary", "08:00").unwrap());
        set_path(&mut root, "quiet_hours.allow", "warning").unwrap();
        put_special(
            &mut root,
            "quiet_hours",
            special("quiet_hours", "23:00-06:00").unwrap(),
        );
        let cfg = valid(&root);
        assert!(cfg.web.enabled && cfg.web.status_page.title == "My server");
        assert_eq!(cfg.interval, GoDuration::secs(60));
        let quiet = cfg.quiet_hours.unwrap();
        assert_eq!(
            (quiet.start.as_str(), quiet.end.as_str()),
            ("23:00", "06:00")
        );
        assert_eq!(quiet.allow, crate::model::Severity::Warning);
        put_special(&mut root, "summary", special("summary", "off").unwrap());
        assert!(valid(&root).summary.is_none());

        for (key, raw) in [
            ("nope", "1"),
            ("web", "1"),
            ("web.nope", "1"),
            ("disk_checks", "[]"),
            ("hub.interval", "1m"),
            ("channels.telegram.buttons", "false"),
            ("channels.slack.url", "https://x"),
        ] {
            assert!(set_path(&mut root, key, raw).is_err(), "{key}");
        }
        assert!(special("webhook_url", "https://example.com/SECRET").is_err());
        assert!(special("summary", "8 o'clock").is_err());
    }

    #[test]
    fn reads_hosts_and_times() {
        let local = |port| ("127.0.0.1".to_owned(), port);
        assert_eq!(host_port("5432").unwrap(), local(Some(5432)));
        assert_eq!(host_port("[::1]:80").unwrap(), ("::1".into(), Some(80)));
        assert_eq!(host_port("::1").unwrap(), ("::1".into(), None));
        assert!(host_port("-x").is_err() && host_port("0").is_err() && host_port("a:b").is_err());
        for (secs, text) in [
            (86400, "24h"),
            (90, "1m30s"),
            (5400, "1h30m"),
            (600, "10m"),
            (30, "30s"),
        ] {
            assert_eq!(short(GoDuration::secs(secs)), text);
        }
        assert_eq!(clean_name("/var/log/My App.log"), "var-log-my-app.log");
        assert_eq!(clean_name(".."), "check");
        assert_eq!(local_url("0.0.0.0:9000"), "http://127.0.0.1:9000");
    }

    #[tokio::test]
    async fn commands_change_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for line in [
            "add website https://example.com",
            "add heartbeat backup 24h",
            "set example.com max_attempts 5",
            "set settings web.enabled true",
            "set example.com",
            "set settings",
            "add help",
            "channel help",
        ] {
            let words: Vec<&str> = line.split(' ').collect();
            run(&path, &words)
                .await
                .unwrap_or_else(|e| panic!("{line}: {e:#}"));
        }
        run(&path, &["remove", "backup"]).await.unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.http_checks[0].common.max_attempts, 5);
        assert!(cfg.web.enabled && cfg.heartbeat_checks.is_empty());
        assert!(run(&path, &["remove", "backup"]).await.is_err());
    }
}
