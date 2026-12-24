//! Command line: the Go version's flags plus subcommands.
use crate::{
    alert::Alerter,
    config::Config,
    duration::GoDuration,
    engine::Engine,
    error, info,
    model::{AuditEntry, CheckState, FixResult, Request, now},
    store::Store,
    warning, web,
};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

const USAGE: &str = "\
Usage: autoops-sentinel [flags] [command]

Without a command it runs as the monitoring agent.

Commands:
  check-config                  validate the config file
  status                        show every check
  history <check>               show the last 24 hours of a check
  audit                         show recent fixes and operator actions
  approvals                     show recent approval requests
  approve <id>                  allow a fix to run once
  deny <id>                     refuse a fix
  pause <duration> [check...]   pause fixes and alerts, for all checks or those named
  resume                        end every active pause
  run <check>                   run a check now
  reset <check>                 forget failed attempts so fixing starts again
  test-alerts                   send a test alert to every channel
  token                         show the dashboard login token

Flags:
  -config string   path to config file (default \"/etc/autoops-sentinel/config.json\")
  -once            run one evaluation cycle and exit
  -dry-run         log remediation commands without executing them
  -json            print status, history, audit and approvals as JSON
  -version         print version and exit
";

#[derive(Debug, PartialEq)]
struct Args {
    config: PathBuf,
    once: bool,
    dry_run: bool,
    version: bool,
    json: bool,
    help: bool,
    command: Vec<String>,
}

pub async fn main() -> ExitCode {
    let args = match parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            eprint!("{message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if args.help {
        eprint!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if args.version {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if args.command.is_empty() {
        return agent(&args).await;
    }
    let command: Vec<&str> = args.command.iter().map(String::as_str).collect();
    let Some(command) = Command::parse(&command) else {
        eprint!(
            "unknown command or wrong arguments: {}\n{USAGE}",
            args.command.join(" ")
        );
        return ExitCode::from(2);
    };
    match command.execute(&args.config, args.json).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Go's flag syntax, except that flags may also follow the command.
fn parse(mut raw: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut args = Args {
        config: "/etc/autoops-sentinel/config.json".into(),
        once: false,
        dry_run: false,
        version: false,
        json: false,
        help: false,
        command: vec![],
    };
    while let Some(arg) = raw.next() {
        if arg == "--" {
            args.command.extend(raw);
            break;
        }
        let Some(flag) = arg.strip_prefix('-').filter(|f| !f.is_empty()) else {
            args.command.push(arg);
            continue;
        };
        let flag = flag.strip_prefix('-').unwrap_or(flag);
        let (name, value) = match flag.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (flag, None),
        };
        let target = match name {
            "config" => {
                args.config = match value {
                    Some(value) => value.into(),
                    None => raw.next().ok_or("flag needs an argument: -config")?.into(),
                };
                continue;
            }
            "once" => &mut args.once,
            "dry-run" => &mut args.dry_run,
            "version" => &mut args.version,
            "json" => &mut args.json,
            "h" | "help" => &mut args.help,
            _ => return Err(format!("flag provided but not defined: -{name}")),
        };
        *target = match value {
            None | Some("1" | "t" | "T" | "true" | "TRUE" | "True") => true,
            Some("0" | "f" | "F" | "false" | "FALSE" | "False") => false,
            Some(value) => {
                return Err(format!(
                    "invalid boolean value {value:?} for -{name}: parse error"
                ));
            }
        };
    }
    Ok(args)
}

async fn agent(args: &Args) -> ExitCode {
    let cfg = match Config::load(&args.config) {
        Ok(cfg) => Arc::new(cfg),
        Err(e) => {
            error!("load config", "path" => args.config.display(), "error" => format!("{e:#}"));
            return ExitCode::FAILURE;
        }
    };
    let store = Store::open(&cfg.state_dir).or_else(|e| {
        warning!("open state database, using memory only", "path" => cfg.state_dir.display(), "error" => format!("{e:#}"));
        Store::in_memory()
    });
    let store = match store {
        Ok(store) => store,
        Err(e) => {
            error!("open state database", "error" => format!("{e:#}"));
            return ExitCode::FAILURE;
        }
    };
    let alerter = Alerter::new(cfg.clone(), store.clone());
    let engine = Engine {
        cfg,
        store,
        alerter,
        dry_run: args.dry_run,
    };
    if args.once {
        once(engine).await
    } else {
        daemon(engine).await
    }
}

async fn once(engine: Engine) -> ExitCode {
    let result = tokio::select! {
        result = engine.run_once() => result,
        () = shutdown() => Err(anyhow::anyhow!("interrupted")),
    };
    engine.alerter.flush(Duration::from_secs(15)).await;
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("run once", "error" => format!("{e:#}"));
            ExitCode::FAILURE
        }
    }
}

async fn daemon(engine: Engine) -> ExitCode {
    let Engine {
        cfg,
        store,
        alerter,
        dry_run,
    } = engine.clone();
    if cfg.web.enabled {
        let app = web::App {
            cfg,
            store,
            alerter: alerter.clone(),
            dry_run,
        };
        // Its own task, so that nothing in the dashboard can stop healing.
        tokio::spawn(async move {
            if let Err(e) = web::serve(app).await {
                error!("web dashboard stopped", "error" => format!("{e:#}"));
            }
        });
    }
    let stopped = tokio::select! {
        result = engine.run() => result.err().map_or_else(String::new, |e| format!("{e:#}")),
        () = alerter.run() => "alert delivery ended".into(),
        () = shutdown() => {
            info!("autoops sentinel stopped");
            return ExitCode::SUCCESS;
        }
    };
    error!("agent stopped", "error" => stopped);
    ExitCode::FAILURE
}

/// Resolves on SIGINT or SIGTERM.
async fn shutdown() {
    let interrupt = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut signal) => _ = signal.recv().await,
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
}

