//! Handlers for everything behind the sign-in, and the heartbeat endpoint.
use super::{App, Error, audit, auth, auth::Caller, lock};
use crate::{
    alert,
    config::{Common, Kind},
    inventory::{self, Collector, Watches},
    maintenance,
    model::*,
    remediate,
};
use axum::{
    Extension, Json, Router,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::{StatusCode, header},
    response::IntoResponse,
    routing::{delete, get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    ops::Deref,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

const DAY: i64 = 86_400;
const MAX_REASON: usize = 200;
const MAX_SAMPLES: usize = 500;
/// Uptime reads a day of samples per check, too much for every poll of the overview.
const UPTIME_CACHE: Duration = Duration::from_secs(30);

type Result<T> = std::result::Result<T, Error>;
type Body<T> = std::result::Result<Json<T>, JsonRejection>;
type Params<T> = std::result::Result<Query<T>, QueryRejection>;
type Id = std::result::Result<Path<i64>, PathRejection>;
type Name = std::result::Result<Path<String>, PathRejection>;

pub struct Inner {
    pub app: App,
    host: String,
    pub checks: Vec<(Common, Kind)>,
    /// Hashed token and check name.
    heartbeats: Vec<(auth::Hash, String)>,
    uptime: Mutex<Option<(Instant, HashMap<String, f64>)>>,
    diagnosing: Mutex<HashSet<String>>,
    inventory: Collector,
}

#[derive(Clone)]
pub struct Api(Arc<Inner>);

impl Deref for Api {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

/// Everything here needs sign-in.
pub fn routes(api: Api) -> Router {
    let mut router = Router::new();
    if api.app.cfg.web.server_page {
        router = router
            .route("/api/server", get(server))
            .route("/api/server/history", get(server_history));
    }
    router
        .route("/api/overview", get(overview))
        .route("/api/checks/{name}", get(check))
        .route("/api/checks/{name}/run", post(run_check))
        .route("/api/checks/{name}/reset", post(reset_check))
        .route("/api/checks/{name}/diagnose", post(diagnose))
        .route("/api/alerts", get(alerts))
        .route("/api/alerts/test", post(test_alerts))
        .route("/api/audit", get(audit_entries))
        .route("/api/approvals", get(approvals))
        .route("/api/approvals/{id}", post(decide))
        .route("/api/maintenance", get(windows).post(pause))
        .route("/api/maintenance/{id}", delete(resume))
        .route("/api/settings", get(settings))
        .with_state(api)
}

/// The secret is the token in the path.
pub fn heartbeats(api: Api) -> Router {
    Router::new()
        .route("/ping/{token}", get(ping).post(ping))
        .with_state(api)
}

impl Api {
    pub fn new(app: App) -> Self {
        let checks = app.cfg.checks();
        let heartbeats = checks
            .iter()
            .filter_map(|(common, kind)| match kind {
                Kind::Heartbeat(h) => Some((auth::hash(&h.token), common.name.clone())),
                _ => None,
            })
            .collect();
        Self(Arc::new(Inner {
            app,
            inventory: Collector::new(crate::hub::host()),
            host: crate::hub::host(),
            checks,
            heartbeats,
            uptime: Mutex::default(),
            diagnosing: Mutex::default(),
        }))
    }

    fn find(&self, name: &str) -> Result<&(Common, Kind)> {
        let found = self.checks.iter().find(|(common, _)| common.name == name);
        found.ok_or_else(|| Error::new(StatusCode::NOT_FOUND, "no such check"))
    }

    fn view(
        &self,
        (common, kind): &(Common, Kind),
        state: Option<CheckState>,
        uptime_24h: Option<f64>,
    ) -> CheckView {
        CheckView {
            state: CheckState {
                name: common.name.clone(),
                kind: kind.name().into(),
                severity: common.severity,
                ..state.unwrap_or_default()
            },
            maintenance: maintenance::active(&self.app.cfg, &self.app.store, &common.name),
            has_fix: !common.levels().is_empty(),
            uptime_24h,
        }
    }

    /// By check, for those with samples in the last 24 hours.
    pub fn uptimes(&self) -> Result<HashMap<String, f64>> {
        let mut cache = lock(&self.uptime);
        if let Some((read, uptime)) = &*cache
            && read.elapsed() < UPTIME_CACHE
        {
            return Ok(uptime.clone());
        }
        let names: Vec<_> = self
            .checks
            .iter()
            .map(|(common, _)| common.name.clone())
            .collect();
        let uptime = self.app.store.uptime(&names, now() - DAY)?;
        *cache = Some((Instant::now(), uptime.clone()));
        Ok(uptime)
    }

    fn log_action(&self, by: &Caller, check: &str, action: &str, output: String) -> Result<()> {
        audit(&self.app.store, &by.actor(), check, action, output)?;
        Ok(())
    }

    fn log_window(&self, by: &Caller, action: &str, window: &Maintenance) -> Result<()> {
        if window.checks.is_empty() {
            return self.log_action(by, "", action, window.reason.clone());
        }
        window
            .checks
            .iter()
            .try_for_each(|check| self.log_action(by, check, action, window.reason.clone()))
    }
}

#[derive(Serialize)]
struct CheckView {
    #[serde(flatten)]
    state: CheckState,
    maintenance: Option<String>,
    has_fix: bool,
    uptime_24h: Option<f64>,
}

#[derive(Default, Serialize)]
pub struct Counts {
    healthy: u32,
    failing: u32,
    unhealthy: u32,
    awaiting_approval: u32,
    gave_up: u32,
    pending: u32,
}

impl Counts {
    pub fn add(&mut self, phase: Phase) {
        *match phase {
            Phase::Healthy => &mut self.healthy,
            Phase::Failing => &mut self.failing,
            Phase::Unhealthy => &mut self.unhealthy,
            Phase::AwaitingApproval => &mut self.awaiting_approval,
            Phase::GaveUp => &mut self.gave_up,
            Phase::Pending => &mut self.pending,
        } += 1;
    }
}

async fn overview(State(api): State<Api>) -> Result<Json<Value>> {
    let store = &api.app.store;
    let mut states: HashMap<_, _> = store
        .states()?
        .into_iter()
        .map(|state| (state.name.clone(), state))
        .collect();
    let uptimes = api.uptimes()?;
    let mut counts = Counts::default();
    let checks: Vec<_> = api
        .checks
        .iter()
        .map(|check| {
            let name = &check.0.name;
            let view = api.view(check, states.remove(name), uptimes.get(name).copied());
            counts.add(view.state.phase);
            view
        })
        .collect();
    Ok(Json(json!({
        "host": api.host,
        "version": env!("CARGO_PKG_VERSION"),
        "now": now(),
        "dry_run": api.app.dry_run,
        "ai_enabled": api.app.cfg.ai.enabled,
        "hub": api.app.cfg.web.hub,
        "last_run": checks.iter().map(|view| view.state.last_run).max().unwrap_or(0),
        "counts": counts,
        "checks": checks,
        "pending_approvals": store.pending_approvals()?,
    })))
}

#[derive(Deserialize)]
struct Hours {
    hours: Option<i64>,
}

impl Hours {
    fn get(self) -> Result<i64> {
        let hours = self.hours.unwrap_or(24);
        if !(1..=720).contains(&hours) {
            return Err(Error::bad("hours must be 1 to 720"));
        }
        Ok(hours)
    }
}

async fn server(State(api): State<Api>) -> Result<impl IntoResponse> {
    let watches = Watches {
        checks: &api.checks,
        config: &api.app.cfg.path,
    };
    let body = api.inventory.json(&watches).await?;
    Ok(([(header::CONTENT_TYPE, "application/json")], body))
}

async fn server_history(
    State(api): State<Api>,
    query: Params<Hours>,
) -> Result<Json<Vec<inventory::Point>>> {
    let hours = query?.0.get()?;
    Ok(Json(inventory::history(&api.app.store, hours, now())?))
}

async fn check(State(api): State<Api>, name: Name, query: Params<Hours>) -> Result<Json<Value>> {
    let Path(name) = name?;
    let hours = query?.0.get()?;
    let found = api.find(&name)?;
    let store = &api.app.store;
    let uptime = store
        .uptime(std::slice::from_ref(&name), now() - DAY)?
        .remove(&name);
    let levels: Vec<_> = found
        .0
        .levels()
        .iter()
        .map(|level| {
            let steps: Vec<_> = level.steps.iter().map(remediate::describe).collect();
            json!({ "steps": steps, "attempts": level.attempts, "approval": level.approval })
        })
        .collect();
    Ok(Json(json!({
        "check": api.view(found, store.state(&name)?, uptime),
        "config": check_config(&api, &name)?,
        "levels": levels,
        "samples": store.samples(&name, now() - hours * 3600, MAX_SAMPLES)?,
        "audit": store.audit(Some(&name), None, 50)?,
        "diagnoses": store.diagnoses(&name, 10)?,
    })))
}

/// The check's entry from the serialized config, which leaves secrets out.
fn check_config(api: &Api, name: &str) -> Result<Value> {
    let config = serde_json::to_value(&*api.app.cfg).map_err(anyhow::Error::from)?;
    let lists = config
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, _)| key.ends_with("_checks"));
    let mut entries = lists.filter_map(|(_, list)| list.as_array()).flatten();
    Ok(entries
        .find(|entry| entry["name"] == name)
        .cloned()
        .unwrap_or_default())
}

async fn run_check(
    State(api): State<Api>,
    Extension(by): Extension<Caller>,
    name: Name,
) -> Result<StatusCode> {
    request(&api, &by, name?.0, "run", Request::RunNow)
}

async fn reset_check(
    State(api): State<Api>,
    Extension(by): Extension<Caller>,
    name: Name,
) -> Result<StatusCode> {
    request(&api, &by, name?.0, "reset", Request::Reset)
}

fn request(
    api: &Api,
    by: &Caller,
    name: String,
    action: &str,
    request: fn(String) -> Request,
) -> Result<StatusCode> {
    api.find(&name)?;
    api.app.store.add_request(&request(name.clone()))?;
    api.log_action(by, &name, action, String::new())?;
    Ok(StatusCode::ACCEPTED)
}

/// Frees the check's slot when the request finishes or the client goes away.
struct Diagnosing<'a>(&'a Api, &'a str);

impl Drop for Diagnosing<'_> {
    fn drop(&mut self) {
        lock(&self.0.diagnosing).remove(self.1);
    }
}

