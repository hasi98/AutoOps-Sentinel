//! Sign-in: the shared token or an account, exchanged for a session cookie. The token also works as
//! a bearer token.
use super::{Error, lock, users};
use crate::{
    model::{Role, now},
    store::Store,
};
use axum::{
    Json, Router,
    extract::{ConnectInfo, FromRequestParts, Request, State, rejection::JsonRejection},
    http::{HeaderMap, Method, StatusCode, header, request::Parts},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::post,
};
use rusqlite::params;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    convert::Infallible,
    fmt::Write,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Instant,
};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;

const COOKIE: &str = "autoops_session";
const SESSION_SECS: i64 = 12 * 3600;
/// Per account; the token counts as one.
const MAX_SESSIONS: i64 = 100;
/// Each password hash takes about 20 MB while it runs.
const MAX_HASHING: usize = 2;

pub type Hash = [u8; 32];

/// Hashing first makes a constant-time comparison independent of length too.
pub fn hash(secret: &str) -> Hash {
    Sha256::digest(secret).into()
}

/// 32 random bytes.
pub fn random_hex() -> String {
    hex(&rand::random())
}

pub fn hex(bytes: &Hash) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(64), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

/// Who sent a request, as `require` found out.
#[derive(Clone)]
pub struct Caller {
    /// Empty for the shared token.
    pub name: String,
    pub role: Role,
    /// Stored id of the session; empty for a bearer token.
    pub session: String,
}

impl Caller {
    fn token(session: String) -> Self {
        Self {
            name: String::new(),
            role: Role::Admin,
            session,
        }
    }

    /// The name used in the audit log.
    pub fn actor(&self) -> String {
        match self.name.as_str() {
            "" => "web".into(),
            name => format!("web:{name}"),
        }
    }

    pub fn require_admin(&self) -> Result<(), Error> {
        match self.role {
            Role::Admin => Ok(()),
            Role::Viewer => Err(Error::new(
                StatusCode::FORBIDDEN,
                "your account may only look, not change things",
            )),
        }
    }
}

pub struct Auth {
    pub store: Store,
    token: Hash,
    secure_cookie: bool,
    limiter: Mutex<Limiter>,
    hashing: Arc<Semaphore>,
}

impl Auth {
    pub fn new(token: &str, secure_cookie: bool, store: Store) -> Self {
        Self {
            store,
            token: hash(token),
            secure_cookie,
            limiter: Mutex::new(Limiter::new(Instant::now())),
            hashing: Arc::new(Semaphore::new(MAX_HASHING)),
        }
    }

