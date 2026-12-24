use autoops_sentinel::{
    alert::Alerter,
    config::Config,
    model::*,
    store::Store,
    web::{self, App},
};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request as HttpRequest, StatusCode, header},
};
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;

const TOKEN: &str = "test-token-0123456789";
const PING: &str = "SECRET-ping-0123456789";

struct Server {
    router: Router,
    store: Store,
    cookie: String,
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {:?}", self.body))
    }
}

impl Server {
    /// Not signed in.
    fn new() -> Self {
        let cfg = Config::parse(&json!({
            "webhook_url": "https://example.test/SECRET",
            "channels": {
                "slack": {"url": "https://example.test/SECRET"},
                "telegram": {"bot_token": "SECRET", "chat_id": "1"},
                "email": {"smtp_host": "mail.test", "smtp_port": 465, "username": "u", "password": "SECRET", "from": "a@mail.test", "to": ["b@mail.test"]},
            },
            "load_checks": [{"name": "load", "max_load_1": 4, "severity": "warning", "remediation": ["true"],
                "escalation": [{"steps": [{"action": "restart_service", "service": "nginx"}], "approval": true}]}],
            "heartbeat_checks": [{"name": "backup", "token": PING, "period": "1h"}],
        }).to_string())
        .unwrap();
        let (cfg, store) = (Arc::new(cfg), Store::in_memory().unwrap());
        let alerter = Alerter::new(cfg.clone(), store.clone());
        let router = web::router(
            App {
                cfg,
                store: store.clone(),
                alerter,
                dry_run: true,
            },
            TOKEN.into(),
        );
        Self {
            router,
            store,
            cookie: String::new(),
        }
    }

