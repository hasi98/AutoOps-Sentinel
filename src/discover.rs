//! Finds things on this server worth watching and suggests checks for them. Only looks: nothing
//! is changed until the user picks a suggestion.
use crate::{
    config::{Config, Kind},
    edit::{self, New, command, file, file::quote},
    exec,
};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
    time::Duration,
};
use tokio::task::JoinSet;

const TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_TIMEOUT: Duration = Duration::from_millis(1500);
const MAX_WEB_PORTS: usize = 60;

const HELP: &str = "\
Usage: autoops-sentinel discover
       autoops-sentinel discover add <id...>
       autoops-sentinel discover add all

Looks around this server and lists what could be watched but isn't yet: services,
containers, databases, websites, disks, certificates and the machine itself.
Looking changes nothing. Add what you like by its id, such as:

  sudo autoops-sentinel discover add service:nginx disk:/

With --json it prints the list as JSON.
";

struct Found {
    /// Stays the same between runs, such as "service:nginx".
    id: String,
    reason: String,
    new: New,
}

impl Found {
    /// None if `args` make no valid check, such as a unit with a strange name.
    fn new(id: String, reason: &str, what: &str, args: &[&str]) -> Option<Self> {
        let new = edit::build(what, args).ok()?;
        new.check().ok()?;
        Some(Self {
            id: clean(&id),
            reason: clean(reason),
            new,
        })
    }
}

/// Names and descriptions come from other programs and end up in a terminal.
pub(crate) fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(120).collect()
}

pub async fn run(config: &Path, words: &[&str], json: bool) -> Result<()> {
    if edit::wants_help(words) {
        print!("{HELP}");
        return Ok(());
    }
    // Without a config file yet, everything found is new.
    let cfg = match file::read(config)? {
        Some(_) => edit::load(config)?,
        None => Config::default(),
    };
    match words {
        [] => {
            let found = unwatched(collect(&cfg).await, &cfg);
            show(config, &found, json)
        }
        ["add", ids @ ..] => {
            ensure!(
                !ids.is_empty(),
                "name what to add, or write: discover add all"
            );
            add(config, collect(&cfg).await, &cfg, ids)
        }
        _ => anyhow::bail!("write: discover, or: discover add <id>. See: discover help"),
    }
}

fn show(config: &Path, found: &[Found], json: bool) -> Result<()> {
    if json {
        let list = found
            .iter()
            .map(|f| {
                let (common, kind) = f.new.check()?;
                Ok(json!({
                    "id": f.id, "reason": f.reason, "adds": edit::describe(&common, &kind),
                    "kind": kind.name(), "check": f.new.body,
                }))
            })
            .collect::<Result<Vec<Value>>>()?;
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(());
    }
    if found.is_empty() {
        println!("Nothing new: everything I can find on this server is already watched.");
    } else {
        println!("Not watched yet:\n");
        for f in found {
            let (common, kind) = f.new.check()?;
            println!("  {}", f.id);
            println!("      Why:  {}", f.reason);
            println!("      Adds: {}", clean(&edit::describe(&common, &kind)));
        }
        println!("\nAdd one or more by id, or all of them:");
        let first = format!("discover add {}", quote(&found[0].id));
        println!("  {}", command(config, &first));
        println!("  {}", command(config, "discover add all"));
    }
    #[cfg(unix)]
    if !nix::unistd::geteuid().is_root() {
        println!("\nWithout sudo, some things can't be seen. Run it with sudo for the full list.");
    }
    Ok(())
}

fn add(config: &Path, found: Vec<Found>, cfg: &Config, ids: &[&str]) -> Result<()> {
    let mut chosen = vec![];
    for id in ids.iter().filter(|id| **id != "all") {
        let Some(at) = found.iter().position(|f| f.id == *id) else {
            anyhow::bail!("found nothing called {id:?}. See the list with: discover");
        };
        if watched(&found[at].new, cfg) {
            println!("{id} is already watched.");
        } else if !chosen.contains(&at) {
            chosen.push(at);
        }
    }
    if ids.contains(&"all") {
        chosen = (0..found.len())
            .filter(|at| !watched(&found[*at].new, cfg))
            .collect();
    }
    if chosen.is_empty() {
        println!("Nothing to add.");
        return Ok(());
    }
    let (names, saved) = edit::change(config, true, |root| {
        chosen
            .iter()
            .map(|at| edit::insert(root, &found[*at].new, false))
            .collect::<Result<Vec<_>>>()
    })?;
    for (at, name) in chosen.iter().zip(names) {
        let (common, kind) = found[*at].new.check()?;
        println!(
            "Added {name:?}: {}.",
            clean(&edit::describe(&common, &kind))
        );
    }
    println!("{}", edit::saved_note(config, &saved));
    println!(
        "\nTo stop watching one: {}",
        command(config, "remove <name>")
    );
    Ok(())
}