    /// Counts a try as failed before it is checked, so that many at once cannot get past the limit.
    fn start_try(&self, ip: IpAddr) -> Result<(), Error> {
        let mut limiter = lock(&self.limiter);
        let now = Instant::now();
        if !limiter.allows(ip, now) {
            return Err(Error::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too many failed sign-ins, wait a few seconds",
            ));
        }
        limiter.failed(ip, now);
        Ok(())
    }

    fn end_try(&self, ip: IpAddr, correct: bool, message: &str) -> Result<(), Error> {
        if correct {
            lock(&self.limiter).succeeded(ip);
            return Ok(());
        }
        crate::warning!("web sign-in failed", "ip" => ip);
        Err(Error::new(StatusCode::UNAUTHORIZED, message))
    }

    /// Checks a token. While too many recent tries failed, even the right one is refused.
    fn check_token(&self, ip: IpAddr, token: &str) -> Result<(), Error> {
        self.start_try(ip)?;
        let correct = hash(token).ct_eq(&self.token).into();
        self.end_try(ip, correct, "wrong token")
    }

    /// Checks an account's password and starts a session.
    async fn sign_in(&self, ip: IpAddr, name: &str, password: String) -> Result<String, Error> {
        self.start_try(ip)?;
        // Phones like to start a name with a capital.
        let name = name.trim().to_ascii_lowercase();
        let stored = users::stored_password(&self.store, &name)?;
        let (correct, stored) = self
            .hashing(move || {
                let correct = users::verify_password(stored.as_deref(), &password);
                (correct, stored.unwrap_or_default())
            })
            .await?;
        let session = if correct {
            self.start_session(&name, &stored)?
        } else {
            None
        };
        self.end_try(ip, session.is_some(), "wrong name or password")?;
        Ok(session.unwrap_or_default())
    }

    /// Runs password hashing off the async threads, a few at a time. The slot is kept even when the
    /// client goes away, because the work goes on.
    pub async fn hashing<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, Error> {
        let slot = self.hashing.clone().acquire_owned().await;
        let slot = slot.map_err(anyhow::Error::from)?;
        let done = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            work()
        });
        Ok(done.await.map_err(anyhow::Error::from)?)
    }

    /// `user` is empty for the shared token. `None` when the account was removed, or its password
    /// changed, since `password` (its stored hash) was read.
    fn start_session(&self, user: &str, password: &str) -> Result<Option<String>, Error> {
        let id = random_hex();
        let now = now();
        self.store
            .execute("DELETE FROM sessions WHERE expires_at <= ?1", [now])?;
        self.store.execute(
            "DELETE FROM sessions WHERE user = ?1 AND id NOT IN
             (SELECT id FROM sessions WHERE user = ?1 ORDER BY expires_at DESC LIMIT ?2)",
            params![user, MAX_SESSIONS - 1],
        )?;
        let stored_id = if user.is_empty() {
            self.token_session_id(&id)
        } else {
            hex(&hash(&id))
        };
        let added = self.store.execute(
            "INSERT INTO sessions (id, user, expires_at) SELECT ?1, ?2, ?3
             WHERE ?2 = '' OR EXISTS (SELECT 1 FROM users WHERE name = ?2 AND password = ?4)",
            params![stored_id, user, now + SESSION_SECS, password],
        )?;
        Ok((added == 1).then_some(id))
    }

    /// Mixing the token in ends these sessions when the token changes.
    fn token_session_id(&self, id: &str) -> String {
        hex(&hash(&format!("{}:{id}", hex(&self.token))))
    }

    /// Who the live session these headers carry belongs to. The account is read each time, so a
    /// removal or a new role counts at once.
    fn session(&self, headers: &HeaderMap) -> Result<Option<Caller>, Error> {
        let ids = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(';'))
            .filter_map(|pair| pair.trim().strip_prefix(COOKIE)?.strip_prefix('='))
            .filter(|id| id.len() == 64)
            .take(3);
        for id in ids {
            let found = self.store.rows(
                "SELECT s.id, s.user, u.role FROM sessions s LEFT JOIN users u ON u.name = s.user
                 WHERE s.expires_at > ?3
                 AND ((s.id = ?1 AND u.role IS NOT NULL) OR (s.id = ?2 AND s.user = ''))",
                params![hex(&hash(id)), self.token_session_id(id), now()],
                |r| {
                    let session = r.get(0)?;
                    Ok(match r.get::<_, Option<String>>(2)? {
                        Some(role) => Caller {
                            name: r.get(1)?,
                            role: users::role(&role),
                            session,
                        },
                        None => Caller::token(session),
                    })
                },
            )?;
            if let Some(caller) = found.into_iter().next() {
                return Ok(Some(caller));
            }
        }
        Ok(None)
    }

    fn cookie(&self, value: &str, max_age: i64) -> String {
        let secure = if self.secure_cookie { "; Secure" } else { "" };
        format!("{COOKIE}={value}; HttpOnly; SameSite=Strict; Path=/; Max-Age={max_age}{secure}")
    }
}

/// Failed tries allowed at once, refilled one at a time. A steady refill, rather than a lockout
/// period, matters because behind a proxy every client shares one address.
struct Bucket {
    tokens: f64,
    updated: Instant,
}

impl Bucket {
    fn refill(&mut self, (size, every): (f64, f64), now: Instant) -> f64 {
        self.tokens = (self.tokens + (now - self.updated).as_secs_f64() / every).min(size);
        self.updated = now;
        self.tokens
    }
}

/// Bucket size, and seconds to refill one try.
const PER_CLIENT: (f64, f64) = (10.0, 5.0);
const GLOBAL: (f64, f64) = (60.0, 1.0);