    async fn signed_in() -> Self {
        let mut server = Self::new();
        let reply = server.login(TOKEN).await;
        assert_eq!(reply.status, StatusCode::NO_CONTENT);
        let cookie = reply.headers[header::SET_COOKIE].to_str().unwrap();
        for attribute in ["HttpOnly", "SameSite=Strict", "Path=/"] {
            assert!(cookie.contains(attribute), "{cookie}");
        }
        server.cookie = cookie.split(';').next().unwrap().into();
        server
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> Reply {
        let mut request = HttpRequest::builder().method(method).uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let body = body.map_or(Body::empty(), |body| Body::from(body.to_string()));
        let request = request
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        let body = to_bytes(body, usize::MAX).await.unwrap();
        Reply {
            status: parts.status,
            headers: parts.headers,
            body: String::from_utf8(body.to_vec()).unwrap(),
        }
    }

    async fn login(&self, token: &str) -> Reply {
        self.send(
            Method::POST,
            "/api/login",
            &[],
            Some(json!({ "token": token })),
        )
        .await
    }

    async fn get(&self, path: &str) -> Reply {
        self.send(Method::GET, path, &[("cookie", &self.cookie)], None)
            .await
    }

    async fn act(&self, method: Method, path: &str, body: Option<Value>) -> Reply {
        self.send(
            method,
            path,
            &[("cookie", &self.cookie), ("x-autoops", "1")],
            body,
        )
        .await
    }

    async fn post(&self, path: &str, body: Value) -> Reply {
        self.act(Method::POST, path, Some(body)).await
    }
}

#[tokio::test]
async fn api_needs_sign_in() {
    let server = Server::new();
    for path in [
        "overview",
        "checks/load",
        "alerts",
        "audit",
        "approvals",
        "maintenance",
        "settings",
    ] {
        let reply = server.get(&format!("/api/{path}")).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{path}");
        assert!(reply.json()["error"].is_string());
    }
    for path in [
        "checks/load/run",
        "checks/load/reset",
        "checks/load/diagnose",
        "approvals/1",
        "maintenance",
        "alerts/test",
    ] {
        assert_eq!(
            server.post(&format!("/api/{path}"), json!({})).await.status,
            StatusCode::UNAUTHORIZED,
            "{path}"
        );
    }
    assert_eq!(
        server
            .act(Method::DELETE, "/api/maintenance/1", None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn login_logout_and_bearer() {
    let server = Server::signed_in().await;
    assert_eq!(server.login("wrong").await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(server.get("/api/overview").await.status, StatusCode::OK);
    assert_eq!(
        server.post("/api/logout", json!(null)).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        server.get("/api/overview").await.status,
        StatusCode::UNAUTHORIZED
    );

    let bearer = |token: &str| format!("Bearer {token}");
    let run = |auth: String| {
        let server = &server;
        async move {
            server
                .send(
                    Method::POST,
                    "/api/checks/load/run",
                    &[("authorization", &auth)],
                    None,
                )
                .await
                .status
        }
    };
    assert_eq!(run(bearer(TOKEN)).await, StatusCode::ACCEPTED);
    assert_eq!(run(bearer("wrong")).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn cookie_actions_need_the_csrf_header() {
    let server = Server::signed_in().await;
    let cookie = [("cookie", &server.cookie[..])];
    for (method, path) in [
        (Method::POST, "/api/checks/load/run"),
        (Method::DELETE, "/api/maintenance/1"),
        (Method::POST, "/api/logout"),
    ] {
        assert_eq!(
            server.send(method, path, &cookie, None).await.status,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    assert!(server.store.take_requests().unwrap().is_empty());
}

#[tokio::test]
async fn failed_logins_are_limited() {
    let server = Server::signed_in().await;
    for n in 0..10 {
        let status = if n % 2 == 0 {
            server.login("wrong").await.status
        } else {
            server
                .send(
                    Method::GET,
                    "/api/overview",
                    &[("authorization", "Bearer wrong")],
                    None,
                )
                .await
                .status
        };
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(
        server.login(TOKEN).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    // People already signed in are not affected.
    assert_eq!(server.get("/api/overview").await.status, StatusCode::OK);
}

#[tokio::test]
async fn overview_lists_configured_checks() {
    let server = Server::signed_in().await;
    for name in ["load", "removed"] {
        let state = CheckState {
            name: name.into(),
            kind: "load".into(),
            phase: Phase::GaveUp,
            last_run: 7,
            ..Default::default()
        };
        server.store.save_state(&state).unwrap();
    }
    for healthy in [true, true, true, false] {
        server
            .store
            .add_sample(
                "load",
                &Sample {
                    time: now(),
                    healthy,
                    detail: String::new(),
                    metric: None,
                },
            )
            .unwrap();
    }
    let approval = server
        .store
        .request_approval("load", 1, &["x".into()], "", 60)
        .unwrap();
    server
        .store
        .request_approval("load", 1, &["x".into()], "", 0)
        .unwrap();

    let body = server.get("/api/overview").await.json();
    assert_eq!(body["dry_run"], true);
    assert_eq!(body["ai_enabled"], false);
    assert_eq!(body["last_run"], 7);
    assert_eq!(
        body["counts"],
        json!({"healthy": 0, "failing": 0, "unhealthy": 0, "awaiting_approval": 0, "gave_up": 1, "pending": 1})
    );
    let checks = body["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 2);
    assert_eq!(
        (
            &checks[0]["name"],
            &checks[0]["severity"],
            &checks[0]["phase"]
        ),
        (&json!("load"), &json!("warning"), &json!("gave_up"))
    );
    assert_eq!(
        (
            &checks[0]["has_fix"],
            &checks[0]["uptime_24h"],
            &checks[0]["maintenance"]
        ),
        (&json!(true), &json!(75.0), &Value::Null)
    );
    assert_eq!(
        (&checks[1]["name"], &checks[1]["kind"], &checks[1]["phase"]),
        (&json!("backup"), &json!("heartbeat"), &json!("pending"))
    );
    assert_eq!(
        (&checks[1]["has_fix"], &checks[1]["uptime_24h"]),
        (&json!(false), &Value::Null)
    );
    assert_eq!(body["pending_approvals"], json!([approval]));
}

#[tokio::test]
async fn check_detail() {
    let server = Server::signed_in().await;
    let body = server.get("/api/checks/load?hours=1").await.json();
    assert_eq!(body["config"]["max_load_1"], 4.0);
    assert_eq!(
        body["levels"][0],
        json!({"steps": ["true"], "attempts": 3, "approval": false})
    );
    assert_eq!(body["levels"][1]["approval"], true);
    for list in ["samples", "audit", "diagnoses"] {
        assert_eq!(body[list], json!([]));
    }
    assert!(
        !server
            .get("/api/checks/backup")
            .await
            .body
            .contains("SECRET")
    );
    assert_eq!(
        server.get("/api/checks/none").await.status,
        StatusCode::NOT_FOUND
    );
    for query in ["hours=0", "hours=721", "hours=x"] {
        let reply = server.get(&format!("/api/checks/load?{query}")).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert!(reply.json()["error"].is_string());
    }
}

#[tokio::test]
async fn settings_hide_secrets() {
    let reply = Server::signed_in().await.get("/api/settings").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(
        !reply.body.contains("SECRET") && !reply.body.contains(TOKEN),
        "{}",
        reply.body
    );
    let channels = reply.json()["channels"].clone();
    assert!(
        channels.as_array().unwrap().contains(&json!("slack")),
        "{channels}"
    );
}

#[tokio::test]
async fn run_reset_and_diagnose() {
    let server = Server::signed_in().await;
    for action in ["run", "reset"] {
        let reply = server
            .act(Method::POST, &format!("/api/checks/load/{action}"), None)
            .await;
        assert_eq!(reply.status, StatusCode::ACCEPTED);
        assert_eq!(
            server
                .act(Method::POST, &format!("/api/checks/none/{action}"), None)
                .await
                .status,
            StatusCode::NOT_FOUND
        );
    }
    let requests = server.store.take_requests().unwrap();
    assert_eq!(
        requests,
        [
            Request::RunNow("load".into()),
            Request::Reset("load".into())
        ]
    );
    let audit = server.get("/api/audit?check=load&limit=1").await.json();
    assert_eq!(
        (&audit[0]["action"], &audit[0]["actor"], &audit[1]),
        (&json!("reset"), &json!("web"), &Value::Null)
    );
    assert_eq!(
        server
            .act(Method::POST, "/api/checks/load/diagnose", None)
            .await
            .status,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn approvals_are_decided_once() {
    let server = Server::signed_in().await;
    let id = server
        .store
        .request_approval("load", 1, &["x".into()], "", 60)
        .unwrap()
        .id;
    let path = format!("/api/approvals/{id}");
    assert_eq!(
        server.post(&path, json!({})).await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let reply = server.post(&path, json!({"approve": true})).await.json();
    assert_eq!(
        (&reply["status"], &reply["decided_by"]),
        (&json!("approved"), &json!("web"))
    );
    assert_eq!(
        server.post(&path, json!({"approve": false})).await.status,
        StatusCode::CONFLICT
    );
    assert_eq!(
        server
            .post("/api/approvals/99", json!({"approve": true}))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        server.get("/api/approvals").await.json()[0]["status"],
        "approved"
    );
}

#[tokio::test]
async fn maintenance_is_added_and_ended() {
    let server = Server::signed_in().await;
    for bad in [
        json!({"reason": " ", "checks": [], "minutes": 5}),
        json!({"reason": "x".repeat(201), "checks": [], "minutes": 5}),
        json!({"reason": "x", "checks": ["none"], "minutes": 5}),
        json!({"reason": "x", "checks": [], "minutes": 0}),
        json!({"reason": "x", "checks": [], "minutes": 43201}),
        json!({"reason": "x", "checks": [], "minutes": 5, "starts_at": i64::MAX}),
    ] {
        assert_eq!(
            server.post("/api/maintenance", bad.clone()).await.status,
            StatusCode::BAD_REQUEST,
            "{bad}"
        );
    }
    let window = server
        .post(
            "/api/maintenance",
            json!({"reason": "upgrade", "checks": ["load"], "minutes": 5}),
        )
        .await
        .json();
    assert_eq!(
        window["ends_at"].as_i64().unwrap() - window["starts_at"].as_i64().unwrap(),
        300
    );
    assert_eq!(
        server.get("/api/maintenance").await.json(),
        json!({"scheduled": [], "temporary": [window]})
    );
    assert_eq!(
        server.get("/api/overview").await.json()["checks"][0]["maintenance"],
        "upgrade"
    );

    let path = format!("/api/maintenance/{}", window["id"]);
    assert_eq!(
        server.act(Method::DELETE, &path, None).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        server.act(Method::DELETE, &path, None).await.status,
        StatusCode::NOT_FOUND
    );
    let actions: Vec<_> = server
        .store
        .audit(Some("load"), None, 9)
        .unwrap()
        .into_iter()
        .map(|e| e.action)
        .collect();
    assert_eq!(actions, ["resume", "pause"]);
}

#[tokio::test]
async fn ping_records_a_beat() {
    let server = Server::new();
    assert_eq!(
        server
            .send(Method::GET, "/ping/unknown", &[], None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(server.store.last_beat("backup").unwrap(), None);
    for method in [Method::GET, Method::POST] {
        let reply = server
            .send(method, &format!("/ping/{PING}"), &[], None)
            .await;
        assert_eq!((reply.status, &reply.body[..]), (StatusCode::OK, "ok"));
    }
    assert!(server.store.last_beat("backup").unwrap().is_some());
}

#[tokio::test]
async fn headers_and_errors() {
    let server = Server::signed_in().await;
    for (path, status, cache) in [
        ("/", StatusCode::OK, Some("no-cache")),
        ("/app.js", StatusCode::OK, Some("no-cache")),
        ("/style.css", StatusCode::OK, Some("no-cache")),
        ("/api/overview", StatusCode::OK, Some("no-store")),
        ("/api/none", StatusCode::NOT_FOUND, Some("no-store")),
        (
            "/api/login",
            StatusCode::METHOD_NOT_ALLOWED,
            Some("no-store"),
        ),
        ("/none", StatusCode::NOT_FOUND, None),
    ] {
        let reply = server.get(path).await;
        assert_eq!(reply.status, status, "{path}");
        assert_eq!(
            reply
                .headers
                .get(header::CACHE_CONTROL)
                .map(|v| v.to_str().unwrap()),
            cache,
            "{path}"
        );
        assert!(
            reply.headers[header::CONTENT_SECURITY_POLICY]
                .to_str()
                .unwrap()
                .contains("frame-ancestors 'none'")
        );
        assert_eq!(reply.headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(reply.headers[header::REFERRER_POLICY], "no-referrer");
        if !status.is_success() {
            assert!(reply.json()["error"].is_string(), "{path}");
        }
    }
    let big = server.login(&"x".repeat(70_000)).await;
    assert_eq!(big.status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[test]
fn token_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config {
        state_dir: dir.path().join("state"),
        ..Default::default()
    };
    let (token, path) = web::token(&cfg).unwrap();
    assert_eq!(token.len(), 64);
    assert_eq!(web::token(&cfg).unwrap(), (token, path.clone()));
    assert_eq!(
        std::fs::read_dir(&cfg.state_dir).unwrap().count(),
        1,
        "temporary file left behind"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    cfg.web.token_file = dir.path().join("custom");
    assert!(
        web::token(&cfg).is_err(),
        "a configured file is not created"
    );
    std::fs::write(&cfg.web.token_file, "short\n").unwrap();
    assert!(web::token(&cfg).is_err());
    std::fs::write(&cfg.web.token_file, "0123456789abcdef\n").unwrap();
    assert_eq!(web::token(&cfg).unwrap().0, "0123456789abcdef");
}
