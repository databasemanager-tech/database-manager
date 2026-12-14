use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::Mutex,
    time::{Duration, Instant},
};

use argon2::{Argon2, PasswordHasher, PasswordVerifier, password_hash::phc::PasswordHash};
use axum::{
    Json,
    extract::{ConnectInfo, FromRequestParts, State},
    http::{HeaderMap, StatusCode, request::Parts},
};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::{AppState, Error, audit};

const COOKIE: &str = "dbm_session";
const SESSION_DAYS: i64 = 7;
const MAX_FAILURES: u32 = 5;
/// Failed sign-ins one address may make across all accounts. Looser than the per-account
/// limit, as a whole office can share an address.
pub(crate) const MAX_FAILURES_PER_IP: u32 = 50;
const LOCK_WINDOW: Duration = Duration::from_secs(300);

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Viewer,
    Operator,
    Admin,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Operator => "operator",
            Role::Admin => "admin",
        }
    }
}

#[derive(Serialize, sqlx::FromRow, Clone)]
pub struct User {
    pub id: Uuid,
    pub name: String,
    pub email: String,
    pub role: String,
    /// Everything this person can reach belongs to this tenant; it never leaves the server.
    #[serde(skip)]
    pub tenant_id: Uuid,
}

impl User {
    /// Admins and operators: anyone who may change things or run backups and restores.
    pub fn require_operator(&self) -> Result<(), Error> {
        if self.role == Role::Viewer.as_str() {
            Err(Error::Forbidden)
        } else {
            Ok(())
        }
    }

    pub fn require_admin(&self) -> Result<(), Error> {
        if self.role == Role::Admin.as_str() {
            Ok(())
        } else {
            Err(Error::Forbidden)
        }
    }
}

/// Login throttling and a cap on parallel argon2 work (each run uses ~19 MiB).
pub struct LoginGuard {
    failures: Mutex<HashMap<String, (u32, Instant)>>,
    hashing: Semaphore,
}

impl Default for LoginGuard {
    fn default() -> Self {
        Self {
            failures: Mutex::default(),
            hashing: Semaphore::new(2),
        }
    }
}

impl LoginGuard {
    fn locked(&self, key: &str) -> bool {
        let mut map = self.failures.lock().unwrap();
        map.retain(|_, (_, since)| since.elapsed() < LOCK_WINDOW);
        map.get(key)
            .is_some_and(|(count, _)| *count >= MAX_FAILURES)
    }

    /// Counts a try before it is checked; `false` once there were too many.
    pub(crate) fn attempt(&self, key: &str) -> bool {
        self.attempt_up_to(key, MAX_FAILURES)
    }

    pub(crate) fn attempt_up_to(&self, key: &str, max: u32) -> bool {
        let mut map = self.failures.lock().unwrap();
        map.retain(|_, (_, since)| since.elapsed() < LOCK_WINDOW);
        let (count, _) = map.entry(key.to_owned()).or_insert((0, Instant::now()));
        if *count >= max {
            return false;
        }
        *count += 1;
        true
    }

    /// Takes back one counted try that turned out to be right.
    fn release(&self, key: &str) {
        if let Some((count, _)) = self.failures.lock().unwrap().get_mut(key) {
            *count = count.saturating_sub(1);
        }
    }

    pub(crate) fn clear(&self, key: &str) {
        self.failures.lock().unwrap().remove(key);
    }
}

