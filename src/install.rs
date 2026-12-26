//! Installs, updates and removes the service.
use crate::{
    alert::describe,
    config::Config,
    discover,
    edit::{self, file},
    exec,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::{Client, StatusCode, Url, redirect::Policy};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{ErrorKind, Write as _},
    path::Path,
    time::Duration,
};

const BINARY: &str = "/usr/local/bin/autoops-sentinel";
const OLD_BINARY: &str = "/usr/local/bin/autoops-sentinel.old";
const UNIT: &str = "autoops-sentinel.service";
const UNIT_FILE: &str = "/etc/systemd/system/autoops-sentinel.service";
const UNIT_TEXT: &str = include_str!("../packaging/autoops-sentinel.service");
/// The unit file names it, so the service always reads this one.
const CONFIG: &str = "/etc/autoops-sentinel/config.json";

const LATEST: &str = "https://api.github.com/repos/hasi98/AutoOps-Sentinel/releases/latest";
const DOWNLOADS: &str = "https://github.com/hasi98/AutoOps-Sentinel/releases/download";
const MAX_BINARY: usize = 200 * 1024 * 1024;
const MAX_TEXT: usize = 1024 * 1024;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
const SETTLE_SECS: u32 = 8;

const HELP: &str = "\
Usage: sudo autoops-sentinel install
       sudo autoops-sentinel update [--check]
       sudo autoops-sentinel uninstall

install    copies this program to /usr/local/bin, makes a starting config if there is
           none, and starts the service now and at every boot. Safe to run again: your
           config and history are never overwritten.
update     downloads the newest release from GitHub, checks it, and restarts the service.
           If the new version doesn't stay up, the old one is put back.
           --check only tells you whether there is a newer one.
uninstall  stops and removes the service and the program. Your config and history stay.

About safety: update compares the download with the checksum published next to it. That
catches a damaged download. It can't protect you if someone takes over the project's
GitHub account, because they could replace the checksum too.
";

pub async fn run(config: &Path, words: &[&str]) -> Result<()> {
    if edit::wants_help(&words[1..]) {
        print!("{HELP}");
        return Ok(());
    }
    ensure!(
        config == Path::new(CONFIG),
        "the service always uses {CONFIG}, so leave out -config"
    );
    match words {
        ["install"] => {
            ready()?;
            install().await
        }
        ["uninstall"] => {
            ready()?;
            uninstall().await
        }
        ["update", "--check" | "-check"] => {
            let (current, latest) = (installed_version().await, latest_version().await?);
            println!("{}", compare(&current, &latest)?.1);
            Ok(())
        }
        ["update"] => {
            ready()?;
            update().await
        }
        _ => bail!("too many words. See: autoops-sentinel {} help", words[0]),
    }
}

fn ready() -> Result<()> {
    ensure!(
        cfg!(target_os = "linux"),
        "this works only on the Linux server that you want to watch"
    );
    #[cfg(unix)]
    ensure!(
        nix::unistd::geteuid().is_root(),
        "this changes the system, so run it again with sudo in front"
    );
    ensure!(
        Path::new("/run/systemd/system").is_dir(),
        "this server doesn't use systemd, so the service can't be installed. You can still run the program yourself"
    );
    Ok(())
}

// ---- install ----

async fn install() -> Result<()> {
    let _lock = file::lock(Path::new("/usr/local/bin"))?;
    let config = Path::new(CONFIG);
    // A config that doesn't work must not take down a service that still runs on the old one.
    let first = file::read(config)?.is_none();
    if !first {
        edit::load(config).context("the config file must be fixed first, nothing was changed")?;
    }

    if copy_self()? {
        println!("Copied the program to {BINARY}.");
    }
    if first {
        let added = create_config(config).await?;
        println!("Created {CONFIG}. It watches: {}.", added.join(", "));
    } else {
        println!("Kept your config {CONFIG}.");
    }
    if write_unit()? {
        println!("Wrote the service file {UNIT_FILE}.");
    }
    systemctl(&["daemon-reload"]).await?;
    systemctl(&["enable", UNIT]).await?;
    systemctl(&["restart", UNIT]).await?;
    println!("Starting the service...");
    if !stays_up().await {
        bail!(
            "the service was installed but doesn't stay up. See why with: sudo journalctl -u autoops-sentinel -n 50"
        );
    }
    println!("The service is running, and starts by itself after a reboot.");
    print!("{}", next_steps(&edit::load(config)?, &login_name()));
    Ok(())
}

