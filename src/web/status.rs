//! The public status page. Only the checks named in the config, and only what is in `Item`.
use super::{Error, api::Api, lock};
use crate::{
    maintenance,
    model::{CheckState, Phase, now},
};
use axum::{
    Json, Router,
    extract::State,
    http::header::{CACHE_CONTROL, CONTENT_TYPE},
    response::IntoResponse,
    routing::get,
};
use serde::Serialize;
use std::{
    collections::HashMap,
    fmt::Write,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Anyone may ask, so the database is read at most this often.
const CACHE: Duration = Duration::from_secs(10);
const CACHE_HEADER: &str = "public, max-age=10";

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ItemState {
    Up,
    Down,
    Maintenance,
    Unknown,
}

#[derive(Serialize)]
struct Item {
    name: String,
    state: ItemState,
    uptime_24h: Option<f64>,
}

#[derive(Serialize)]
struct Status {
    title: String,
    ok: bool,
    updated: i64,
    checks: Vec<Item>,
}

struct Page {
    api: Api,
    cache: Mutex<Option<(Instant, Arc<Status>)>>,
}

pub fn routes(api: Api) -> Router {
    let page = Page {
        api,
        cache: Mutex::default(),
    };
    Router::new()
        .route("/status", get(html_page))
        .route("/status.json", get(json))
        .route("/status.css", get(css))
        .with_state(Arc::new(page))
}

async fn json(State(page): State<Arc<Page>>) -> Result<impl IntoResponse, Error> {
    let status = page.status()?;
    Ok((
        [(CACHE_CONTROL, CACHE_HEADER)],
        Json(serde_json::to_value(&*status).map_err(anyhow::Error::from)?),
    ))
}

async fn html_page(State(page): State<Arc<Page>>) -> Result<impl IntoResponse, Error> {
    let headers = [
        (CONTENT_TYPE, "text/html; charset=utf-8"),
        (CACHE_CONTROL, CACHE_HEADER),
    ];
    Ok((headers, html(&*page.status()?)))
}

async fn css() -> impl IntoResponse {
    let headers = [
        (CONTENT_TYPE, "text/css; charset=utf-8"),
        (CACHE_CONTROL, "no-cache"),
    ];
    (headers, include_str!("status.css"))
}

impl Page {
    fn status(&self) -> Result<Arc<Status>, Error> {
        // Held while reading, so that many visitors at once cause one read.
        let mut cache = lock(&self.cache);
        if let Some((read, status)) = &*cache
            && read.elapsed() < CACHE
        {
            return Ok(status.clone());
        }
        let status = Arc::new(self.read()?);
        *cache = Some((Instant::now(), status.clone()));
        Ok(status)
    }

    fn read(&self) -> Result<Status, Error> {
        let app = &self.api.app;
        let (settings, now) = (&app.cfg.web.status_page, now());
        let stale = (app.cfg.interval.as_secs().saturating_mul(10)).max(900);
        let states: HashMap<_, _> = app
            .store
            .states()?
            .into_iter()
            .map(|state| (state.name.clone(), state))
            .collect();
        let uptimes = self.api.uptimes()?;
        let checks: Vec<_> = settings
            .checks
            .iter()
            .map(|name| Item {
                name: name.clone(),
                state: if maintenance::active(&app.cfg, &app.store, name).is_some() {
                    ItemState::Maintenance
                } else {
                    item_state(states.get(name), now, stale)
                },
                uptime_24h: uptimes.get(name).copied(),
            })
            .collect();
        Ok(Status {
            title: match settings.title.trim() {
                "" => "Status".into(),
                title => title.into(),
            },
            ok: checks
                .iter()
                .all(|c| matches!(c.state, ItemState::Up | ItemState::Maintenance)),
            updated: now,
            checks,
        })
    }
}

/// A failure below the check's threshold may be a blip, so it still counts as up. A result older
/// than `stale` seconds says nothing about now.
fn item_state(state: Option<&CheckState>, now: i64, stale: i64) -> ItemState {
    match state {
        Some(state) if now - state.last_run < stale => match state.phase {
            Phase::Pending => ItemState::Unknown,
            Phase::Healthy | Phase::Failing => ItemState::Up,
            Phase::Unhealthy | Phase::AwaitingApproval | Phase::GaveUp => ItemState::Down,
        },
        _ => ItemState::Unknown,
    }
}

fn html(status: &Status) -> String {
    let any = |state| status.checks.iter().any(|check| check.state == state);
    let (class, headline) = if any(ItemState::Down) {
        ("down", "Something is not working")
    } else if any(ItemState::Unknown) {
        ("unknown", "Some results are not in yet")
    } else if any(ItemState::Maintenance) {
        ("maintenance", "Working, with maintenance under way")
    } else {
        ("up", "Everything is working")
    };
    let mut items = String::new();
    for check in &status.checks {
        let (class, text) = match check.state {
            ItemState::Up => ("up", "Working"),
            ItemState::Down => ("down", "Not working"),
            ItemState::Maintenance => ("maintenance", "Maintenance"),
            ItemState::Unknown => ("unknown", "Not known"),
        };
        // Rounded down, so that 100% always means no failure at all.
        let uptime = check.uptime_24h.map_or(String::new(), |uptime| {
            format!("{:.1}% up in 24 hours", (uptime * 10.0).floor() / 10.0)
        });
        let _ = writeln!(
            items,
            "<li><span class=\"name\">{}</span><span class=\"uptime\">{uptime}</span><span class=\"state {class}\">{text}</span></li>",
            escape(&check.name)
        );
    }
    let updated = chrono::DateTime::from_timestamp(status.updated, 0)
        .map(|time| time.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_default();
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light dark">
<meta http-equiv="refresh" content="60">
<title>{title}</title>
<link rel="stylesheet" href="/status.css">
</head>
<body>
<main>
<h1>{title}</h1>
<p class="headline {class}">{headline}</p>
<ul>
{items}</ul>
<p class="updated">Updated {updated}. This page refreshes every minute.</p>
</main>
</body>
</html>
"#,
        title = escape(&status.title),
    )
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states() {
        let state = |phase, last_run| {
            let state = CheckState {
                phase,
                last_run,
                ..Default::default()
            };
            item_state(Some(&state), 1000, 100)
        };
        assert_eq!(item_state(None, 1000, 100), ItemState::Unknown);
        assert_eq!(state(Phase::Healthy, 990), ItemState::Up);
        assert_eq!(state(Phase::Failing, 990), ItemState::Up);
        assert_eq!(state(Phase::GaveUp, 990), ItemState::Down);
        assert_eq!(state(Phase::Healthy, 900), ItemState::Unknown);
        assert_eq!(state(Phase::Pending, 0), ItemState::Unknown);
    }

    #[test]
    fn page_is_escaped() {
        let page = html(&Status {
            title: "<script>".into(),
            ok: false,
            updated: 0,
            checks: vec![Item {
                name: "a & \"b\"".into(),
                state: ItemState::Down,
                uptime_24h: Some(99.99),
            }],
        });
        assert!(!page.contains("<script>"));
        assert!(page.contains("a &amp; &quot;b&quot;") && page.contains("99.9% up"));
        assert!(page.contains("Something is not working"));
    }
}
