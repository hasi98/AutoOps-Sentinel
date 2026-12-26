#![cfg(unix)]
//! The running agent takes over a changed config file without a restart.
use autoops_sentinel::{agent, model::*, store::Store};
use serde_json::{Value, json};
use std::{io::ErrorKind, net::SocketAddr, path::PathBuf, time::Duration};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

struct Bench {
    dir: TempDir,
}

impl Bench {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn path(&self, name: &str) -> String {
        let path = self.dir.path().join(name).display().to_string();
        path.replace('\\', "/")
    }

    fn marks(&self, name: &str) -> usize {
        std::fs::read_to_string(self.path(name))
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn write(&self, mut cfg: Value) {
        cfg["state_dir"] = json!(self.path("state"));
        std::fs::write(self.path("config.json"), cfg.to_string()).unwrap();
    }

    fn state(&self, check: &str) -> Option<CheckState> {
        let store = Store::open(&PathBuf::from(self.path("state"))).unwrap();
        store.state(check).unwrap()
    }

    async fn runs(&self, check: &str) {
        wait_until(check, || self.state(check).is_some_and(|s| s.last_run > 0)).await;
    }

    /// Runs the agent until `story` ends.
    async fn during(&self, story: impl Future<Output = ()>) {
        let config = PathBuf::from(self.path("config.json"));
        tokio::select! {
            _ = agent::run(&config, false, false) => panic!("the agent stopped"),
            () = story => {}
        }
    }
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let waiting = async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let waited = tokio::time::timeout(Duration::from_secs(20), waiting).await;
    waited.unwrap_or_else(|_| panic!("never happened: {what}"));
}

fn checks(names: &[&str]) -> Value {
    let checks: Vec<_> = names
        .iter()
        .map(|name| json!({"name": name, "command": "true"}))
        .collect();
    json!({ "command_checks": checks })
}

async fn free_address() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap()
}

async fn answers(address: SocketAddr) -> bool {
    let Ok(mut stream) = TcpStream::connect(address).await else {
        return false;
    };
    let request = "GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    answer.starts_with("HTTP/1.1 200")
}

#[tokio::test]
async fn takes_over_a_changed_config_and_ignores_a_broken_one() {
    let b = Bench::new();
    let (first, second) = (free_address().await, free_address().await);
    let config = |names: &[&str], address: SocketAddr| {
        let mut cfg = checks(names);
        cfg["interval"] = json!("1s");
        cfg["web"] = json!({"enabled": true, "listen": address});
        cfg
    };
    b.write(config(&["a"], first));
    b.during(async {
        b.runs("a").await;
        assert!(answers(first).await);

        std::fs::write(b.path("config.json"), "{ broken").unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(answers(first).await);
        let last_run = b.state("a").unwrap().last_run;
        assert!(now() - last_run <= 2, "checks go on");

        // The same address again, with a connection open that never finishes its request.
        let mut stuck = TcpStream::connect(first).await.unwrap();
        stuck.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
        b.write(config(&["a", "b"], first));
        b.runs("b").await;
        assert!(answers(first).await);

        b.write(config(&["b"], second));
        wait_until("a is gone", || b.state("a").is_none()).await;
        b.runs("b").await;
        assert!(answers(second).await);
        let old = TcpStream::connect(first).await.map(drop);
        assert_eq!(old.unwrap_err().kind(), ErrorKind::ConnectionRefused);
    })
    .await;
}

#[tokio::test]
async fn a_running_fix_finishes_before_the_change() {
    let b = Bench::new();
    let (started, finished) = (b.path("started"), b.path("finished"));
    let mut cfg = json!({"command_checks": [{
        "name": "c", "command": "false", "max_attempts": 1,
        "remediation": [format!("echo x >> {started}; sleep 5; echo x >> {finished}")],
    }]});
    b.write(cfg.clone());
    b.during(async {
        wait_until("the fix starts", || b.marks("started") == 1).await;
        let checks = cfg["command_checks"].as_array_mut().unwrap();
        checks.push(json!({"name": "new", "command": "true"}));
        b.write(cfg);
        b.runs("new").await;
        assert_eq!((b.marks("started"), b.marks("finished")), (1, 1));
        let state = b.state("c").unwrap();
        assert_eq!((state.phase, state.attempts), (Phase::GaveUp, 1));
    })
    .await;
    assert_eq!(b.marks("started"), 1);
}

#[tokio::test]
async fn undelivered_alerts_follow_a_new_state_directory() {
    let b = Bench::new();
    // Nothing listens there, so the alert stays queued.
    let webhook = format!("http://{}", free_address().await);
    let mut cfg = checks(&["a"]);
    cfg["command_checks"][0]["command"] = json!("false");
    cfg["webhook_url"] = json!(webhook);
    b.write(cfg.clone());
    b.during(async {
        b.runs("a").await;
        wait_until("the alert is sent", || b.state("a").unwrap().alerted).await;
        let listener = TcpListener::bind(webhook.trim_start_matches("http://"))
            .await
            .unwrap();
        cfg["state_dir"] = json!(b.path("other"));
        std::fs::write(b.path("config.json"), cfg.to_string()).unwrap();
        let hit = tokio::time::timeout(Duration::from_secs(25), listener.accept()).await;
        let mut buffer = [0; 1024];
        let n = hit.unwrap().unwrap().0.read(&mut buffer).await.unwrap();
        assert!(buffer[..n].starts_with(b"POST"));
    })
    .await;
}

#[tokio::test]
async fn calls_the_watchdog_once_checks_run() {
    let b = Bench::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = checks(&["a"]);
    cfg["watchdog"] = json!({"url": format!("http://{}/ping-id", listener.local_addr().unwrap())});
    b.write(cfg);
    b.during(async {
        let hit = tokio::time::timeout(Duration::from_secs(10), listener.accept()).await;
        let mut buffer = [0; 1024];
        let n = hit.unwrap().unwrap().0.read(&mut buffer).await.unwrap();
        assert!(buffer[..n].starts_with(b"GET /ping-id "));
        b.runs("a").await;
    })
    .await;
}

/// The same size and time of change, so only the signal can tell.
#[tokio::test]
async fn hangup_reads_the_config_again() {
    let b = Bench::new();
    b.write(checks(&["a"]));
    b.during(async {
        b.runs("a").await;
        let path = b.path("config.json");
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        std::io::Write::write_all(&mut &file, text.replace("\"a\"", "\"b\"").as_bytes()).unwrap();
        file.set_modified(modified).unwrap();
        #[cfg(unix)]
        nix::sys::signal::raise(nix::sys::signal::Signal::SIGHUP).unwrap();
        b.runs("b").await;
    })
    .await;
}
