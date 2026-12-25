//! Accounts, login sessions, and the guard that protects the API.
//!
//! - Passwords: Argon2id (PHC strings). Unknown usernames are checked against a dummy
//!   hash so a miss takes as long as a wrong password (no username probing by timing).
//! - Sessions: 32 random bytes in an `HttpOnly; SameSite=Lax` cookie. The database holds
//!   only the token's BLAKE3 hash. 30-day sliding expiry.
//! - Validated sessions are cached for a minute, so per-message checks on the WebSocket
//!   are a hash lookup, and revocations made elsewhere (CLI) take effect within a minute.
//! - First account: while no users exist, only a browser on this machine (loopback, not
//!   via a proxy) may create one. Otherwise use `safelight user add`.
//! - Login, logout, setup and the WebSocket reject cross-site requests (Origin check).

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use argon2::Argon2;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use axum::Json;
use axum::extract::{ConnectInfo, FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use crate::AppState;

pub const SESSION_COOKIE: &str = "safelight_session";
const SESSION_SECS: i64 = 30 * 24 * 3600;
/// Only push a session's expiry forward once it's this old, to avoid a write per request.
const EXTEND_AFTER_SECS: i64 = 3600;
const CACHE_TTL: Duration = Duration::from_secs(60);
const MAX_FAILURES: u32 = 5;
const FAILURE_WINDOW: Duration = Duration::from_secs(15 * 60);
pub const MIN_PASSWORD_LEN: usize = 8;

// ---------------------------------------------------------------------------------------
// Passwords and tokens

pub fn validate_password(password: &str) -> Result<(), String> {
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(format!(
            "passwords need at least {MIN_PASSWORD_LEN} characters"
        ));
    }
    if password.len() > 1024 {
        return Err("password is too long".into());
    }
    Ok(())
}

pub fn hash_password(password: &str) -> Result<String, String> {
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|h| h.to_string())
        .map_err(|e| e.to_string())
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    Argon2::default()
        .verify_password(password.as_bytes(), hash)
        .is_ok()
}

/// A hash no password matches, used to spend the same time on unknown usernames.
fn dummy_hash() -> &'static str {
    static DUMMY: OnceLock<String> = OnceLock::new();
    DUMMY.get_or_init(|| hash_password(&hex(&random_bytes())).expect("argon2 with default params"))
}

fn random_bytes() -> [u8; 32] {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("OS random number generator");
    bytes
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A new secret token: 32 random bytes as hex.
pub(crate) fn new_token() -> String {
    hex(&random_bytes())
}

pub fn token_hash(token: &str) -> [u8; 32] {
    *blake3::hash(token.as_bytes()).as_bytes()
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------------------
// Request helpers

fn session_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| *name == SESSION_COOKIE)
        .map(|(_, value)| value.to_owned())
        .filter(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Requests from other sites carry an `Origin` that doesn't match our `Host`.
/// Requests without `Origin` (curl, same-origin GETs) are allowed.
pub fn same_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    origin.split_once("://").map(|(_, rest)| rest) == Some(host)
}

/// True only for direct connections from this machine (not forwarded by a proxy, which
/// would also appear to come from loopback).
fn is_local(peer: Option<SocketAddr>, headers: &HeaderMap) -> bool {
    let forwarded = ["x-forwarded-for", "forwarded", "x-real-ip"]
        .iter()
        .any(|h| headers.contains_key(*h));
    !forwarded && peer.is_some_and(|p| p.ip().is_loopback())
}

fn wants_secure_cookie(state: &AppState, headers: &HeaderMap) -> bool {
    state.auth.secure_cookies
        || headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            == Some("https")
}

fn session_cookie(token: &str, secure: bool) -> HeaderValue {
    let secure = if secure { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_SECS}{secure}"
    ))
    .expect("cookie is ASCII")
}

fn clear_cookie() -> HeaderValue {
    HeaderValue::from_static("safelight_session=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0")
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(ErrorBody {
            error: message.into(),
        }),
    )
        .into_response()
}

#[derive(Serialize)]
struct ErrorBody {
    error: String,
}

// ---------------------------------------------------------------------------------------
// State

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthUser {
    pub user_id: i64,
    pub username: String,
    pub token_hash: [u8; 32],
    /// View-only account.
    pub viewer: bool,
}

struct Cached {
    user: AuthUser,
    expires_at: i64,
    checked: Instant,
}