pub struct Limiter {
    global: Bucket,
    /// Only clients with recent failures, so the global limit bounds its size.
    clients: HashMap<IpAddr, Bucket>,
}

impl Limiter {
    pub fn new(now: Instant) -> Self {
        Self {
            global: Bucket {
                tokens: GLOBAL.0,
                updated: now,
            },
            clients: HashMap::new(),
        }
    }

    pub fn allows(&mut self, ip: IpAddr, now: Instant) -> bool {
        let client = self
            .clients
            .get_mut(&ip)
            .is_none_or(|bucket| bucket.refill(PER_CLIENT, now) >= 1.0);
        self.global.refill(GLOBAL, now) >= 1.0 && client
    }

    pub fn failed(&mut self, ip: IpAddr, now: Instant) {
        self.clients
            .retain(|_, bucket| bucket.refill(PER_CLIENT, now) < PER_CLIENT.0);
        self.clients
            .entry(ip)
            .or_insert(Bucket {
                tokens: PER_CLIENT.0,
                updated: now,
            })
            .tokens -= 1.0;
        self.global.tokens -= 1.0;
    }

    /// Takes one `failed` back.
    fn succeeded(&mut self, ip: IpAddr) {
        if let Some(bucket) = self.clients.get_mut(&ip) {
            bucket.tokens += 1.0;
        }
        self.global.tokens += 1.0;
    }
}

/// The peer address; an IPv6 client counts as its /64. Forwarding headers can be forged, so they are ignored.
pub struct Client(pub IpAddr);

impl<S: Sync> FromRequestParts<S> for Client {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|info| info.0.ip().to_canonical());
        Ok(Self(match peer {
            Some(IpAddr::V6(ip)) => Ipv6Addr::from_bits(ip.to_bits() >> 64 << 64).into(),
            Some(ip) => ip,
            None => Ipv4Addr::UNSPECIFIED.into(),
        }))
    }
}

/// Browsers do not let another site add this header without permission.
fn require_csrf_header(headers: &HeaderMap) -> Result<(), Error> {
    match headers.get("x-autoops") {
        Some(value) if value == "1" => Ok(()),
        _ => Err(Error::new(
            StatusCode::FORBIDDEN,
            "missing X-AutoOps header",
        )),
    }
}

/// The token of an `Authorization: Bearer` header. Other schemes are ignored: a proxy with Basic
/// authentication makes browsers send their own.
pub fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(token.trim())
}

/// Middleware for every route that needs a signed-in user. Refuses every change by a viewer here, so
/// that a new route cannot forget to.
pub async fn require(
    State(auth): State<Arc<Auth>>,
    Client(ip): Client,
    mut request: Request,
    next: Next,
) -> Result<Response, Error> {
    let headers = request.headers();
    let changes = !matches!(*request.method(), Method::GET | Method::HEAD);
    let caller = if let Some(token) = bearer(headers) {
        auth.check_token(ip, token)?;
        Caller::token(String::new())
    } else {
        let caller = auth
            .session(headers)?
            .ok_or_else(|| Error::new(StatusCode::UNAUTHORIZED, "sign in first"))?;
        if changes {
            require_csrf_header(headers)?;
        }
        caller
    };
    if changes && request.uri().path() != format!("/api/users/{}/password", caller.name) {
        caller.require_admin()?;
    }
    request.extensions_mut().insert(caller);
    Ok(next.run(request).await)
}

pub fn routes(auth: Arc<Auth>) -> Router {
    Router::new()
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .with_state(auth)
}

/// Either the token, or a name and password.
#[derive(Deserialize)]
struct Login {
    token: Option<String>,
    username: Option<String>,
    password: Option<String>,
}

async fn login(
    State(auth): State<Arc<Auth>>,
    Client(ip): Client,
    body: Result<Json<Login>, JsonRejection>,
) -> Result<impl IntoResponse, Error> {
    let session = match body?.0 {
        Login {
            token: Some(token), ..
        } => {
            auth.check_token(ip, token.trim())?;
            auth.start_session("", "")?.unwrap_or_default()
        }
        Login {
            username: Some(name),
            password: Some(password),
            ..
        } => auth.sign_in(ip, &name, password).await?,
        _ => return Err(Error::bad("send a token, or a username and password")),
    };
    let cookie = auth.cookie(&session, SESSION_SECS);
    Ok((StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]))
}

