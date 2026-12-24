//! Sign-in: one shared token, exchanged for a session cookie or sent as a bearer token.
use super::{Error, lock};
use axum::{
    Json, Router,
    extract::{ConnectInfo, FromRequestParts, Request, State, rejection::JsonRejection},
    http::{HeaderMap, Method, StatusCode, header, request::Parts},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::post,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    convert::Infallible,
    fmt::Write,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

const COOKIE: &str = "autoops_session";
const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);
const MAX_SESSIONS: usize = 100;

pub type Hash = [u8; 32];

/// Hashing first makes a constant-time comparison independent of length too.
pub fn hash(secret: &str) -> Hash {
    Sha256::digest(secret).into()
}

/// 32 random bytes.
pub fn random_hex() -> String {
    rand::random::<[u8; 32]>()
        .iter()
        .fold(String::with_capacity(64), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

pub struct Auth {
    token: Hash,
    secure_cookie: bool,
    /// Expiry by hashed session id.
    sessions: Mutex<HashMap<Hash, Instant>>,
    limiter: Mutex<Limiter>,
}

impl Auth {
    pub fn new(token: &str, secure_cookie: bool) -> Self {
        Self {
            token: hash(token),
            secure_cookie,
            sessions: Mutex::default(),
            limiter: Mutex::new(Limiter::new(Instant::now())),
        }
    }

    /// Checks a token. While too many recent tries failed, even the right one is refused.
    fn check_token(&self, ip: IpAddr, token: &str) -> Result<(), Error> {
        let mut limiter = lock(&self.limiter);
        let now = Instant::now();
        if !limiter.allows(ip, now) {
            return Err(Error::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too many failed sign-ins, wait a few seconds",
            ));
        }
        if bool::from(hash(token).ct_eq(&self.token)) {
            return Ok(());
        }
        limiter.failed(ip, now);
        drop(limiter);
        crate::warning!("web sign-in failed", "ip" => ip);
        Err(Error::new(StatusCode::UNAUTHORIZED, "wrong token"))
    }

    fn start_session(&self) -> String {
        let id = random_hex();
        let now = Instant::now();
        let mut sessions = lock(&self.sessions);
        sessions.retain(|_, expires| *expires > now);
        if sessions.len() >= MAX_SESSIONS {
            let oldest = sessions
                .iter()
                .min_by_key(|(_, expires)| **expires)
                .map(|(id, _)| *id);
            oldest.map(|id| sessions.remove(&id));
        }
        sessions.insert(hash(&id), now + SESSION_TTL);
        id
    }

    /// The hashed id of the live session these headers carry.
    fn session(&self, headers: &HeaderMap) -> Option<Hash> {
        let sessions = lock(&self.sessions);
        headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(';'))
            .filter_map(|pair| pair.trim().strip_prefix(COOKIE)?.strip_prefix('='))
            .map(hash)
            .find(|id| {
                sessions
                    .get(id)
                    .is_some_and(|expires| *expires > Instant::now())
            })
    }

    fn cookie(&self, value: &str, max_age: u64) -> String {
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

struct Limiter {
    global: Bucket,
    /// Only clients with recent failures, so the global limit bounds its size.
    clients: HashMap<IpAddr, Bucket>,
}

impl Limiter {
    fn new(now: Instant) -> Self {
        Self {
            global: Bucket {
                tokens: GLOBAL.0,
                updated: now,
            },
            clients: HashMap::new(),
        }
    }

    fn allows(&mut self, ip: IpAddr, now: Instant) -> bool {
        let client = self
            .clients
            .get_mut(&ip)
            .is_none_or(|bucket| bucket.refill(PER_CLIENT, now) >= 1.0);
        self.global.refill(GLOBAL, now) >= 1.0 && client
    }

    fn failed(&mut self, ip: IpAddr, now: Instant) {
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
}

/// The peer address; an IPv6 client counts as its /64. Forwarding headers can be forged, so they are ignored.
pub struct Client(IpAddr);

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

/// Middleware for every route that needs a signed-in user.
pub async fn require(
    State(auth): State<Arc<Auth>>,
    Client(ip): Client,
    request: Request,
    next: Next,
) -> Result<Response, Error> {
    let headers = request.headers();
    // Other schemes are ignored: a proxy with Basic authentication makes browsers send their own.
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok()?.split_once(' '));
    match bearer {
        Some((scheme, token)) if scheme.eq_ignore_ascii_case("bearer") => {
            auth.check_token(ip, token.trim())?
        }
        _ => {
            auth.session(headers)
                .ok_or_else(|| Error::new(StatusCode::UNAUTHORIZED, "sign in first"))?;
            if !matches!(*request.method(), Method::GET | Method::HEAD) {
                require_csrf_header(headers)?;
            }
        }
    }
    Ok(next.run(request).await)
}

pub fn routes(auth: Arc<Auth>) -> Router {
    Router::new()
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .with_state(auth)
}

#[derive(Deserialize)]
struct Login {
    token: String,
}

async fn login(
    State(auth): State<Arc<Auth>>,
    Client(ip): Client,
    body: Result<Json<Login>, JsonRejection>,
) -> Result<impl IntoResponse, Error> {
    let Json(login) = body?;
    auth.check_token(ip, login.token.trim())?;
    let cookie = auth.cookie(&auth.start_session(), SESSION_TTL.as_secs());
    Ok((StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]))
}

async fn logout(
    State(auth): State<Arc<Auth>>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, Error> {
    if let Some(id) = auth.session(&headers) {
        require_csrf_header(&headers)?;
        lock(&auth.sessions).remove(&id);
    }
    Ok((
        StatusCode::NO_CONTENT,
        [(header::SET_COOKIE, auth.cookie("", 0))],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn sessions_expire_and_are_capped() {
        let auth = Auth::new("0123456789abcdef", true);
        let headers = |id: &str| {
            HeaderMap::from_iter([(
                header::COOKIE,
                format!("x=1; {COOKIE}={id}").parse().unwrap(),
            )])
        };
        let first = auth.start_session();
        assert!(auth.session(&headers(&first)).is_some());
        lock(&auth.sessions).insert(hash(&first), Instant::now());
        assert!(auth.session(&headers(&first)).is_none());
        (0..MAX_SESSIONS + 5).for_each(|_| drop(auth.start_session()));
        assert_eq!(lock(&auth.sessions).len(), MAX_SESSIONS);
        assert!(auth.cookie("v", 1).ends_with("; Secure"));
    }
}