/// 256 random bits, hex encoded.
pub fn new_token() -> String {
    rand::random::<[u8; 32]>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn token_hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

pub async fn hash_password(state: &AppState, password: String) -> Result<String, Error> {
    let _permit = state
        .guard
        .hashing
        .acquire()
        .await
        .map_err(|e| Error::Internal(e.to_string()))?;
    tokio::task::spawn_blocking(move || {
        Argon2::default()
            .hash_password(password.as_bytes())
            .map(|h: PasswordHash| h.to_string())
    })
    .await
    .map_err(|e| Error::Internal(e.to_string()))?
    .map_err(|e| Error::Internal(e.to_string()))
}

pub(crate) async fn verify_password(
    state: &AppState,
    password: String,
    hash: String,
) -> Result<bool, Error> {
    let _permit = state
        .guard
        .hashing
        .acquire()
        .await
        .map_err(|e| Error::Internal(e.to_string()))?;
    tokio::task::spawn_blocking(move || {
        PasswordHash::new(&hash).is_ok_and(|parsed| {
            Argon2::default()
                .verify_password(password.as_bytes(), &parsed)
                .is_ok()
        })
    })
    .await
    .map_err(|e| Error::Internal(e.to_string()))
}

pub fn check_password_rules(password: &str) -> Result<(), Error> {
    if (12..=256).contains(&password.chars().count()) {
        Ok(())
    } else {
        Err(Error::Invalid("password_length"))
    }
}

pub fn normalize_account(name: &str, email: &str) -> Result<(String, String), Error> {
    let name = name.trim();
    let email = email.trim().to_lowercase();
    if name.is_empty() || name.len() > 100 {
        return Err(Error::Invalid("name"));
    }
    if email.len() > 254
        || !email
            .split_once('@')
            .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty())
    {
        return Err(Error::Invalid("email"));
    }
    Ok((name.to_owned(), email))
}

/// `action` must match what the web form renders the widget with.
pub(crate) async fn check_human(
    app: &AppState,
    token: Option<&str>,
    action: &str,
    ip: &str,
) -> Result<(), Error> {
    match &app.config.turnstile {
        Some(turnstile) => turnstile.verify(token, action, ip).await,
        None => Ok(()),
    }
}

/// Client address, for the audit log and throttling.
pub struct Ip(pub String);

impl FromRequestParts<AppState> for Ip {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Error> {
        let peer = ConnectInfo::<SocketAddr>::from_request_parts(parts, state)
            .await
            .ok()
            .map(|c| c.0.ip());
        let trusted = match (&state.config.trust_proxy, peer) {
            (Some(proxy), Some(peer)) => proxy.is(peer).await,
            _ => false,
        };
        Ok(Ip(client_address(&parts.headers, peer, trusted)))
    }
}

/// The reverse proxy whose X-Forwarded-For is believed, found by host name, so a caller
/// that reaches the server directly cannot claim another address.
pub struct Proxy {
    host: String,
    /// The proxy's addresses and when they were looked up.
    known: Mutex<Option<(Instant, Vec<IpAddr>)>>,
}

impl Proxy {
    const REFRESH: Duration = Duration::from_secs(30);

    pub fn new(host: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            known: Mutex::new(None),
        }
    }

    /// Whether `peer` is the proxy. A name that does not resolve trusts no one.
    async fn is(&self, peer: IpAddr) -> bool {
        let peer = peer.to_canonical();
        if let Ok(ip) = self.host.parse::<IpAddr>() {
            return ip.to_canonical() == peer;
        }
        let cached = self
            .known
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(at, _)| at.elapsed() < Self::REFRESH)
            .map(|(_, ips)| ips.contains(&peer));
        if let Some(found) = cached {
            return found;
        }
        let lookup = tokio::net::lookup_host((self.host.as_str(), 0));
        let ips: Vec<IpAddr> = match tokio::time::timeout(Duration::from_secs(2), lookup).await {
            Ok(Ok(addrs)) => addrs.map(|a| a.ip().to_canonical()).collect(),
            // A failed lookup keeps the last answer: otherwise, until the next one, every caller
            // would be seen as the proxy and share its login and replay limits.
            _ => self
                .known
                .lock()
                .unwrap()
                .as_ref()
                .map(|(_, ips)| ips.clone())
                .unwrap_or_default(),
        };
        let found = ips.contains(&peer);
        *self.known.lock().unwrap() = Some((Instant::now(), ips));
        found
    }
}

fn client_address(headers: &HeaderMap, peer: Option<IpAddr>, trust_proxy: bool) -> String {
    // The last entry of the last header is the one our own proxy wrote; anything before
    // it came from the caller. Something that is not an address is not believed.
    let forwarded = trust_proxy
        .then(|| headers.get_all("x-forwarded-for").iter().next_back())
        .flatten()
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit(',').next())
        .and_then(|v| v.trim().parse::<IpAddr>().ok());
    // `to_canonical` writes an IPv4 caller on an IPv6 socket as IPv4.
    forwarded
        .or(peer)
        .map_or_else(|| "unknown".into(), |ip| ip.to_canonical().to_string())
}

