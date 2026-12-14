mod agents;
mod audit;
mod auth;
mod branding;
mod crypto;
mod dashboard;
mod e2ee;
mod error;
mod events;
mod jobs;
mod keys;
mod lang;
mod license;
mod notices;
mod notify;
mod plan;
mod profile;
mod prune;
mod recover;
mod reports;
mod resources;
mod rotate;
mod schedule;
mod scheduler;
mod snapshots;
mod ssh;
mod teams;
mod tenant;
mod tenants;
mod tokens;
mod turnstile;
mod users;
mod web;

use std::sync::Arc;

use axum::{
    Router,
    extract::Request,
    http::{HeaderValue, Method, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use dbm_shared::e2ee::Keypair;
use sqlx::PgPool;

pub use auth::Proxy;
pub use crypto::{MasterKey, load_transport_key};

/// `None` unless `text` is an age X25519 recipient.
pub fn parse_recipient(text: &str) -> Option<String> {
    text.trim()
        .parse::<age::x25519::Recipient>()
        .ok()
        .map(|r| r.to_string())
}
pub use error::Error;
pub use license::{install_from_cli as install_license, may_add_tenant, vendor_key};
pub use recover::reset_password;
pub use rotate::{hold_running_lock, rotate_master_key, rotate_transport_key};
pub use tenants::{
    PLANS, create as create_tenant, list as list_tenants, set_plan as set_tenant_plan,
};
pub use turnstile::{Turnstile, VERIFY_URL};

pub struct Config {
    pub cookie_secure: bool,
    /// Read the client address from X-Forwarded-For, but only on connections from this proxy.
    pub trust_proxy: Option<Proxy>,
    /// Bot check on sign-in and first-time setup.
    pub turnstile: Option<Turnstile>,
    /// Refuse API requests that are not end-to-end encrypted.
    pub e2ee_required: bool,
    /// A second age recipient whose private key is kept offline, for disaster recovery.
    pub extra_recipient: Option<String>,
    /// Base address of the Telegram Bot API; tests point it elsewhere.
    pub telegram_api: String,
    /// Whether a Mattermost webhook may point at a private, loopback or link-local address.
    /// A shared installation turns this off so a tenant cannot make the server call inside.
    pub private_webhooks: bool,
    /// The operator's mail server, for e-mail alerts. `None` turns e-mail channels off.
    pub smtp: Option<Smtp>,
    /// The address people reach this installation at, for links in e-mail. With a mail
    /// server it also opens self-service sign-up.
    pub public_url: Option<String>,
}

/// Where alert e-mail goes out and who it is from.
pub struct Smtp {
    pub transport: lettre::AsyncSmtpTransport<lettre::Tokio1Executor>,
    pub from: lettre::message::Mailbox,
}

pub const TELEGRAM_API: &str = "https://api.telegram.org";

#[derive(Clone)]
pub struct AppState {
    /// Runs as `dbm_app` for the caller's tenant; row-level security hides the rest.
    db: PgPool,
    /// Not limited to one tenant: sign-in, the scheduler, billing and the console.
    sys: PgPool,
    config: Arc<Config>,
    guard: Arc<auth::LoginGuard>,
    token_rate: Arc<tokens::Rate>,
    transport: Arc<e2ee::Transport>,
    master: Arc<MasterKey>,
    events: events::Sender,
    /// Checks license keys; the vendor's key unless a test brings its own.
    license_key: Arc<[u8]>,
    /// Held from counting to inserting, so parallel requests cannot all pass one plan limit.
    // shortcut: one server process and one lock for all teams; use an advisory lock per team
    // if the server is ever run more than once.
    creating: Arc<tokio::sync::Mutex<()>>,
}

impl AppState {
    /// `transport_key` comes from `load_transport_key`.
    pub fn new(db: PgPool, config: Config, transport_key: Keypair, master: MasterKey) -> Self {
        let transport = e2ee::Transport::new(transport_key, config.e2ee_required);
        Self {
            db: tenant::scoped(&db),
            sys: db,
            config: Arc::new(config),
            guard: Arc::default(),
            token_rate: Arc::default(),
            transport: Arc::new(transport),
            master: Arc::new(master),
            events: events::channel(),
            license_key: license::vendor_key().into(),
            creating: Arc::default(),
        }
    }

    fn mfa_required(&self) -> bool {
        false
    }

    /// Verifies license keys against `public_key` instead of the vendor's (tests).
    pub fn with_license_key(mut self, public_key: &[u8]) -> Self {
        self.license_key = public_key.into();
        self
    }

    /// Starts forwarding database changes to open pages. Holds one database connection.
    pub async fn watch_changes(&self) -> Result<(), sqlx::Error> {
        events::watch(&self.sys, self.events.clone()).await
    }

    /// Runs due backups, retention and alerts every few seconds, forever.
    pub async fn run_scheduler(self) {
        scheduler::run(self).await;
    }

    /// One pass of the scheduler.
    pub async fn schedule_once(&self) {
        scheduler::round(self).await;
    }

    /// One pass of the history pruning: audit lines and finished jobs older than the plan keeps.
    pub async fn prune_once(&self) -> Result<(u64, u64), String> {
        let done = prune::run(self).await.map_err(|e| e.detail().to_string())?;
        Ok((done.audit, done.jobs))
    }

    /// Sends the alerts that are due, retrying failed ones with a growing pause.
    pub async fn send_alerts(&self) -> Result<(), String> {
        notify::send_pending(self)
            .await
            .map_err(|e| e.detail().to_string())
    }

    /// Ends the open event streams, so a graceful shutdown does not wait for them.
    pub fn close_streams(&self) {
        let _ = self.events.send(events::Signal::Close);
    }
}

pub fn app(state: AppState) -> Router {
    // Browser API: cookie session plus the CSRF header on every change.
    let browser = Router::new()
        .route("/auth/state", get(auth::state))
        .route("/auth/setup", post(auth::setup))
        .route("/auth/login", post(auth::login))
        .route("/auth/logout", post(auth::logout))
        .route("/auth/password", post(auth::change_password))
        .route("/auth/lang", post(auth::set_lang))
        .route("/auth/timezone", post(auth::set_timezone))
        .route("/auth/profile", get(profile::get).put(profile::update))
        .route("/auth/look", post(profile::set_look))
        .route(
            "/auth/sessions",
            get(profile::sessions).delete(profile::sign_out_others),
        )
        .route(
            "/auth/sessions/{id}",
            axum::routing::delete(profile::sign_out),
        )
        .route("/users", get(users::list).post(users::create))
        .route("/users/{id}", put(users::update).delete(users::remove))
        .route("/agents", get(agents::list))
        .route("/agents/tokens", post(agents::create_token))
        .route("/agents/{id}", put(agents::rename).delete(agents::remove))
        .route("/agents/{id}/revoke", post(agents::revoke))
        .route("/plan", get(plan::get))
        .route(
            "/license",
            get(license::get).put(license::put).delete(license::delete),
        )
        .route("/audit", get(audit::list))
        .route("/audit/export", get(audit::export))
        .route("/ssh-configs", get(ssh::list).post(ssh::create))
        .route("/ssh-configs/{id}", put(ssh::update).delete(ssh::delete))
        .route("/ssh-configs/{id}/test", post(ssh::test))
        .route(
            "/database-servers",
            get(resources::list_servers).post(resources::create_server),
        )
        .route(
            "/database-servers/{id}",
            put(resources::update_server).delete(resources::delete_server),
        )
        .route("/database-servers/{id}/test", post(resources::test_server))
        .route(
            "/destinations",
            get(resources::list_destinations).post(resources::create_destination),
        )
        .route(
            "/destinations/{id}",
            put(resources::update_destination).delete(resources::delete_destination),
        )
        .route("/destinations/{id}/test", post(resources::test_destination))
        .route(
            "/backups",
            get(resources::list_backups).post(resources::create_backup),
        )
        .route(
            "/backups/{id}",
            put(resources::update_backup).delete(resources::delete_backup),
        )
        .route("/backups/{id}/run", post(snapshots::run_backup))
        .route("/snapshots", get(snapshots::list))
        .route(
            "/snapshots/{id}",
            get(snapshots::get).delete(snapshots::delete),
        )
        .route("/snapshots/{id}/restore", post(snapshots::restore))
        .route("/snapshots/{id}/download", post(snapshots::download))
        .route("/downloads/{job}", get(snapshots::download_link))
        .route("/schedule/preview", get(schedule::preview))
        .route("/dashboard", get(dashboard::get))
        .route("/reports/recovery", get(reports::recovery))
        .route("/reports/recovery/{id}/targets", put(reports::set_targets))
        .route(
            "/notification-channels",
            get(notify::list).post(notify::create),
        )
        .route(
            "/notification-channels/{id}",
            put(notify::update).delete(notify::delete),
        )
        .route("/notification-channels/{id}/test", post(notify::test))
        .route("/notifications/read", get(notices::get).post(notices::mark))
        .route("/jobs", get(jobs::list))
        .route("/jobs/{id}", get(jobs::get))
        .route("/jobs/{id}/cancel", post(jobs::cancel))
        .route("/backup-keys/export", post(keys::export))
        .route("/events", get(events::stream))
        .route("/api-tokens", get(tokens::list).post(tokens::create))
        .route("/api-tokens/{id}", axum::routing::delete(tokens::remove))
        .route("/me/teams", get(teams::mine).post(teams::create))
        .route("/me/teams/current", axum::routing::put(teams::rename))
        .route("/me/teams/active", axum::routing::post(teams::switch))
        .route("/me/teams/{id}", axum::routing::delete(teams::leave))
        .route(
            "/me/invitations/{id}",
            axum::routing::post(teams::accept).delete(teams::decline),
        )
        .route("/invitations", get(teams::invitations).post(teams::invite))
        .route("/invitations/{id}", axum::routing::delete(teams::withdraw))
        .route(
            "/branding",
            get(branding::get)
                .put(branding::put)
                .delete(branding::remove),
        );
    let browser = browser
        .layer(middleware::from_fn(tenant::layer))
        .layer(middleware::from_fn_with_state(state.clone(), e2ee::layer))
        .layer(middleware::from_fn(csrf))
        .layer(middleware::from_fn(audit::remember_client));

    // Agent API: bearer credential, no cookies.
    let agent = Router::new()
        .route("/agent/enroll", post(agents::enroll))
        .route("/agent/heartbeat", post(agents::heartbeat))
        .route("/agent/jobs/claim", post(jobs::claim))
        .route("/agent/jobs/report", post(jobs::report))
        .route("/agent/jobs/finish", post(jobs::finish))
        .layer(middleware::from_fn(tenant::layer))
        .layer(middleware::from_fn_with_state(state.clone(), e2ee::layer))
        .layer(middleware::from_fn(audit::remember_client));

    let api = browser.merge(agent).route("/e2ee", get(e2ee::info));
    let router = Router::new()
        .nest("/api", api.fallback(|| async { Error::NotFound }))
        .route("/healthz", get(|| async { "ok" }))
        .fallback(web::spa);
    router
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

/// A custom header cannot be sent cross-origin without a CORS preflight, which is never allowed here.
async fn csrf(request: Request, next: Next) -> Response {
    if request.method() != Method::GET && !request.headers().contains_key("x-dbm-csrf") {
        return Error::Forbidden.into_response();
    }
    next.run(request).await
}

async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    // The rest of the policy is in the page itself (see web/vite.config.ts).
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("frame-ancestors 'none'"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    response
}