struct Failures {
    count: u32,
    first: Instant,
}

pub struct Auth {
    cache: Mutex<HashMap<[u8; 32], Cached>>,
    failures: Mutex<HashMap<IpAddr, Failures>>,
    /// Always mark cookies `Secure` (set when serving over HTTPS directly).
    pub secure_cookies: bool,
    /// Hash of the desktop app's sign-in secret ([`crate::ServerConfig::local_token`]).
    local_token: Mutex<Option<[u8; 32]>>,
}

impl Auth {
    pub fn new(secure_cookies: bool) -> Self {
        Self {
            cache: Mutex::new(HashMap::new()),
            failures: Mutex::new(HashMap::new()),
            secure_cookies,
            local_token: Mutex::new(None),
        }
    }

    pub fn set_local_token(&self, token: Option<&str>) {
        *self
            .local_token
            .lock()
            .unwrap_or_else(PoisonError::into_inner) =
            token.filter(|t| t.len() >= 32).map(token_hash);
    }

    fn local_token_matches(&self, token: &str) -> bool {
        let Some(expected) = *self
            .local_token
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        else {
            return false;
        };
        // Compare hashes in constant time.
        let got = token_hash(token);
        got.iter()
            .zip(expected)
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
    }

    /// Drop a signed-out session from the cache at once.
    pub(crate) fn forget(&self, token_hash: &[u8; 32]) {
        self.revoke(token_hash);
    }

    fn revoke(&self, token_hash: &[u8; 32]) {
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(token_hash);
    }

    /// `Some(retry_after)` if this address is locked out.
    fn locked_out(&self, ip: IpAddr) -> Option<Duration> {
        let mut failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        let f = failures.get(&ip)?;
        let elapsed = f.first.elapsed();
        if elapsed > FAILURE_WINDOW {
            failures.remove(&ip);
            return None;
        }
        (f.count >= MAX_FAILURES).then(|| FAILURE_WINDOW - elapsed)
    }

    fn record_failure(&self, ip: IpAddr) {
        let mut failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        let f = failures.entry(ip).or_insert(Failures {
            count: 0,
            first: Instant::now(),
        });
        if f.first.elapsed() > FAILURE_WINDOW {
            *f = Failures {
                count: 0,
                first: Instant::now(),
            };
        }
        f.count += 1;
    }

    fn clear_failures(&self, ip: IpAddr) {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&ip);
    }
}

impl AppState {
    /// The user behind a session token hash, if the session is valid.
    pub async fn authenticate(self: &Arc<Self>, token_hash: [u8; 32]) -> Option<AuthUser> {
        let now = now_secs();
        {
            let cache = self
                .auth
                .cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(c) = cache.get(&token_hash)
                && c.checked.elapsed() < CACHE_TTL
                && c.expires_at > now
            {
                return Some(c.user.clone());
            }
        }
        let session = self
            .read(move |c| c.session(&token_hash))
            .await
            .ok()
            .flatten();
        let Some(session) = session else {
            self.auth.revoke(&token_hash);
            return None;
        };
        let mut expires_at = session.expires_at;
        if SESSION_SECS - (expires_at - now) > EXTEND_AFTER_SECS {
            expires_at = now + SESSION_SECS;
            let _ = self
                .write(move |c| c.extend_session(&token_hash, expires_at))
                .await;
        }
        let user = AuthUser {
            user_id: session.user_id,
            username: session.username,
            token_hash,
            viewer: session.viewer,
        };
        self.auth
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                token_hash,
                Cached {
                    user: user.clone(),
                    expires_at,
                    checked: Instant::now(),
                },
            );
        Some(user)
    }

    async fn start_session(
        self: &Arc<Self>,
        user_id: i64,
        user_agent: Option<String>,
    ) -> Result<String, String> {
        let token = hex(&random_bytes());
        let hash = token_hash(&token);
        let expires_at = now_secs() + SESSION_SECS;
        self.write(move |c| c.create_session(&hash, user_id, expires_at, user_agent.as_deref()))
            .await?;
        Ok(token)
    }
}

/// Extractor: handlers that take an `AuthUser` require a valid session.
impl FromRequestParts<Arc<AppState>> for AuthUser {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let unauthorized = || error(StatusCode::UNAUTHORIZED, "sign in required");
        let token = session_token(&parts.headers).ok_or_else(unauthorized)?;
        state
            .authenticate(token_hash(&token))
            .await
            .ok_or_else(unauthorized)
    }
}

