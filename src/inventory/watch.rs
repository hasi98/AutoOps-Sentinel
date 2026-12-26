//! Which checks cover something, and the command that would add one.
use crate::{
    config::{Common, Kind},
    discover::{covers, database_args},
    edit::{self, New, file::quote},
};
use serde::Serialize;
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
};

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Watch {
    pub watched: Vec<String>,
    pub add: Option<String>,
}

pub struct Watches<'a> {
    pub checks: &'a [(Common, Kind)],
    /// The config file, named in commands when it isn't the usual one.
    pub config: &'a Path,
}

/// What may be suggested for a service.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Offer {
    /// Alert and restart.
    Fix,
    /// Restarting it by itself could break more than it fixes.
    AlertOnly,
    /// Such as a job that runs and ends: a check would always fail.
    No,
}

impl Watches<'_> {
    pub fn only_watched(&self, covers: impl Fn(&Kind) -> bool) -> Watch {
        let covering = self.checks.iter().filter(|(_, kind)| covers(kind));
        Watch {
            watched: covering.map(|(common, _)| common.name.clone()).collect(),
            add: None,
        }
    }

    /// `what` and `args` as in the command "add".
    pub fn item(&self, what: &str, args: &[&str]) -> Watch {
        match target(what, args) {
            Some((_, kind)) => {
                let watch = self.only_watched(|other| covers(other, &kind));
                self.offer(watch, what, args)
            }
            None => Watch::default(),
        }
    }

    pub fn service(&self, name: &str, offer: Offer) -> Watch {
        let mut watch = self.item("service", &[name]);
        watch.add = watch.add.filter(|_| offer != Offer::No);
        if let (Some(add), Offer::AlertOnly) = (&mut watch.add, offer) {
            *add += " --alert-only";
        }
        watch
    }

    pub fn container(&self, name: &str, offer: bool) -> Watch {
        let mut watch = self.item("container", &[name]);
        watch.add = watch.add.filter(|_| offer);
        watch
    }

    /// Watched by a heartbeat check with its name, also in the form that "add" gives names.
    /// `every` is None when it can't be suggested.
    pub fn job(&self, name: &str, every: Option<&str>) -> Watch {
        let added = target("heartbeat", &[name, "1h"]).map(|(new, _)| new.body["name"].clone());
        let named = |common: &Common| {
            common.name == name || added.as_ref().is_some_and(|added| *added == common.name)
        };
        let covering = self
            .checks
            .iter()
            .filter(|(common, kind)| matches!(kind, Kind::Heartbeat(_)) && named(common));
        let watch = Watch {
            watched: covering.map(|(common, _)| common.name.clone()).collect(),
            add: None,
        };
        match every {
            Some(every) if target("heartbeat", &[name, every]).is_some() => {
                self.offer(watch, "heartbeat", &[name, every])
            }
            _ => watch,
        }
    }

    /// Covered by any check that connects to it. Nothing can be suggested for UDP.
    pub fn port(&self, addr: SocketAddr, tcp: bool) -> Watch {
        if !tcp {
            return Watch::default();
        }
        let watch = self.only_watched(|kind| connects(kind, addr));
        let ip = match addr.ip() {
            ip if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
            ip => ip,
        };
        let addr = SocketAddr::new(ip, addr.port());
        if let Some(args) = database_args(&addr) {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            return self.offer(watch, "database", &args);
        }
        let place = if ip == Ipv4Addr::LOCALHOST {
            addr.port().to_string()
        } else {
            addr.to_string()
        };
        self.offer(watch, "port", &[&place])
    }

    fn offer(&self, mut watch: Watch, what: &str, args: &[&str]) -> Watch {
        // A word with a dash in front would be read as an option.
        let odd = |arg: &&str| arg.starts_with('-') || arg.contains(char::is_control);
        if watch.watched.is_empty() && !args.iter().any(odd) {
            let args: String = args.iter().map(|arg| format!(" {}", quote(arg))).collect();
            watch.add = Some(command(self.config, &format!("add {what}{args}")));
        }
        watch
    }
}

fn command(config: &Path, words: &str) -> String {
    if config.as_os_str().is_empty() {
        format!("sudo autoops-sentinel {words}")
    } else {
        edit::command(config, words)
    }
}

/// The check that `add` would make. None when it would refuse.
fn target(what: &str, args: &[&str]) -> Option<(New, Kind)> {
    let new = edit::build(what, args).ok()?;
    let (_, kind) = new.check().ok()?;
    Some((new, kind))
}

fn connects(kind: &Kind, addr: SocketAddr) -> bool {
    let to = |host: &str, port: u16| port == addr.port() && reaches(host, addr.ip());
    match kind {
        Kind::Tcp(c) => to(&c.host, c.port),
        Kind::Tls(c) => to(&c.host, c.port),
        Kind::Database(c) => to(&c.host, edit::database_port(c)),
        Kind::Http(c) => reqwest::Url::parse(&c.url).is_ok_and(|url| {
            let place = url.host_str().zip(url.port_or_known_default());
            place.is_some_and(|(host, port)| to(host, port))
        }),
        _ => false,
    }
}