/// The signed-in user. Extracting it is what protects a route.
pub struct Auth(pub User);

impl FromRequestParts<AppState> for Auth {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Error> {
        // A script or the CLI sends a token and no cookie.
        let cookie = CookieJar::from_headers(&parts.headers)
            .get(COOKIE)
            .is_some();
        let user = match crate::tokens::bearer(parts) {
            Some(token) if !cookie => crate::tokens::user(state, parts, token).await?,
            _ => session_user(state, &parts.headers).await?,
        };
        crate::tenant::enter(user.tenant_id);
        Ok(Auth(user))
    }
}

/// A session still waiting for its second step, or for one to be set up.
const PENDING_MINUTES: i32 = 30;

/// A valid session cookie. The first step is proven; the second may not be yet.
pub struct Session {
    pub user: User,
    /// Whether this account has two-step verification turned on.
    pub has_mfa: bool,
    verified_at: Option<time::OffsetDateTime>,
}

impl Session {
    /// May use the app: the second step is passed, or none is asked for.
    pub fn complete(&self, state: &AppState) -> bool {
        if self.has_mfa {
            self.verified_at.is_some()
        } else {
            !state.mfa_required()
        }
    }
}

impl FromRequestParts<AppState> for Session {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Error> {
        let session = session(state, &parts.headers).await?;
        crate::tenant::enter(session.user.tenant_id);
        Ok(session)
    }
}

pub async fn session(state: &AppState, headers: &HeaderMap) -> Result<Session, Error> {
    let jar = CookieJar::from_headers(headers);
    let hash = token_hash(jar.get(COOKIE).ok_or(Error::Unauthorized)?.value());
    #[derive(sqlx::FromRow)]
    struct Row {
        #[sqlx(flatten)]
        user: User,
        has_mfa: bool,
        verified_at: Option<time::OffsetDateTime>,
    }
    let row = sqlx::query_as::<_, Row>(
        // A session in another team carries the role of that membership. Without the
        // membership it is refused, not silently moved.
        "SELECT u.id, u.name, u.email, coalesce(m.role, u.role) AS role,
                coalesce(m.tenant_id, u.tenant_id) AS tenant_id,
                u.mfa_at IS NOT NULL AS has_mfa, s.mfa_at AS verified_at
         FROM sessions s JOIN users u ON u.id = s.user_id
         JOIN tenants home ON home.id = u.tenant_id
         LEFT JOIN memberships m ON m.user_id = u.id AND m.tenant_id = s.tenant_id
         JOIN tenants t ON t.id = coalesce(m.tenant_id, u.tenant_id)
         WHERE s.token_hash = $1 AND s.expires_at > now()
           AND (s.tenant_id IS NULL OR m.tenant_id IS NOT NULL)
           AND home.suspended_at IS NULL AND t.suspended_at IS NULL",
    )
    .bind(&hash)
    .fetch_optional(&state.sys)
    .await?
    .ok_or(Error::Unauthorized)?;
    Ok(Session {
        user: row.user,
        has_mfa: row.has_mfa,
        verified_at: row.verified_at,
    })
}

/// The signed-in user behind the session cookie, past every step of signing in.
pub async fn session_user(state: &AppState, headers: &HeaderMap) -> Result<User, Error> {
    let session = session(state, headers).await?;
    if session.complete(state) {
        Ok(session.user)
    } else {
        Err(Error::Unauthorized)
    }
}

/// The stored form of the session this browser holds.
pub fn session_hash(jar: &CookieJar) -> Option<Vec<u8>> {
    jar.get(COOKIE).map(|cookie| token_hash(cookie.value()))
}

fn session_cookie(state: &AppState, value: String, max_age: time::Duration) -> Cookie<'static> {
    Cookie::build((COOKIE, value))
        .path("/")
        .http_only(true)
        .secure(state.config.cookie_secure)
        .same_site(SameSite::Strict)
        .max_age(max_age)
        .build()
}

