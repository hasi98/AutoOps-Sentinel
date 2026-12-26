//! CPU, swap, inodes, network traffic, temperature and GPU.
use super::{
    first_line, outcome,
    system::{blocking, meminfo_kb, read_proc},
    unhealthy,
};
use crate::{config::*, exec, model::Outcome};
use std::{fs, path::Path, time::Duration};
use tokio::time::{Instant, sleep};

/// Time between the two readings of a counter that only ever grows.
const SAMPLE: Duration = Duration::from_secs(1);

pub async fn cpu(cfg: &Cpu) -> Outcome {
    match cpu_used().await {
        Ok(used) => {
            let detail = format!(
                "CPU used {used:.1}%, threshold {:.1}%",
                cfg.max_used_percent
            );
            outcome(used <= cfg.max_used_percent, detail, Some(used))
        }
        Err(e) => unhealthy(e),
    }
}

async fn cpu_used() -> Result<f64, String> {
    let read = || read_proc("/proc/stat").and_then(|text| cpu_times(&text));
    let before = read()?;
    sleep(SAMPLE).await;
    busy_percent(&before, &read()?).ok_or_else(|| "/proc/stat did not change".into())
}

/// user, nice, system, idle, iowait, irq, softirq, steal.
/// The guest columns that follow are already counted in user and nice.
pub(crate) fn cpu_times(stat: &str) -> Result<[u64; 8], String> {
    let line = stat
        .lines()
        .find_map(|line| line.strip_prefix("cpu "))
        .ok_or("no cpu line in /proc/stat")?;
    let mut times = [0; 8];
    let mut fields = line.split_whitespace();
    for time in &mut times {
        *time = fields
            .next()
            .and_then(|field| field.parse().ok())
            .ok_or("unexpected cpu line in /proc/stat")?;
    }
    Ok(times)
}

pub(crate) fn busy_percent(before: &[u64; 8], after: &[u64; 8]) -> Option<f64> {
    // The kernel lets some of these, notably iowait, step back a little.
    let spent = |i: usize| after[i].saturating_sub(before[i]);
    let total: u64 = (0..8).map(spent).sum();
    let idle = spent(3) + spent(4);
    (total > 0).then(|| (total - idle) as f64 / total as f64 * 100.0)
}

pub fn swap(cfg: &Swap) -> Outcome {
    read_proc("/proc/meminfo")
        .and_then(|text| judge_swap(cfg, &text))
        .unwrap_or_else(unhealthy)
}

fn judge_swap(cfg: &Swap, meminfo: &str) -> Result<Outcome, String> {
    let total = meminfo_kb(meminfo, "SwapTotal")?;
    let free = meminfo_kb(meminfo, "SwapFree")?;
    if total == 0 {
        return Ok(outcome(true, "no swap configured".into(), None));
    }
    let used = total.saturating_sub(free) as f64 / total as f64 * 100.0;
    let detail = format!(
        "swap used {used:.1}%, threshold {:.1}%",
        cfg.max_used_percent
    );
    Ok(outcome(used <= cfg.max_used_percent, detail, Some(used)))
}

pub async fn inode(name: &str, cfg: &Inode, timeout: Duration) -> Outcome {
    let cfg = cfg.clone();
    blocking(name, timeout, move || match inodes(&cfg.path) {
        Ok((total, available)) => judge_inodes(&cfg, total, available),
        Err(e) => unhealthy(format!("{}: {e}", cfg.path)),
    })
    .await
}

/// Total inodes, and those available to unprivileged users.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // The width differs between targets.
fn inodes(path: &str) -> std::io::Result<(u64, u64)> {
    let stat = nix::sys::statvfs::statvfs(path)?;
    Ok((stat.files() as u64, stat.files_available() as u64))
}

#[cfg(not(unix))]
fn inodes(_: &str) -> std::io::Result<(u64, u64)> {
    Err(std::io::ErrorKind::Unsupported.into())
}

fn judge_inodes(cfg: &Inode, total: u64, available: u64) -> Outcome {
    if total == 0 {
        let detail = format!("{}: this filesystem has no inode limit", cfg.path);
        return outcome(true, detail, None);
    }
    let used = total.saturating_sub(available) as f64 / total as f64 * 100.0;
    let detail = format!(
        "{} inodes used {used:.1}%, threshold {:.1}%",
        cfg.path, cfg.max_used_percent
    );
    outcome(used <= cfg.max_used_percent, detail, Some(used))
}

