//! How busy the machine is: processor, memory, disks and network.
use super::{
    Notes, POOR, one_decimal,
    watch::{Watch, Watches},
};
use crate::{
    checks::{
        resources::{busy_percent, cpu_times, interfaces, mbps},
        system::{Guard, meminfo_kb, read_proc, space},
    },
    config::Kind,
    discover::{least_memory, mounts},
};
use serde::Serialize;
use std::{path::Path, time::Duration};
use tokio::{task::JoinSet, time::Instant};

const DISK_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_DISKS: usize = 32;

#[derive(Serialize)]
pub struct Usage {
    cpu: Option<f64>,
    cores: usize,
    load: [Option<f64>; 3],
    memory: Memory,
    swap: Swap,
    disks: Vec<Disk>,
    network: Vec<Interface>,
    cpu_watch: Watch,
    memory_watch: Watch,
    swap_watch: Watch,
}

#[derive(Serialize)]
struct Memory {
    total_mb: Option<u64>,
    available_mb: Option<u64>,
}

#[derive(Serialize)]
struct Swap {
    total_mb: Option<u64>,
    used_mb: Option<u64>,
}

#[derive(Serialize)]
struct Disk {
    path: String,
    total_mb: Option<u64>,
    available_mb: Option<u64>,
    used_percent: Option<f64>,
    #[serde(flatten)]
    watch: Watch,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct Interface {
    name: String,
    pub rx_mbps: Option<f64>,
    pub tx_mbps: Option<f64>,
}

/// Counters that only ever grow. Two readings make a rate.
#[derive(Clone)]
pub struct Counters {
    pub at: Instant,
    cpu: Option<[u64; 8]>,
    network: Vec<(String, (u64, u64))>,
}

impl Counters {
    pub fn read() -> Self {
        let network = read_proc("/proc/net/dev").unwrap_or_default();
        Self {
            at: Instant::now(),
            cpu: read_proc("/proc/stat")
                .and_then(|text| cpu_times(&text))
                .ok(),
            network: interfaces(&network)
                .filter(|(name, _)| is_real(name))
                .filter_map(|(name, bytes)| Some((name.to_owned(), bytes?)))
                .collect(),
        }
    }

    pub fn cpu_since(&self, before: &Self) -> Option<f64> {
        busy_percent(before.cpu.as_ref()?, self.cpu.as_ref()?).map(one_decimal)
    }

    pub fn traffic_since(&self, before: &Self) -> Vec<Interface> {
        let rates = |name: &str, bytes| {
            let (_, old) = before.network.iter().find(|(n, _)| n == name)?;
            mbps(*old, bytes, self.at - before.at)
        };
        self.network
            .iter()
            .map(|(name, bytes)| {
                let rates = rates(name, *bytes);
                Interface {
                    name: name.clone(),
                    rx_mbps: rates.map(|(rx, _)| two_decimals(rx)),
                    tx_mbps: rates.map(|(_, tx)| two_decimals(tx)),
                }
            })
            .collect()
    }
}

/// Finer than the others: most servers are far below 1 Mbit/s.
pub fn two_decimals(n: f64) -> f64 {
    (n * 100.0).round() / 100.0
}

/// Leaves out loopback and everything made by software, such as bridges, bonds, VLANs, tunnels
/// and the ends of container cables: their traffic also passes a real one and would count twice.
fn is_real(name: &str) -> bool {
    const MADE_UP: [&str; 31] = [
        "lo",
        "veth",
        "docker",
        "br-",
        "virbr",
        "vnet",
        "tap",
        "tun",
        "wg",
        "tailscale",
        "zt",
        "cni",
        "flannel",
        "cali",
        "cilium",
        "lxc",
        "lxd",
        "podman",
        "vxlan",
        "geneve",
        "kube",
        "nodelocaldns",
        "dummy",
        "ifb",
        "sit",
        "gre",
        "erspan",
        "ip6",
        "tunl",
        "bond",
        "team",
    ];
    let bridge = name
        .strip_prefix("br")
        .is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit()));
    !(MADE_UP.iter().any(|start| name.starts_with(start)) || bridge || name.contains(['.', ':']))
}

pub struct Meminfo {
    pub total_kb: u64,
    /// None on very old kernels.
    pub available_kb: Option<u64>,
    pub swap_total_kb: u64,
    pub swap_free_kb: u64,
}

impl Meminfo {
    pub fn read() -> Option<Self> {
        Self::parse(&read_proc("/proc/meminfo").ok()?)
    }

    fn parse(text: &str) -> Option<Self> {
        let kb = |field| meminfo_kb(text, field).ok();
        Some(Self {
            total_kb: kb("MemTotal").filter(|kb| *kb > 0)?,
            available_kb: kb("MemAvailable"),
            swap_total_kb: kb("SwapTotal").unwrap_or(0),
            swap_free_kb: kb("SwapFree").unwrap_or(0),
        })
    }

    /// Percent in use.
    pub fn memory(&self) -> Option<f64> {
        percent(self.total_kb, self.available_kb?)
    }

    /// None without swap.
    pub fn swap(&self) -> Option<f64> {
        percent(self.swap_total_kb, self.swap_free_kb)
    }
}

/// The part that is not available.
pub fn percent(total: u64, available: u64) -> Option<f64> {
    (total > 0).then(|| one_decimal(total.saturating_sub(available) as f64 / total as f64 * 100.0))
}