/// `verified_at`: when the second step was passed, if it was. Without it the session is
/// short-lived until it is, whenever the account or the installation asks for one.
pub(crate) async fn start_session(
    state: &AppState,
    jar: CookieJar,
    user_id: Uuid,
    verified_at: Option<time::OffsetDateTime>,
) -> Result<CookieJar, Error> {
    let token = new_token();
    sqlx::query("DELETE FROM sessions WHERE expires_at <= now()")
        .execute(&state.sys)
        .await?;
    sqlx::query(
        "INSERT INTO sessions (token_hash, user_id, mfa_at, expires_at)
         SELECT $1, id, $3, now() + CASE
             WHEN $3 IS NULL AND (mfa_at IS NOT NULL OR $4) THEN make_interval(mins => $5)
             ELSE make_interval(days => $6) END
         FROM users WHERE id = $2",
    )
    .bind(token_hash(&token))
    .bind(user_id)
    .bind(verified_at)
    .bind(state.mfa_required())
    .bind(PENDING_MINUTES)
    .bind(SESSION_DAYS as i32)
    .execute(&state.sys)
    .await?;
    Ok(jar.add(session_cookie(
        state,
        token,
        time::Duration::days(SESSION_DAYS),
    )))
}

#[derive(Serialize)]
pub struct AuthState {
    setup_required: bool,
    user: Option<User>,
    /// Whether this installation has two-step verification.
    two_step: bool,
    /// What a half signed-in browser still has to do: `setup` or `verify`.
    mfa_step: Option<&'static str>,
    /// Public site key; present when the sign-in form must show the widget.
    turnstile_site_key: Option<String>,
    /// Whether anyone may create their own account (needs `DBM_PUBLIC_URL` and a mail server).
    signup_enabled: bool,
    /// Whether a forgotten password can be reset by e-mail.
    reset_enabled: bool,
    /// Whether this account may open the platform console.
    platform_admin: bool,
    /// The zone this person chose for dates; empty follows the device.
    timezone: String,
    /// The language this person chose; none until they do.
    lang: Option<String>,
    /// Colours chosen on the account; empty until then.
    appearance: String,
    accent: String,
    /// When the picture last changed, so it is fetched only then.
    avatar: Option<i64>,
    /// Where the terms and privacy policy are: the landing site, when there is one.
    legal_url: Option<String>,
    /// The central sign-in page and the app it leads to; both absent without `DBM_SSO_URL`.
    sso_url: Option<String>,
    app_url: Option<String>,
    /// Google and GitHub, when they are set up.
    providers: Vec<&'static str>,
}

pub async fn state(
    State(app): State<AppState>,
    Ip(ip): Ip,
    headers: HeaderMap,
    user: Result<Auth, Error>,
) -> Result<Json<AuthState>, Error> {
    let user = match user {
        Ok(Auth(user)) => Some(user),
        Err(Error::Unauthorized) => None,
        Err(other) => return Err(other),
    };
    let mfa_step = match &user {
        Some(_) => None,
        None => match session(&app, &headers).await {
            Ok(half) if !half.complete(&app) => Some(if half.has_mfa { "verify" } else { "setup" }),
            Ok(_) | Err(Error::Unauthorized) => None,
            Err(other) => return Err(other),
        },
    };
    let setup_required = user.is_none()
        && !sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM users)")
            .fetch_one(&app.sys)
            .await?;
    // Self-hosted: no operator console, accounts are made by administrators.
    let (platform_admin, signup) = (false, false);
    let (timezone, lang, appearance, accent, avatar): Preferences = match &user {
        Some(user) => {
            seen(&app, &headers, &ip).await?;
            sqlx::query_as(
                "SELECT timezone, lang, appearance, accent,
                        floor(extract(epoch FROM avatar_at) * 1000)::bigint
                 FROM users WHERE id = $1",
            )
            .bind(user.id)
            .fetch_one(&app.sys)
            .await?
        }
        None => Default::default(),
    };
    let (sso_url, app_url, providers) = (None, None, Vec::new());
    let turnstile_site_key = app.config.turnstile.as_ref().map(|t| t.site_key.clone());
    Ok(Json(AuthState {
        setup_required,
        user,
        two_step: app.mfa_required(),
        mfa_step,
        turnstile_site_key,
        signup_enabled: signup,
        reset_enabled: signup,
        platform_admin,
        timezone,
        lang,
        appearance,
        accent,
        avatar,
        legal_url: legal_url(&app),
        sso_url,
        app_url,
        providers,
    }))
}

