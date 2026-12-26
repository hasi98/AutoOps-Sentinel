//! Dashboard and JSON API. See docs/api.md.
mod api;
mod auth;
pub mod users;

use crate::{
    alert::Alerter,
    config::Config,
    store::{Store, create_private_dir},
};
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::json;
use std::{
    fs::OpenOptions,
    io::{ErrorKind, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

const MAX_BODY: usize = 64 * 1024;
const MIN_TOKEN: usize = 16;

#[derive(Clone)]
pub struct App {
    pub cfg: Arc<Config>,
    pub store: Store,
    pub alerter: Alerter,
    pub dry_run: bool,
}

/// Reads or creates the login token. Returns it with the path it lives at.
pub fn token(cfg: &Config) -> Result<(String, PathBuf)> {
    let configured = !cfg.web.token_file.as_os_str().is_empty();
    let path = if configured {
        cfg.web.token_file.clone()
    } else {
        cfg.state_dir.join("web-token")
    };
    let raw = match std::fs::read_to_string(&path) {
        Err(e) if e.kind() == ErrorKind::NotFound && !configured => {
            create_token(&cfg.state_dir, &path).and_then(|()| Ok(std::fs::read_to_string(&path)?))
        }
        other => other.map_err(Into::into),
    };
    let token = raw
        .with_context(|| format!("web token {}", path.display()))?
        .trim()
        .to_owned();
    ensure!(
        token.len() >= MIN_TOKEN,
        "web token in {} must be at least {MIN_TOKEN} characters",
        path.display()
    );
    Ok((token, path))
}

/// Writes a private temporary file and links it into place, so that another process starting at
/// the same time sees either no token or a complete one, and both end up with the same.
fn create_token(dir: &Path, path: &Path) -> Result<()> {
    create_private_dir(dir)?;
    let temp = path.with_extension(format!("{:016x}.tmp", rand::random::<u64>()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = (|| {
        let mut file = options.open(&temp)?;
        writeln!(file, "{}", auth::random_hex())?;
        file.sync_all()?;
        match std::fs::hard_link(&temp, path) {
            Err(e) if e.kind() != ErrorKind::AlreadyExists => Err(e),
            _ => Ok(()),
        }
    })();
    let _ = std::fs::remove_file(&temp);
    Ok(written?)
}

/// All routes, ready to serve or to call in tests.
pub fn router(app: App, token: String) -> Router {
    let auth = Arc::new(auth::Auth::new(&token, app.cfg.web.secure_cookie));
    let asset = |kind: &'static str, body: &'static str| {
        get(move || async move {
            (
                [
                    (header::CONTENT_TYPE, kind),
                    (header::CACHE_CONTROL, "no-cache"),
                ],
                body,
            )
        })
    };
    Router::new()
        .merge(api::routes(app, auth.clone()))
        .merge(auth::routes(auth))
        .route(
            "/",
            asset(
                "text/html; charset=utf-8",
                include_str!("assets/index.html"),
            ),
        )
        .route(
            "/app.js",
            asset(
                "text/javascript; charset=utf-8",
                include_str!("assets/app.js"),
            ),
        )
        .route(
            "/style.css",
            asset("text/css; charset=utf-8", include_str!("assets/style.css")),
        )
        .fallback(|| async { Error::new(StatusCode::NOT_FOUND, "not found") })
        .method_not_allowed_fallback(|| async {
            Error::new(StatusCode::METHOD_NOT_ALLOWED, "method not allowed")
        })
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(middleware::from_fn(security_headers))
}

/// Binds `cfg.web.listen` and serves until `stop` resolves, then finishes open requests.
pub async fn serve(app: App, stop: impl Future<Output = ()> + Send + 'static) -> Result<()> {
    let (token, path) = token(&app.cfg)?;
    let listen = app.cfg.web.listen.clone();
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .with_context(|| format!("web dashboard: listen on {listen}"))?;
    let address = listener.local_addr()?;
    crate::info!("web dashboard started", "address" => address, "token_file" => path.display());
    if !address.ip().is_loopback() && !app.cfg.web.secure_cookie {
        crate::warning!(
            "web dashboard is reachable from the network without HTTPS; put it behind an HTTPS proxy and set web.secure_cookie",
            "address" => address
        );
    }
    axum::serve(
        listener,
        router(app, token).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(stop)
    .await?;
    Ok(())
}

async fn security_headers(request: Request, next: Next) -> Response {
    let cacheable =
        !request.uri().path().starts_with("/api") && !request.uri().path().starts_with("/ping");
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    let csp = "default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'";
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(csp),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    if !cacheable {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

/// The data behind these locks stays valid if a handler panics.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An error response: `{"error": "message"}`.
#[derive(Debug)]
struct Error(StatusCode, String);

impl Error {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self(status, message.into())
    }
    fn bad(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for Error {
    fn from(e: anyhow::Error) -> Self {
        crate::error!("web request failed", "error" => format!("{e:#}"));
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal error, see the agent's log",
        )
    }
}

macro_rules! from_rejection {
    ($($rejection:ident),*) => {
        $(impl From<axum::extract::rejection::$rejection> for Error {
            fn from(e: axum::extract::rejection::$rejection) -> Self {
                Self::new(e.status(), e.body_text())
            }
        })*
    };
}
from_rejection!(JsonRejection, PathRejection, QueryRejection);