async fn logout(
    State(auth): State<Arc<Auth>>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, Error> {
    if let Some(caller) = auth.session(&headers)? {
        require_csrf_header(&headers)?;
        auth.store
            .execute("DELETE FROM sessions WHERE id = ?1", [caller.session])?;
    }
    Ok((
        StatusCode::NO_CONTENT,
        [(header::SET_COOKIE, auth.cookie("", 0))],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn limiter_blocks_then_recovers() {
        let start = Instant::now();
        let mut limiter = Limiter::new(start);
        let [a, b] = [1, 2].map(|n| IpAddr::from([10, 0, 0, n]));
        for _ in 0..10 {
            assert!(limiter.allows(a, start));
            limiter.failed(a, start);
        }
        assert!(!limiter.allows(a, start));
        assert!(limiter.allows(b, start));
        // Being refused does not extend the wait.
        assert!(!limiter.allows(a, start + Duration::from_secs(4)));
        assert!(limiter.allows(a, start + Duration::from_secs(6)));
    }

    #[test]
    fn global_limit_covers_many_addresses() {
        let start = Instant::now();
        let mut limiter = Limiter::new(start);
        (0..60).for_each(|n| limiter.failed(IpAddr::from([10, 0, 0, n]), start));
        let new = IpAddr::from([10, 0, 1, 1]);
        assert!(!limiter.allows(new, start));
        let later = start + Duration::from_secs(120);
        assert!(limiter.allows(new, later));
        limiter.failed(new, later);
        assert_eq!(limiter.clients.len(), 1);
    }

    fn cookie(id: &str) -> HeaderMap {
        let value = format!("x=1; {COOKIE}={id}").parse().unwrap();
        HeaderMap::from_iter([(header::COOKIE, value)])
    }

    #[test]
    fn sessions_expire_and_are_capped() {
        let store = Store::in_memory().unwrap();
        let auth = Auth::new("0123456789abcdef", true, store.clone());
        let start = || auth.start_session("", "").unwrap().unwrap();
        let live = |id: &str| auth.session(&cookie(id)).unwrap().is_some();
        let first = start();
        assert!(live(&first));
        store
            .execute("UPDATE sessions SET expires_at = ?1", [now()])
            .unwrap();
        assert!(!live(&first));
        (0..MAX_SESSIONS + 5).for_each(|_| drop(start()));
        let count = "SELECT count(*) FROM sessions";
        let count: i64 = store.rows(count, [], |r| r.get(0)).unwrap()[0];
        assert_eq!(count, MAX_SESSIONS);
        assert!(live(&start()));
        assert!(auth.cookie("v", 1).ends_with("; Secure"));
    }

    #[test]
    fn a_new_token_ends_only_token_sessions() {
        let store = Store::in_memory().unwrap();
        store
            .execute(
                "INSERT INTO users (name, role, password, created_at) VALUES ('bob', 'viewer', 'h', 0)",
                [],
            )
            .unwrap();
        let auth = Auth::new("0123456789abcdef", false, store.clone());
        let token = auth.start_session("", "").unwrap().unwrap();
        let bob = auth.start_session("bob", "h").unwrap().unwrap();
        assert!(auth.start_session("bob", "old").unwrap().is_none());
        assert!(auth.start_session("eve", "").unwrap().is_none());

        let restarted = Auth::new("0123456789abcdef", false, store.clone());
        let name = |auth: &Auth, id: &str| Some(auth.session(&cookie(id)).unwrap()?.actor());
        assert_eq!(name(&restarted, &token).as_deref(), Some("web"));
        assert_eq!(name(&restarted, &bob).as_deref(), Some("web:bob"));
        let changed = Auth::new("fedcba9876543210", false, store);
        assert_eq!(name(&changed, &token), None);
        assert_eq!(name(&changed, &bob).as_deref(), Some("web:bob"));
    }
}