/// False if this is already the installed program.
fn copy_self() -> Result<bool> {
    let current = std::env::current_exe().context("find this program's own file")?;
    let same = fs::canonicalize(BINARY).is_ok_and(|installed| {
        fs::canonicalize(&current).is_ok_and(|current| current == installed)
    });
    if same {
        return Ok(false);
    }
    let content = fs::read(&current).with_context(|| format!("read {}", current.display()))?;
    file::replace(Path::new(BINARY), &content, 0o755, None)?;
    Ok(true)
}

/// Returns the names of the checks in it.
async fn create_config(path: &Path) -> Result<Vec<String>> {
    let basics = discover::basics().await;
    let (names, _) = edit::change(path, true, |root| {
        ensure!(root.is_empty(), "{} appeared meanwhile", path.display());
        let start = json!({
            "interval": "30s",
            "log_file": "/var/log/autoops-sentinel/alerts.jsonl",
            "web": {"enabled": true, "listen": format!("127.0.0.1:{}", free_port())},
        });
        if let Value::Object(start) = start {
            root.extend(start);
        }
        basics
            .iter()
            .map(|new| edit::insert(root, new, false))
            .collect::<Result<Vec<_>>>()
    })?;
    Ok(names)
}

/// Another program may already use the usual port.
fn free_port() -> u16 {
    (8080..8180)
        .find(|port| std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok())
        .unwrap_or(8080)
}

/// False if the file is already right. One the user changed is kept as a copy.
fn write_unit() -> Result<bool> {
    let path = Path::new(UNIT_FILE);
    match fs::read_to_string(path) {
        Ok(old) if old == UNIT_TEXT => return Ok(false),
        Ok(old) => {
            let backup = file::backup_path(path);
            file::replace(&backup, old.as_bytes(), 0o644, None)?;
            println!(
                "The service file was different; the old one is now {}.",
                backup.display()
            );
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).context(UNIT_FILE),
    }
    file::replace(path, UNIT_TEXT.as_bytes(), 0o644, None)?;
    Ok(true)
}

async fn systemctl(args: &[&str]) -> Result<()> {
    let out = exec::run("systemctl", args, COMMAND_TIMEOUT).await;
    ensure!(
        out.ok(),
        "systemctl {} failed: {} {}",
        args.join(" "),
        out.error,
        out.text.trim()
    );
    Ok(())
}

async fn is_active() -> bool {
    exec::run(
        "systemctl",
        &["is-active", "--quiet", UNIT],
        COMMAND_TIMEOUT,
    )
    .await
    .ok()
}

/// systemd calls the service active at once, and restarts it 5 seconds after a crash.
async fn stays_up() -> bool {
    for _ in 0..SETTLE_SECS {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if !is_active().await {
            return false;
        }
    }
    true
}

/// Who signed in to this server, for the tunnel command.
fn login_name() -> String {
    let name = std::env::var("SUDO_USER").unwrap_or_default();
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    if name.is_empty() || !name.chars().all(plain) {
        "root".into()
    } else {
        name
    }
}

fn next_steps(cfg: &Config, user: &str) -> String {
    let mut out = String::from("\nWhat to do next\n");
    let listen = cfg.web.listen.parse::<std::net::SocketAddr>();
    match listen {
        Ok(addr) if cfg.web.enabled => {
            let port = addr.port();
            let host = if addr.ip().is_unspecified() {
                "127.0.0.1".into()
            } else {
                edit::local_url(&cfg.web.listen)
                    .trim_start_matches("http://")
                    .trim_end_matches(&format!(":{port}"))
                    .to_owned()
            };
            out += &format!(
                "\n1. Open the dashboard. On your own computer (not on this server), run:\n     ssh -L {port}:{host}:{port} {user}@your-server\n   Use the name or address you always sign in with instead of your-server. Keep\n   that window open, and visit http://localhost:{port} in your browser.\n   To sign in you need the token. Show it with:\n     sudo autoops-sentinel token\n"
            );
        }
        _ => {
            out += "\n1. The dashboard is off. Turn it on with:\n     sudo autoops-sentinel set settings web.enabled true\n";
        }
    }
    out + "\n2. See what else on this server could be watched:\n     sudo autoops-sentinel discover\n\n3. Get alerts on your phone:\n     sudo autoops-sentinel channel telegram\n\nSee how everything is doing at any time with: sudo autoops-sentinel status\n"
}