fn unwatched(found: Vec<Found>, cfg: &Config) -> Vec<Found> {
    found
        .into_iter()
        .filter(|f| !watched(&f.new, cfg))
        .collect()
}

fn watched(new: &New, cfg: &Config) -> bool {
    let Ok((_, kind)) = new.check() else {
        return true;
    };
    cfg.checks().iter().any(|(_, other)| covers(other, &kind))
}

/// Whether the existing check `other` already watches what `kind` would.
pub(crate) fn covers(other: &Kind, kind: &Kind) -> bool {
    // Another page of the same site watches the site too.
    let site = |url: &str| {
        let url = reqwest::Url::parse(url).ok()?;
        let host = url.host_str()?;
        let host = if edit::is_local(host) { "local" } else { host };
        Some((host.to_owned(), url.port_or_known_default()))
    };
    match (kind, other) {
        (Kind::Http(a), Kind::Http(b)) => site(&a.url) == site(&b.url),
        _ => edit::same_target(kind, other),
    }
}

async fn collect(cfg: &Config) -> Vec<Found> {
    let (machine, drives, services, containers, ports) =
        tokio::join!(machine(), drives(), services(), containers(), ports(cfg));
    let mut seen = HashSet::new();
    [
        machine,
        drives,
        services,
        containers,
        ports,
        certificates(Path::new("/etc/letsencrypt/live")),
    ]
    .into_iter()
    .flatten()
    .filter(|f| seen.insert(f.id.clone()))
    .collect()
}

// ---- the machine itself ----

/// What every server should watch. Also the starting config of a new install.
pub async fn basics() -> Vec<New> {
    let basic = |f: &Found| !f.id.starts_with("swap") && !f.id.starts_with("inode");
    machine()
        .await
        .into_iter()
        .filter(basic)
        .map(|f| f.new)
        .collect()
}

async fn machine() -> Vec<Found> {
    let read = |path| std::fs::read_to_string(path).unwrap_or_default();
    let is_dir = |mount: &Mount| Path::new(&mount.path).is_dir();
    let mounts = mounts(&read("/proc/mounts"));
    let mut found = space(&mounts.into_iter().filter(is_dir).collect::<Vec<_>>());
    if cfg!(target_os = "linux") {
        found.extend(resources(&read("/proc/meminfo"), cores()));
    }
    found
}

fn cores() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

#[derive(Debug, PartialEq)]
pub(crate) struct Mount {
    pub(crate) path: String,
    kind: String,
}

/// Real, writable, local filesystems: one mount point for each device.
pub(crate) fn mounts(proc_mounts: &str) -> Vec<Mount> {
    const REAL: [&str; 11] = [
        "ext2", "ext3", "ext4", "xfs", "btrfs", "zfs", "f2fs", "jfs", "bcachefs", "ntfs3", "exfat",
    ];
    const SKIP: [&str; 5] = [
        "/boot",
        "/snap",
        "/run",
        "/var/lib/docker",
        "/var/lib/containers",
    ];
    let mut by_device = BTreeMap::<&str, Mount>::new();
    for line in proc_mounts.lines() {
        let mut words = line.split(' ');
        let (Some(device), Some(path), Some(kind), Some(options)) =
            (words.next(), words.next(), words.next(), words.next())
        else {
            continue;
        };
        let path = unescape(path);
        let root = path == "/" && kind == "overlay";
        let skip = SKIP.iter().any(|dir| {
            path.strip_prefix(dir)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        });
        if !(REAL.contains(&kind) || root) || skip || options.split(',').any(|o| o == "ro") {
            continue;
        }
        let mount = Mount {
            path,
            kind: kind.into(),
        };
        // Bind mounts show the same device again, deeper down.
        match by_device.get(device) {
            Some(old) if old.path.len() <= mount.path.len() => {}
            _ => _ = by_device.insert(device, mount),
        }
    }
    let mut mounts: Vec<_> = by_device.into_values().collect();
    mounts.sort_by(|a, b| a.path.cmp(&b.path));
    mounts
}

/// The kernel writes spaces and such as "\040".
fn unescape(path: &str) -> String {
    ["\\040 ", "\\011\t", "\\012\n", "\\134\\"]
        .iter()
        .fold(path.to_owned(), |path, rule| {
            path.replace(&rule[..4], &rule[4..])
        })
}