async fn diagnose(State(api): State<Api>, name: Name) -> Result<Json<Diagnosis>> {
    let Path(name) = name?;
    api.find(&name)?;
    let cfg = &api.app.cfg;
    if !cfg.ai.enabled {
        return Err(Error::new(
            StatusCode::CONFLICT,
            "AI diagnosis is off in the config",
        ));
    }
    if !lock(&api.diagnosing).insert(name.clone()) {
        return Err(Error::new(
            StatusCode::CONFLICT,
            "a diagnosis of this check is already running",
        ));
    }
    let _slot = Diagnosing(&api, &name);
    let diagnosis = crate::ai::diagnose(cfg, &api.app.store, &name).await;
    Ok(Json(diagnosis.map_err(|e| {
        Error::new(StatusCode::BAD_GATEWAY, format!("{e:#}"))
    })?))
}

#[derive(Deserialize)]
struct Page {
    check: Option<String>,
    before: Option<i64>,
    limit: Option<usize>,
}

impl Page {
    fn limit(&self) -> usize {
        self.limit.unwrap_or(50).clamp(1, 200)
    }
}

async fn alerts(State(api): State<Api>, page: Params<Page>) -> Result<Json<Vec<AlertRecord>>> {
    let page = page?;
    Ok(Json(api.app.store.alerts(page.before, page.limit())?))
}