// ---- uninstall ----

async fn uninstall() -> Result<()> {
    let _lock = file::lock(Path::new("/usr/local/bin"))?;
    let state = Config::load(Path::new(CONFIG))
        .map_or_else(|_| Config::default().state_dir, |cfg| cfg.state_dir);
    if Path::new(UNIT_FILE).exists() {
        systemctl(&["disable", "--now", UNIT]).await?;
    } else if is_active().await {
        systemctl(&["stop", UNIT]).await?;
    }
    let mut removed = vec![];
    for path in [UNIT_FILE, BINARY, OLD_BINARY] {
        match fs::remove_file(path) {
            Ok(()) => removed.push(path),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("remove {path}")),
        }
    }
    systemctl(&["daemon-reload"]).await?;
    if removed.is_empty() {
        println!("AutoOps Sentinel is not installed here, so there was nothing to remove.");
    } else {
        println!(
            "Stopped AutoOps Sentinel and removed: {}.",
            removed.join(", ")
        );
    }
    println!("Your settings and history were kept, in case you install it again:");
    for path in [
        Path::new("/etc/autoops-sentinel"),
        &state,
        Path::new("/var/log/autoops-sentinel"),
    ] {
        if path.exists() {
            println!("  {}", path.display());
        }
    }
    println!(
        "They hold passwords and tokens. Delete those folders yourself if you don't need them."
    );
    Ok(())
}

// ---- update ----

async fn update() -> Result<()> {
    ensure!(
        Path::new(BINARY).exists(),
        "AutoOps Sentinel is not installed yet. Run: sudo autoops-sentinel install"
    );
    let (current, latest) = (installed_version().await, latest_version().await?);
    let (newer, message) = compare(&current, &latest)?;
    println!("{message}");
    if !newer {
        return Ok(());
    }

    let _lock = file::lock(Path::new("/usr/local/bin"))?;
    let asset = asset(std::env::consts::ARCH)?;
    let client = client()?;
    let sums = get(
        &client,
        &format!("{DOWNLOADS}/v{latest}/SHA256SUMS"),
        MAX_TEXT,
    )
    .await?;
    let expected = checksum(&String::from_utf8_lossy(&sums), &asset)
        .with_context(|| format!("the release has no checksum for {asset}"))?;

    println!("Downloading version {latest}...");
    // In the same folder, so that it can be moved into place in one step.
    let (temp, mut file) = file::Temp::new(Path::new(BINARY))?;
    let mut hash = Sha256::new();
    fetch(
        &client,
        &format!("{DOWNLOADS}/v{latest}/{asset}"),
        MAX_BINARY,
        |chunk| {
            hash.update(chunk);
            file.write_all(chunk).context("save the download")
        },
    )
    .await?;
    let actual = hex(&hash.finalize());
    ensure!(
        actual == expected,
        "the download is damaged: its checksum is wrong. Nothing was changed; try again later"
    );
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    file.sync_all()?;
    // A program that is still open for writing can't be started.
    drop(file);

    let program = temp.path.to_string_lossy().into_owned();
    let version = version_of(&program).await;
    ensure!(
        version.as_deref() == Some(latest.as_str()),
        "the new version doesn't run on this server. Nothing was changed"
    );
    if Path::new(CONFIG).exists() {
        let args = ["-config", CONFIG, "check-config"];
        let out = exec::run(&program, &args, COMMAND_TIMEOUT).await;
        ensure!(
            out.ok(),
            "the new version doesn't accept your config, so nothing was changed: {}",
            out.text.trim()
        );
    }

    let running = is_active().await;
    keep_old(Path::new(BINARY), Path::new(OLD_BINARY))?;
    temp.move_to(Path::new(BINARY))?;
    if !running {
        println!(
            "Updated to version {latest}. The service is not running; start it with: sudo systemctl start autoops-sentinel"
        );
        return Ok(());
    }
    println!("Restarting the service...");
    if systemctl(&["restart", UNIT]).await.is_ok() && stays_up().await {
        println!(
            "Updated to version {latest}. The version before is in {OLD_BINARY}.\nTo also refresh the service file, run: sudo autoops-sentinel install"
        );
        return Ok(());
    }
    println!("The new version doesn't stay up. Going back to version {current}...");
    fs::rename(OLD_BINARY, BINARY).context("put the old version back")?;
    // After several crashes in a row systemd refuses to start it until this is cleared.
    let _ = systemctl(&["reset-failed", UNIT]).await;
    systemctl(&["restart", UNIT]).await?;
    if stays_up().await {
        bail!(
            "version {latest} did not work, so version {current} is running again. See why with: sudo journalctl -u autoops-sentinel -n 50"
        )
    }
    bail!(
        "version {latest} did not work, and version {current} doesn't start either. See why with: sudo journalctl -u autoops-sentinel -n 50"
    )
}