fn space(mounts: &[Mount]) -> Vec<Found> {
    let disk = |mount: &Mount| {
        let reason = format!("a {} disk is in use at {}", mount.kind, mount.path);
        Found::new(
            format!("disk:{}", mount.path),
            &reason,
            "disk",
            &[&mount.path],
        )
    };
    // The others make room for files as needed.
    let fixed = |mount: &&Mount| mount.kind.starts_with("ext") || mount.kind == "xfs";
    let inode = |mount: &Mount| {
        let reason = format!(
            "{} can run out of room for files while space is left",
            mount.path
        );
        Found::new(
            format!("inode:{}", mount.path),
            &reason,
            "inode",
            &[&mount.path],
        )
    };
    (mounts.iter().filter_map(disk))
        .chain(mounts.iter().filter(fixed).filter_map(inode))
        .collect()
}

/// How much memory should stay available, in MB.
pub(crate) fn least_memory(total_mb: u64) -> u64 {
    (total_mb / 20).clamp(32, 2048)
}

fn resources(meminfo: &str, cores: usize) -> Vec<Found> {
    let mb = |name: &str| {
        let line = meminfo.lines().find_map(|line| line.strip_prefix(name));
        line.and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
            .map_or(0, |kb| kb / 1024)
    };
    let (memory, swap) = (mb("MemTotal:"), mb("SwapTotal:"));
    let mut found = vec![];
    if memory > 0 {
        let least = least_memory(memory).to_string();
        let reason = format!("this server has {memory} MB of memory");
        found.push(Found::new("memory".into(), &reason, "memory", &[&least]));
    }
    let plural = if cores == 1 { "" } else { "s" };
    let reason = format!("this server has {cores} processor core{plural}");
    let load = (cores * 2).to_string();
    found.push(Found::new("load".into(), &reason, "load", &[&load]));
    found.push(Found::new("cpu".into(), &reason, "cpu", &[]));
    if swap > 0 {
        let reason = format!("this server has {swap} MB of swap");
        found.push(Found::new("swap".into(), &reason, "swap", &[]));
    }
    found.into_iter().flatten().collect()
}

// ---- disk health ----

async fn drives() -> Vec<Found> {
    let names: Vec<String> = std::fs::read_dir("/sys/block")
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| is_drive(name))
        .take(32)
        .collect();
    let mut found = vec![];
    for name in names {
        let device = format!("/dev/{name}");
        let out = exec::run("smartctl", &["-H", "-j", &device], TIMEOUT).await;
        if out.error == exec::not_installed("smartctl") {
            break;
        }
        // Virtual disks have no health report, so a check would always fail.
        if reports_health(&out.text) {
            found.extend(Found::new(
                format!("smart:{device}"),
                "this disk can report its own health",
                "smart",
                &[&device],
            ));
        }
    }
    found.sort_by(|a, b| a.id.cmp(&b.id));
    found
}

fn is_drive(name: &str) -> bool {
    name.starts_with("sd") || name.starts_with("hd") || name.starts_with("nvme")
}

fn reports_health(output: &str) -> bool {
    let report: Value = serde_json::from_str(output).unwrap_or_default();
    report["smart_status"]["passed"].is_boolean()
}

// ---- services ----

/// Parts of the system itself, by the start of their name. They are either restarted by systemd,
/// not worth waking anyone for, or not safe to restart.
const PLUMBING: &[&str] = &[
    "NetworkManager",
    "ModemManager",
    "accounts-daemon",
    "acpid",
    "alsa",
    "amazon-ssm-agent",
    "apparmor",
    "apport",
    "atd",
    "auditd",
    "avahi",
    "blk-availability",
    "bluetooth",
    "bolt",
    "chrony",
    "cloud-",
    "colord",
    "console-",
    "container-getty",
    "cups",
    "dbus",
    "display-manager",
    "dmesg",
    "e2scrub",
    "finalrd",
    "firewalld",
    "fwupd",
    "gdm",
    "getty",
    "google-",
    "grub",
    "gssproxy",
    "hv-",
    "irqbalance",
    "iscsid",
    "kdump",
    "kerneloops",
    "keyboard-setup",
    "lightdm",
    "lvm2",
    "lxd-agent",
    "mdmonitor",
    "multipathd",
    "networkd-dispatcher",
    "networking",
    "nftables",
    "ntp",
    "open-iscsi",
    "open-vm-tools",
    "oracle-cloud-agent",
    "packagekit",
    "plymouth",
    "polkit",
    "power-profiles",
    "qemu-guest-agent",
    "rpcbind",
    "rsyslog",
    "rtkit",
    "sddm",
    "serial-getty",
    "setvtrgb",
    "smartd",
    "smartmontools",
    "snapd",
    "sssd",
    "switcheroo",
    "sysstat",
    "systemd-",
    "thermald",
    "tuned",
    "ubuntu-",
    "udisks2",
    "ufw",
    "unattended-upgrades",
    "upower",
    "user-runtime-dir",
    "user@",
    "vgauth",
    "vmtoolsd",
    "walinuxagent",
    "whoopsie",
    "wpa_supplicant",
];
/// Started by a socket on some systems, and so not "enabled" themselves.
const BY_SOCKET: [&str; 5] = ["ssh", "sshd", "docker", "containerd", "podman"];
const OWN_UNIT_DIR: &str = "/etc/systemd/system/";

