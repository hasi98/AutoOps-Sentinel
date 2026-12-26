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
    /// The file this was read from, for commands shown to the user. Empty when unknown.
    #[serde(skip)]
    pub path: PathBuf,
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
    pub cpu_checks: Vec<Check<Cpu>>,
    pub swap_checks: Vec<Check<Swap>>,
    pub inode_checks: Vec<Check<Inode>>,
    pub network_checks: Vec<Check<Network>>,
    pub temperature_checks: Vec<Check<Temperature>>,
    pub gpu_checks: Vec<Check<Gpu>>,
    pub ping_checks: Vec<Check<Ping>>,
    pub dns_checks: Vec<Check<Dns>>,
    pub database_checks: Vec<Check<Database>>,
    pub log_checks: Vec<Check<Log>>,
    pub login_checks: Vec<Check<Login>>,
    pub file_checks: Vec<Check<File>>,

    pub maintenance: Vec<Window>,
    pub channels: Channels,
    /// Alerts below `allow` wait until the quiet hours end.
    pub quiet_hours: Option<QuietHours>,
    /// Alerts raised within this time of each other go out as one message. 0 sends each at once.
    pub group_alerts: GoDuration,
    pub summary: Option<Summary>,
    pub watchdog: Option<Watchdog>,
    /// Report to another AutoOps that shows several servers.
    pub hub: Option<Hub>,
    pub web: Web,
    pub ai: Ai,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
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
            cpu_checks: vec![],
            swap_checks: vec![],
            inode_checks: vec![],
            network_checks: vec![],
            temperature_checks: vec![],
            gpu_checks: vec![],
            ping_checks: vec![],
            dns_checks: vec![],
            database_checks: vec![],
            log_checks: vec![],
            login_checks: vec![],
            file_checks: vec![],
            maintenance: vec![],
            channels: Channels::default(),
            quiet_hours: None,
            group_alerts: GoDuration(0),
            summary: None,
            watchdog: None,
            hub: None,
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
    /// While one of these checks is failing, this one neither runs fixes nor alerts.
    pub depends_on: Vec<String>,
    /// Also alert when the metric is far from its usual range.
    pub anomaly: bool,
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
            depends_on: vec![],
            anomaly: false,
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
fn five_minutes() -> GoDuration {
    GoDuration::secs(300)
}
fn one_minute() -> GoDuration {
    GoDuration::secs(60)
}
fn ntfy_server() -> String {
    "https://ntfy.sh".into()
}
fn localhost() -> String {
    "127.0.0.1".into()
}
fn yes() -> bool {
    true
}
fn critical() -> Severity {
    Severity::Critical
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
    /// Alert when the disk will be full within this many days at its recent growth. 0 turns it off.
    #[serde(default)]
    pub forecast_days: u32,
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

/// All cores together, averaged over about a second.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Cpu {
    pub max_used_percent: f64,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Swap {
    pub max_used_percent: f64,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Inode {
    pub path: String,
    pub max_used_percent: f64,
}
/// Megabits per second, averaged over about a second. At least one limit is set.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Network {
    pub interface: String,
    #[serde(default)]
    pub max_rx_mbps: Option<f64>,
    #[serde(default)]
    pub max_tx_mbps: Option<f64>,
}
/// The hottest sensor, or the one whose name contains `sensor`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Temperature {
    pub max_celsius: f64,
    #[serde(default)]
    pub sensor: String,
}
/// NVIDIA cards, through nvidia-smi. At least one limit is set.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Gpu {
    #[serde(default)]
    pub max_celsius: Option<f64>,
    #[serde(default)]
    pub max_used_percent: Option<f64>,
    #[serde(default)]
    pub max_memory_percent: Option<f64>,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Ping {
    pub host: String,
    #[serde(default)]
    pub max_ms: Option<f64>,
    #[serde(default = "ten_seconds")]
    pub timeout: GoDuration,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Dns {
    pub host: String,
    /// Addresses that must all be in the answer. Empty accepts any answer.
    #[serde(default)]
    pub expect: Vec<std::net::IpAddr>,
    #[serde(default = "ten_seconds")]
    pub timeout: GoDuration,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseEngine {
    Postgres,
    Mysql,
    Redis,
}
/// Healthy when the server answers in its own protocol. Needs no account: any sign-in it starts is refused.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Database {
    pub engine: DatabaseEngine,
    #[serde(default = "localhost")]
    pub host: String,
    /// 0 means the engine's usual port.
    #[serde(default)]
    pub port: u16,
    #[serde(default = "ten_seconds")]
    pub timeout: GoDuration,
}
/// Counts lines matching the regular expression in a file, or in a service's journal.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Log {
    #[serde(default)]
    pub file: String,
    #[serde(default)]
    pub service: String,
    pub pattern: String,
    /// More matches than this within `within` is unhealthy.
    #[serde(default)]
    pub max_matches: u32,
    #[serde(default = "five_minutes")]
    pub within: GoDuration,
}
/// Failed SSH sign-ins.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Login {
    pub max_failures: u32,
    #[serde(default = "five_minutes")]
    pub within: GoDuration,
}
/// Unhealthy once the file's content differs from the first run; `reset` accepts the new content.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct File {
    pub path: String,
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
    Cpu(Cpu),
    Swap(Swap),
    Inode(Inode),
    Network(Network),
    Temperature(Temperature),
    Gpu(Gpu),
    Ping(Ping),
    Dns(Dns),
    Database(Database),
    Log(Log),
    Login(Login),
    File(File),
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
            Kind::Cpu(_) => "cpu",
            Kind::Swap(_) => "swap",
            Kind::Inode(_) => "inode",
            Kind::Network(_) => "network",
            Kind::Temperature(_) => "temperature",
            Kind::Gpu(_) => "gpu",
            Kind::Ping(_) => "ping",
            Kind::Dns(_) => "dns",
            Kind::Database(_) => "database",
            Kind::Log(_) => "log",
            Kind::Login(_) => "login",
            Kind::File(_) => "file",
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
            Kind::Cpu(c) => (
                c.max_used_percent > 0.0,
                "cpu checks require name and max_used_percent",
            ),
            Kind::Swap(c) => (
                c.max_used_percent > 0.0,
                "swap checks require name and max_used_percent",
            ),
            Kind::Inode(c) => (
                !c.path.is_empty() && c.max_used_percent > 0.0,
                "inode checks require name, path, and max_used_percent",
            ),
            Kind::Network(c) => (
                !c.interface.is_empty() && (c.max_rx_mbps.is_some() || c.max_tx_mbps.is_some()),
                "network checks require name, interface, and max_rx_mbps or max_tx_mbps",
            ),
            Kind::Temperature(c) => (
                c.max_celsius > 0.0,
                "temperature checks require name and max_celsius",
            ),
            Kind::Gpu(c) => (
                c.max_celsius.is_some()
                    || c.max_used_percent.is_some()
                    || c.max_memory_percent.is_some(),
                "gpu checks require name and max_celsius, max_used_percent, or max_memory_percent",
            ),
            // A leading dash would be read as an option by the ping program.
            Kind::Ping(c) => (
                !c.host.is_empty() && !c.host.starts_with('-'),
                "ping checks require name and host",
            ),
            Kind::Dns(c) => (!c.host.is_empty(), "dns checks require name and host"),
            Kind::Database(c) => (
                !c.host.is_empty(),
                "database checks require name and engine",
            ),
            Kind::Log(c) => (
                c.file.is_empty() != c.service.is_empty()
                    && c.within.as_secs() > 0
                    && !c.pattern.is_empty()
                    && regex::Regex::new(&c.pattern).is_ok(),
                "log checks require name, either file or service, and a valid pattern",
            ),
            Kind::Login(c) => (
                c.within.as_secs() > 0,
                "login checks require name and max_failures",
            ),
            Kind::File(c) => (!c.path.is_empty(), "file checks require name and path"),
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
    pub ntfy: Option<Ntfy>,
    pub pagerduty: Option<Pagerduty>,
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
    /// Approve and Reject buttons, and commands such as /status.
    #[serde(default = "yes")]
    pub buttons: bool,
    /// Telegram user ids allowed to use them. Empty: only the owner of a private `chat_id`.
    #[serde(default)]
    pub allowed_users: Vec<i64>,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Ntfy {
    #[serde(default = "ntfy_server")]
    pub server: String,
    /// Anyone who knows the topic can read it, so it is a secret.
    #[serde(skip_serializing)]
    pub topic: String,
    #[serde(default, skip_serializing)]
    pub token: String,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Pagerduty {
    #[serde(skip_serializing)]
    pub routing_key: String,
}

/// In the server's local time. `end` before `start` runs past midnight.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct QuietHours {
    pub start: String,
    pub end: String,
    /// This severity and above are still sent at once.
    #[serde(default = "critical")]
    pub allow: Severity,
}
/// One message a day, at a local time such as "08:00".
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Summary {
    pub time: String,
}
/// Calls an outside service such as healthchecks.io, which alerts when the calls stop.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Watchdog {
    #[serde(skip_serializing)]
    pub url: String,
    #[serde(default = "one_minute")]
    pub interval: GoDuration,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Hub {
    /// Address of the hub's dashboard, such as https://hub.example.com.
    pub url: String,
    /// Printed by `autoops-sentinel server add <name>` on the hub.
    #[serde(skip_serializing)]
    pub token: String,
    #[serde(default = "one_minute")]
    pub interval: GoDuration,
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
    /// Prometheus metrics at `/metrics`, for signed-in clients (bearer token).
    pub metrics: bool,
    /// Accept reports from other servers and show them.
    pub hub: bool,
    /// The "This server" page: what runs here and how busy it is.
    pub server_page: bool,
    pub status_page: StatusPage,
}
/// A page at `/status` that anyone who can reach the dashboard's port may read.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct StatusPage {
    pub enabled: bool,
    pub title: String,
    /// Only these are shown, by name, without details.
    pub checks: Vec<String>,
}
impl Default for Web {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: "127.0.0.1:8080".into(),
            token_file: PathBuf::new(),
            secure_cookie: false,
            metrics: false,
            hub: false,
            server_page: true,
            status_page: StatusPage::default(),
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
        let mut cfg = Self::parse(&raw)?;
        cfg.path = std::path::absolute(path).unwrap_or_else(|_| path.into());
        Ok(cfg)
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
            command_checks => Command, cpu_checks => Cpu, swap_checks => Swap, inode_checks => Inode, network_checks => Network, temperature_checks => Temperature, gpu_checks => Gpu, ping_checks => Ping, dns_checks => Dns, database_checks => Database, log_checks => Log, login_checks => Login, file_checks => File,
        );
        all
    }

    /// Go treated an explicit "0s" as unset.
    fn set_defaults(&mut self) {
        let defaults = Config::default();
        let network = (self.http_checks.iter_mut().map(|c| &mut c.spec.timeout))
            .chain(self.tcp_checks.iter_mut().map(|c| &mut c.spec.timeout))
            .chain(self.tls_checks.iter_mut().map(|c| &mut c.spec.timeout))
            .chain(self.ping_checks.iter_mut().map(|c| &mut c.spec.timeout))
            .chain(self.dns_checks.iter_mut().map(|c| &mut c.spec.timeout))
            .chain(self.database_checks.iter_mut().map(|c| &mut c.spec.timeout));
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
        self.validate_dependencies(&names)?;
        for check in &self.web.status_page.checks {
            ensure!(
                names.contains(check),
                "web.status_page: unknown check {check:?}"
            );
        }
        let clock = |raw: &str| chrono::NaiveTime::parse_from_str(raw, "%H:%M").is_ok();
        if let Some(quiet) = &self.quiet_hours {
            ensure!(
                clock(&quiet.start) && clock(&quiet.end) && quiet.start != quiet.end,
                "quiet_hours need different start and end times as HH:MM"
            );
        }
        if let Some(summary) = &self.summary {
            ensure!(clock(&summary.time), "summary.time must be HH:MM");
        }
        ensure!(
            (0..=3600).contains(&self.group_alerts.as_secs()),
            "group_alerts must be at most 1h"
        );
        let web_url = |url: &str| url.starts_with("http://") || url.starts_with("https://");
        if let Some(watchdog) = &self.watchdog {
            ensure!(
                web_url(&watchdog.url) && watchdog.interval >= GoDuration::secs(10),
                "watchdog needs an http(s) url and an interval of at least 10s"
            );
        }
        if let Some(hub) = &self.hub {
            ensure!(
                web_url(&hub.url) && !hub.token.is_empty() && hub.interval >= GoDuration::secs(10),
                "hub needs an http(s) url, a token, and an interval of at least 10s"
            );
        }
        if self.web.enabled {
            self.web
                .listen
                .parse::<std::net::SocketAddr>()
                .context("web.listen must be an address and port, such as 127.0.0.1:8080")?;
        }
        Ok(())
    }

    fn validate_dependencies(&self, names: &HashSet<String>) -> Result<()> {
        let checks = self.checks();
        for (common, _) in &checks {
            for other in &common.depends_on {
                ensure!(
                    names.contains(other),
                    "{}: depends_on names unknown check {other:?}",
                    common.name
                );
            }
        }
        // Drop checks whose dependencies are all dropped; whatever remains is in or behind a circle.
        let mut left: Vec<&Common> = checks.iter().map(|(common, _)| common).collect();
        loop {
            let before = left.len();
            let open: HashSet<&str> = left.iter().map(|c| c.name.as_str()).collect();
            left.retain(|c| c.depends_on.iter().any(|d| open.contains(d.as_str())));
            if left.is_empty() {
                return Ok(());
            }
            ensure!(
                left.len() < before,
                "{}: depends_on goes in a circle",
                left[0].name
            );
        }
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

    #[test]
    fn dependencies_must_exist_and_not_circle() {
        let parse = |a: &str, b: &str| {
            Config::parse(&format!(
                r#"{{"load_checks":[{{"name":"a","max_load_1":1,"depends_on":[{a}]}},{{"name":"b","max_load_1":1,"depends_on":[{b}]}}]}}"#
            ))
        };
        assert!(parse("", r#""a""#).is_ok());
        assert!(parse("", r#""x""#).is_err());
        assert!(parse(r#""a""#, "").is_err());
        assert!(parse(r#""b""#, r#""a""#).is_err());
    }

    #[test]
    fn new_sections_parse_with_defaults() {
        let cfg = Config::parse(
            r#"{"quiet_hours":{"start":"22:00","end":"07:00"},"summary":{"time":"08:00"},
                "watchdog":{"url":"https://x/SECRET"},"hub":{"url":"https://h","token":"SECRET"},
                "channels":{"ntfy":{"topic":"SECRET"},"pagerduty":{"routing_key":"SECRET"},"telegram":{"bot_token":"SECRET","chat_id":"1"}},
                "log_checks":[{"name":"l","file":"/x","pattern":"err"}],
                "database_checks":[{"name":"d","engine":"postgres"}]}"#,
        )
        .unwrap();
        assert_eq!(cfg.quiet_hours.as_ref().unwrap().allow, Severity::Critical);
        assert!(cfg.channels.telegram.as_ref().unwrap().buttons);
        assert!(!serde_json::to_string(&cfg).unwrap().contains("SECRET"));
        assert!(
            Config::parse(r#"{"log_checks":[{"name":"l","file":"/x","pattern":"("}]}"#).is_err()
        );
    }
}
