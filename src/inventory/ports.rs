//! Ports that programs on this server listen on.
use super::{programs, watch::Watch};
use crate::{
    checks::system::read_proc,
    discover::{LISTEN, Socket, clean, socket},
};
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io::{self, BufRead, BufReader},
    net::{IpAddr, SocketAddr},
    ops::RangeInclusive,
};

/// A UDP socket that is not connected to anyone, in /proc/net/udp.
const UNCONNECTED: &str = "07";
const MAX_PORTS: usize = 500;

#[derive(Debug, Serialize)]
pub struct Port {
    port: u16,
    protocol: &'static str,
    address: IpAddr,
    program: Option<String>,
    public: bool,
    #[serde(flatten)]
    pub watch: Watch,
}

impl Port {
    pub fn addr(&self) -> SocketAddr {
        SocketAddr::new(self.address, self.port)
    }

    pub fn is_tcp(&self) -> bool {
        self.protocol == "tcp"
    }
}

/// The error is only for whether it worked at all.
pub fn scan() -> io::Result<Vec<Port>> {
    let mut sockets = vec![];
    let ephemeral = read_proc("/proc/sys/net/ipv4/ip_local_port_range");
    let ephemeral = range(&ephemeral.unwrap_or_default());
    for (at, (file, protocol)) in [
        ("tcp", "tcp"),
        ("tcp6", "tcp"),
        ("udp", "udp"),
        ("udp6", "udp"),
    ]
    .into_iter()
    .enumerate()
    {
        let file = match File::open(format!("/proc/net/{file}")) {
            Ok(file) => file,
            Err(e) if at == 0 => return Err(e),
            // Without IPv6, for example.
            Err(_) => continue,
        };
        // Line by line: a busy server has a hundred thousand connections.
        let lines = BufReader::new(file).lines().map_while(Result::ok);
        let found = lines.filter_map(|line| listens(&line, protocol, &ephemeral));
        sockets.extend(found.take(MAX_PORTS).map(|socket| (protocol, socket)));
    }
    let wanted = sockets.iter().map(|(_, socket)| socket.inode);
    let owners = owners(wanted.filter(|inode| *inode != 0).collect());
    Ok(merge(sockets, &owners))
}

/// The ports that clients get. 32768 to 60999 by default.
fn range(text: &str) -> RangeInclusive<u16> {
    let mut numbers = text.split_whitespace().map(|n| n.parse().ok());
    match (numbers.next().flatten(), numbers.next().flatten()) {
        (Some(from), Some(to)) => from..=to,
        _ => 32768..=60999,
    }
}

/// UDP does not tell a server from a client that waits for an answer, so a program's socket on a
/// port from the range for clients is taken for a client. The kernel's own, such as WireGuard's,
/// are servers.
fn listens(line: &str, protocol: &str, ephemeral: &RangeInclusive<u16>) -> Option<Socket> {
    if protocol == "tcp" {
        return socket(line, LISTEN);
    }
    socket(line, UNCONNECTED)
        .filter(|socket| socket.inode == 0 || !ephemeral.contains(&socket.addr.port()))
}

/// The name of the program that holds each socket.
fn owners(mut wanted: HashSet<u64>) -> HashMap<u64, String> {
    let mut owners = HashMap::new();
    let mut pids: Vec<u32> = programs::pids().map(Iterator::collect).unwrap_or_default();
    // systemd also holds the sockets of services that it starts on demand. Ask it last.
    pids.sort_by_key(|pid| (*pid == 1, *pid));
    for pid in pids {
        if wanted.is_empty() {
            break;
        }
        let Ok(files) = fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        let links = files
            .flatten()
            .filter_map(|file| fs::read_link(file.path()).ok());
        let held: Vec<u64> = links
            .filter_map(|link| inode(link.to_str()?))
            .filter(|inode| wanted.remove(inode))
            .collect();
        if held.is_empty() {
            continue;
        }
        let name = fs::read(format!("/proc/{pid}/comm")).unwrap_or_default();
        let name = clean(&String::from_utf8_lossy(&name));
        if !name.is_empty() {
            owners.extend(held.into_iter().map(|inode| (inode, name.clone())));
        }
    }
    owners
}

/// The number in "socket:[123]".
fn inode(link: &str) -> Option<u64> {
    link.strip_prefix("socket:[")?
        .strip_suffix(']')?
        .parse()
        .ok()
}