/// The unit was made on this server, not by a package.
pub(crate) fn own_unit(fragment_path: &str) -> bool {
    fragment_path.starts_with(OWN_UNIT_DIR)
}

/// Starts by itself: at boot, or through its socket.
pub(crate) fn starts_itself(name: &str, file_state: &str) -> bool {
    file_state.starts_with("enabled") || file_state == "generated" || BY_SOCKET.contains(&name)
}

/// These run and end, so "not running" is normal.
pub(crate) fn one_time(kind: &str, remain_after_exit: &str) -> bool {
    kind == "oneshot" && remain_after_exit != "yes"
}

pub(crate) fn is_plumbing(name: &str, own: bool) -> bool {
    PLUMBING.iter().any(|start| name.starts_with(start)) && (!own || name.starts_with("systemd-"))
}

async fn services() -> Vec<Found> {
    let list = [
        "list-units",
        "--type=service",
        "--state=running,failed",
        "--plain",
        "--no-legend",
        "--no-pager",
        "--full",
    ];
    let out = exec::run("systemctl", &list, TIMEOUT).await;
    if !out.ok() {
        return vec![];
    }
    let units: Vec<&str> = out
        .text
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|unit| unit.ends_with(".service"))
        .take(500)
        .collect();
    if units.is_empty() {
        return vec![];
    }
    let properties = "Id,Description,ActiveState,UnitFileState,FragmentPath,Type,RemainAfterExit";
    let mut args = vec!["show", "--no-pager", "-p", properties, "--"];
    args.extend(units);
    let out = exec::run("systemctl", &args, TIMEOUT).await;
    suggest_services(&out.text)
}

/// Reads `systemctl show`: "Key=value" lines, with an empty line between units.
fn suggest_services(show: &str) -> Vec<Found> {
    show.split("\n\n")
        .filter_map(|block| {
            let unit: BTreeMap<&str, &str> = block
                .lines()
                .filter_map(|line| line.split_once('='))
                .collect();
            let get = |key| unit.get(key).copied().unwrap_or_default();
            let name = get("Id").strip_suffix(".service")?;
            let own = own_unit(get("FragmentPath"));
            if name.is_empty()
                || name.starts_with("autoops")
                || one_time(get("Type"), get("RemainAfterExit"))
                || is_plumbing(name, own)
                || !(own || starts_itself(name, get("UnitFileState")))
            {
                return None;
            }
            let state = if get("ActiveState") == "failed" {
                "has FAILED"
            } else {
                "is running"
            };
            let reason = format!("this service {state}: {}", get("Description"));
            Found::new(format!("service:{name}"), &reason, "service", &[name])
        })
        .collect()
}

// ---- containers ----

/// Runs Docker, or Podman without it, like the container check. Also returns which one.
pub(crate) async fn container_engine(
    args: &[&str],
    timeout: Duration,
) -> (&'static str, exec::Output) {
    let out = exec::run("docker", args, timeout).await;
    if out.error != exec::not_installed("docker") {
        return ("docker", out);
    }
    ("podman", exec::run("podman", args, timeout).await)
}

async fn containers() -> Vec<Found> {
    let (engine, out) = container_engine(&["ps", "-aq"], TIMEOUT).await;
    if !out.ok() {
        return vec![];
    }
    let is_id = |id: &&str| id.len() >= 8 && id.chars().all(|c| c.is_ascii_hexdigit());
    let ids: Vec<&str> = out.text.lines().map(str::trim).filter(is_id).collect();
    if ids.is_empty() {
        return vec![];
    }
    let format = "{{.Name}} {{.HostConfig.RestartPolicy.Name}} {{.State.Status}}";
    let mut args = vec!["inspect", "--format", format, "--"];
    args.extend(ids.iter().take(200));
    suggest_containers(&exec::run(engine, &args, TIMEOUT).await.text)
}