pub async fn network(cfg: &Network) -> Outcome {
    match traffic(&cfg.interface).await {
        Ok((rx, tx)) => judge_network(cfg, rx, tx),
        Err(e) => unhealthy(e),
    }
}

/// Megabits per second received and sent.
async fn traffic(interface: &str) -> Result<(f64, f64), String> {
    let read = || {
        let bytes = interface_bytes(&read_proc("/proc/net/dev")?, interface)?;
        Ok::<_, String>((bytes, Instant::now()))
    };
    let (mut before, mut at) = read()?;
    for _ in 0..3 {
        sleep(SAMPLE).await;
        let (after, now) = read()?;
        if let Some(rates) = mbps(before, after, now - at) {
            return Ok(rates);
        }
        // The counters started over (the interface was recreated, say), so measure again from here.
        (before, at) = (after, now);
    }
    Err(format!("{interface}: traffic counters keep resetting"))
}

/// Every interface in /proc/net/dev with its bytes received and sent since it came up.
pub(crate) fn interfaces(net_dev: &str) -> impl Iterator<Item = (&str, Option<(u64, u64)>)> {
    net_dev.lines().filter_map(|line| {
        // An alias such as eth0:1 has a colon of its own.
        let (name, counters) = line.rsplit_once(':')?;
        let column = |i| counters.split_whitespace().nth(i)?.parse().ok();
        Some((name.trim(), column(0).zip(column(8))))
    })
}

fn interface_bytes(net_dev: &str, interface: &str) -> Result<(u64, u64), String> {
    let Some((_, bytes)) = interfaces(net_dev).find(|(name, _)| *name == interface) else {
        let names: Vec<_> = interfaces(net_dev).map(|(name, _)| name).collect();
        return Err(format!(
            "no network interface {interface:?}, available: {}",
            names.join(", ")
        ));
    };
    bytes.ok_or_else(|| format!("unexpected /proc/net/dev line for {interface}"))
}

/// None when a counter went backwards.
pub(crate) fn mbps(before: (u64, u64), after: (u64, u64), elapsed: Duration) -> Option<(f64, f64)> {
    let rate = |before, after: u64| {
        Some(after.checked_sub(before)? as f64 * 8.0 / 1e6 / elapsed.as_secs_f64())
    };
    Some((rate(before.0, after.0)?, rate(before.1, after.1)?))
}

fn judge_network(cfg: &Network, rx: f64, tx: f64) -> Outcome {
    let describe = |verb, rate, limit: Option<f64>| {
        let limit = limit
            .map(|limit| format!(", threshold {limit:.1} Mbps"))
            .unwrap_or_default();
        format!("{verb} {rate:.1} Mbps{limit}")
    };
    let detail = format!(
        "{} {}; {}",
        cfg.interface,
        describe("receiving", rx, cfg.max_rx_mbps),
        describe("sending", tx, cfg.max_tx_mbps)
    );
    let healthy = within(rx, cfg.max_rx_mbps) && within(tx, cfg.max_tx_mbps);
    outcome(healthy, detail, Some(rx.max(tx)))
}

fn within(value: f64, limit: Option<f64>) -> bool {
    limit.is_none_or(|limit| value <= limit)
}

pub async fn temperature(name: &str, cfg: &Temperature, timeout: Duration) -> Outcome {
    let cfg = cfg.clone();
    // Some drivers ask slow hardware for each reading.
    blocking(name, timeout, move || {
        judge_temperature(&cfg, &sensors(Path::new("/sys/class")))
    })
    .await
}

struct Sensor {
    name: String,
    /// None when it cannot be read or the reading makes no sense.
    celsius: Option<f64>,
}