// ---------------------------------------------------------------------------------------
// Handlers

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct AuthStatus {
    pub authenticated: bool,
    pub username: Option<String>,
    /// No accounts exist yet.
    pub setup_required: bool,
    /// This client may create the first account (setup required and on this machine).
    pub setup_allowed: bool,
}

#[derive(Debug, Deserialize)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

/// The TCP peer, when the server was started with connect info (always, via `serve`).
pub struct Peer(pub Option<SocketAddr>);

impl<S: Send + Sync> FromRequestParts<S> for Peer {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Peer(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(a)| *a),
        ))
    }
}

pub async fn status(
    State(state): State<Arc<AppState>>,
    Peer(peer): Peer,
    headers: HeaderMap,
) -> Response {
    let user = match session_token(&headers) {
        Some(t) => state.authenticate(token_hash(&t)).await,
        None => None,
    };
    let setup_required = state
        .read(|c| c.user_count())
        .await
        .map(|n| n == 0)
        .unwrap_or(false);
    Json(AuthStatus {
        authenticated: user.is_some(),
        username: user.map(|u| u.username),
        setup_required,
        setup_allowed: setup_required && is_local(peer, &headers),
    })
    .into_response()
}

pub async fn login(
    State(state): State<Arc<AppState>>,
    Peer(peer): Peer,
    headers: HeaderMap,
    Json(creds): Json<Credentials>,
) -> Response {
    if !same_origin(&headers) {
        return error(StatusCode::FORBIDDEN, "cross-site request refused");
    }
    let ip = peer.map(|p| p.ip()).unwrap_or(IpAddr::from([0, 0, 0, 0]));
    if let Some(wait) = state.auth.locked_out(ip) {
        let minutes = wait.as_secs().div_ceil(60);
        let mut res = error(
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "Too many failed attempts. Try again in {minutes} minute{}.",
                if minutes == 1 { "" } else { "s" }
            ),
        );
        res.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(wait.as_secs()));
        return res;
    }

    let username = creds.username.trim().to_owned();
    let found = state
        .read(move |c| c.credentials(&username))
        .await
        .ok()
        .flatten();
    let password = creds.password;
    let (ok, found) = tokio::task::spawn_blocking(move || {
        let hash = found
            .as_ref()
            .map(|f| f.password_hash.as_str())
            .unwrap_or_else(|| dummy_hash());
        (verify_password(&password, hash) && found.is_some(), found)
    })
    .await
    .unwrap_or((false, None));

    let Some(user) = found.filter(|_| ok) else {
        state.auth.record_failure(ip);
        return error(StatusCode::UNAUTHORIZED, "Wrong username or password.");
    };
    state.auth.clear_failures(ip);
    finish_login(&state, &headers, user.user_id, user.username).await
}