/// Reads "/name policy state" lines. A restart policy says that it should always run.
fn suggest_containers(inspect: &str) -> Vec<Found> {
    inspect
        .lines()
        .filter_map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            let &[name, policy, state] = words.as_slice() else {
                return None;
            };
            let name = name.trim_start_matches('/');
            let keeps = matches!(policy, "always" | "unless-stopped" | "on-failure");
            // Stopped on purpose, or a job that ended.
            let done = state == "created" || state == "exited" && policy != "always";
            if !keeps || done || name.contains("autoops") {
                return None;
            }
            let reason = format!("this container is set to always run, and is now {state}");
            Found::new(format!("container:{name}"), &reason, "container", &[name])
        })
        .collect()
}

// ---- ports ----

/// Databases with a check of their own.
const DATABASES: [(u16, &str, &str); 3] = [
    (5432, "postgres", "PostgreSQL"),
    (3306, "mysql", "MySQL or MariaDB"),
    (6379, "redis", "Redis"),
];
/// Other data stores, watched as a port.
const STORES: [(u16, &str); 6] = [
    (1433, "SQL Server"),
    (5672, "RabbitMQ"),
    (9042, "Cassandra"),
    (9092, "Kafka"),
    (11211, "Memcached"),
    (27017, "MongoDB"),
];
/// Speak something other than HTTP, or belong to the system. A request would only fill their logs.
const NOT_WEB: [u16; 20] = [
    21, 22, 23, 25, 53, 110, 111, 139, 143, 389, 443, 445, 465, 587, 631, 636, 873, 993, 995, 2049,
];

async fn ports(cfg: &Config) -> Vec<Found> {
    let read = |path| std::fs::read_to_string(path).unwrap_or_default();
    let open = listening(&(read("/proc/net/tcp") + &read("/proc/net/tcp6")));
    let mut found = known_ports(&open);

    let own = cfg.web.listen.parse::<SocketAddr>().ok();
    let own = own.filter(|_| cfg.web.enabled).map(|addr| addr.port());
    let known = |port: u16| {
        DATABASES.iter().any(|(p, ..)| *p == port) || STORES.iter().any(|(p, _)| *p == port)
    };
    let web = open
        .into_iter()
        .filter(|addr| !NOT_WEB.contains(&addr.port()) && !known(addr.port()))
        .filter(|addr| Some(addr.port()) != own)
        .take(MAX_WEB_PORTS);
    // No proxy: this must only ever talk to this machine.
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(HTTP_TIMEOUT)
        .build();
    let Ok(client) = client else {
        return found;
    };
    let mut tasks = JoinSet::new();
    for addr in web {
        let client = client.clone();
        tasks.spawn(async move { Some((addr, answers(&client, addr).await?)) });
    }
    let mut sites = BTreeSet::new();
    while let Some(done) = tasks.join_next().await {
        sites.extend(done.ok().flatten());
    }
    found.extend(sites.into_iter().filter_map(|(addr, s)| website(addr, s)));
    found
}

/// The status of the first page. None if it isn't a web server, is broken, or is AutoOps itself.
async fn answers(client: &reqwest::Client, addr: SocketAddr) -> Option<u16> {
    let mut response = client.get(format!("http://{addr}/")).send().await.ok()?;
    let status = response.status().as_u16();
    let mut start = vec![];
    while start.len() < 4096 {
        match response.chunk().await {
            Ok(Some(chunk)) => start.extend_from_slice(&chunk),
            _ => break,
        }
    }
    let own = String::from_utf8_lossy(&start).contains("<title>AutoOps");
    // 400 is how HTTPS ports answer a plain request.
    (status < 500 && status != 400 && !own).then_some(status)
}

fn website(addr: SocketAddr, status: u16) -> Option<Found> {
    let port = addr.port();
    let place = if addr.ip().is_loopback() {
        port.to_string()
    } else {
        addr.to_string()
    };
    let url = if port == 80 {
        format!("http://{}/", host(addr.ip()))
    } else {
        format!("http://{addr}/")
    };
    let reason = format!("port {port} answers web requests (status {status})");
    let mut found = Found::new(format!("website:{place}"), &reason, "website", &[&url])?;
    // Asking for a sign-in, for example, is a normal answer here.
    if status >= 400 {
        found
            .new
            .body
            .insert("expect_status".into(), json!([status]));
    }
    Some(found)
}

fn host(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    }
}

/// What to write after "add database" for a port that a known database uses.
pub(crate) fn database_args(addr: &SocketAddr) -> Option<Vec<String>> {
    let (_, engine, _) = DATABASES.iter().find(|(port, ..)| *port == addr.port())?;
    let mut args = vec![(*engine).to_owned()];
    // The defaults already mean this server and the usual port.
    if addr.ip() != Ipv4Addr::LOCALHOST {
        args.push(addr.to_string());
    }
    Some(args)
}

