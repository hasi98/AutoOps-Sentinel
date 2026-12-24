//! Config file. Every config written for the Go version stays valid: new keys are optional.
use crate::{duration::GoDuration, model::Severity};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub interval: GoDuration,
    pub command_timeout: GoDuration,
    pub alert_cooldown: GoDuration,
    pub log_file: String,
    #[serde(skip_serializing)]
    pub webhook_url: String,
    /// Database and generated web token live here.
    pub state_dir: PathBuf,
    pub history_days: u32,
    /// How long an approval request stays valid.
    pub approval_ttl: GoDuration,

    pub disk_checks: Vec<Check<Disk>>,
    pub memory_checks: Vec<Check<Memory>>,
    pub load_checks: Vec<Check<Load>>,
    pub systemd_checks: Vec<Check<Systemd>>,
    pub http_checks: Vec<Check<Http>>,
    pub tcp_checks: Vec<Check<Tcp>>,
    pub tls_checks: Vec<Check<Tls>>,
    pub process_checks: Vec<Check<Process>>,
    pub container_checks: Vec<Check<Container>>,
    pub smart_checks: Vec<Check<Smart>>,
    pub heartbeat_checks: Vec<Check<Heartbeat>>,
    pub command_checks: Vec<Check<Command>>,

    pub maintenance: Vec<Window>,
    pub channels: Channels,
    pub web: Web,
    pub ai: Ai,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            interval: GoDuration::secs(30),
            command_timeout: GoDuration::secs(30),
            alert_cooldown: GoDuration::secs(600),
            log_file: String::new(),
            webhook_url: String::new(),
            state_dir: "/var/lib/autoops-sentinel".into(),
            history_days: 30,
            approval_ttl: GoDuration::secs(3600),
            disk_checks: vec![],
            memory_checks: vec![],
            load_checks: vec![],
            systemd_checks: vec![],
            http_checks: vec![],
            tcp_checks: vec![],
            tls_checks: vec![],
            process_checks: vec![],
            container_checks: vec![],
            smart_checks: vec![],
            heartbeat_checks: vec![],
            command_checks: vec![],
            maintenance: vec![],
            channels: Channels::default(),
            web: Web::default(),
            ai: Ai::default(),
        }
    }
}

/// Settings every check has, plus the settings of its kind.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Check<K> {
    #[serde(flatten)]
    pub common: Common,
    #[serde(flatten)]
    pub spec: K,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Common {
    pub name: String,
    pub severity: Severity,
    /// Failures in a row before anything happens.
    pub fail_threshold: u32,
    /// First fix level: every step runs, in order, on each attempt.
    pub remediation: Vec<Step>,
    /// Attempts at the first level. 0 means no limit.
    pub max_attempts: u32,
    /// Wait after a failed attempt; doubles each time, up to one hour.
    pub backoff: GoDuration,
    /// Ask a human before the first level runs.
    pub approval: bool,
    /// Further levels, tried in order when the one before is used up.
    pub escalation: Vec<Level>,
    pub alert_on_remediate: bool,
}

impl Default for Common {
    fn default() -> Self {
        Self {
            name: String::new(),
            severity: Severity::Critical,
            fail_threshold: 1,
            remediation: vec![],
            max_attempts: 3,
            backoff: GoDuration::secs(30),
            approval: false,
            escalation: vec![],
            alert_on_remediate: false,
        }
    }
}

