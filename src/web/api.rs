//! Handlers for everything behind the sign-in, and the heartbeat endpoint.
use super::{App, Error, auth, lock};
use crate::{
    alert,
    config::{Common, Kind},
    maintenance,
    model::*,
    remediate,
};
use axum::{
    Json, Router,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::StatusCode,
    middleware,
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

struct Inner {
    app: App,
    host: String,
    checks: Vec<(Common, Kind)>,
    /// Hashed token and check name.
    heartbeats: Vec<(auth::Hash, String)>,
    uptime: Mutex<Option<(Instant, HashMap<String, f64>)>>,
    diagnosing: Mutex<HashSet<String>>,
}

#[derive(Clone)]
struct Api(Arc<Inner>);

impl Deref for Api {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

/// Everything here needs sign-in, except the heartbeat route, whose secret is the token in its path.
pub fn routes(app: App, auth: Arc<auth::Auth>) -> Router {
    let api = Api::new(app);
    let signed_in = Router::new()
        .route("/api/overview", get(overview))
        .route("/api/checks/{name}", get(check))
        .route("/api/checks/{name}/run", post(run_check))
        .route("/api/checks/{name}/reset", post(reset_check))
        .route("/api/checks/{name}/diagnose", post(diagnose))
        .route("/api/alerts", get(alerts))
        .route("/api/alerts/test", post(test_alerts))
        .route("/api/audit", get(audit))
        .route("/api/approvals", get(approvals))
        .route("/api/approvals/{id}", post(decide))
        .route("/api/maintenance", get(windows).post(pause))
        .route("/api/maintenance/{id}", delete(resume))
        .route("/api/settings", get(settings))
        .route_layer(middleware::from_fn_with_state(auth, auth::require));
    signed_in
        .route("/ping/{token}", get(ping).post(ping))
        .with_state(api)
}

impl Api {
    fn new(app: App) -> Self {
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
            host: host(),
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

    fn uptimes(&self) -> Result<HashMap<String, f64>> {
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

    /// Records what an operator did. `check` is empty when it covers all of them, as in the CLI.
    fn log_action(&self, check: &str, action: &str, output: String) -> Result<()> {
        self.app.store.add_audit(&AuditEntry {
            id: 0,
            time: now(),
            check: check.into(),
            action: action.into(),
            level: 0,
            attempt: 0,
            result: FixResult::Succeeded,
            output,
            duration_ms: 0,
            actor: "web".into(),
        })?;
        Ok(())
    }

    fn log_window(&self, action: &str, window: &Maintenance) -> Result<()> {
        if window.checks.is_empty() {
            return self.log_action("", action, window.reason.clone());
        }
        window
            .checks
            .iter()
            .try_for_each(|check| self.log_action(check, action, window.reason.clone()))
    }
}

fn host() -> String {
    #[cfg(unix)]
    let name = nix::unistd::gethostname()
        .ok()
        .and_then(|name| name.into_string().ok());
    #[cfg(not(unix))]
    let name = std::env::var("COMPUTERNAME").ok();
    name.unwrap_or_else(|| "unknown".into())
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
struct Counts {
    healthy: u32,
    failing: u32,
    unhealthy: u32,
    awaiting_approval: u32,
    gave_up: u32,
    pending: u32,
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
            *match view.state.phase {
                Phase::Healthy => &mut counts.healthy,
                Phase::Failing => &mut counts.failing,
                Phase::Unhealthy => &mut counts.unhealthy,
                Phase::AwaitingApproval => &mut counts.awaiting_approval,
                Phase::GaveUp => &mut counts.gave_up,
                Phase::Pending => &mut counts.pending,
            } += 1;
            view
        })
        .collect();
    Ok(Json(json!({
        "host": api.host,
        "version": env!("CARGO_PKG_VERSION"),
        "now": now(),
        "dry_run": api.app.dry_run,
        "ai_enabled": api.app.cfg.ai.enabled,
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

async fn check(State(api): State<Api>, name: Name, query: Params<Hours>) -> Result<Json<Value>> {
    let Path(name) = name?;
    let hours = query?.hours.unwrap_or(24);
    if !(1..=720).contains(&hours) {
        return Err(Error::bad("hours must be 1 to 720"));
    }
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

async fn run_check(State(api): State<Api>, name: Name) -> Result<StatusCode> {
    request(&api, name?.0, "run", Request::RunNow)
}

async fn reset_check(State(api): State<Api>, name: Name) -> Result<StatusCode> {
    request(&api, name?.0, "reset", Request::Reset)
}

fn request(
    api: &Api,
    name: String,
    action: &str,
    request: fn(String) -> Request,
) -> Result<StatusCode> {
    api.find(&name)?;
    api.app.store.add_request(&request(name.clone()))?;
    api.log_action(&name, action, String::new())?;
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
async fn audit(State(api): State<Api>, page: Params<Page>) -> Result<Json<Vec<AuditEntry>>> {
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

async fn decide(State(api): State<Api>, id: Id, body: Body<Decision>) -> Result<Json<Approval>> {
    let (Path(id), Json(decision)) = (id?, body?);
    let store = &api.app.store;
    if let Some(approval) = store.decide_approval(id, decision.approve, "web")? {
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

async fn pause(State(api): State<Api>, body: Body<Pause>) -> Result<Json<Maintenance>> {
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
        "web",
    )?;
    api.log_window("pause", &window)?;
    Ok(Json(window))
}

async fn resume(State(api): State<Api>, id: Id) -> Result<StatusCode> {
    let Path(id) = id?;
    let store = &api.app.store;
    let window = store
        .maintenance()?
        .into_iter()
        .find(|window| window.id == id);
    match window {
        Some(window) if store.end_maintenance(id)? => api.log_window("resume", &window)?,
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