/// Total and available bytes. A disk that hangs, such as one gone bad, takes a thread but not us.
/// None for a mount that is a single file, as inside containers.
pub async fn disk_space(path: &str) -> Result<Option<(u64, u64)>, String> {
    static DISKS: Guard<Result<Option<(u64, u64)>, String>> = Guard::new();
    let owned = path.to_owned();
    let work = move || {
        if !Path::new(&owned).is_dir() {
            return Ok(None);
        }
        space(&owned).map(Some).map_err(|e| e.to_string())
    };
    DISKS.run(path, DISK_TIMEOUT, work).await?
}

async fn disks(watches: &Watches<'_>, notes: &mut Notes) -> Vec<Disk> {
    let list = mounts(&read_proc("/proc/mounts").unwrap_or_default());
    let mut tasks = JoinSet::new();
    for mount in list.into_iter().take(MAX_DISKS) {
        tasks.spawn(async move {
            let space = disk_space(&mount.path).await;
            (mount.path, space)
        });
    }
    let mut disks = vec![];
    let mut silent = vec![];
    while let Some(done) = tasks.join_next().await {
        let Ok((path, space)) = done else { continue };
        let space = match space {
            Ok(None) => continue,
            Ok(space) => space.filter(|(total, _)| *total > 0),
            Err(_) => {
                silent.push(path.clone());
                None
            }
        };
        disks.push(Disk {
            total_mb: space.map(|(total, _)| total >> 20),
            available_mb: space.map(|(_, available)| available >> 20),
            used_percent: space.and_then(|(total, available)| percent(total, available)),
            watch: watches.item("disk", &[&path]),
            path,
        });
    }
    disks.sort_by(|a, b| a.path.cmp(&b.path));
    if !silent.is_empty() {
        silent.sort();
        let list = silent.join(", ");
        notes.insert(
            "usage",
            format!("These disks did not answer and may be broken or disconnected: {list}."),
        );
    }
    disks
}

pub async fn usage(
    before: Option<&Counters>,
    now: &Counters,
    watches: &Watches<'_>,
    notes: &mut Notes,
) -> Usage {
    let memory = Meminfo::read();
    let memory = memory.as_ref();
    let load = read_proc("/proc/loadavg").unwrap_or_default();
    let mut load = load.split_whitespace().map(|n| n.parse().ok());
    let total_mb = memory.map(|m| m.total_kb / 1024);
    let swap_mb = memory.map(|m| m.swap_total_kb / 1024);
    let least = total_mb.map(|total| least_memory(total).to_string());
    let least: Vec<&str> = least.as_deref().into_iter().collect();
    let swap_watch = if swap_mb.unwrap_or(0) > 0 {
        watches.item("swap", &[])
    } else {
        watches.only_watched(|kind| matches!(kind, Kind::Swap(_)))
    };
    let disks = disks(watches, notes).await;
    if memory.is_none() {
        notes.insert("usage", format!("Memory and processor use {POOR}"));
    }
    Usage {
        cpu: before.and_then(|before| now.cpu_since(before)),
        cores: std::thread::available_parallelism().map_or(1, usize::from),
        load: [(); 3].map(|()| load.next().flatten()),
        memory: Memory {
            total_mb,
            available_mb: memory.and_then(|m| m.available_kb).map(|kb| kb / 1024),
        },
        swap: Swap {
            total_mb: swap_mb,
            used_mb: memory.map(|m| m.swap_total_kb.saturating_sub(m.swap_free_kb) / 1024),
        },
        disks,
        network: before.map_or_else(Vec::new, |before| now.traffic_since(before)),
        cpu_watch: watches.item("cpu", &[]),
        memory_watch: watches.item("memory", &least),
        swap_watch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_real_interfaces() {
        for real in ["eth0", "ens3", "enp1s0f1", "wlan0", "venet0", "eno1"] {
            assert!(is_real(real), "{real}");
        }
        for made_up in [
            "lo",
            "docker0",
            "br-1a2b",
            "br0",
            "veth12@if3",
            "wg0",
            "tun0",
            "eth0.100",
            "bond0",
        ] {
            assert!(!is_real(made_up), "{made_up}");
        }
    }

    #[test]
    fn makes_rates_of_two_readings() {
        let at = Instant::now();
        let reading = |at, cpu, eth0: (u64, u64)| Counters {
            at,
            cpu: Some([cpu, 0, 0, 100, 0, 0, 0, 0]),
            network: vec![("eth0".into(), eth0), ("eth1".into(), (cpu, cpu))],
        };
        let before = reading(at, 0, (0, 500));
        let mut after = reading(at + Duration::from_secs(8), 100, (1_500_000, 0));
        after.network.push(("new".into(), (1, 1)));
        assert_eq!(after.cpu_since(&before), Some(100.0));
        let traffic = after.traffic_since(&before);
        // A counter that went back says nothing.
        assert_eq!((traffic[0].rx_mbps, traffic[0].tx_mbps), (None, None));
        assert_eq!(traffic[1].rx_mbps, Some(0.0));
        assert_eq!(traffic[2].rx_mbps, None);
        let mut later = reading(at + Duration::from_secs(8), 1, (1_500_000, 500));
        later.cpu = None;
        assert_eq!(later.traffic_since(&before)[0].rx_mbps, Some(1.5));
        assert_eq!(later.cpu_since(&before), None);
    }

    #[test]
    fn reads_memory() {
        let text = "MemTotal: 1000 kB\nMemAvailable: 250 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n";
        let memory = Meminfo::parse(text).unwrap();
        assert_eq!((memory.memory(), memory.swap()), (Some(75.0), None));
        assert!(Meminfo::parse("").is_none());
        assert_eq!(percent(3, 2), Some(33.3));
    }
}