fn known_ports(open: &BTreeSet<SocketAddr>) -> Vec<Found> {
    let place = |addr: &SocketAddr| {
        if addr.ip().is_loopback() {
            String::new()
        } else {
            format!("@{}", addr.ip())
        }
    };
    let database = |addr: &SocketAddr| {
        let (_, engine, label) = DATABASES.iter().find(|(port, ..)| *port == addr.port())?;
        let reason = format!("something listens on port {}, used by {label}", addr.port());
        let id = format!("database:{engine}{}", place(addr));
        let args = database_args(addr)?;
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        Found::new(id, &reason, "database", &args)
    };
    let store = |addr: &SocketAddr| {
        let (port, label) = STORES.iter().find(|(port, _)| *port == addr.port())?;
        let reason = format!("something listens on port {port}, used by {label}");
        let id = format!("port:{port}{}", place(addr));
        Found::new(id, &reason, "port", &[&addr.to_string()])
    };
    open.iter()
        .filter_map(|addr| database(addr).or_else(|| store(addr)))
        .collect()
}

/// Where to reach the listening ports in /proc/net/tcp and tcp6, one address for each port.
fn listening(proc_net: &str) -> BTreeSet<SocketAddr> {
    let mut ports = BTreeMap::<u16, IpAddr>::new();
    for socket in proc_net.lines().filter_map(|line| socket(line, LISTEN)) {
        let port = socket.addr.port();
        let ip = match socket.addr.ip() {
            ip if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
            ip => ip,
        };
        // Prefer the loopback address, which stays the same.
        match ports.get(&port) {
            Some(old) if old.is_loopback() && (old.is_ipv4() || !ip.is_loopback()) => {}
            _ => _ = ports.insert(port, ip),
        }
    }
    ports
        .into_iter()
        .map(|(port, ip)| SocketAddr::new(ip, port))
        .collect()
}

/// The state of a TCP socket that waits for connections, in /proc/net/tcp.
pub(crate) const LISTEN: &str = "0A";

pub(crate) struct Socket {
    pub(crate) addr: SocketAddr,
    /// 0 when it belongs to the kernel.
    pub(crate) inode: u64,
}

/// Reads a line of /proc/net/{tcp,tcp6,udp,udp6}. None when it is not in this state.
pub(crate) fn socket(line: &str, state: &str) -> Option<Socket> {
    let mut words = line.split_whitespace();
    let (ip, port) = words.nth(1)?.split_once(':')?;
    if words.nth(1)? != state {
        return None;
    }
    let ip = hex_ip(ip)?.to_canonical();
    let port = u16::from_str_radix(port, 16).ok()?;
    let inode = words.nth(5).and_then(|inode| inode.parse().ok());
    Some(Socket {
        addr: SocketAddr::new(ip, port),
        inode: inode.unwrap_or(0),
    })
}

/// The kernel prints addresses as 32-bit words in the machine's byte order (little-endian here).
fn hex_ip(hex: &str) -> Option<IpAddr> {
    if !hex.is_ascii() {
        return None;
    }
    let word = |at: usize| {
        let word = u32::from_str_radix(hex.get(at..at + 8)?, 16).ok()?;
        Some(word.to_le_bytes())
    };
    match hex.len() {
        8 => Some(Ipv4Addr::from(word(0)?).into()),
        32 => {
            let bytes = [word(0)?, word(8)?, word(16)?, word(24)?].concat();
            Some(Ipv6Addr::from(<[u8; 16]>::try_from(bytes).ok()?).into())
        }
        _ => None,
    }
}

// ---- certificates ----

fn certificates(live: &Path) -> Vec<Found> {
    let mut found: Vec<_> = std::fs::read_dir(live)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let pem = std::fs::read(entry.path().join("cert.pem")).ok()?;
            let host = certificate_host(&pem)?;
            Found::new(
                format!("cert:{host}"),
                "Let's Encrypt made a certificate for it on this server",
                "cert",
                &[&host],
            )
        })
        .collect();
    found.sort_by(|a, b| a.id.cmp(&b.id));
    found
}