impl Common {
    /// All fix levels in order. Empty when the check only alerts.
    pub fn levels(&self) -> Vec<Level> {
        let first = (!self.remediation.is_empty()).then(|| Level {
            steps: self.remediation.clone(),
            attempts: self.max_attempts,
            approval: self.approval,
        });
        first
            .into_iter()
            .chain(self.escalation.iter().cloned())
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Level {
    pub steps: Vec<Step>,
    #[serde(default = "one")]
    pub attempts: u32,
    #[serde(default)]
    pub approval: bool,
}

/// A shell command, or a built-in fix such as `{"action": "restart_service", "service": "nginx"}`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Step {
    Shell(String),
    Builtin(Builtin),
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Builtin {
    /// Vacuum the journal and clean the package cache. Never deletes user files.
    DiskCleanup {
        #[serde(default = "seven")]
        journal_days: u32,
    },
    RestartService {
        service: String,
    },
    RestartContainer {
        container: String,
    },
    /// Force logrotate; with no config path, the system one.
    RotateLogs {
        #[serde(default = "logrotate_conf")]
        config: String,
    },
}

fn one() -> u32 {
    1
}
fn seven() -> u32 {
    7
}
fn logrotate_conf() -> String {
    "/etc/logrotate.conf".into()
}
fn ten_seconds() -> GoDuration {
    GoDuration::secs(10)
}
fn fourteen() -> i64 {
    14
}
fn https_port() -> u16 {
    443
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Disk {
    pub path: String,
    pub max_used_percent: f64,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Memory {
    pub min_available_mb: u64,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Load {
    pub max_load_1: f64,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Systemd {
    pub service: String,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Http {
    pub url: String,
    /// Accepted status codes. Empty means any 2xx or 3xx.
    #[serde(default)]
    pub expect_status: Vec<u16>,
    #[serde(default)]
    pub contains: String,
    #[serde(default = "ten_seconds")]
    pub timeout: GoDuration,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Tcp {
    pub host: String,
    pub port: u16,
    #[serde(default = "ten_seconds")]
    pub timeout: GoDuration,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Tls {
    pub host: String,
    #[serde(default = "https_port")]
    pub port: u16,
    #[serde(default = "fourteen")]
    pub min_days_left: i64,
    #[serde(default = "ten_seconds")]
    pub timeout: GoDuration,
}
/// Matches the process name exactly, or the full command line when `cmdline` is set.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Process {
    #[serde(default)]
    pub process: String,
    #[serde(default)]
    pub cmdline: String,
    #[serde(default = "one")]
    pub min_count: u32,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Container {
    pub container: String,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Smart {
    pub device: String,
}
/// A job that must call `/ping/<token>` at least every `period` + `grace`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Heartbeat {
    #[serde(skip_serializing)]
    pub token: String,
    pub period: GoDuration,
    #[serde(default)]
    pub grace: GoDuration,
}
/// Healthy when the command exits 0. A number on the first output line becomes the metric.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Command {
    pub command: String,
}

#[derive(Debug, Clone)]
pub enum Kind {
    Disk(Disk),
    Memory(Memory),
    Load(Load),
    Systemd(Systemd),
    Http(Http),
    Tcp(Tcp),
    Tls(Tls),
    Process(Process),
    Container(Container),
    Smart(Smart),
    Heartbeat(Heartbeat),
    Command(Command),
}

impl Kind {
    pub fn name(&self) -> &'static str {
        match self {
            Kind::Disk(_) => "disk",
            Kind::Memory(_) => "memory",
            Kind::Load(_) => "load",
            Kind::Systemd(_) => "systemd",
            Kind::Http(_) => "http",
            Kind::Tcp(_) => "tcp",
            Kind::Tls(_) => "tls",
            Kind::Process(_) => "process",
            Kind::Container(_) => "container",
            Kind::Smart(_) => "smart",
            Kind::Heartbeat(_) => "heartbeat",
            Kind::Command(_) => "command",
        }
    }

    fn problem(&self) -> Option<&'static str> {
        let (ok, message) = match self {
            Kind::Disk(c) => (
                !c.path.is_empty() && c.max_used_percent > 0.0,
                "disk checks require name, path, and max_used_percent",
            ),
            Kind::Memory(c) => (
                c.min_available_mb > 0,
                "memory checks require name and min_available_mb",
            ),
            Kind::Load(c) => (
                c.max_load_1 > 0.0,
                "load checks require name and max_load_1",
            ),
            Kind::Systemd(c) => (
                !c.service.is_empty(),
                "systemd checks require name and service",
            ),
            Kind::Http(c) => (
                c.url.starts_with("http://") || c.url.starts_with("https://"),
                "http checks require name and an http(s) url",
            ),
            Kind::Tcp(c) => (
                !c.host.is_empty() && c.port > 0,
                "tcp checks require name, host, and port",
            ),
            Kind::Tls(c) => (
                !c.host.is_empty() && c.port > 0,
                "tls checks require name and host",
            ),
            Kind::Process(c) => (
                c.process.is_empty() != c.cmdline.is_empty(),
                "process checks require name and either process or cmdline",
            ),
            Kind::Container(c) => (
                !c.container.is_empty(),
                "container checks require name and container",
            ),
            Kind::Smart(c) => (
                c.device.starts_with("/dev/"),
                "smart checks require name and a /dev/ device",
            ),
            Kind::Heartbeat(c) => (
                c.token.len() >= 16 && c.period.0 > 0,
                "heartbeat checks require name, period, and a token of at least 16 characters",
            ),
            Kind::Command(c) => (
                !c.command.is_empty(),
                "command checks require name and command",
            ),
        };
        (!ok).then_some(message)
    }
}

/// Recurring maintenance in the server's local time. `end` before `start` runs past midnight.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Window {
    pub name: String,
    /// "mon".."sun"; empty means every day. For overnight windows, the day it starts.
    #[serde(default)]
    pub days: Vec<String>,
    pub start: String,
    pub end: String,
    /// Empty means every check.
    #[serde(default)]
    pub checks: Vec<String>,
}

/// Secrets are never serialized, so the config can be shown in the dashboard.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Channels {
    pub slack: Option<Hook>,
    pub discord: Option<Hook>,
    pub telegram: Option<Telegram>,
    pub email: Option<Email>,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Hook {
    #[serde(skip_serializing)]
    pub url: String,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Telegram {
    #[serde(skip_serializing)]
    pub bot_token: String,
    pub chat_id: String,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Email {
    pub smtp_host: String,
    /// 465 uses TLS from the start; any other port requires STARTTLS.
    pub smtp_port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default, skip_serializing)]
    pub password: String,
    pub from: String,
    pub to: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Web {
    pub enabled: bool,
    pub listen: String,
    /// File holding the login token. Empty: `<state_dir>/web-token`, generated on first start.
    pub token_file: PathBuf,
    /// Set when served over HTTPS by a reverse proxy, so the cookie is marked Secure.
    pub secure_cookie: bool,
}
impl Default for Web {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: "127.0.0.1:8080".into(),
            token_file: PathBuf::new(),
            secure_cookie: false,
        }
    }
}

/// Optional. Sends the failing check's details and recent logs to the Claude API.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Ai {
    pub enabled: bool,
    pub model: String,
    /// Environment variable that holds the API key.
    pub api_key_env: String,
    /// Diagnose without being asked when every fix has failed.
    pub auto: bool,
}
impl Default for Ai {
    fn default() -> Self {
        Self {
            enabled: false,
            model: "claude-opus-5-6".into(),
            api_key_env: "ANTHROPIC_API_KEY".into(),
            auto: false,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let raw =
            std::fs::read_to_string(path).with_context(|| format!("open {}", path.display()))?;
        Self::parse(&raw)
    }

    pub fn parse(raw: &str) -> Result<Self> {
        let mut value: Value = serde_json::from_str(raw)?;
        normalize(&mut value);
        let mut cfg: Config = from_value(value)?;
        cfg.set_defaults();
        cfg.validate()?;
        Ok(cfg)
    }

    /// Every check, in the order the Go version ran them, then the new kinds.
    pub fn checks(&self) -> Vec<(Common, Kind)> {
        let mut all = vec![];
        macro_rules! add {
            ($($field:ident => $kind:ident),* $(,)?) => {
                $(all.extend(self.$field.iter().map(|c| (c.common.clone(), Kind::$kind(c.spec.clone()))));)*
            };
        }
        add!(
            disk_checks => Disk, memory_checks => Memory, load_checks => Load, systemd_checks => Systemd,
            http_checks => Http, tcp_checks => Tcp, tls_checks => Tls, process_checks => Process,
            container_checks => Container, smart_checks => Smart, heartbeat_checks => Heartbeat,
            command_checks => Command,
        );
        all
    }

    /// Go treated an explicit "0s" as unset.
    fn set_defaults(&mut self) {
        let defaults = Config::default();
        let network = (self.http_checks.iter_mut().map(|c| &mut c.spec.timeout))
            .chain(self.tcp_checks.iter_mut().map(|c| &mut c.spec.timeout))
            .chain(self.tls_checks.iter_mut().map(|c| &mut c.spec.timeout));
        for timeout in network.filter(|t| t.0 <= 0) {
            *timeout = ten_seconds();
        }
        for (value, default) in [
            (&mut self.interval, defaults.interval),
            (&mut self.command_timeout, defaults.command_timeout),
            (&mut self.alert_cooldown, defaults.alert_cooldown),
            (&mut self.approval_ttl, defaults.approval_ttl),
        ] {
            if value.0 == 0 {
                *value = default;
            }
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.interval >= GoDuration::secs(1),
            "interval must be at least 1s"
        );
        let mut names = HashSet::new();
        let mut tokens = HashSet::new();
        for (common, kind) in self.checks() {
            if let Some(problem) = kind.problem() {
                anyhow::bail!("{problem}");
            }
            ensure!(
                !common.name.is_empty(),
                "{} checks require name",
                kind.name()
            );
            // Names are URL path segments.
            ensure!(
                !matches!(common.name.as_str(), "." | ".."),
                "check name {:?} is reserved",
                common.name
            );
            ensure!(
                names.insert(common.name.clone()),
                "check name {:?} is used twice",
                common.name
            );
            ensure!(
                common.fail_threshold > 0,
                "{}: fail_threshold must be at least 1",
                common.name
            );
            ensure!(
                common.escalation.iter().all(|l| !l.steps.is_empty()),
                "{}: escalation levels need steps",
                common.name
            );
            if let Kind::Heartbeat(h) = kind {
                ensure!(
                    tokens.insert(h.token),
                    "{}: heartbeat token is used twice",
                    common.name
                );
            }
        }
        for window in &self.maintenance {
            crate::maintenance::validate(window)?;
            for check in &window.checks {
                ensure!(
                    names.contains(check),
                    "maintenance {:?}: unknown check {check:?}",
                    window.name
                );
            }
        }
        if self.web.enabled {
            self.web
                .listen
                .parse::<std::net::SocketAddr>()
                .context("web.listen must be an address and port, such as 127.0.0.1:8080")?;
        }
        Ok(())
    }
}

fn from_value<T: DeserializeOwned>(value: Value) -> Result<T> {
    Ok(serde_json::from_value(value)?)
}

/// Go's decoder ignores key case and treats null as unset.
fn normalize(value: &mut Value) {
    match value {
        Value::Object(map) => {
            *map = std::mem::take(map)
                .into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, mut v)| {
                    normalize(&mut v);
                    (k.to_lowercase(), v)
                })
                .collect();
        }
        Value::Array(items) => items.iter_mut().for_each(normalize),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_defaults() {
        let cfg =
            Config::parse(r#"{"disk_checks":[{"name":"root","path":"/","max_used_percent":90}]}"#)
                .unwrap();
        assert_eq!(cfg.interval, GoDuration::secs(30));
        assert_eq!(cfg.command_timeout, GoDuration::secs(30));
        assert_eq!(cfg.alert_cooldown, GoDuration::secs(600));
        assert_eq!(cfg.disk_checks[0].common.max_attempts, 3);
    }

    #[test]
    fn rejects_bad_configs() {
        for raw in [
            r#"{"disk_checks":[{"name":"root","path":"/","max_used_percent":0}]}"#,
            r#"{"interval":"10ms"}"#,
            r#"{"load_checks":[{"name":"a","max_load_1":1},{"name":"a","max_load_1":2}]}"#,
            r#"{"heartbeat_checks":[{"name":"b","token":"short","period":"1h"}]}"#,
        ] {
            assert!(Config::parse(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn accepts_go_quirks_and_new_steps() {
        let cfg = Config::parse(
            r#"{"Interval":"0s","load_checks":[{"NAME":"l","max_load_1":8,"remediation":null}],
                "systemd_checks":[{"name":"n","service":"nginx","remediation":["true",{"action":"restart_service","service":"nginx"}],
                "escalation":[{"steps":[{"action":"disk_cleanup"}],"approval":true}]}]}"#,
        )
        .unwrap();
        assert_eq!(cfg.interval, GoDuration::secs(30));
        let levels = cfg.systemd_checks[0].common.levels();
        assert_eq!(levels.len(), 2);
        assert_eq!(
            levels[0].steps[1],
            Step::Builtin(Builtin::RestartService {
                service: "nginx".into()
            })
        );
        assert!(levels[1].approval);
    }

    #[test]
    fn zero_network_timeout_means_default() {
        let cfg =
            Config::parse(r#"{"tcp_checks":[{"name":"t","host":"h","port":1,"timeout":"0s"}]}"#)
                .unwrap();
        assert_eq!(cfg.tcp_checks[0].spec.timeout, GoDuration::secs(10));
    }

    #[test]
    fn example_configs_are_valid() {
        Config::parse(include_str!("../configs/example.json")).unwrap();
        Config::parse(include_str!("../configs/full-example.json")).unwrap();
    }

    #[test]
    fn serialized_config_has_no_secrets() {
        let cfg = Config::parse(r#"{"channels":{"slack":{"url":"https://hooks/SECRET"},"telegram":{"bot_token":"SECRET","chat_id":"1"}},
            "heartbeat_checks":[{"name":"b","token":"SECRET-0123456789","period":"1h"}]}"#).unwrap();
        assert!(!serde_json::to_string(&cfg).unwrap().contains("SECRET"));
    }
}
