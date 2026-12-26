//! The hub's routes: reports from other servers, and managing which ones may send them.
use super::{
    Error, audit,
    auth::{Caller, Client, Limiter, bearer},
    lock,
};
use crate::{
    hub,
    model::{Report, now},
    store::Store,
};
use axum::{
    Extension, Json, Router,
    extract::{
        DefaultBodyLimit, FromRequest, Path, Request, State,
        rejection::{JsonRejection, PathRejection},
    },
    http::StatusCode,
    routing::{delete, get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

/// Room for well over a thousand checks: the sender cuts long texts.
const MAX_REPORT: usize = 4 * 1024 * 1024;

type Result<T> = std::result::Result<T, Error>;

struct Reports {
    store: Store,
    /// Apart from the sign-in limit, so that a removed server that keeps trying from behind the same
    /// proxy cannot keep people out.
    limiter: Mutex<Limiter>,
}

/// Not behind the sign-in: a server's token is good for this one route and nothing else.
pub fn reports(store: Store) -> Router {
    let state = Reports {
        store,
        limiter: Mutex::new(Limiter::new(Instant::now())),
    };
    Router::new()
        .route("/api/hub/report", post(report))
        .layer(DefaultBodyLimit::max(MAX_REPORT))
        .with_state(Arc::new(state))
}

pub fn routes(store: Store) -> Router {
    Router::new()
        .route("/api/servers", get(list).post(add))
        .route("/api/servers/{name}", delete(remove))
        .with_state(store)
}

/// The token is checked before the body is read. A right one always passes: tokens are random and
/// too long to guess, and refusing a report would look like a silent server.
async fn report(
    State(state): State<Arc<Reports>>,
    Client(ip): Client,
    request: Request,
) -> Result<StatusCode> {
    let token = bearer(request.headers()).unwrap_or_default();
    let Some(name) = hub::server_name(&state.store, token)? else {
        let mut limiter = lock(&state.limiter);
        let now = Instant::now();
        if !limiter.allows(ip, now) {
            return Err(Error::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too many wrong tokens, wait a few seconds",
            ));
        }
        limiter.failed(ip, now);
        crate::warning!("server report refused, wrong token", "ip" => ip);
        return Err(Error::new(StatusCode::UNAUTHORIZED, "wrong token"));
    };
    let Json(report) = Json::<Report>::from_request(request, &()).await?;
    hub::save_report(&state.store, &name, report)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list(State(store): State<Store>) -> Result<Json<Value>> {
    let now = now();
    let servers: Vec<_> = hub::list(&store)?
        .into_iter()
        .map(|server| {
            let online = hub::online(&server, now);
            let mut counts = super::api::Counts::default();
            let (host, version, checks, approvals) = match server.report {
                Some(r) => (Some(r.host), Some(r.version), r.checks, r.pending_approvals),
                None => (None, None, vec![], vec![]),
            };
            checks.iter().for_each(|check| counts.add(check.phase));
            json!({
                "name": server.name,
                "host": host,
                "version": version,
                "added_at": server.added_at,
                "last_seen": server.last_seen,
                "online": online,
                "counts": counts,
                "checks": checks,
                "pending_approvals": approvals,
            })
        })
        .collect();
    Ok(Json(servers.into()))
}

#[derive(Deserialize)]
struct NewServer {
    name: String,
}

async fn add(
    State(store): State<Store>,
    Extension(caller): Extension<Caller>,
    body: std::result::Result<Json<NewServer>, JsonRejection>,
) -> Result<(StatusCode, Json<Value>)> {
    let Json(NewServer { name }) = body?;
    hub::check_name(&name).map_err(|e| Error::bad(e.to_string()))?;
    let token = hub::add(&store, &name)?
        .ok_or_else(|| Error::new(StatusCode::CONFLICT, "that name is already taken"))?;
    let action = format!("add server {name}");
    audit(&store, &caller.actor(), "", &action, String::new())?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "name": name, "token": token })),
    ))
}

async fn remove(
    State(store): State<Store>,
    Extension(caller): Extension<Caller>,
    name: std::result::Result<Path<String>, PathRejection>,
) -> Result<StatusCode> {
    let Path(name) = name?;
    if !hub::remove(&store, &name)? {
        return Err(Error::new(StatusCode::NOT_FOUND, "no such server"));
    }
    let action = format!("remove server {name}");
    audit(&store, &caller.actor(), "", &action, String::new())?;
    Ok(StatusCode::NO_CONTENT)
}