type Preferences = (String, Option<String>, String, String, Option<i64>);

/// Keeps the "where you are signed in" list current. The app asks for its state on every
/// page, so writing at most every few minutes is enough.
async fn seen(app: &AppState, headers: &HeaderMap, ip: &str) -> Result<(), Error> {
    let Some(hash) = session_hash(&CookieJar::from_headers(headers)) else {
        return Ok(());
    };
    sqlx::query(
        "UPDATE sessions SET seen_at = now(), ip = $2, user_agent = $3
         WHERE token_hash = $1
           AND (seen_at IS NULL OR seen_at < now() - interval '5 minutes' OR ip <> $2)",
    )
    .bind(hash)
    .bind(ip)
    .bind(audit::client_agent())
    .execute(&app.sys)
    .await?;
    Ok(())
}

fn legal_url(_app: &AppState) -> Option<String> {
    None
}

#[derive(Deserialize)]
pub struct Setup {
    name: String,
    email: String,
    password: String,
    lang: Option<String>,
    turnstile_token: Option<String>,
}

/// Creates the first administrator. Refused once any user exists.
pub async fn setup(
    State(app): State<AppState>,
    Ip(ip): Ip,
    jar: CookieJar,
    Json(body): Json<Setup>,
) -> Result<(CookieJar, Json<User>), Error> {
    let (name, email) = normalize_account(&body.name, &body.email)?;
    check_password_rules(&body.password)?;
    // Refused before any hashing: once set up, this route must cost a caller nothing of ours.
    let taken: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users)")
        .fetch_one(&app.sys)
        .await?;
    if taken {
        return Err(Error::Conflict("already_set_up"));
    }
    check_human(&app, body.turnstile_token.as_deref(), "setup", &ip).await?;
    let hash = hash_password(&app, body.password).await?;

    let mut tx = app.sys.begin().await?;
    // Two first-time requests must not both succeed.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('dbm-users'))")
        .execute(&mut *tx)
        .await?;
    let user = sqlx::query_as::<_, User>(
        "INSERT INTO users (name, email, password_hash, role, tenant_id, lang)
         SELECT $1, $2, $3, 'admin', (SELECT id FROM tenants ORDER BY created_at, id LIMIT 1), $4
         WHERE NOT EXISTS (SELECT 1 FROM users)
         RETURNING id, name, email, role, tenant_id",
    )
    .bind(name)
    .bind(email)
    .bind(hash)
    .bind(body.lang.as_deref().map(|l| crate::lang::pick(Some(l))))
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::Conflict("already_set_up"))?;
    audit::record(
        &mut *tx,
        Some(&user),
        "create",
        "first administrator",
        &ip,
        true,
    )
    .await?;
    tx.commit().await?;

    let jar = start_session(&app, jar, user.id, None).await?;
    Ok((jar, Json(user)))
}

#[derive(Deserialize)]
pub struct Login {
    email: String,
    password: String,
    lang: Option<String>,
    turnstile_token: Option<String>,
}