/// Leaves `binary` in place, so that there is never a moment without one.
fn keep_old(binary: &Path, old: &Path) -> Result<()> {
    match fs::remove_file(old) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            return Err(e).with_context(|| format!("remove {}", old.display()));
        }
        _ => {}
    }
    fs::hard_link(binary, old)
        .or_else(|_| fs::copy(binary, old).map(drop))
        .with_context(|| format!("keep the old version as {}", old.display()))
}

async fn version_of(program: &str) -> Option<String> {
    let out = exec::run(program, &["-version"], Duration::from_secs(10)).await;
    out.ok().then(|| out.text.trim().to_owned())
}

/// This program may be a fresh download that is newer than the installed one.
async fn installed_version() -> String {
    let installed = version_of(BINARY).await;
    installed.unwrap_or_else(|| env!("CARGO_PKG_VERSION").into())
}

async fn latest_version() -> Result<String> {
    let answer = get(&client()?, LATEST, MAX_TEXT).await?;
    let release: Value = serde_json::from_slice(&answer).unwrap_or_default();
    let tag = release["tag_name"].as_str().unwrap_or_default();
    let version = tag.strip_prefix('v').unwrap_or_default();
    // It becomes part of an address, so only plain versions are accepted.
    ensure!(
        numbers(version).is_some(),
        "GitHub's newest release has no usable version number"
    );
    Ok(version.to_owned())
}

/// "1.2.3" without anything after it.
fn numbers(version: &str) -> Option<[u32; 3]> {
    let parts: Vec<&str> = version.split('.').collect();
    let digits = |part: &&str| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit());
    if !parts.iter().all(digits) {
        return None;
    }
    let parts: Result<Vec<u32>, _> = parts.into_iter().map(str::parse).collect();
    parts.ok()?.try_into().ok()
}

/// Whether `latest` is newer, and what to tell the user.
fn compare(current: &str, latest: &str) -> Result<(bool, String)> {
    let base = current.split(['-', '+']).next().unwrap_or_default();
    let (have, newest) = numbers(base)
        .zip(numbers(latest))
        .with_context(|| format!("can't compare the versions {current:?} and {latest:?}"))?;
    // A pre-release comes before the release with the same numbers.
    let newer = newest > have || newest == have && current.contains('-');
    let message = if newer {
        format!("Version {latest} is available; you have {current}.")
    } else {
        format!("You have version {current}, which is the newest.")
    };
    Ok((newer, message))
}

fn asset(arch: &str) -> Result<String> {
    ensure!(
        matches!(arch, "x86_64" | "aarch64"),
        "there are no ready-made downloads for {arch} processors"
    );
    Ok(format!("autoops-sentinel-linux-{arch}"))
}

