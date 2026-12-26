//! Several servers in one dashboard: servers report to a hub, which alerts when one goes silent.
//! Reports only go one way. The hub cannot approve or run anything on another server.
use crate::{
    alert::{Alerter, describe, http},
    cli,
    config::{Config, Hub},
    model::*,
    store::Store,
    web::{audit, hash, hex, random_hex, valid_name},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::StatusCode;
use rusqlite::params;
use serde_json::json;
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

/// Longest text in a report. The full one stays on the server itself.
const MAX_TEXT: usize = 1000;
const MAX_CHECKS: usize = 5000;
const MAX_APPROVALS: usize = 1000;
const MAX_INTERVAL: i64 = 86_400;

const POST_TIMEOUT: Duration = Duration::from_secs(10);
/// How often to look for a changed phase, and the least time between two reports.
const POLL: Duration = Duration::from_secs(1);
const MIN_GAP: Duration = Duration::from_secs(2);
/// Soon enough that a short outage of the hub does not look like a silent server.
const RETRY: Duration = Duration::from_secs(15);

const WATCH_EVERY: Duration = Duration::from_secs(10);
/// Silence shorter than this is never reported.
const MIN_GRACE: i64 = 120;

const HELP: &str = "\
Show several servers in this dashboard. Each one reports its checks here; this one,
the hub, can look at them but cannot change anything on them.

  server add <name>       allow a server to report, and print the settings it needs
  server remove <name>    forget a server; its token stops working
  server list             show the servers and when each last reported
";

/// `server add|remove|list` on the hub.
pub fn run(config: &Path, words: &[&str]) -> Result<()> {
    let open = || {
        let cfg =
            Config::load(config).with_context(|| format!("load config {}", config.display()))?;
        let store = Store::open(&cfg.state_dir)?;
        anyhow::Ok((cfg, store))
    };
    match words {
        [] | ["help"] => print!("{HELP}"),
        ["add", name] => {
            check_name(name)?;
            let (cfg, store) = open()?;
            let token = add(&store, name)?
                .with_context(|| format!("there already is a server {name:?}"))?;
            audit(
                &store,
                "cli",
                "",
                &format!("add server {name}"),
                String::new(),
            )?;
            print!("{}", instructions(&cfg, name, &token));
        }
        ["remove", name] => {
            let (_, store) = open()?;
            ensure!(remove(&store, name)?, "there is no server {name:?}");
            let action = format!("remove server {name}");
            audit(&store, "cli", "", &action, String::new())?;
            println!("removed {name}; also delete the \"hub\" settings on that server");
        }
        ["list"] => {
            let (_, store) = open()?;
            let now = now();
            let rows = list(&store)?
                .into_iter()
                .map(|server| {
                    let state = match server.last_seen {
                        0 => "never reported",
                        _ if online(&server, now) => "online",
                        _ => "silent",
                    };
                    let (host, version, checks) = match server.report {
                        Some(r) => (r.host, r.version, r.checks),
                        None => Default::default(),
                    };
                    let healthy = checks.iter().filter(|c| c.phase == Phase::Healthy).count();
                    [
                        server.name,
                        state.into(),
                        cli::when(server.last_seen),
                        format!("{healthy} of {}", checks.len()),
                        version,
                        host,
                    ]
                })
                .collect();
            let header = ["NAME", "STATE", "LAST SEEN", "HEALTHY", "VERSION", "HOST"];
            print!("{}", cli::table(header, rows));
        }
        _ => bail!("unknown server command or wrong arguments\n\n{HELP}"),
    }
    Ok(())
}

fn instructions(cfg: &Config, name: &str, token: &str) -> String {
    let address = cfg.web.listen.parse::<std::net::SocketAddr>().ok();
    // Any other address may not be how the other server reaches this one.
    let known = address.filter(|a| !a.ip().is_loopback() && !a.ip().is_unspecified());
    let url = known.map_or("https://hub.example.com".into(), |a| format!("http://{a}"));
    let settings = json!({ "hub": { "url": url, "token": token, "interval": "60s" } });
    let settings = serde_json::to_string_pretty(&settings).unwrap_or_default();
    // Without the outer braces it can be pasted between other settings.
    let settings: Vec<_> = settings
        .lines()
        .filter(|line| !matches!(*line, "{" | "}"))
        .collect();
    let mut text = format!(
        "Added {name}. On that server, put this in /etc/autoops-sentinel/config.json, next to the\nother settings. The agent there picks it up by itself:\n\n{}\n\n",
        settings.join("\n")
    );
    if known.is_none() {
        text += "Replace https://hub.example.com with the address of this dashboard.\n";
    }
    text += "The token is shown only this once.\n";
    if !(cfg.web.enabled && cfg.web.hub) {
        text += "\nThis server is not a hub yet: set \"enabled\" and \"hub\" to true under \"web\" in its config.\n";
    }
    text
}

pub(crate) fn check_name(name: &str) -> Result<()> {
    ensure!(
        valid_name(name, 64),
        "a name is 1 to 64 letters, digits, dots, dashes or underscores, and starts with a letter or digit"
    );
    Ok(())
}

pub(crate) fn host() -> String {
    #[cfg(unix)]
    let name = nix::unistd::gethostname()
        .ok()
        .and_then(|name| name.into_string().ok());
    #[cfg(not(unix))]
    let name = std::env::var("COMPUTERNAME").ok();
    name.unwrap_or_else(|| "unknown".into())
}

/// Returns the new server's token, of which only a hash is kept. `None` when the name is taken.
pub(crate) fn add(store: &Store, name: &str) -> Result<Option<String>> {
    let token = random_hex();
    let added = store.execute(
        "INSERT OR IGNORE INTO servers (name, token, added_at) VALUES (?1, ?2, ?3)",
        params![name, hex(&hash(&token)), now()],
    )?;
    Ok((added == 1).then_some(token))
}

pub(crate) fn remove(store: &Store, name: &str) -> Result<bool> {
    let removed = store.execute("DELETE FROM servers WHERE name = ?1", [name])? == 1;
    store.set_setting(&silent_key(name), None)?;
    Ok(removed)
}

pub(crate) fn list(store: &Store) -> Result<Vec<Server>> {
    store.rows(
        "SELECT name, added_at, last_seen, report FROM servers ORDER BY name",
        [],
        |r| {
            let report: Option<String> = r.get(3)?;
            Ok(Server {
                name: r.get(0)?,
                added_at: r.get(1)?,
                last_seen: r.get(2)?,
                // One saved by another version may not fit; the next report replaces it.
                report: report.and_then(|raw| serde_json::from_str(&raw).ok()),
            })
        },
    )
}

/// The server a token belongs to. The lookup is by hash, so its timing tells nothing about tokens.
pub(crate) fn server_name(store: &Store, token: &str) -> Result<Option<String>> {
    let found = store.rows(
        "SELECT name FROM servers WHERE token = ?1",
        [hex(&hash(token))],
        |r| r.get(0),
    )?;
    Ok(found.into_iter().next())
}

pub(crate) fn save_report(store: &Store, name: &str, report: Report) -> Result<()> {
    store.execute(
        "UPDATE servers SET last_seen = ?2, report = ?3 WHERE name = ?1",
        params![name, now(), serde_json::to_string(&trim(report))?],
    )?;
    Ok(())
}

/// Cuts long texts and lists, and drops control characters. Applied when sending, to keep reports
/// small, and again when receiving, because another server is not trusted.
fn trim(mut report: Report) -> Report {
    let clean = |text: &mut String| {
        *text = text
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
            .take(MAX_TEXT)
            .collect();
    };
    clean(&mut report.host);
    clean(&mut report.version);
    report.interval = report.interval.clamp(10, MAX_INTERVAL);
    report.checks.truncate(MAX_CHECKS);
    for check in &mut report.checks {
        clean(&mut check.name);
        clean(&mut check.kind);
        clean(&mut check.detail);
    }
    report.pending_approvals.truncate(MAX_APPROVALS);
    for approval in &mut report.pending_approvals {
        clean(&mut approval.check);
        clean(&mut approval.detail);
        approval.actions.truncate(100);
        approval.actions.iter_mut().for_each(clean);
        if let Some(by) = &mut approval.decided_by {
            clean(by);
        }
    }
    report
}

/// Seconds without a report before a server counts as silent.
fn grace(server: &Server) -> i64 {
    let interval = server.report.as_ref().map_or(60, |report| report.interval);
    interval
        .clamp(10, MAX_INTERVAL)
        .saturating_mul(3)
        .max(MIN_GRACE)
}

pub(crate) fn online(server: &Server, now: i64) -> bool {
    server.last_seen > 0 && now - server.last_seen < grace(server)
}

/// Sends reports to `cfg.hub` until dropped. Never returns; does nothing when no hub is set.
pub async fn send_reports(cfg: Arc<Config>, store: Store) {
    let Some(hub) = &cfg.hub else {
        return std::future::pending().await;
    };
    let interval = hub.interval.std().min(Duration::from_secs(86_400));
    if hub.url.starts_with("http://") {
        crate::warning!(
            "reports to the hub are not encrypted; use an https address unless the network between is private"
        );
    }
    let mut last: Option<(Instant, Duration)> = None;
    let mut reported = None;
    let mut failing = false;
    loop {
        let waited = last.map_or(Duration::MAX, |(at, _)| at.elapsed());
        let due = last.is_none_or(|(_, wait)| waited >= wait);
        if due || (!failing && waited >= MIN_GAP) {
            let result = match report(&cfg, &store, interval) {
                // Compared before sending, so a change during a slow request is sent after it.
                Ok(report) if due || reported.as_ref() != Some(&summary(&report)) => {
                    let sent = post(hub, &report).await;
                    if sent.is_ok() {
                        reported = Some(summary(&report));
                    }
                    Some(sent)
                }
                Ok(_) => None,
                Err(e) => Some(Err(e)),
            };
            if let Some(result) = result {
                match &result {
                    Err(e) if !failing => {
                        crate::error!("report to hub failed, will keep trying", "error" => format!("{e:#}"));
                    }
                    Ok(()) if failing => crate::info!("reporting to hub again"),
                    _ => {}
                }
                failing = result.is_err();
                let wait = if failing {
                    interval.min(RETRY)
                } else {
                    interval
                };
                last = Some((Instant::now(), wait));
            }
        }
        tokio::time::sleep(POLL).await;
    }
}

fn report(cfg: &Config, store: &Store, interval: Duration) -> Result<Report> {
    let mut saved = store.states()?;
    let checks = cfg
        .checks()
        .into_iter()
        .map(|(common, kind)| {
            let found = saved.iter().position(|state| state.name == common.name);
            let state = found.map(|i| saved.swap_remove(i)).unwrap_or_default();
            CheckState {
                name: common.name,
                kind: kind.name().into(),
                severity: common.severity,
                ..state
            }
        })
        .collect();
    Ok(trim(Report {
        host: host(),
        version: env!("CARGO_PKG_VERSION").into(),
        interval: interval.as_secs() as i64,
        checks,
        pending_approvals: store.pending_approvals()?,
    }))
}

type Summary = (Vec<(String, Phase)>, Vec<i64>);

/// What the hub should hear about at once.
fn summary(report: &Report) -> Summary {
    let phases = report.checks.iter().map(|c| (c.name.clone(), c.phase));
    let approvals = report.pending_approvals.iter().map(|a| a.id);
    (phases.collect(), approvals.collect())
}

async fn post(hub: &Hub, report: &Report) -> Result<()> {
    let url = format!("{}/api/hub/report", hub.url.trim_end_matches('/'));
    let response = http()?
        .post(url)
        .bearer_auth(hub.token.trim())
        .timeout(POST_TIMEOUT)
        .json(report)
        .send()
        .await
        .map_err(|e| anyhow!(describe(&e.without_url())))?;
    match response.status() {
        status if status.is_success() => Ok(()),
        StatusCode::UNAUTHORIZED => bail!("the hub does not know this token"),
        StatusCode::NOT_FOUND => bail!("the hub answered 404; is web.hub on there?"),
        status => bail!("the hub answered {status}"),
    }
}

/// Set while a server is silent and an alert about it went out.
fn silent_key(name: &str) -> String {
    format!("server_silent:{name}")
}

/// On a hub, alerts when a server goes silent. Never returns; does nothing when `web.hub` is off.
pub async fn watch_servers(cfg: Arc<Config>, store: Store, alerter: Alerter) {
    if !(cfg.web.enabled && cfg.web.hub) {
        return std::future::pending().await;
    }
    let mut listening_since = now();
    let mut last = listening_since;
    let mut failing = false;
    loop {
        let now = now();
        // The machine slept or its clock was set: nothing could be heard in between.
        if !(0..=60).contains(&(now - last)) {
            listening_since = now;
        }
        last = now;
        let result = look(&store, &alerter, listening_since, now);
        if let Err(e) = &result
            && !failing
        {
            crate::error!("watching servers failed", "error" => format!("{e:#}"));
        }
        failing = result.is_err();
        tokio::time::sleep(WATCH_EVERY).await;
    }
}

fn look(store: &Store, alerter: &Alerter, listening_since: i64, now: i64) -> Result<()> {
    for server in list(store)? {
        let key = silent_key(&server.name);
        let alerted = store.setting(&key)?.is_some();
        let Some(change) = change(&server, alerted, listening_since, now) else {
            continue;
        };
        // Not just the name: a check may have the same one.
        let subject = format!("server {}", server.name);
        let sent = match change {
            Change::Silent => alerter.send(
                &subject,
                Severity::Critical,
                "server_silent",
                &format!("no report for {} minutes", (now - server.last_seen) / 60),
                "The server may be down or cut off from the network, or autoops-sentinel stopped there.",
            ),
            Change::Back => alerter.send(
                &subject,
                Severity::Info,
                "recovered",
                "reporting again",
                "The server is reporting to this hub again.",
            ),
        };
        // An error comes after the alert was queued, or from a store that cannot save this either.
        let sent = sent.unwrap_or_else(|e| {
            crate::error!("alert about a server", "server" => server.name, "error" => format!("{e:#}"));
            true
        });
        // Held back by the cooldown: if it is still silent afterwards, the alert goes out then.
        if sent {
            let silent = matches!(change, Change::Silent);
            store.set_setting(&key, silent.then_some("1"))?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    Silent,
    Back,
}

/// Silence only counts from when this hub began listening.
fn change(server: &Server, alerted: bool, listening_since: i64, now: i64) -> Option<Change> {
    if alerted {
        return online(server, now).then_some(Change::Back);
    }
    let heard = server.last_seen.max(listening_since);
    (server.last_seen > 0 && now - heard >= grace(server)).then_some(Change::Silent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(interval: i64) -> Report {
        Report {
            host: "h".into(),
            version: "1".into(),
            interval,
            checks: vec![],
            pending_approvals: vec![],
        }
    }

    fn server(last_seen: i64, interval: i64) -> Server {
        Server {
            name: "s".into(),
            added_at: 0,
            last_seen,
            report: (last_seen > 0).then(|| sample(interval)),
        }
    }

    #[test]
    fn silence_starts_after_three_intervals() {
        assert_eq!(change(&server(1000, 60), false, 0, 1179), None);
        assert_eq!(
            change(&server(1000, 60), false, 0, 1180),
            Some(Change::Silent)
        );
        // At least two minutes, and an odd interval does no harm.
        assert_eq!(change(&server(1000, 10), false, 0, 1119), None);
        assert_eq!(
            change(&server(1000, 10), false, 0, 1120),
            Some(Change::Silent)
        );
        assert_eq!(change(&server(1000, -5), false, 0, 1119), None);
        assert_eq!(change(&server(1000, i64::MAX), false, 0, 90_000), None);
        // Never reported yet.
        assert_eq!(change(&server(0, 60), false, 0, 9999), None);
    }

    #[test]
    fn a_hub_that_was_down_waits_before_blaming_others() {
        let old = server(1000, 60);
        assert_eq!(change(&old, false, 5000, 5179), None);
        assert_eq!(change(&old, false, 5000, 5180), Some(Change::Silent));
        // An alerted server is back only after a new report, not because the hub restarted.
        assert_eq!(change(&old, true, 5000, 5001), None);
        assert_eq!(change(&server(5000, 60), true, 0, 5001), Some(Change::Back));
    }

    #[test]
    fn one_alert_per_incident() {
        let store = Store::in_memory().unwrap();
        let alerter = Alerter::new(Arc::default(), store.clone());
        let statuses = || -> Vec<String> {
            let alerts = store.alerts(None, 10).unwrap();
            alerts.into_iter().map(|a| a.event.status).collect()
        };
        assert!(add(&store, "s").unwrap().is_some() && add(&store, "s").unwrap().is_none());
        save_report(&store, "s", sample(60)).unwrap();
        let now = now();
        look(&store, &alerter, now, now).unwrap();
        assert!(statuses().is_empty());
        look(&store, &alerter, now, now + 200).unwrap();
        look(&store, &alerter, now, now + 300).unwrap();
        look(&store, &alerter, now + 300, now + 300).unwrap();
        assert_eq!(statuses(), ["server_silent"]);
        look(&store, &alerter, now, now).unwrap();
        look(&store, &alerter, now, now).unwrap();
        assert_eq!(statuses(), ["recovered", "server_silent"]);

        // A server added again under an old name starts clean.
        store.set_setting(&silent_key("s"), Some("1")).unwrap();
        assert!(remove(&store, "s").unwrap() && !remove(&store, "s").unwrap());
        assert_eq!(store.setting(&silent_key("s")).unwrap(), None);
    }

    #[test]
    fn reports_are_trimmed() {
        let mut report = sample(0);
        report.host = "a\u{1b}[31mb".into();
        report.checks = vec![
            CheckState {
                detail: "é".repeat(2000),
                ..Default::default()
            };
            MAX_CHECKS + 1
        ];
        let report = trim(report);
        assert_eq!((&report.host[..], report.interval), ("a[31mb", 10));
        assert_eq!(report.checks.len(), MAX_CHECKS);
        assert_eq!(report.checks[0].detail.chars().count(), MAX_TEXT);
    }

    #[test]
    fn prints_the_settings_to_copy() {
        let mut cfg = Config::default();
        let text = instructions(&cfg, "web", "TOKEN");
        assert!(text.contains("\"token\": \"TOKEN\"") && text.contains("Replace"));
        assert!(text.contains("not a hub yet"));
        let start = text.find("  \"hub\"").unwrap();
        let end = text[start..].find("\n\n").unwrap();
        let config = format!("{{{}}}", &text[start..start + end]);
        assert_eq!(Config::parse(&config).unwrap().hub.unwrap().token, "TOKEN");

        cfg.web.enabled = true;
        cfg.web.hub = true;
        cfg.web.listen = "10.0.0.5:8080".into();
        let text = instructions(&cfg, "web", "TOKEN");
        assert!(text.contains("http://10.0.0.5:8080") && !text.contains("Replace"));
        assert!(!text.contains("not a hub yet"));
    }
}