enum Command<'a> {
    CheckConfig,
    Status,
    History(&'a str),
    Audit,
    Approvals,
    Decide(i64, bool),
    Pause(GoDuration, &'a [&'a str]),
    Resume,
    Run(&'a str),
    Reset(&'a str),
    TestAlerts,
    Token,
}

impl<'a> Command<'a> {
    fn parse(words: &'a [&'a str]) -> Option<Self> {
        Some(match words {
            ["check-config"] => Self::CheckConfig,
            ["status"] => Self::Status,
            ["history", check] => Self::History(check),
            ["audit"] => Self::Audit,
            ["approvals"] => Self::Approvals,
            ["approve", id] => Self::Decide(id.parse().ok()?, true),
            ["deny", id] => Self::Decide(id.parse().ok()?, false),
            ["pause", duration, checks @ ..] => Self::Pause(duration.parse().ok()?, checks),
            ["resume"] => Self::Resume,
            ["run", check] => Self::Run(check),
            ["reset", check] => Self::Reset(check),
            ["test-alerts"] => Self::TestAlerts,
            ["token"] => Self::Token,
            _ => return None,
        })
    }

    async fn execute(self, config: &Path, json: bool) -> Result<()> {
        let cfg =
            Config::load(config).with_context(|| format!("load config {}", config.display()))?;
        let names: Vec<String> = cfg
            .checks()
            .into_iter()
            .map(|(common, _)| common.name)
            .collect();
        match self {
            Self::CheckConfig => {
                println!("{} is valid: {} checks", config.display(), names.len());
                return Ok(());
            }
            Self::Token => {
                let (token, path) = web::token(&cfg)?;
                println!("{}\n{token}", path.display());
                return Ok(());
            }
            _ => {}
        }
        let known = |check: &str| {
            ensure!(
                names.iter().any(|name| name == check),
                "unknown check {check:?}"
            );
            Ok(())
        };
        let store = Store::open(&cfg.state_dir)
            .with_context(|| format!("open state in {}", cfg.state_dir.display()))?;

        match self {
            Self::CheckConfig | Self::Token => {}
            Self::Status => {
                let saved = store.states()?;
                let states: Vec<_> = cfg
                    .checks()
                    .into_iter()
                    .map(|(common, kind)| {
                        saved
                            .iter()
                            .find(|s| s.name == common.name)
                            .cloned()
                            .unwrap_or_else(|| CheckState {
                                name: common.name,
                                kind: kind.name().into(),
                                severity: common.severity,
                                ..Default::default()
                            })
                    })
                    .collect();
                show(
                    json,
                    &states,
                    ["CHECK", "KIND", "PHASE", "SINCE", "LAST RUN", "DETAIL"],
                    |s| {
                        [
                            s.name.clone(),
                            s.kind.clone(),
                            text(&s.phase),
                            when(s.since),
                            when(s.last_run),
                            s.detail.clone(),
                        ]
                    },
                )?;
            }
            Self::History(check) => {
                known(check)?;
                show(
                    json,
                    &store.samples(check, now() - 24 * 3600, 200)?,
                    ["TIME", "HEALTHY", "VALUE", "DETAIL"],
                    |s| {
                        let metric = s.metric.map_or("-".into(), |m| format!("{m:.1}"));
                        [
                            when(s.time),
                            if s.healthy { "yes" } else { "no" }.into(),
                            metric,
                            s.detail.clone(),
                        ]
                    },
                )?;
            }
            Self::Audit => {
                show(
                    json,
                    &store.audit(None, None, 50)?,
                    ["TIME", "CHECK", "RESULT", "BY", "ACTION", "OUTPUT"],
                    |e| {
                        [
                            when(e.time),
                            e.check.clone(),
                            text(&e.result),
                            e.actor.clone(),
                            e.action.clone(),
                            e.output.clone(),
                        ]
                    },
                )?;
            }
            Self::Approvals => {
                show(
                    json,
                    &store.approvals(50)?,
                    ["ID", "CHECK", "STATUS", "REQUESTED", "EXPIRES", "ACTIONS"],
                    |a| {
                        let id = a.id.to_string();
                        [
                            id,
                            a.check.clone(),
                            text(&a.status),
                            when(a.requested_at),
                            when(a.expires_at),
                            a.actions.join("; "),
                        ]
                    },
                )?;
            }
            Self::Decide(id, approve) => {
                let Some(approval) = store.decide_approval(id, approve, "cli")? else {
                    bail!("approval {id} does not exist, was already decided, or has expired");
                };
                let verb = if approve { "approved" } else { "denied" };
                println!(
                    "{verb} for {}: {}",
                    approval.check,
                    approval.actions.join("; ")
                );
            }
            Self::Pause(duration, checks) => {
                ensure!(duration.as_secs() > 0, "the duration must be at least 1s");
                checks.iter().try_for_each(|check| known(check))?;
                let checks: Vec<String> = checks.iter().map(|c| c.to_string()).collect();
                let until = now().saturating_add(duration.as_secs());
                store.add_maintenance(
                    "paused from the command line",
                    &checks,
                    now(),
                    until,
                    "cli",
                )?;
                record_window(&store, &checks, &format!("pause {duration}"))?;
                let what = if checks.is_empty() {
                    "all checks".into()
                } else {
                    checks.join(", ")
                };
                println!("paused {what} until {}", when(until));
            }
            Self::Resume => {
                let mut ended = 0;
                for window in store.maintenance()?.iter().filter(|w| w.starts_at <= now()) {
                    if store.end_maintenance(window.id)? {
                        ended += 1;
                        record_window(&store, &window.checks, "resume")?;
                    }
                }
                println!("ended {ended} active pauses");
            }
            Self::Run(check) => {
                known(check)?;
                store.add_request(&Request::RunNow(check.into()))?;
                record(&store, check, "run")?;
                println!("queued; the running agent picks it up within a second");
            }
            Self::Reset(check) => {
                known(check)?;
                store.add_request(&Request::Reset(check.into()))?;
                record(&store, check, "reset")?;
                println!("queued; the running agent picks it up within a second");
            }
            Self::TestAlerts => {
                let results = Alerter::new(Arc::new(cfg), store).test().await;
                ensure!(!results.is_empty(), "no alert channels are configured");
                for (channel, error) in &results {
                    println!("{channel}: {}", error.as_deref().unwrap_or("sent"));
                }
                ensure!(
                    results.iter().all(|(_, error)| error.is_none()),
                    "some channels failed"
                );
            }
        }
        Ok(())
    }
}