/// Reads the output of sha256sum: "<hash>  <file>", or "<hash> *<file>".
fn checksum(sums: &str, asset: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, name) = line.trim().split_once(char::is_whitespace)?;
        let name = name.trim_start();
        let name = name.strip_prefix('*').unwrap_or(name);
        let valid = hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit());
        (name == asset && valid).then(|| hash.to_lowercase())
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// GitHub sends downloads on to its storage host, which the shared alert client would not follow.
fn client() -> Result<Client> {
    let redirects = Policy::custom(|attempt| {
        if attempt.previous().len() > 5 {
            attempt.error("too many redirects")
        } else if is_github(attempt.url()) {
            attempt.follow()
        } else {
            attempt.error("redirected away from GitHub")
        }
    });
    Client::builder()
        .https_only(true)
        .redirect(redirects)
        .user_agent(concat!("autoops-sentinel/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(15 * 60))
        .build()
        .map_err(|e| anyhow!("set up the download: {}", describe(&e)))
}

fn is_github(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str().is_some_and(|host| {
            host == "github.com"
                || host == "api.github.com"
                || host.ends_with(".githubusercontent.com")
        })
}

async fn get(client: &Client, url: &str, max: usize) -> Result<Vec<u8>> {
    let mut content = vec![];
    fetch(client, url, max, |chunk| {
        content.extend_from_slice(chunk);
        Ok(())
    })
    .await?;
    Ok(content)
}

async fn fetch(
    client: &Client,
    url: &str,
    max: usize,
    mut save: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    // The storage address after a redirect holds a signature, so errors leave addresses out.
    let failed = |e: reqwest::Error| anyhow!("GitHub: {}", describe(&e.without_url()));
    let mut response = client.get(url).send().await.map_err(failed)?;
    match response.status() {
        StatusCode::OK => {}
        StatusCode::NOT_FOUND if url == LATEST => bail!("no release has been published yet"),
        StatusCode::NOT_FOUND => bail!("the release has no file for this kind of server"),
        StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS => {
            bail!("GitHub is refusing requests for now. Try again in an hour")
        }
        status => bail!("GitHub answered {status}. Try again later"),
    }
    let mut size = 0;
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        size += chunk.len();
        ensure!(size <= max, "the download is larger than expected");
        save(&chunk)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        let newer = |current, latest| compare(current, latest).unwrap().0;
        assert!(newer("0.3.0", "0.3.1") && newer("0.9.9", "0.10.0") && newer("0.3.0-rc1", "0.3.0"));
        assert!(!newer("0.3.0", "0.3.0") && !newer("1.0.0", "0.9.0"));
        for bad in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "1.2.x",
            "1.2.3/../x",
            "+1.2.3",
            "1.2.3-rc1",
        ] {
            assert!(numbers(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn reads_checksums() {
        let (a, b) = ("A".repeat(64), "b".repeat(64));
        let sums = format!(
            "{a}  autoops-sentinel-linux-aarch64\n{b} *autoops-sentinel-linux-x86_64\nshort  other\n"
        );
        assert_eq!(checksum(&sums, "autoops-sentinel-linux-x86_64"), Some(b));
        assert_eq!(
            checksum(&sums, "autoops-sentinel-linux-aarch64"),
            Some("a".repeat(64))
        );
        assert_eq!(checksum(&sums, "other"), None);
        assert_eq!(checksum(&sums, "autoops-sentinel-linux"), None);
        assert_eq!(hex(&[0, 171]), "00ab");
    }

    #[test]
    fn follows_redirects_only_within_github() {
        let allowed = |url: &str| is_github(&Url::parse(url).unwrap());
        assert!(allowed("https://github.com/x"));
        assert!(allowed("https://release-assets.githubusercontent.com/x"));
        for url in [
            "http://github.com/x",
            "https://github.com.example.com/x",
            "https://evilgithubusercontent.com/x",
            "https://example.com/github.com",
        ] {
            assert!(!allowed(url), "{url}");
        }
        assert!(asset("x86_64").is_ok() && asset("riscv64").is_err());
        assert!(client().is_ok());
    }

    #[test]
    fn next_steps_match_the_config() {
        let mut cfg = Config::default();
        assert!(next_steps(&cfg, "me").contains("web.enabled true"));
        cfg.web.enabled = true;
        cfg.web.listen = "127.0.0.1:8081".into();
        assert!(next_steps(&cfg, "me").contains("ssh -L 8081:127.0.0.1:8081 me@your-server"));
        cfg.web.listen = "0.0.0.0:9000".into();
        assert!(next_steps(&cfg, "me").contains("ssh -L 9000:127.0.0.1:9000 "));
        cfg.web.listen = "[::1]:9000".into();
        assert!(next_steps(&cfg, "me").contains("ssh -L 9000:[::1]:9000 "));
    }

    #[test]
    fn unit_uses_the_installed_files() {
        assert!(UNIT_TEXT.contains(&format!("ExecStart={BINARY} -config {CONFIG}")));
    }

    #[tokio::test]
    async fn starting_config_is_valid_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("config.json");
        create_config(&path).await.unwrap();
        assert!(Config::load(&path).unwrap().web.enabled);
        assert!(create_config(&path).await.is_err());
    }

    #[test]
    fn keeps_the_old_program_next_to_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let (binary, old) = (dir.path().join("b"), dir.path().join("b.old"));
        fs::write(&binary, "1").unwrap();
        fs::write(&old, "0").unwrap();
        keep_old(&binary, &old).unwrap();
        file::replace(&binary, b"2", 0o755, None).unwrap();
        assert_eq!(fs::read(&old).unwrap(), b"1");
        assert_eq!(fs::read(&binary).unwrap(), b"2");
    }
}