/// `GET /auth/local?token=…`: the desktop app's window signing in. With the app's
/// secret, from this machine, it starts a session for the library's first account
/// and goes to the app (with no account yet, to creating one, which is allowed
/// locally anyway).
pub async fn local(
    State(state): State<Arc<AppState>>,
    Peer(peer): Peer,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>,
) -> Response {
    let token = query.get("token").map(String::as_str).unwrap_or("");
    if !is_local(peer, &headers) || !state.auth.local_token_matches(token) {
        return error(StatusCode::FORBIDDEN, "not allowed");
    }
    let home = || {
        (
            StatusCode::SEE_OTHER,
            [(header::LOCATION, HeaderValue::from_static("/"))],
        )
            .into_response()
    };
    let Some(user) = state
        .read(|c| c.users())
        .await
        .ok()
        .and_then(|u| u.into_iter().min_by_key(|u| u.id))
    else {
        return home();
    };
    let agent = Some("Safelight desktop".to_owned());
    match state.start_session(user.id, agent).await {
        Ok(session) => {
            let mut res = home();
            res.headers_mut().insert(
                header::SET_COOKIE,
                session_cookie(&session, wants_secure_cookie(&state, &headers)),
            );
            res
        }
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn finish_login(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    user_id: i64,
    username: String,
) -> Response {
    let agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    match state.start_session(user_id, agent).await {
        Ok(token) => {
            let mut res = Json(AuthStatus {
                authenticated: true,
                username: Some(username),
                setup_required: false,
                setup_allowed: false,
            })
            .into_response();
            res.headers_mut().insert(
                header::SET_COOKIE,
                session_cookie(&token, wants_secure_cookie(state, headers)),
            );
            res
        }
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

pub async fn setup(
    State(state): State<Arc<AppState>>,
    Peer(peer): Peer,
    headers: HeaderMap,
    Json(creds): Json<Credentials>,
) -> Response {
    if !same_origin(&headers) {
        return error(StatusCode::FORBIDDEN, "cross-site request refused");
    }
    if !is_local(peer, &headers) {
        return error(
            StatusCode::FORBIDDEN,
            "Create the first account from the computer running Safelight, or run `safelight user add`.",
        );
    }
    let username = creds.username.trim().to_owned();
    if let Err(e) = safelight_catalog::auth::validate_username(&username) {
        return error(StatusCode::BAD_REQUEST, e.to_string());
    }
    if let Err(e) = validate_password(&creds.password) {
        return error(StatusCode::BAD_REQUEST, e);
    }
    let password = creds.password;
    let Ok(Ok(hash)) = tokio::task::spawn_blocking(move || hash_password(&password)).await else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "couldn't hash password");
    };
    // Check-and-create in one writer call so two racing setups can't both succeed.
    let name = username.clone();
    let created = state
        .write(move |c| {
            if c.user_count()? > 0 {
                return Ok(None);
            }
            c.create_user(&name, &hash).map(Some)
        })
        .await;
    match created {
        Ok(Some(user_id)) => finish_login(&state, &headers, user_id, username).await,
        Ok(None) => error(
            StatusCode::CONFLICT,
            "An account already exists; sign in instead.",
        ),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}

pub async fn logout(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if !same_origin(&headers) {
        return error(StatusCode::FORBIDDEN, "cross-site request refused");
    }
    if let Some(token) = session_token(&headers) {
        let hash = token_hash(&token);
        state.auth.revoke(&hash);
        let _ = state.write(move |c| c.delete_session(&hash)).await;
    }
    let mut res = StatusCode::NO_CONTENT.into_response();
    res.headers_mut().insert(header::SET_COOKIE, clear_cookie());
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_round_trip() {
        let h = hash_password("correct horse").unwrap();
        assert!(h.starts_with("$argon2id$"));
        assert!(verify_password("correct horse", &h));
        assert!(!verify_password("correct horsf", &h));
        assert!(!verify_password("anything", dummy_hash()));
        assert!(validate_password("short").is_err());
        assert!(validate_password("long enough").is_ok());
    }

    #[test]
    fn cookie_and_origin_parsing() {
        let token = hex(&random_bytes());
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("a=b; {SESSION_COOKIE}={token}; c=d")).unwrap(),
        );
        assert_eq!(session_token(&h).as_deref(), Some(token.as_str()));
        h.insert(
            header::COOKIE,
            HeaderValue::from_static("safelight_session=not-hex"),
        );
        assert_eq!(session_token(&h), None);

        let mut h = HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_static("nas.local:7420"));
        assert!(same_origin(&h), "no Origin header: allowed");
        h.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://nas.local:7420"),
        );
        assert!(same_origin(&h));
        h.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.example"),
        );
        assert!(!same_origin(&h));
    }

    #[test]
    fn lockout_after_repeated_failures() {
        let auth = Auth::new(false);
        let ip = IpAddr::from([10, 0, 0, 5]);
        for _ in 0..MAX_FAILURES {
            assert!(auth.locked_out(ip).is_none());
            auth.record_failure(ip);
        }
        assert!(auth.locked_out(ip).is_some());
        assert!(
            auth.locked_out(IpAddr::from([10, 0, 0, 6])).is_none(),
            "per address"
        );
        auth.clear_failures(ip);
        assert!(auth.locked_out(ip).is_none());
    }

    #[test]
    fn proxied_requests_are_not_local() {
        let peer = Some(SocketAddr::from(([127, 0, 0, 1], 5000)));
        let mut h = HeaderMap::new();
        assert!(is_local(peer, &h));
        h.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.9"));
        assert!(!is_local(peer, &h));
        assert!(!is_local(
            Some(SocketAddr::from(([192, 168, 1, 20], 5000))),
            &HeaderMap::new()
        ));
    }
}