pub async fn login(
    State(app): State<AppState>,
    Ip(ip): Ip,
    jar: CookieJar,
    Json(body): Json<Login>,
) -> Result<(CookieJar, Json<User>), Error> {
    let email: String = body.email.trim().to_lowercase().chars().take(254).collect();
    // Keyed on both, so one address cannot lock every account and one account cannot be sprayed.
    let key = format!("{ip}|{email}");
    if app.guard.locked(&key) {
        return Err(Error::TooManyAttempts);
    }
    if body.password.len() > 1024 {
        return Err(Error::BadCredentials);
    }
    // Before any password work, so bots cost neither argon2 time nor lockouts of real users.
    check_human(&app, body.turnstile_token.as_deref(), "login", &ip).await?;
    let from_ip = format!("login|{ip}");
    if !app.guard.attempt(&key) || !app.guard.attempt_up_to(&from_ip, MAX_FAILURES_PER_IP) {
        return Err(Error::TooManyAttempts);
    }

    #[derive(sqlx::FromRow)]
    struct Row {
        #[sqlx(flatten)]
        user: User,
        password_hash: String,
        suspended: bool,
    }
    let row = sqlx::query_as::<_, Row>(
        "SELECT id, name, email, role, tenant_id, password_hash,
                (SELECT suspended_at IS NOT NULL FROM tenants WHERE id = users.tenant_id) AS suspended
         FROM users WHERE email = $1",
    )
    .bind(&email)
    .fetch_optional(&app.sys)
    .await?;

    let ok = match &row {
        Some(row) => verify_password(&app, body.password, row.password_hash.clone()).await?,
        // Spend the same time for unknown accounts.
        None => hash_password(&app, body.password).await.map(|_| false)?,
    };
    let tenant = row.as_ref().map(|r| r.user.tenant_id);
    let Some(row) = row.filter(|_| ok) else {
        // A known account shows the attempt to its own tenant. An unknown one belongs to
        // nobody, so the first tenant (the operator's own) sees it.
        let tenant = match tenant {
            Some(tenant) => Some(tenant),
            None => {
                sqlx::query_scalar("SELECT id FROM tenants ORDER BY created_at, id LIMIT 1")
                    .fetch_optional(&app.sys)
                    .await?
            }
        };
        audit::record_in(&app.sys, tenant, None, "login", &email, &ip, false).await?;
        return Err(Error::BadCredentials);
    };

    if row.suspended {
        audit::record(
            &app.sys,
            Some(&row.user),
            "login",
            "web (tenant suspended)",
            &ip,
            false,
        )
        .await?;
        return Err(Error::Suspended);
    }
    app.guard.clear(&key);
    app.guard.release(&from_ip);
    // The mails follow the language the person last used.
    if let Some(lang) = body.lang.as_deref() {
        sqlx::query("UPDATE users SET lang = $2 WHERE id = $1 AND lang <> $2")
            .bind(row.user.id)
            .bind(crate::lang::pick(Some(lang)))
            .execute(&app.sys)
            .await?;
    }
    audit::record(&app.sys, Some(&row.user), "login", "web", &ip, true).await?;
    let jar = start_session(&app, jar, row.user.id, None).await?;
    Ok((jar, Json(row.user)))
}

pub async fn logout(
    State(app): State<AppState>,
    jar: CookieJar,
) -> Result<(CookieJar, StatusCode), Error> {
    if let Some(cookie) = jar.get(COOKIE) {
        sqlx::query("DELETE FROM sessions WHERE token_hash = $1")
            .bind(token_hash(cookie.value()))
            .execute(&app.sys)
            .await?;
    }
    let jar = jar.add(session_cookie(&app, String::new(), time::Duration::ZERO));
    Ok((jar, StatusCode::NO_CONTENT))
}

#[derive(Deserialize)]
pub struct ChangePassword {
    current: String,
    new: String,
}

#[derive(Deserialize)]
pub struct SetTimezone {
    timezone: String,
}

