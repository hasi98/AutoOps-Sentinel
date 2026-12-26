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
const PASSWORD: &str = "correct horse battery";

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
        Self::with(json!({}))
    }

    /// With these `web` settings.
    fn with(web: Value) -> Self {
        let cfg = Config::parse(&json!({
            "web": web,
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
        Self::new().into_signed_in().await
    }

    async fn into_signed_in(self) -> Self {
        let mut server = self;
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

    async fn login_as(&self, name: &str, password: &str) -> Reply {
        let body = json!({ "username": name, "password": password });
        self.send(Method::POST, "/api/login", &[], Some(body)).await
    }

    /// The same server, as seen by another account. `self` must be an admin.
    async fn account(&self, name: &str, role: &str) -> Self {
        let user = json!({ "name": name, "password": PASSWORD, "role": role });
        let reply = self.post("/api/users", user).await;
        assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
        let reply = self.login_as(name, PASSWORD).await;
        assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);
        self.with_cookie(&reply)
    }

    fn with_cookie(&self, login: &Reply) -> Self {
        let cookie = login.headers[header::SET_COOKIE].to_str().unwrap();
        Self {
            router: self.router.clone(),
            store: self.store.clone(),
            cookie: cookie.split(';').next().unwrap().into(),
        }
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
        "me",
        "users",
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
        "users",
        "users/bob/password",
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
    assert_eq!(body["hub"], false);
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

#[tokio::test]
async fn a_viewer_changes_nothing() {
    let admin = Server::with(json!({"hub": true, "metrics": true}))
        .into_signed_in()
        .await;
    let viewer = admin.account("val", "viewer").await;
    assert_eq!(
        viewer.get("/api/me").await.json(),
        json!({"name": "val", "role": "viewer"})
    );
    for path in ["/api/overview", "/api/settings", "/api/servers", "/metrics"] {
        assert_eq!(viewer.get(path).await.status, StatusCode::OK, "{path}");
    }
    assert_eq!(viewer.get("/api/users").await.status, StatusCode::FORBIDDEN);

    let approval = admin
        .store
        .request_approval("load", 1, &["x".into()], "", 60)
        .unwrap();
    let audited = admin.store.audit(None, None, 100).unwrap().len();
    let approve = format!("/api/approvals/{}", approval.id);
    for (method, path, body) in [
        (Method::POST, "/api/checks/load/run", json!(null)),
        (Method::POST, "/api/checks/load/reset", json!(null)),
        (Method::POST, "/api/checks/load/diagnose", json!(null)),
        (Method::POST, &approve[..], json!({"approve": true})),
        (
            Method::POST,
            "/api/maintenance",
            json!({"reason": "x", "minutes": 5}),
        ),
        (Method::DELETE, "/api/maintenance/1", json!(null)),
        (Method::POST, "/api/alerts/test", json!(null)),
        (
            Method::POST,
            "/api/users",
            json!({"name": "eve", "password": PASSWORD, "role": "admin"}),
        ),
        (Method::DELETE, "/api/users/val", json!(null)),
        (
            Method::POST,
            "/api/users/other/password",
            json!({"password": PASSWORD}),
        ),
        (Method::POST, "/api/servers", json!({"name": "web"})),
        (Method::DELETE, "/api/servers/web", json!(null)),
    ] {
        let reply = viewer.act(method.clone(), path, Some(body)).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{method} {path}");
        assert!(reply.json()["error"].is_string());
    }
    assert!(admin.store.take_requests().unwrap().is_empty());
    assert_eq!(admin.store.pending_approvals().unwrap(), [approval]);
    assert_eq!(admin.store.audit(None, None, 100).unwrap().len(), audited);

    // Their own password is theirs to change.
    let change = json!({"password": "another good one"});
    let path = "/api/users/val/password";
    let no_header = [("cookie", &viewer.cookie[..])];
    let reply = viewer
        .send(Method::POST, path, &no_header, Some(change.clone()))
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        viewer.post(path, change).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        viewer.post("/api/logout", json!(null)).await.status,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn accounts_are_managed_by_admins() {
    let token = Server::signed_in().await;
    assert_eq!(
        token.get("/api/me").await.json(),
        json!({"name": "", "role": "admin"})
    );
    let ann = token.account("ann", "admin").await;
    for (name, password, status) in [
        ("ann", PASSWORD, StatusCode::CONFLICT),
        ("Bad Name", PASSWORD, StatusCode::BAD_REQUEST),
        ("bob", "too short", StatusCode::BAD_REQUEST),
        ("bob", PASSWORD, StatusCode::CREATED),
    ] {
        let user = json!({"name": name, "password": password, "role": "viewer"});
        assert_eq!(ann.post("/api/users", user).await.status, status, "{name}");
    }
    let users = ann.get("/api/users").await;
    assert_eq!(users.json()[1]["name"], "bob");
    assert_eq!(users.json()[1]["role"], "viewer");
    assert!(!users.body.contains("argon2"), "{}", users.body);

    // Actions carry the account's name.
    ann.act(Method::POST, "/api/checks/load/run", None).await;
    let audit = ann.get("/api/audit").await.json();
    assert_eq!(
        (&audit[0]["action"], &audit[0]["actor"]),
        (&json!("run"), &json!("web:ann"))
    );
    assert_eq!(audit[1]["action"], "add user bob (viewer)");
    let id = ann
        .store
        .request_approval("load", 1, &["x".into()], "", 60)
        .unwrap()
        .id;
    let decided = ann
        .post(&format!("/api/approvals/{id}"), json!({"approve": false}))
        .await;
    assert_eq!(decided.json()["decided_by"], "web:ann");

    // Even the last admin account may go: the token still works.
    let gone = |path| ann.act(Method::DELETE, path, None);
    assert_eq!(gone("/api/users/ann").await.status, StatusCode::NO_CONTENT);
    assert_eq!(
        ann.get("/api/me").await.status,
        StatusCode::UNAUTHORIZED,
        "a removed account's session ends"
    );
    let again = token.act(Method::DELETE, "/api/users/ann", None).await;
    assert_eq!(again.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_new_password_ends_other_sessions() {
    let admin = Server::signed_in().await;
    let bob = admin.account("bob", "viewer").await;
    // Names are not case-sensitive when signing in.
    let elsewhere = admin.with_cookie(&admin.login_as(" Bob", PASSWORD).await);
    assert_eq!(elsewhere.get("/api/me").await.status, StatusCode::OK);

    let path = "/api/users/bob/password";
    let set = |password: &str| json!({ "password": password });
    assert_eq!(
        bob.post(path, set("short")).await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        bob.post(path, set("new password")).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(bob.get("/api/me").await.status, StatusCode::OK);
    assert_eq!(
        elsewhere.get("/api/me").await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        admin.login_as("bob", PASSWORD).await.status,
        StatusCode::UNAUTHORIZED
    );

    // Set by someone else, it ends all of them, but not the other's own.
    assert_eq!(
        admin.post(path, set("third password")).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(bob.get("/api/me").await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(admin.get("/api/me").await.status, StatusCode::OK);
    assert_eq!(
        admin
            .post("/api/users/none/password", set("third password"))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn account_sign_ins_tell_nothing_and_are_limited() {
    let server = Server::signed_in().await;
    server.account("bob", "admin").await;
    let known = server.login_as("bob", "wrong password").await;
    let unknown = server.login_as("nobody", "wrong password").await;
    assert_eq!(known.status, StatusCode::UNAUTHORIZED);
    assert_eq!((known.status, &known.body), (unknown.status, &unknown.body));
    for bad in [json!({}), json!({"username": "bob"})] {
        let reply = server
            .send(Method::POST, "/api/login", &[], Some(bad))
            .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    }
    // Many at once count too. The clock refills one try every five seconds, so allow for a few.
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..20 {
        let router = server.router.clone();
        set.spawn(async move {
            let body = json!({"username": "bob", "password": "wrong password"});
            let request = HttpRequest::post("/api/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            router.oneshot(request).await.unwrap().status()
        });
    }
    let statuses = set.join_all().await;
    let limited = statuses
        .iter()
        .filter(|s| **s == StatusCode::TOO_MANY_REQUESTS)
        .count();
    assert!(limited >= 8, "{statuses:?}");
}

#[tokio::test]
async fn optional_pages_are_off_by_default() {
    let server = Server::signed_in().await;
    for path in ["/status", "/status.json", "/metrics", "/api/servers"] {
        assert_eq!(
            server.get(path).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    assert_eq!(
        server.post("/api/hub/report", json!({})).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn status_page_shows_only_what_is_listed() {
    let server = Server::with(json!({"status_page": {"enabled": true, "checks": ["load"]}}));
    for (name, phase) in [("load", Phase::GaveUp), ("backup", Phase::Healthy)] {
        let state = CheckState {
            name: name.into(),
            phase,
            detail: "HIDDEN-detail".into(),
            last_run: now(),
            ..Default::default()
        };
        server.store.save_state(&state).unwrap();
    }
    server
        .store
        .add_maintenance(
            "HIDDEN-reason",
            &["backup".into()],
            now(),
            now() + 60,
            "HIDDEN",
        )
        .unwrap();
    // No sign-in.
    let reply = server.send(Method::GET, "/status.json", &[], None).await;
    let body = reply.json();
    let updated = body["updated"].clone();
    assert_eq!(
        body,
        json!({"title": "Status", "ok": false, "updated": updated,
            "checks": [{"name": "load", "state": "down", "uptime_24h": null}]})
    );
    let page = server.send(Method::GET, "/status", &[], None).await;
    assert_eq!(
        page.headers[header::CONTENT_TYPE],
        "text/html; charset=utf-8"
    );
    assert!(page.body.contains("load") && page.body.contains("Not working"));
    assert!(!page.body.contains("<script") && !page.body.contains("style="));
    let host = std::env::var("COMPUTERNAME").unwrap_or("HIDDEN".into());
    for text in [&reply.body, &page.body] {
        for hidden in [
            "HIDDEN",
            "backup",
            "SECRET",
            "gave_up",
            env!("CARGO_PKG_VERSION"),
            &host,
        ] {
            assert!(!text.contains(hidden), "{hidden}: {text}");
        }
    }
    let css = server.send(Method::GET, "/status.css", &[], None).await;
    assert_eq!(css.status, StatusCode::OK);

    // Answers come from the cache for a while.
    let state = CheckState {
        name: "load".into(),
        phase: Phase::Healthy,
        last_run: now(),
        ..Default::default()
    };
    server.store.save_state(&state).unwrap();
    let again = server.send(Method::GET, "/status.json", &[], None).await;
    assert_eq!(again.json()["checks"][0]["state"], "down");
}

#[tokio::test]
async fn metrics_need_sign_in() {
    let server = Server::with(json!({"metrics": true}));
    assert_eq!(
        server.get("/metrics").await.status,
        StatusCode::UNAUTHORIZED
    );
    let state = CheckState {
        name: "load".into(),
        phase: Phase::Failing,
        metric: Some(4.5),
        last_run: 7,
        consecutive_failures: 2,
        ..Default::default()
    };
    server.store.save_state(&state).unwrap();
    server
        .store
        .request_approval("load", 1, &["x".into()], "", 60)
        .unwrap();
    let auth = format!("Bearer {TOKEN}");
    let reply = server
        .send(Method::GET, "/metrics", &[("authorization", &auth)], None)
        .await;
    assert!(
        reply.headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/plain; version=0.0.4")
    );
    assert_eq!(reply.headers[header::CACHE_CONTROL], "no-store");
    let version = env!("CARGO_PKG_VERSION");
    for line in [
        &format!("autoops_build_info{{version=\"{version}\"}} 1")[..],
        "# TYPE autoops_check_up gauge",
        r#"autoops_check_up{check="load",kind="load"} 0"#,
        r#"autoops_check_phase{check="load",phase="failing"} 1"#,
        r#"autoops_check_phase{check="load",phase="healthy"} 0"#,
        r#"autoops_check_phase{check="backup",phase="pending"} 1"#,
        r#"autoops_check_value{check="load",kind="load"} 4.5"#,
        r#"autoops_check_last_run_timestamp_seconds{check="load"} 7"#,
        r#"autoops_check_consecutive_failures{check="load"} 2"#,
        "# TYPE autoops_fixes_total counter",
        r#"autoops_fixes_total{check="load",result="succeeded"} 0"#,
        "autoops_pending_approvals 1",
    ] {
        assert!(
            reply.body.lines().any(|l| l == line),
            "{line}\n{}",
            reply.body
        );
    }
    assert!(!reply.body.contains(r#"autoops_check_up{check="backup""#));
}

fn report(detail: &str, checks: usize) -> Value {
    let check = |n| CheckState {
        name: format!("c{n}"),
        phase: Phase::Healthy,
        detail: detail.into(),
        ..Default::default()
    };
    let checks: Vec<_> = (0..checks).map(check).collect();
    json!({"host": "web.example.com", "version": "0.3.0", "interval": 60, "checks": checks, "pending_approvals": []})
}

#[tokio::test]
async fn servers_report_to_the_hub() {
    let server = Server::with(json!({"hub": true})).into_signed_in().await;
    assert_eq!(server.get("/api/overview").await.json()["hub"], true);
    for bad in ["", "../x", "a b"] {
        let reply = server.post("/api/servers", json!({"name": bad})).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{bad}");
    }
    let added = server.post("/api/servers", json!({"name": "web"})).await;
    assert_eq!(added.status, StatusCode::CREATED);
    let token = added.json()["token"].as_str().unwrap().to_owned();
    let again = server.post("/api/servers", json!({"name": "web"})).await;
    assert_eq!(again.status, StatusCode::CONFLICT);
    let list = server.get("/api/servers").await;
    assert!(!list.body.contains(&token));
    let before = &list.json()[0];
    assert_eq!(
        (&before["host"], &before["online"], &before["checks"]),
        (&Value::Null, &json!(false), &json!([]))
    );

    let auth = format!("Bearer {token}");
    let send = |auth: String, body: Value| {
        let server = &server;
        async move {
            let headers = [("authorization", &auth[..])];
            server
                .send(Method::POST, "/api/hub/report", &headers, Some(body))
                .await
                .status
        }
    };
    // Bigger than what other routes take.
    let big = report(&"x".repeat(500), 500);
    assert!(big.to_string().len() > 300_000);
    assert_eq!(send(auth.clone(), big).await, StatusCode::NO_CONTENT);
    let huge = report(&"x".repeat(10_000), 500);
    assert_eq!(
        send(auth.clone(), huge).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let after = server.get("/api/servers").await.json()[0].clone();
    assert_eq!(
        (
            &after["host"],
            &after["online"],
            &after["counts"]["healthy"]
        ),
        (&json!("web.example.com"), &json!(true), &json!(500))
    );
    assert_eq!(after["checks"][0]["name"], "c0");

    // The token is good for nothing else, and the dashboard's is no server's.
    for (method, path) in [
        (Method::GET, "/api/overview"),
        (Method::GET, "/api/servers"),
        (Method::GET, "/api/me"),
        (Method::POST, "/api/checks/load/run"),
        (Method::DELETE, "/api/servers/web"),
    ] {
        let headers = [("authorization", &auth[..])];
        let reply = server.send(method, path, &headers, None).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{path}");
    }
    assert_eq!(server.login(&token).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        send(format!("Bearer {TOKEN}"), report("", 1)).await,
        StatusCode::UNAUTHORIZED
    );

    // Wrong tokens are limited, but do not shut out a right one, or people.
    let mut last = StatusCode::OK;
    for _ in 0..12 {
        last = send("Bearer wrong".into(), json!(null)).await;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        send(auth.clone(), report("", 1)).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(server.login(TOKEN).await.status, StatusCode::NO_CONTENT);

    let removed = server.act(Method::DELETE, "/api/servers/web", None).await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    assert_eq!(
        send(auth, report("", 1)).await,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn sends_reports_and_stops() {
    let server = Server::with(json!({"hub": true})).into_signed_in().await;
    let added = server.post("/api/servers", json!({"name": "web"})).await;
    let token = added.json()["token"].clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let hub = server.router.clone();
    tokio::spawn(async move { axum::serve(listener, hub).await.unwrap() });

    let cfg = Config::parse(
        &json!({"load_checks": [{"name": "l", "max_load_1": 1}], "hub": {"url": url, "token": token, "interval": "1h"}})
            .to_string(),
    )
    .unwrap();
    let store = Store::in_memory().unwrap();
    let sender = tokio::spawn(autoops_sentinel::hub::send_reports(
        Arc::new(cfg),
        store.clone(),
    ));
    let phase = async |wanted: &str| {
        for _ in 0..100 {
            let seen = server.get("/api/servers").await.json()[0]["checks"][0]["phase"].clone();
            if seen == wanted {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the hub never saw {wanted}");
    };
    phase("pending").await;
    // Long before the next report is due.
    let state = CheckState {
        name: "l".into(),
        phase: Phase::Unhealthy,
        ..Default::default()
    };
    store.save_state(&state).unwrap();
    phase("unhealthy").await;
    sender.abort();
}

#[tokio::test]
async fn server_page_is_for_anyone_signed_in() {
    let server = Server::new();
    for path in ["/api/server", "/api/server/history"] {
        assert_eq!(server.get(path).await.status, StatusCode::UNAUTHORIZED);
    }
    let mut server = server.into_signed_in().await;
    let made = json!({"name": "eve", "password": PASSWORD, "role": "viewer"});
    assert!(server.post("/api/users", made).await.status.is_success());
    let reply = server.login_as("eve", PASSWORD).await;
    let cookie = reply.headers[header::SET_COOKIE].to_str().unwrap();
    server.cookie = cookie.split(';').next().unwrap().into();

    let reply = server.get("/api/server").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.headers[header::CONTENT_TYPE], "application/json");
    assert!(!reply.body.contains("SECRET"));
    let page = reply.json();
    assert!(page["collected_at"].as_i64().unwrap() > 0 && page["host"].is_string());
    for list in ["services", "jobs", "programs", "containers", "ports"] {
        assert!(page[list].is_array(), "{list}");
        // Whatever is missing on this machine is explained. No jobs and no containers is normal.
        let empty = page[list].as_array().unwrap().is_empty();
        let normal = ["jobs", "containers"].contains(&list);
        assert!(
            !empty || normal || page["notes"][list].is_string(),
            "{list}"
        );
    }
    let usage = &page["usage"];
    assert!(usage["cores"].as_u64().unwrap() > 0);
    for part in ["memory", "swap", "cpu_watch", "memory_watch", "swap_watch"] {
        assert!(usage[part].is_object(), "{part}");
    }
    assert_eq!(usage["load"].as_array().unwrap().len(), 3);
    assert_eq!(
        usage["cpu_watch"],
        json!({"watched": [], "add": "sudo autoops-sentinel add cpu"})
    );

    let history = server.get("/api/server/history?hours=1").await;
    assert_eq!(
        (history.status, history.json()),
        (StatusCode::OK, json!([]))
    );
    let bad = server.get("/api/server/history?hours=0").await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn server_page_can_be_off() {
    let server = Server::with(json!({"server_page": false}));
    let server = server.into_signed_in().await;
    for path in ["/api/server", "/api/server/history"] {
        assert_eq!(server.get(path).await.status, StatusCode::NOT_FOUND);
    }
}
