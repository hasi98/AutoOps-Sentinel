//! The long-running process: engine, alert delivery and dashboard.
use crate::{
    alert::Alerter, config::Config, engine::Engine, error, info, store::Store, warning, web,
};
use std::{path::Path, process::ExitCode, sync::Arc, time::Duration};

/// Runs the agent, or one evaluation with `once`.
pub async fn run(config: &Path, once: bool, dry_run: bool) -> ExitCode {
    let cfg = match Config::load(config) {
        Ok(cfg) => Arc::new(cfg),
        Err(e) => {
            error!("load config", "path" => config.display(), "error" => format!("{e:#}"));
            return ExitCode::FAILURE;
        }
    };
    let store = Store::open(&cfg.state_dir).or_else(|e| {
        warning!("open state database, using memory only", "path" => cfg.state_dir.display(), "error" => format!("{e:#}"));
        Store::in_memory()
    });
    let store = match store {
        Ok(store) => store,
        Err(e) => {
            error!("open state database", "error" => format!("{e:#}"));
            return ExitCode::FAILURE;
        }
    };
    let alerter = Alerter::new(cfg.clone(), store.clone());
    let engine = Engine {
        cfg,
        store,
        alerter,
        dry_run,
    };
    if once {
        run_once(engine).await
    } else {
        daemon(engine).await
    }
}

async fn run_once(engine: Engine) -> ExitCode {
    let result = tokio::select! {
        result = engine.run_once() => result,
        () = shutdown() => Err(anyhow::anyhow!("interrupted")),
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

async fn daemon(engine: Engine) -> ExitCode {
    let Engine {
        cfg,
        store,
        alerter,
        dry_run,
    } = engine.clone();
    if cfg.web.enabled {
        let app = web::App {
            cfg,
            store,
            alerter: alerter.clone(),
            dry_run,
        };
        // Its own task, so that nothing in the dashboard can stop healing.
        tokio::spawn(async move {
            if let Err(e) = web::serve(app, std::future::pending()).await {
                error!("web dashboard stopped", "error" => format!("{e:#}"));
            }
        });
    }
    let stopped = tokio::select! {
        result = engine.run() => result.err().map_or_else(String::new, |e| format!("{e:#}")),
        () = alerter.run() => "alert delivery ended".into(),
        () = shutdown() => {
            info!("autoops sentinel stopped");
            return ExitCode::SUCCESS;
        }
    };
    error!("agent stopped", "error" => stopped);
    ExitCode::FAILURE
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