/// One entry per check, or one with no check when the window covers all.
fn record_window(store: &Store, checks: &[String], action: &str) -> Result<()> {
    if checks.is_empty() {
        return record(store, "", action);
    }
    checks
        .iter()
        .try_for_each(|check| record(store, check, action))
}

/// Audits an operator action.
fn record(store: &Store, check: &str, action: &str) -> Result<()> {
    store.add_audit(&AuditEntry {
        id: 0,
        time: now(),
        check: check.into(),
        action: action.into(),
        level: 0,
        attempt: 0,
        result: FixResult::Succeeded,
        output: String::new(),
        duration_ms: 0,
        actor: "cli".into(),
    })?;
    Ok(())
}

fn show<T: Serialize, const N: usize>(
    json: bool,
    items: &[T],
    header: [&str; N],
    row: impl Fn(&T) -> [String; N],
) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(items)?);
    } else {
        print!("{}", table(header, items.iter().map(row).collect()));
    }
    Ok(())
}

/// Every column but the last is padded; cells are cut to one short line.
fn table<const N: usize>(header: [&str; N], rows: Vec<[String; N]>) -> String {
    const MAX: usize = 80;
    let clean = |cell: String| {
        // Command output may hold terminal escape sequences.
        let line: String = cell
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        if line.chars().count() > MAX {
            line.chars().take(MAX - 3).chain("...".chars()).collect()
        } else {
            line
        }
    };
    let rows: Vec<[String; N]> = std::iter::once(header.map(str::to_owned))
        .chain(rows.into_iter().map(|row| row.map(clean)))
        .collect();
    let widths: [usize; N] = std::array::from_fn(|i| {
        rows.iter()
            .map(|row| row[i].chars().count())
            .max()
            .unwrap_or(0)
    });
    let mut out = String::new();
    for row in &rows {
        let line: String = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:<width$}  "))
            .collect();
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// The JSON name of an enum value.
fn text(value: &impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn when(time: i64) -> String {
    match chrono::DateTime::from_timestamp(time, 0) {
        Some(utc) if time > 0 => utc
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
        _ => "-".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Result<Args, String> {
        parse(line.split_whitespace().map(str::to_owned))
    }

    #[test]
    fn parses_go_flags() {
        let parsed = args("-config a.json --once -dry-run=false").unwrap();
        assert_eq!(parsed.config, PathBuf::from("a.json"));
        assert!(parsed.once && !parsed.dry_run && parsed.command.is_empty());
        assert_eq!(args("--config=b").unwrap().config, PathBuf::from("b"));
        assert!(args("-h").unwrap().help);
        for bad in ["-nope", "-config", "-once=maybe", "---once", "-=x"] {
            assert!(args(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn flags_go_before_or_after_the_command() {
        assert_eq!(
            args("-json -config c history root").unwrap(),
            args("history root --config c --json").unwrap()
        );
        assert_eq!(args("run -- -odd").unwrap().command, ["run", "-odd"]);
    }

    #[test]
    fn parses_commands() {
        assert!(matches!(
            Command::parse(&["approve", "3"]),
            Some(Command::Decide(3, true))
        ));
        assert!(
            matches!(Command::parse(&["pause", "1h", "a"]), Some(Command::Pause(d, ["a"])) if d == GoDuration::secs(3600))
        );
        for bad in [
            &["approve"][..],
            &["approve", "x"],
            &["pause"],
            &["pause", "5"],
            &["status", "x"],
            &["nope"],
        ] {
            assert!(Command::parse(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn aligns_tables() {
        let rows = vec![
            ["a".into(), "x\ny".into()],
            ["long".into(), "\u{1b}[31mz".into()],
        ];
        assert_eq!(table(["N", "D"], rows), "N     D\na     x\nlong  [31mz\n");
    }
}