/// Every temperature sensor under /sys/class, sorted by name.
fn sensors(class: &Path) -> Vec<Sensor> {
    let mut found = Vec::new();
    for chip in list(&class.join("hwmon")) {
        let dir = class.join("hwmon").join(&chip);
        let chip = read_line(&dir.join("name")).unwrap_or(chip);
        for file in list(&dir) {
            let Some(id) = file
                .strip_suffix("_input")
                .filter(|id| id.starts_with("temp"))
            else {
                continue;
            };
            let label = read_line(&dir.join(format!("{id}_label")));
            found.push(Sensor {
                name: format!("{chip} {}", label.as_deref().unwrap_or(id)),
                celsius: celsius(&dir.join(&file)),
            });
        }
    }
    for zone in list(&class.join("thermal")) {
        if !zone.starts_with("thermal_zone") {
            continue;
        }
        let dir = class.join("thermal").join(&zone);
        found.push(Sensor {
            celsius: celsius(&dir.join("temp")),
            name: read_line(&dir.join("type")).unwrap_or(zone),
        });
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

/// Names in a directory; none if it cannot be read.
fn list(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect()
}

fn read_line(path: &Path) -> Option<String> {
    let line = first_line(&fs::read_to_string(path).ok()?);
    (!line.is_empty()).then_some(line)
}

fn celsius(path: &Path) -> Option<f64> {
    let degrees = read_line(path)?.parse::<f64>().ok()? / 1000.0;
    // Unconnected inputs report values such as -128, 127 or 255.
    (degrees > -55.0 && degrees < 125.0).then_some(degrees)
}

fn judge_temperature(cfg: &Temperature, sensors: &[Sensor]) -> Outcome {
    if sensors.is_empty() {
        return unhealthy(
            "this machine exposes no temperature sensors (normal for a cloud or virtual machine)",
        );
    }
    let wanted = cfg.sensor.to_lowercase();
    let matching: Vec<_> = sensors
        .iter()
        .filter(|sensor| sensor.name.to_lowercase().contains(&wanted))
        .collect();
    let names = |sensors: &mut dyn Iterator<Item = &Sensor>| {
        let mut names: Vec<_> = sensors.map(|sensor| sensor.name.as_str()).collect();
        names.dedup();
        names.join(", ")
    };
    if matching.is_empty() {
        return unhealthy(format!(
            "no temperature sensor matches {:?}, available: {}",
            cfg.sensor,
            names(&mut sensors.iter())
        ));
    }
    let hottest = matching
        .iter()
        .filter_map(|sensor| Some((&sensor.name, sensor.celsius?)))
        .max_by(|a, b| a.1.total_cmp(&b.1));
    let Some((name, degrees)) = hottest else {
        return unhealthy(format!(
            "no usable temperature reading from {}",
            names(&mut matching.into_iter())
        ));
    };
    let detail = format!("{name} {degrees:.1}°C, threshold {:.1}°C", cfg.max_celsius);
    outcome(degrees <= cfg.max_celsius, detail, Some(degrees))
}

pub async fn gpu(cfg: &Gpu, timeout: Duration) -> Outcome {
    let args = [
        "--query-gpu=index,name,temperature.gpu,utilization.gpu,memory.used,memory.total",
        "--format=csv,noheader,nounits",
    ];
    let out = exec::run("nvidia-smi", &args, timeout).await;
    if out.ok() {
        return judge_gpus(cfg, &out.text);
    }
    if out.error == exec::not_installed("nvidia-smi") {
        return unhealthy(format!("{} (it comes with the NVIDIA driver)", out.error));
    }
    let said = first_line(&out.text);
    let separator = if said.is_empty() { "" } else { ": " };
    unhealthy(format!("nvidia-smi: {}{separator}{said}", out.error))
}

#[derive(Debug, Clone, PartialEq)]
enum Reading {
    Value(f64),
    /// This card does not measure it.
    Unsupported,
    /// What nvidia-smi printed instead, such as "ERR!".
    Failed(String),
}

impl Reading {
    fn parse(text: &str) -> Self {
        match text.trim().trim_matches(['[', ']']) {
            "N/A" | "Not Supported" => Self::Unsupported,
            text => match text.parse::<f64>() {
                Ok(value) if value.is_finite() => Self::Value(value),
                _ => Self::Failed(text.to_owned()),
            },
        }
    }

    fn value(&self) -> Option<f64> {
        match self {
            Self::Value(value) => Some(*value),
            _ => None,
        }
    }
}

struct Card {
    name: String,
    celsius: Reading,
    used: Reading,
    memory: Reading,
}

impl Card {
    /// Parses "0, NVIDIA T4, 45, 12, 1024, 16384". Anything else, such as a warning, is None.
    fn parse(line: &str) -> Option<Self> {
        // From the right, so that a comma in the product name does no harm.
        let mut fields = line.rsplitn(5, ',');
        let total = Reading::parse(fields.next()?);
        let used = Reading::parse(fields.next()?);
        let busy = Reading::parse(fields.next()?);
        let celsius = Reading::parse(fields.next()?);
        let (index, name) = fields.next()?.split_once(',')?;
        let index: u32 = index.trim().parse().ok()?;
        let memory = match (used, total) {
            (Reading::Value(_), Reading::Value(0.0)) => Reading::Unsupported,
            (Reading::Value(used), Reading::Value(total)) => Reading::Value(used / total * 100.0),
            (Reading::Value(_), other) | (other, _) => other,
        };
        Some(Self {
            name: format!("GPU {index} ({})", name.trim()),
            celsius,
            used: busy,
            memory,
        })
    }

    fn readings<'a>(
        &'a self,
        cfg: &Gpu,
    ) -> [(&'static str, &'static str, &'a Reading, Option<f64>); 3] {
        [
            ("temperature", "°C", &self.celsius, cfg.max_celsius),
            ("used", "%", &self.used, cfg.max_used_percent),
            ("memory used", "%", &self.memory, cfg.max_memory_percent),
        ]
    }

    fn healthy(&self, cfg: &Gpu) -> bool {
        self.readings(cfg)
            .into_iter()
            .all(|(_, _, reading, limit)| match reading {
                Reading::Value(value) => within(*value, limit),
                Reading::Unsupported => true,
                Reading::Failed(_) => limit.is_none(),
            })
    }

    /// The readings that have a limit.
    fn describe(&self, cfg: &Gpu) -> String {
        let parts: Vec<_> = self
            .readings(cfg)
            .into_iter()
            .filter_map(|(what, unit, reading, limit)| {
                let limit = limit?;
                Some(match reading {
                    Reading::Value(value) => {
                        format!("{what} {value:.1}{unit}, threshold {limit:.1}{unit}")
                    }
                    Reading::Unsupported => format!("{what} not reported by this card"),
                    Reading::Failed(text) => format!("{what} could not be read ({text})"),
                })
            })
            .collect();
        format!("{} {}", self.name, parts.join("; "))
    }
}

fn judge_gpus(cfg: &Gpu, output: &str) -> Outcome {
    let cards: Vec<_> = output.lines().filter_map(Card::parse).collect();
    let by_heat = |a: &&Card, b: &&Card| {
        let heat = |card: &Card| card.celsius.value().unwrap_or(f64::NEG_INFINITY);
        heat(a).total_cmp(&heat(b))
    };
    let Some(hottest) = cards.iter().max_by(by_heat) else {
        return unhealthy(format!(
            "nvidia-smi listed no cards: {}",
            first_line(output)
        ));
    };
    let metric = hottest.celsius.value();

    // A limit that no card can ever reach would look healthy forever.
    for (i, (what, _, _, limit)) in hottest.readings(cfg).into_iter().enumerate() {
        let unsupported = |card: &Card| *card.readings(cfg)[i].2 == Reading::Unsupported;
        if limit.is_some() && cards.iter().all(unsupported) {
            let detail = format!(
                "{}: {what} is not reported by this card, so remove that limit",
                hottest.name
            );
            return outcome(false, detail, metric);
        }
    }

    let failing: Vec<_> = cards
        .iter()
        .filter(|card| !card.healthy(cfg))
        .map(|card| card.describe(cfg))
        .collect();
    if !failing.is_empty() {
        return outcome(false, failing.join("; "), metric);
    }
    let others = match cards.len() {
        1 => String::new(),
        count => format!(" (hottest of {count} cards, all within limits)"),
    };
    outcome(true, hottest.describe(cfg) + &others, metric)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_cpu() {
        let stat = "cpu  100 10 50 800 40 0 5 5 60 10\ncpu0 1 2 3 4 5 6 7 8 9 10\nintr 1\n";
        let before = cpu_times(stat).unwrap();
        assert_eq!(before, [100, 10, 50, 800, 40, 0, 5, 5]);
        // 20 user (all of it guest), 5 steal, 70 idle, 5 iowait.
        let after = cpu_times("cpu  120 10 50 870 45 0 5 10 80 10\n").unwrap();
        assert_eq!(busy_percent(&before, &after), Some(25.0));
        assert_eq!(busy_percent(&before, &before), None);
        // iowait going backwards.
        let after = [110, 10, 50, 890, 30, 0, 5, 5];
        assert_eq!(busy_percent(&before, &after), Some(10.0));

        assert!(cpu_times("cpu0 1 2 3 4 5 6 7 8\n").is_err());
        assert!(cpu_times("cpu  1 2 x 4 5 6 7 8\n").is_err());
        assert!(cpu_times("cpu  1 2 3\n").is_err());
    }

    #[test]
    fn judges_swap() {
        let cfg = Swap {
            max_used_percent: 50.0,
        };
        let judge = |text| judge_swap(&cfg, text).unwrap();
        let out = judge("SwapCached: 9 kB\nSwapTotal:    2000 kB\nSwapFree:     500 kB\n");
        assert_eq!((out.healthy, out.metric), (false, Some(75.0)));
        assert_eq!(out.detail, "swap used 75.0%, threshold 50.0%");
        assert!(judge("SwapTotal: 2000 kB\nSwapFree: 1000 kB\n").healthy);
        let out = judge("SwapTotal: 0 kB\nSwapFree: 0 kB\n");
        assert_eq!(
            (out.healthy, out.detail.as_str()),
            (true, "no swap configured")
        );
        assert!(judge_swap(&cfg, "MemTotal: 1 kB\n").is_err());
    }

    #[test]
    fn judges_inodes() {
        let cfg = Inode {
            path: "/".into(),
            max_used_percent: 90.0,
        };
        let out = judge_inodes(&cfg, 1000, 50);
        assert_eq!((out.healthy, out.metric), (false, Some(95.0)));
        assert_eq!(out.detail, "/ inodes used 95.0%, threshold 90.0%");
        assert!(judge_inodes(&cfg, 1000, 100).healthy);
        let out = judge_inodes(&cfg, 0, 0);
        assert!(out.healthy && out.detail.contains("no inode limit"));
    }

    const NET_DEV: &str = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 5000      50    0    0    0     0          0         0     5000      50    0    0    0     0       0          0
  eth0:1000000 900    0    0    0     0          0         0  2000000     800    0    0    0     0       0          0
eth0:1: 7 1 0 0 0 0 0 0 8 1 0 0 0 0 0 0
";

    #[test]
    fn measures_traffic() {
        assert_eq!(interface_bytes(NET_DEV, "eth0"), Ok((1_000_000, 2_000_000)));
        assert_eq!(interface_bytes(NET_DEV, "eth0:1"), Ok((7, 8)));
        assert_eq!(
            interface_bytes(NET_DEV, "wlan0"),
            Err(r#"no network interface "wlan0", available: lo, eth0, eth0:1"#.into())
        );
        assert!(interface_bytes("eth0: 1 2\n", "eth0").is_err());

        let two = Duration::from_secs(2);
        assert_eq!(mbps((0, 0), (1_000_000, 250_000), two), Some((4.0, 1.0)));
        assert_eq!(mbps((10, 0), (5, 10), two), None);
        assert_eq!(mbps((0, 10), (5, 5), two), None);
    }

    #[test]
    fn judges_traffic() {
        let mut cfg = Network {
            interface: "eth0".into(),
            max_rx_mbps: Some(100.0),
            max_tx_mbps: None,
        };
        let out = judge_network(&cfg, 100.0, 250.0);
        assert_eq!((out.healthy, out.metric), (true, Some(250.0)));
        assert_eq!(
            out.detail,
            "eth0 receiving 100.0 Mbps, threshold 100.0 Mbps; sending 250.0 Mbps"
        );
        assert!(!judge_network(&cfg, 101.0, 0.0).healthy);
        cfg.max_tx_mbps = Some(200.0);
        assert!(!judge_network(&cfg, 0.0, 250.0).healthy);
    }

    #[test]
    fn reads_temperatures() {
        let root = tempfile::tempdir().unwrap();
        let judge = |sensor: &str| {
            let cfg = Temperature {
                max_celsius: 80.0,
                sensor: sensor.into(),
            };
            judge_temperature(&cfg, &sensors(root.path()))
        };
        assert!(judge("").detail.contains("exposes no temperature sensors"));

        for (file, text) in [
            ("hwmon/hwmon0/name", "coretemp\n"),
            ("hwmon/hwmon0/temp1_input", "85500\n"),
            ("hwmon/hwmon0/temp1_label", "Package id 0\n"),
            ("hwmon/hwmon0/temp1_max", "100000\n"),
            ("hwmon/hwmon0/fan1_input", "99000\n"),
            ("hwmon/hwmon1/name", "nvme\n"),
            ("hwmon/hwmon1/temp1_input", "40850\n"),
            ("hwmon/hwmon2/name", "nct6775\n"),
            ("hwmon/hwmon2/temp3_input", "127000\n"),
            ("thermal/thermal_zone0/type", "x86_pkg_temp\n"),
            ("thermal/thermal_zone0/temp", "61000\n"),
            ("thermal/cooling_device0/type", "Processor\n"),
        ] {
            let path = root.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let out = judge("");
        assert_eq!((out.healthy, out.metric), (false, Some(85.5)));
        assert_eq!(out.detail, "coretemp Package id 0 85.5°C, threshold 80.0°C");
        let out = judge("NVMe");
        assert!(out.healthy);
        assert_eq!(out.detail, "nvme temp1 40.9°C, threshold 80.0°C");
        assert_eq!(judge("x86_pkg").metric, Some(61.0));
        assert_eq!(
            judge("nct").detail,
            "no usable temperature reading from nct6775 temp3"
        );
        assert_eq!(
            judge("disk").detail,
            "no temperature sensor matches \"disk\", available: \
             coretemp Package id 0, nct6775 temp3, nvme temp1, x86_pkg_temp"
        );
    }

    #[test]
    fn judges_gpus() {
        let heat = Gpu {
            max_celsius: Some(80.0),
            max_used_percent: None,
            max_memory_percent: None,
        };
        let two = "0, NVIDIA GeForce RTX 3080, 45, 12, 1024, 10240\n1, Tesla T4, 71, [N/A], 8192, 16384\n";
        let out = judge_gpus(&heat, two);
        assert_eq!((out.healthy, out.metric), (true, Some(71.0)));
        assert_eq!(
            out.detail,
            "GPU 1 (Tesla T4) temperature 71.0°C, threshold 80.0°C (hottest of 2 cards, all within limits)"
        );

        let memory = Gpu {
            max_celsius: None,
            max_used_percent: Some(5.0),
            max_memory_percent: Some(60.0),
        };
        let out = judge_gpus(&memory, two);
        assert_eq!((out.healthy, out.metric), (false, Some(71.0)));
        assert_eq!(
            out.detail,
            "GPU 0 (NVIDIA GeForce RTX 3080) used 12.0%, threshold 5.0%; memory used 10.0%, threshold 60.0%"
        );

        let out = judge_gpus(&memory, "0, Tesla T4, 50, [Not Supported], 1, 2\n");
        assert!(!out.healthy && out.detail.contains("remove that limit"));
        let out = judge_gpus(&heat, "0, Tesla T4, ERR!, 0, 1, 2\n");
        assert!(!out.healthy && out.detail.ends_with("could not be read (ERR!)"));
        let out = judge_gpus(&heat, "No devices were found\n");
        assert_eq!(
            out.detail,
            "nvidia-smi listed no cards: No devices were found"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn runs_on_this_machine() {
        let max_used_percent = 100.0;
        let timeout = Duration::from_secs(10);
        let path = "/".into();
        let network_cfg = Network {
            interface: "lo".into(),
            max_rx_mbps: Some(1e9),
            max_tx_mbps: None,
        };
        let inode_cfg = Inode {
            path,
            max_used_percent,
        };
        for out in [
            cpu(&Cpu { max_used_percent }).await,
            swap(&Swap { max_used_percent }),
            inode("i", &inode_cfg, timeout).await,
            network(&network_cfg).await,
        ] {
            assert!(out.healthy, "{}", out.detail);
        }
    }
}