/// A connection to `host` arrives at a program listening on `ip`. Other names are not looked up,
/// so a check of this server's public name does not count.
fn reaches(host: &str, ip: IpAddr) -> bool {
    let host = host.trim_matches(['[', ']']);
    if edit::is_local(host) {
        return ip.is_unspecified() || ip == Ipv4Addr::LOCALHOST || ip == Ipv6Addr::LOCALHOST;
    }
    host.parse::<IpAddr>().is_ok_and(|host| host == ip)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn with<T>(config: &str, test: impl Fn(&Watches) -> T) -> T {
        let checks = Config::parse(config).unwrap().checks();
        test(&Watches {
            checks: &checks,
            config: Path::new("/etc/autoops-sentinel/config.json"),
        })
    }

    fn watched(names: &[&str]) -> Watch {
        Watch {
            watched: names.iter().map(|name| name.to_string()).collect(),
            add: None,
        }
    }

    fn add(words: &str) -> Watch {
        Watch {
            watched: vec![],
            add: Some(format!("sudo autoops-sentinel add {words}")),
        }
    }

    #[test]
    fn services_need_a_service_check() {
        with(
            r#"{"systemd_checks":[{"name":"web","service":"nginx.service"}],
                "process_checks":[{"name":"p","process":"redis"}],
                "tcp_checks":[{"name":"t","host":"127.0.0.1","port":6379}]}"#,
            |w| {
                assert_eq!(w.service("nginx", Offer::Fix), watched(&["web"]));
                assert_eq!(w.service("redis", Offer::Fix), add("service redis"));
                assert_eq!(
                    w.service("dbus", Offer::AlertOnly),
                    add("service dbus --alert-only")
                );
                assert_eq!(w.service("redis", Offer::No), Watch::default());
                assert_eq!(w.service("-x", Offer::Fix), Watch::default());
                assert_eq!(
                    w.service(r"a\x2db$(id)", Offer::Fix),
                    add(r"service 'a\x2db$(id)'")
                );
            },
        );
    }

    #[test]
    fn ports_accept_every_check_that_connects() {
        let at = |addr: &str| addr.parse::<SocketAddr>().unwrap();
        with(
            r#"{"tcp_checks":[{"name":"tcp","host":"localhost","port":22}],
                "http_checks":[{"name":"http","url":"http://127.0.0.1:3000/health"},
                               {"name":"https","url":"https://10.0.0.5/"},
                               {"name":"other","url":"https://example.com:9000/"}],
                "tls_checks":[{"name":"tls","host":"10.0.0.5"}],
                "database_checks":[{"name":"db","engine":"postgres"}]}"#,
            |w| {
                assert_eq!(w.port(at("0.0.0.0:22"), true), watched(&["tcp"]));
                assert_eq!(w.port(at("[::]:3000"), true), watched(&["http"]));
                assert_eq!(w.port(at("10.0.0.5:443"), true), watched(&["https", "tls"]));
                assert_eq!(w.port(at("[::1]:5432"), true), watched(&["db"]));
                assert_eq!(w.port(at("10.0.0.5:22"), true), add("port 10.0.0.5:22"));
                assert_eq!(w.port(at("0.0.0.0:9000"), true), add("port 9000"));
                assert_eq!(w.port(at("[::1]:81"), true), add("port '[::1]:81'"));
                assert_eq!(w.port(at("0.0.0.0:6379"), true), add("database redis"));
                assert_eq!(
                    w.port(at("10.0.0.5:3306"), true),
                    add("database mysql 10.0.0.5:3306")
                );
                assert_eq!(w.port(at("0.0.0.0:22"), false), Watch::default());
            },
        );
    }

    #[test]
    fn jobs_match_a_heartbeat_by_name() {
        with(
            r#"{"heartbeat_checks":[{"name":"my-backup","token":"0123456789abcdef","period":"1h"}],
                "load_checks":[{"name":"clean","max_load_1":1}]}"#,
            |w| {
                assert_eq!(w.job("my-backup", None), watched(&["my-backup"]));
                assert_eq!(w.job("My Backup", Some("1d")), watched(&["my-backup"]));
                assert_eq!(w.job("clean", Some("1d")), add("heartbeat clean 1d"));
                assert_eq!(w.job("clean", None), Watch::default());
            },
        );
    }

    #[test]
    fn disks_containers_and_the_machine() {
        with(
            r#"{"disk_checks":[{"name":"root","path":"/","max_used_percent":90}],
                "inode_checks":[{"name":"i","path":"/srv","max_used_percent":90}],
                "container_checks":[{"name":"c","container":"web"}],
                "cpu_checks":[{"name":"cpu","max_used_percent":90}],
                "load_checks":[{"name":"load","max_load_1":1}]}"#,
            |w| {
                assert_eq!(w.item("disk", &["/"]), watched(&["root"]));
                assert_eq!(w.item("disk", &["/srv"]), add("disk /srv"));
                assert_eq!(w.item("disk", &["/a b"]), add("disk '/a b'"));
                assert_eq!(w.item("cpu", &[]), watched(&["cpu"]));
                assert_eq!(w.item("memory", &["99"]), add("memory 99"));
                assert_eq!(w.container("web", true), watched(&["c"]));
                assert_eq!(w.container("db", true), add("container db"));
                assert_eq!(w.container("db", false), Watch::default());
            },
        );
        let elsewhere = Watches {
            checks: &[],
            config: Path::new("/srv/my config.json"),
        };
        assert_eq!(
            elsewhere.item("cpu", &[]).add.unwrap(),
            "sudo autoops-sentinel -config '/srv/my config.json' add cpu"
        );
    }
}
