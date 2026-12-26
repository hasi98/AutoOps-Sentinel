//! The long-running process: engine, alert delivery and dashboard, restarted inside the process
//! when the config file changes.
use crate::{
    alert::{self, Alerter},
    config::{Config, Watchdog},
    engine::Engine,
    error, hub, info, inventory,
    store::Store,
    warning, web,
};
use anyhow::{Result, anyhow, bail};
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::{
    sync::oneshot,
    task::{JoinHandle, JoinSet},
    time::{MissedTickBehavior, interval, sleep, timeout},
};

const WATCH_EVERY: Duration = Duration::from_secs(2);
/// The config file must stay the same this long before it is read.
const SETTLE: Duration = Duration::from_millis(500);
const WEB_STOP: Duration = Duration::from_secs(5);
/// How long alerts being sent may take to finish before a reload. The rest stays queued.
const ALERTS_STOP: Duration = Duration::from_secs(15);
const WATCHDOG_TIMEOUT: Duration = Duration::from_secs(10);

/// Runs the agent, or one evaluation with `once`.
pub async fn run(config: &Path, once: bool, dry_run: bool) -> ExitCode {
    let mut watch = ConfigWatch::new(config);
    let cfg = match watch.load() {
        Ok(cfg) => Arc::new(cfg),
        Err(e) => {
            error!("load config", "path" => config.display(), "error" => format!("{e:#}"));
            return ExitCode::FAILURE;
        }
    };
    let store = match open_store(&cfg.state_dir) {
        Ok(store) => store,
        Err(e) => {
            error!("open state database", "error" => format!("{e:#}"));
            return ExitCode::FAILURE;
        }
    };
    let alerter = Alerter::new(cfg.clone(), store.clone());
    let engine = Engine::new(cfg, store, alerter, dry_run);
    if once {
        return run_once(engine).await;
    }
    info!("autoops sentinel started", "interval" => engine.cfg.interval);
    tokio::select! {
        Err(e) = daemon(engine, watch) => {
            error!("agent stopped", "error" => format!("{e:#}"));
            ExitCode::FAILURE
        }
        () = shutdown() => {
            info!("autoops sentinel stopped");
            ExitCode::SUCCESS
        }
    }
}

/// An unusable state directory must not stop monitoring.
fn open_store(state_dir: &Path) -> Result<Store> {
    Store::open(state_dir).or_else(|e| {
        warning!("open state database, using memory only", "path" => state_dir.display(), "error" => format!("{e:#}"));
        Store::in_memory()
    })
}

async fn run_once(engine: Engine) -> ExitCode {
    let result = tokio::select! {
        result = engine.run_once() => result,
        () = shutdown() => Err(anyhow!("interrupted")),
    };
    engine.alerter.flush(Duration::from_secs(15)).await;
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("run once", "error" => format!("{e:#}"));
            ExitCode::FAILURE
        }
    }
}

/// Returns only when something broke.
async fn daemon(mut engine: Engine, mut watch: ConfigWatch) -> Result<()> {
    watch.listen();
    loop {
        let cfg = Arc::new(run_until_changed(&engine, &mut watch).await?);
        let store = if cfg.state_dir == engine.cfg.state_dir {
            engine.store.clone()
        } else {
            let store = open_store(&cfg.state_dir)?;
            if let Err(e) = move_queue(&engine.store, &store) {
                error!("move undelivered alerts to the new state directory", "error" => format!("{e:#}"));
            }
            store
        };
        let alerter = Alerter::new(cfg.clone(), store.clone());
        info!("config reloaded", "checks" => cfg.checks().len());
        engine = engine.reloaded(cfg, store, alerter);
    }
}

/// Runs everything with one config until the file holds another, then stops it all.
async fn run_until_changed(engine: &Engine, watch: &mut ConfigWatch) -> Result<Config> {
    let Engine {
        cfg,
        store,
        alerter,
        ..
    } = engine;
    let web = cfg.web.enabled.then(|| Web::start(engine));
    // Tasks of their own, so that nothing in them can stop healing. Dropping the set ends them.
    let mut extras = JoinSet::new();
    extras.spawn(hub::send_reports(cfg.clone(), store.clone()));
    extras.spawn(inventory::keep_history(cfg.clone(), store.clone()));
    extras.spawn(hub::watch_servers(
        cfg.clone(),
        store.clone(),
        alerter.clone(),
    ));
    if let Some(watchdog) = cfg.watchdog.clone() {
        extras.spawn(call_watchdog(watchdog, engine.clone()));
    }

    let (stop, stopped) = oneshot::channel::<()>();
    let monitoring = engine.run_until(async {
        let _ = stopped.await;
    });
    let alerts = alerter.run();
    tokio::pin!(monitoring, alerts);
    let next = tokio::select! {
        result = &mut monitoring => return Err(ended(result)),
        () = &mut alerts => bail!("alert delivery ended"),
        next = watch.changed() => next,
    };

    // The dashboard and alerts go on while a running fix finishes.
    let _ = stop.send(());
    tokio::select! {
        result = &mut monitoring => result?,
        () = &mut alerts => bail!("alert delivery ended"),
    }
    let delivered = async {
        tokio::select! {
            () = &mut alerts => {}
            _ = timeout(ALERTS_STOP, nothing_due(store)) => {}
        }
    };
    let closed = async {
        if let Some(web) = web {
            web.stop().await;
        }
    };
    tokio::join!(delivered, closed);
    extras.shutdown().await;
    Ok(next)
}

fn ended(result: Result<()>) -> anyhow::Error {
    result.err().unwrap_or_else(|| anyhow!("monitoring ended"))
}