/// The first name in the certificate that can be visited. The folder's name may differ.
fn certificate_host(pem: &[u8]) -> Option<String> {
    use x509_parser::prelude::{GeneralName, parse_x509_pem};
    let (_, pem) = parse_x509_pem(pem).ok()?;
    let certificate = pem.parse_x509().ok()?;
    let names = certificate.subject_alternative_name().ok()??;
    names
        .value
        .general_names
        .iter()
        .find_map(|name| match name {
            GeneralName::DNSName(host) if !host.contains('*') => Some(host.to_string()),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(found: &[Found]) -> Vec<&str> {
        found.iter().map(|f| f.id.as_str()).collect()
    }

    #[test]
    fn picks_services_worth_watching() {
        let unit = |id: &str, state: &str, file_state: &str, path: &str, kind: &str| {
            format!(
                "Type={kind}\nRemainAfterExit=no\nId={id}.service\nDescription=About {id} = x\nActiveState={state}\nFragmentPath={path}{id}.service\nUnitFileState={file_state}\n"
            )
        };
        let lib = "/usr/lib/systemd/system/";
        let show = [
            unit("nginx", "active", "enabled", lib, "forking"),
            unit("ssh", "active", "disabled", lib, "notify"),
            unit("cron", "active", "enabled", lib, "simple"),
            unit("mysql", "failed", "enabled", lib, "notify"),
            unit("my-app", "active", "disabled", OWN_UNIT_DIR, "simple"),
            unit("started-by-hand", "active", "disabled", lib, "simple"),
            unit("systemd-journald", "active", "static", lib, "notify"),
            unit("dbus", "active", "enabled", lib, "notify"),
            unit("snapd", "active", "enabled", lib, "notify"),
            unit("snap.app.web", "active", "enabled", OWN_UNIT_DIR, "simple"),
            unit("getty@tty1", "active", "enabled", lib, "idle"),
            unit("my-backup", "failed", "enabled", OWN_UNIT_DIR, "oneshot"),
            unit(
                "autoops-sentinel",
                "active",
                "enabled",
                OWN_UNIT_DIR,
                "simple",
            ),
        ]
        .join("\n");
        let found = suggest_services(&show);
        assert_eq!(
            ids(&found),
            [
                "service:nginx",
                "service:ssh",
                "service:cron",
                "service:mysql",
                "service:my-app",
                "service:snap.app.web"
            ]
        );
        assert_eq!(found[0].reason, "this service is running: About nginx = x");
        assert!(found[3].reason.contains("FAILED"));
        assert!(suggest_services("").is_empty());
    }

    #[test]
    fn picks_containers_that_should_run() {
        let found = suggest_containers(
            "/web unless-stopped running\n/db always exited\n/old unless-stopped exited\n/job no exited\n/x  running\n/new always created\nWARNING: something odd here\n",
        );
        assert_eq!(ids(&found), ["container:web", "container:db"]);
    }

    #[test]
    fn reads_listening_ports() {
        let text = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1 1
   1: 0100007F:1538 00000000:0000 0A 00000000:00000000 00:00000000 00000000   113        0 2 1
   2: 0A00000A:0050 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 3 1
   3: 0A00000A:0016 0B00000A:C350 01 00000000:00000000 00:00000000 00000000     0        0 4 1
   0: 00000000000000000000000000000000:0BB8 00000000000000000000000000000000:0000 0A 0 0 0 0 5
   1: 00000000000000000000000001000000:18EB 00000000000000000000000000000000:0000 0A 0 0 0 0 6
   2: 00000000000000000000000001000000:1538 00000000000000000000000000000000:0000 0A 0 0 0 0 7
   3: 0000000000000000FFFF00000100007F:0277 00000000000000000000000000000000:0000 0A 0 0 0 0 7
";
        let open: Vec<String> = listening(text).iter().map(|a| a.to_string()).collect();
        assert_eq!(
            open,
            [
                "10.0.0.10:80",
                "127.0.0.1:631",
                "127.0.0.1:3000",
                "127.0.0.1:5432",
                "127.0.0.1:8080",
                "[::1]:6379"
            ]
        );
        let found = known_ports(&listening(text));
        assert_eq!(ids(&found), ["database:postgres", "database:redis"]);
        assert_eq!(found[1].new.body["host"], "::1");
        assert!(!found[0].new.body.contains_key("host"));
        let mongo = known_ports(&["10.0.0.10:27017".parse().unwrap()].into());
        assert_eq!(ids(&mongo), ["port:27017@10.0.0.10"]);
    }

    #[test]
    fn websites_keep_their_normal_status() {
        let site = website("127.0.0.1:3000".parse().unwrap(), 401).unwrap();
        assert_eq!(site.id, "website:3000");
        assert_eq!(site.new.body["url"], "http://127.0.0.1:3000/");
        assert_eq!(site.new.body["name"], "web-3000");
        assert_eq!(site.new.body["expect_status"], json!([401]));
        let site = website("10.0.0.10:80".parse().unwrap(), 200).unwrap();
        assert_eq!(site.id, "website:10.0.0.10:80");
        assert!(!site.new.body.contains_key("expect_status"));
    }

    #[test]
    fn picks_real_filesystems() {
        let found = mounts(
            "sysfs /sys sysfs rw,nosuid 0 0\n\
             /dev/sda1 / ext4 rw,relatime,discard 0 0\n\
             /dev/sda1 /srv/bind ext4 rw 0 0\n\
             /dev/sda15 /boot/efi vfat rw 0 0\n\
             /dev/sda16 /boot ext4 rw 0 0\n\
             /dev/loop0 /snap/core/1 squashfs ro 0 0\n\
             /dev/sdb1 /mnt/my\\040disk xfs rw 0 0\n\
             /dev/sdc1 /media/dvd ext4 ro 0 0\n\
             nas:/x /nas nfs4 rw 0 0\n\
             overlay /var/lib/docker/overlay2/x/merged overlay rw 0 0\n\
             pool/data /data zfs rw 0 0\n",
        );
        let paths: Vec<_> = found.iter().map(|m| m.path.as_str()).collect();
        assert_eq!(paths, ["/", "/data", "/mnt/my disk"]);
        assert_eq!(
            ids(&space(&found)),
            [
                "disk:/",
                "disk:/data",
                "disk:/mnt/my disk",
                "inode:/",
                "inode:/mnt/my disk"
            ]
        );
        assert_eq!(mounts("overlay / overlay rw 0 0")[0].path, "/");
    }

    #[test]
    fn scales_limits_to_the_machine() {
        let found = resources("MemTotal:  4028000 kB\nSwapTotal: 2097148 kB\n", 4);
        assert_eq!(ids(&found), ["memory", "load", "cpu", "swap"]);
        assert_eq!(found[0].new.body["min_available_mb"], 196);
        assert_eq!(found[1].new.body["max_load_1"], 8);
        assert_eq!(
            ids(&resources("MemTotal: 1000000 kB\nSwapTotal: 0 kB\n", 1)),
            ["memory", "load", "cpu"]
        );
    }

    #[test]
    fn leaves_out_what_is_watched() {
        let cfg = Config::parse(
            r#"{"systemd_checks":[{"name":"a","service":"nginx.service"}],
                "http_checks":[{"name":"b","url":"http://localhost:3000/health"}]}"#,
        )
        .unwrap();
        let find =
            |what: &str, arg: &str| Found::new(format!("{what}:{arg}"), "", what, &[arg]).unwrap();
        let found = vec![
            find("service", "nginx"),
            find("service", "cron"),
            find("website", "http://127.0.0.1:3000/"),
            find("website", "http://127.0.0.1:4000/"),
        ];
        assert_eq!(
            ids(&unwatched(found, &cfg)),
            ["service:cron", "website:http://127.0.0.1:4000/"]
        );
    }

    #[test]
    fn adds_chosen_suggestions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let found = || resources("MemTotal: 1000000 kB\n", 1);
        let load = || Config::load(&path).unwrap();
        assert!(add(&path, found(), &Config::default(), &["nope"]).is_err());
        assert!(!path.exists());
        add(&path, found(), &Config::default(), &["cpu", "cpu"]).unwrap();
        assert_eq!(load().checks().len(), 1);
        add(&path, found(), &load(), &["all"]).unwrap();
        assert_eq!(load().checks().len(), 3);
        add(&path, found(), &load(), &["all", "cpu"]).unwrap();
        assert_eq!(load().checks().len(), 3);
    }

    #[tokio::test]
    async fn asks_only_web_servers_that_work() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(HTTP_TIMEOUT)
            .build()
            .unwrap();
        for (answer, expected) in [
            ("HTTP/1.1 401 No\r\nContent-Length: 0\r\n\r\n", Some(401)),
            ("HTTP/1.1 502 No\r\nContent-Length: 0\r\n\r\n", None),
            ("SSH-2.0-OpenSSH_9.6\r\n", None),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 31\r\n\r\n<title>AutoOps Sentinel</title>",
                None,
            ),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = stream.read(&mut [0; 1024]).await;
                let _ = stream.write_all(answer.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
            assert_eq!(answers(&client, addr).await, expected, "{answer}");
        }
    }

    #[test]
    fn disk_health_needs_a_report() {
        assert!(reports_health(r#"{"smart_status": {"passed": false}}"#));
        assert!(!reports_health(r#"{"smartctl": {"exit_status": 4}}"#));
        assert!(!reports_health(""));
        assert!(is_drive("nvme0n1") && !is_drive("loop0") && !is_drive("sr0"));
    }

    #[test]
    fn reads_the_name_in_a_certificate() {
        let pem = include_bytes!("checks/testdata/expired.pem");
        assert_eq!(certificate_host(pem).as_deref(), Some("example.test"));
        assert!(certificate_host(b"not a certificate").is_none());
        assert!(certificates(Path::new("/no/such/folder")).is_empty());
    }
}