async fn test_alerts(State(api): State<Api>) -> Json<Value> {
    let results = api.app.alerter.test().await;
    results
        .into_iter()
        .map(|(channel, error)| json!({ "channel": channel, "error": error }))
        .collect::<Value>()
        .into()
}

/// Entries of checks that left the config stay readable, so the name is not validated.
async fn audit_entries(
    State(api): State<Api>,
    page: Params<Page>,
) -> Result<Json<Vec<AuditEntry>>> {
    let page = page?;
    Ok(Json(api.app.store.audit(
        page.check.as_deref(),
        page.before,
        page.limit(),
    )?))
}

async fn approvals(State(api): State<Api>) -> Result<Json<Vec<Approval>>> {
    Ok(Json(api.app.store.approvals(200)?))
}

#[derive(Deserialize)]
struct Decision {
    approve: bool,
}

async fn decide(
    State(api): State<Api>,
    Extension(by): Extension<Caller>,
    id: Id,
    body: Body<Decision>,
) -> Result<Json<Approval>> {
    let (Path(id), Json(decision)) = (id?, body?);
    let store = &api.app.store;
    if let Some(approval) = store.decide_approval(id, decision.approve, &by.actor())? {
        return Ok(Json(approval));
    }
    Err(match store.approval(id)? {
        Some(_) => Error::new(
            StatusCode::CONFLICT,
            "this approval was already decided or has expired",
        ),
        None => Error::new(StatusCode::NOT_FOUND, "no such approval"),
    })
}