/// One line for each port and program. "Every address" and "only this server" exist in IPv4 and
/// IPv6, and most programs use both; the IPv4 one is kept.
fn merge(sockets: Vec<(&'static str, Socket)>, owners: &HashMap<u64, String>) -> Vec<Port> {
    let mut ports = BTreeMap::new();
    for (protocol, socket) in sockets {
        let (ip, port) = (socket.addr.ip(), socket.addr.port());
        let program = owners.get(&socket.inode).cloned();
        let place = match ip {
            ip if ip.is_unspecified() => "any".to_owned(),
            ip if ip == IpAddr::from([127, 0, 0, 1]) || ip.is_ipv6() && ip.is_loopback() => {
                "local".to_owned()
            }
            ip => ip.to_string(),
        };
        let entry = Port {
            port,
            protocol,
            address: ip,
            public: !ip.is_loopback(),
            program: program.clone(),
            watch: Watch::default(),
        };
        match ports.entry((port, protocol, place, program)) {
            std::collections::btree_map::Entry::Vacant(vacant) => _ = vacant.insert(entry),
            std::collections::btree_map::Entry::Occupied(mut old) if ip.is_ipv4() => {
                old.insert(entry);
            }
            _ => {}
        }
    }
    ports.into_values().take(MAX_PORTS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TCP: &str = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 100 1 0000000000000000 100 0 0 10 0
   1: 0100007F:1538 00000000:0000 0A 00000000:00000000 00:00000000 00000000   113        0 101 1 0000000000000000 100 0 0 10 0
   2: 0A00000A:0016 0B00000A:C350 01 00000000:00000000 00:00000000 00000000     0        0 102 1 0000000000000000 100 0 0 10 0
   3: 3500007F:0035 00000000:0000 0A 00000000:00000000 00:00000000 00000000   101        0 103 1 0000000000000000 100 0 0 10 0
";
    const TCP6: &str = "\
   0: 00000000000000000000000000000000:0016 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 104 1 0000000000000000 100 0 0 10 0
   1: 00000000000000000000000000000000:C000 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 105 1 0000000000000000 100 0 0 10 0
";
    const UDP: &str = "\
  100: 00000000:0044 00000000:0000 07 00000000:00000000 00:00000000 00000000     0        0 200 2 0000000000000000 0
  101: 00000000:D431 00000000:0000 07 00000000:00000000 00:00000000 00000000     0        0 201 2 0000000000000000 0
  102: 00000000:CA6C 00000000:0000 07 00000000:00000000 00:00000000 00000000     0        0 0 2 0000000000000000 0
  103: 0A00000A:9C40 08080808:0035 01 00000000:00000000 00:00000000 00000000     0        0 203 2 0000000000000000 0
";

    #[test]
    fn lists_ports_that_listen() {
        let ephemeral = range("32768\t60999\n");
        let mut sockets = vec![];
        for (text, protocol) in [(TCP, "tcp"), (TCP6, "tcp"), (UDP, "udp")] {
            let found = text
                .lines()
                .filter_map(|line| listens(line, protocol, &ephemeral));
            sockets.extend(found.map(|socket| (protocol, socket)));
        }
        let owners = HashMap::from([
            (100, "sshd".to_owned()),
            (104, "sshd".to_owned()),
            (101, "postgres".to_owned()),
        ]);
        let seen: Vec<_> = merge(sockets, &owners)
            .into_iter()
            .map(|p| {
                (
                    p.port,
                    p.protocol,
                    p.address.to_string(),
                    p.program,
                    p.public,
                )
            })
            .collect();
        let program = |name: &str| Some(name.to_owned());
        assert_eq!(
            seen,
            [
                (22, "tcp", "0.0.0.0".to_owned(), program("sshd"), true),
                (53, "tcp", "127.0.0.53".to_owned(), None, false),
                (68, "udp", "0.0.0.0".to_owned(), None, true),
                (
                    5432,
                    "tcp",
                    "127.0.0.1".to_owned(),
                    program("postgres"),
                    false
                ),
                (49152, "tcp", "::".to_owned(), None, true),
                (51820, "udp", "0.0.0.0".to_owned(), None, true),
            ]
        );
    }

    #[test]
    fn reads_small_things() {
        assert_eq!(inode("socket:[123]"), Some(123));
        assert_eq!(inode("/dev/null"), None);
        assert_eq!(range(""), 32768..=60999);
        assert_eq!(range("1024 65535"), 1024..=65535);
    }
}