/// An IANA zone, or empty to follow the device.
pub async fn set_timezone(
    State(app): State<AppState>,
    Auth(user): Auth,
    Json(body): Json<SetTimezone>,
) -> Result<StatusCode, Error> {
    if !body.timezone.is_empty() && body.timezone.parse::<chrono_tz::Tz>().is_err() {
        return Err(Error::Invalid("timezone"));
    }
    sqlx::query("UPDATE users SET timezone = $2 WHERE id = $1")
        .bind(user.id)
        .bind(&body.timezone)
        .execute(&app.sys)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct SetLang {
    lang: String,
}

/// The language of the mails this person gets, kept in step with the web app.
pub async fn set_lang(
    State(app): State<AppState>,
    Auth(user): Auth,
    Json(body): Json<SetLang>,
) -> Result<StatusCode, Error> {
    sqlx::query("UPDATE users SET lang = $2 WHERE id = $1")
        .bind(user.id)
        .bind(crate::lang::pick(Some(&body.lang)))
        .execute(&app.sys)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Also signs out every other session of this user.
pub async fn change_password(
    State(app): State<AppState>,
    Auth(user): Auth,
    Ip(ip): Ip,
    jar: CookieJar,
    Json(body): Json<ChangePassword>,
) -> Result<(CookieJar, StatusCode), Error> {
    check_password_rules(&body.new)?;
    let key = format!("{ip}|{}", user.email);
    if !app.guard.attempt(&key) {
        return Err(Error::TooManyAttempts);
    }
    let current: String = sqlx::query_scalar("SELECT password_hash FROM users WHERE id = $1")
        .bind(user.id)
        .fetch_one(&app.sys)
        .await?;
    if body.current.len() > 1024 || !verify_password(&app, body.current, current).await? {
        return Err(Error::Invalid("wrong_password"));
    }
    let hash = hash_password(&app, body.new).await?;
    sqlx::query("UPDATE users SET password_hash = $1 WHERE id = $2")
        .bind(hash)
        .bind(user.id)
        .execute(&app.sys)
        .await?;
    // The new session stays as far through sign-in as the one it replaces.
    let verified_at: Option<time::OffsetDateTime> =
        sqlx::query_scalar("SELECT mfa_at FROM sessions WHERE token_hash = $1")
            .bind(session_hash(&jar))
            .fetch_optional(&app.sys)
            .await?
            .flatten();
    sqlx::query("DELETE FROM sessions WHERE user_id = $1")
        .bind(user.id)
        .execute(&app.sys)
        .await?;
    sqlx::query("DELETE FROM api_tokens WHERE user_id = $1")
        .bind(user.id)
        .execute(&app.sys)
        .await?;
    audit::record(&app.sys, Some(&user), "update", "own password", &ip, true).await?;
    let jar = start_session(&app, jar, user.id, verified_at).await?;
    Ok((jar, StatusCode::NO_CONTENT))
}

/// Re-checks the password before a sensitive action, with the same lockout as signing in.
pub async fn confirm_password(
    app: &AppState,
    user: &User,
    ip: &str,
    password: String,
) -> Result<(), Error> {
    let key = format!("{ip}|{}", user.email);
    if !app.guard.attempt(&key) {
        return Err(Error::TooManyAttempts);
    }
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM users WHERE id = $1")
        .bind(user.id)
        .fetch_one(&app.sys)
        .await?;
    if password.len() > 1024 || !verify_password(app, password, hash).await? {
        return Err(Error::Invalid("wrong_password"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_address_our_proxy_wrote_is_believed() {
        let peer = Some("::ffff:10.0.0.2".parse().unwrap());
        let mut headers = HeaderMap::new();
        assert_eq!(client_address(&headers, peer, true), "10.0.0.2");
        assert_eq!(client_address(&headers, None, true), "unknown");
        headers.append("x-forwarded-for", "6.6.6.6".parse().unwrap());
        headers.append("x-forwarded-for", "7.7.7.7, 203.0.113.9".parse().unwrap());
        assert_eq!(client_address(&headers, peer, true), "203.0.113.9");
        assert_eq!(client_address(&headers, peer, false), "10.0.0.2");
        headers.append("x-forwarded-for", "<script>".parse().unwrap());
        assert_eq!(client_address(&headers, peer, true), "10.0.0.2");
    }

    #[tokio::test]
    async fn only_the_proxy_host_is_believed() {
        let local: IpAddr = "127.0.0.1".parse().unwrap();
        let other: IpAddr = "10.0.0.9".parse().unwrap();
        let by_name = Proxy::new("localhost");
        assert!(by_name.is(local).await);
        assert!(by_name.is("::ffff:127.0.0.1".parse().unwrap()).await);
        assert!(!by_name.is(other).await);
        assert!(Proxy::new("10.0.0.9").is(other).await);
        assert!(!Proxy::new("dbm-no-such-host.invalid").is(local).await);

        // The name stops resolving: the proxy found before is still believed.
        let gone = Proxy::new("dbm-no-such-host.invalid");
        let stale = Instant::now().checked_sub(Proxy::REFRESH * 2).unwrap();
        *gone.known.lock().unwrap() = Some((stale, vec![local]));
        assert!(gone.is(local).await);
        assert!(!gone.is(other).await);
    }
}