/// An alert stays due while it is being sent, so then none is cut off and sent twice.
async fn nothing_due(store: &Store) {
    while store.due_deliveries().is_ok_and(|due| !due.is_empty()) {
        sleep(Duration::from_millis(100)).await;
    }
}

/// Takes undelivered alerts along when `state_dir` changes.
fn move_queue(from: &Store, to: &Store) -> Result<()> {
    type Row = (i64, String, String, i64, i64);
    let rows: Vec<Row> = from.rows(
        "SELECT id, channel, event, attempts, next_try_at FROM outbox ORDER BY id",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    for (id, channel, event, attempts, next_try_at) in rows {
        to.execute(
            "INSERT INTO outbox (channel, event, attempts, next_try_at) VALUES (?1, ?2, ?3, ?4)",
            (channel, event, attempts, next_try_at),
        )?;
        from.delivered(id)?;
    }
    Ok(())
}

struct Web {
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Web {
    fn start(engine: &Engine) -> Self {
        let app = web::App {
            cfg: engine.cfg.clone(),
            store: engine.store.clone(),
            alerter: engine.alerter.clone(),
            dry_run: engine.dry_run,
        };
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let stopped = async {
                let _ = stopped.await;
            };
            if let Err(e) = web::serve(app, stopped).await {
                error!("web dashboard stopped", "error" => format!("{e:#}"));
            }
        });
        Self { stop, task }
    }

    /// Lets open requests finish for a while. The port is free afterwards.
    async fn stop(mut self) {
        let _ = self.stop.send(());
        if timeout(WEB_STOP, &mut self.task).await.is_err() {
            self.task.abort();
            let _ = self.task.await;
        }
    }
}

/// Calls the watchdog's address while checks complete. When this agent hangs or dies the calls
/// stop, and the service behind the address raises the alarm.
async fn call_watchdog(watchdog: Watchdog, engine: Engine) {
    let mut failed = false;
    loop {
        while !engine.progressing() {
            sleep(Duration::from_secs(1)).await;
        }
        match call(&watchdog.url).await {
            Ok(()) => failed = false,
            // Once, not on every call while it lasts.
            Err(e) if !failed => {
                failed = true;
                warning!("watchdog call failed", "error" => format!("{e:#}"));
            }
            Err(_) => {}
        }
        sleep(watchdog.interval.std()).await;
    }
}

/// Errors never contain the address, which is a secret.
async fn call(url: &str) -> Result<()> {
    let response = alert::http()?
        .get(url)
        .timeout(WATCHDOG_TIMEOUT)
        .send()
        .await
        .map_err(|e| anyhow!(alert::describe(&e.without_url())))?;
    if !response.status().is_success() {
        bail!("the watchdog service returned {}", response.status());
    }
    Ok(())
}

/// Tells one version of a file from the next, also when an editor replaces it.
#[derive(Debug, Clone, PartialEq)]
struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
    inode: u64,
}

struct ConfigWatch {
    path: PathBuf,
    /// The version last read. None when there was no file.
    seen: Option<Stamp>,
    /// The config in use, for comparing.
    current: String,
    #[cfg(unix)]
    hangup: Option<tokio::signal::unix::Signal>,
}

impl ConfigWatch {
    fn new(path: &Path) -> Self {
        Self {
            path: path.into(),
            seen: None,
            current: String::new(),
            #[cfg(unix)]
            hangup: None,
        }
    }

    /// From here on SIGHUP no longer ends the program.
    fn listen(&mut self) {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            self.hangup = signal(SignalKind::hangup()).ok();
        }
    }

    fn load(&mut self) -> Result<Config> {
        // Before reading, so that a change in between is noticed.
        self.seen = self.stamp();
        let cfg = Config::load(&self.path)?;
        self.current = format!("{cfg:?}");
        Ok(cfg)
    }

    fn stamp(&self) -> Option<Stamp> {
        let meta = std::fs::metadata(&self.path).ok()?;
        #[cfg(unix)]
        let inode = std::os::unix::fs::MetadataExt::ino(&meta);
        #[cfg(not(unix))]
        let inode = 0;
        Some(Stamp {
            modified: meta.modified().ok(),
            len: meta.len(),
            inode,
        })
    }

    /// Resolves with the next config that is valid and different.
    async fn changed(&mut self) -> Config {
        let mut poll = interval(WATCH_EVERY);
        poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = poll.tick() => {
                    if self.stamp() == self.seen {
                        continue;
                    }
                }
                () = self.hangup() => {}
            }
            self.settle().await;
            let before = self.current.clone();
            match self.load() {
                Ok(cfg) if self.current != before => return cfg,
                Ok(_) => info!("config file read again, nothing changed"),
                Err(e) => {
                    error!("the changed config is not valid, keeping the old one", "path" => self.path.display(), "error" => format!("{e:#}"));
                }
            }
        }
    }

    /// Waits until an editor is done writing.
    async fn settle(&self) {
        let mut stamp = self.stamp();
        loop {
            sleep(SETTLE).await;
            let again = self.stamp();
            if again == stamp {
                return;
            }
            stamp = again;
        }
    }

    /// Resolves on SIGHUP.
    #[cfg(unix)]
    async fn hangup(&mut self) {
        match &mut self.hangup {
            Some(hangup) => _ = hangup.recv().await,
            None => std::future::pending().await,
        }
    }

    #[cfg(not(unix))]
    async fn hangup(&mut self) {
        std::future::pending().await
    }
}

/// Resolves on SIGINT or SIGTERM.
async fn shutdown() {
    let interrupt = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut signal) => _ = signal.recv().await,
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
}