async fn windows(State(api): State<Api>) -> Result<Json<Value>> {
    Ok(Json(
        json!({ "scheduled": api.app.cfg.maintenance, "temporary": api.app.store.maintenance()? }),
    ))
}

#[derive(Deserialize)]
struct Pause {
    reason: String,
    #[serde(default)]
    checks: Vec<String>,
    minutes: i64,
    starts_at: Option<i64>,
}

async fn pause(
    State(api): State<Api>,
    Extension(by): Extension<Caller>,
    body: Body<Pause>,
) -> Result<Json<Maintenance>> {
    let Json(Pause {
        reason,
        mut checks,
        minutes,
        starts_at,
    }) = body?;
    let reason = reason.trim();
    if reason.is_empty() || reason.chars().count() > MAX_REASON {
        return Err(Error::bad(format!(
            "reason must be 1 to {MAX_REASON} characters"
        )));
    }
    if !(1..=43_200).contains(&minutes) {
        return Err(Error::bad("minutes must be 1 to 43200"));
    }
    if let Some(unknown) = checks.iter().find(|name| api.find(name).is_err()) {
        return Err(Error::bad(format!("unknown check {unknown:?}")));
    }
    checks.sort();
    checks.dedup();
    let now = now();
    let starts_at = starts_at.unwrap_or(now).max(now);
    if starts_at > now + 365 * DAY {
        return Err(Error::bad("starts_at must be within a year"));
    }
    let window = api.app.store.add_maintenance(
        reason,
        &checks,
        starts_at,
        starts_at + minutes * 60,
        &by.actor(),
    )?;
    api.log_window(&by, "pause", &window)?;
    Ok(Json(window))
}

async fn resume(
    State(api): State<Api>,
    Extension(by): Extension<Caller>,
    id: Id,
) -> Result<StatusCode> {
    let Path(id) = id?;
    let store = &api.app.store;
    let window = store
        .maintenance()?
        .into_iter()
        .find(|window| window.id == id);
    match window {
        Some(window) if store.end_maintenance(id)? => api.log_window(&by, "resume", &window)?,
        _ => {
            return Err(Error::new(
                StatusCode::NOT_FOUND,
                "no such maintenance window",
            ));
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn settings(State(api): State<Api>) -> Json<Value> {
    Json(json!({ "config": *api.app.cfg, "channels": alert::channels(&api.app.cfg) }))
}

async fn ping(State(api): State<Api>, token: Name) -> Result<&'static str> {
    let given = auth::hash(&token?.0);
    // Compares every token, so timing does not tell which one was close.
    let mut found = None;
    for (token, name) in &api.heartbeats {
        if bool::from(token.ct_eq(&given)) {
            found = Some(name);
        }
    }
    let name = found.ok_or_else(|| Error::new(StatusCode::NOT_FOUND, "not found"))?;
    api.app.store.beat(name)?;
    Ok("ok")
}
