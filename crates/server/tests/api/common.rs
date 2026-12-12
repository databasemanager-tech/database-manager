//! What the test modules share.

pub(crate) use axum::{
    Router,
    body::Body,
    extract::connect_info::MockConnectInfo,
    http::{Request, StatusCode, header},
};
pub(crate) use dbm_server::{
    AppState, Config, MasterKey, Turnstile, app, hold_running_lock, load_transport_key,
    reset_password, rotate_master_key, rotate_transport_key,
};
pub(crate) use dbm_shared::e2ee::{self, Keypair};
pub(crate) use http_body_util::BodyExt;
pub(crate) use serde_json::{Value, json};
pub(crate) use sqlx::PgPool;
pub(crate) use tower::ServiceExt;

pub(crate) const PASSWORD: &str = "test-password-123";

pub(crate) fn router(db: PgPool) -> Router {
    router_with(db, None)
}

pub(crate) fn router_with(db: PgPool, turnstile: Option<Turnstile>) -> Router {
    build(db, turnstile, false, Keypair::generate())
}

pub(crate) fn build(
    db: PgPool,
    turnstile: Option<Turnstile>,
    e2ee_required: bool,
    key: Keypair,
) -> Router {
    build_as(db, turnstile, e2ee_required, key, true)
}

/// `enterprise`: an Enterprise key goes in before the first request; else no key at all.
pub(crate) fn build_as(
    db: PgPool,
    turnstile: Option<Turnstile>,
    e2ee_required: bool,
    key: Keypair,
    enterprise: bool,
) -> Router {
    let config = Config {
        cookie_secure: true,
        trust_proxy: None,
        turnstile,
        e2ee_required,
        extra_recipient: None,
        telegram_api: "http://127.0.0.1:9".into(),
        private_webhooks: true,
        smtp: None,
        public_url: None,
    };
    let master = MasterKey::parse("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    let state = AppState::new(db.clone(), config, key, master).with_license_key(&license_keys().1);
    let router = if enterprise {
        licensed(db, app(state))
    } else {
        app(state)
    };
    router.layer(MockConnectInfo(std::net::SocketAddr::from((
        [10, 0, 0, 1],
        5000,
    ))))
}

/// The test vendor's signing key pair (PKCS#8, public), made once per run.
pub(crate) fn license_keys() -> &'static (Vec<u8>, Vec<u8>) {
    static KEYS: std::sync::OnceLock<(Vec<u8>, Vec<u8>)> = std::sync::OnceLock::new();
    KEYS.get_or_init(|| dbm_shared::license::generate().unwrap())
}

pub(crate) fn license_key(edition: dbm_shared::plan::Edition, expires_at: i64) -> String {
    let license = dbm_shared::license::License {
        id: uuid::Uuid::new_v4(),
        customer: "Test Customer".into(),
        edition,
        issued_at: 0,
        expires_at,
    };
    dbm_shared::license::sign(&license_keys().0, &license).unwrap()
}

/// Far beyond any test run.
pub(crate) const NEVER: i64 = 4_102_444_800;

pub(crate) async fn install_license(db: &PgPool, key: &str) {
    sqlx::query(
        "INSERT INTO license (id, key) VALUES (1, $1) ON CONFLICT (id) DO UPDATE SET key = $1",
    )
    .bind(key)
    .execute(db)
    .await
    .unwrap();
}

/// Most tests run on Enterprise so the edition does not get in their way; the editions have
/// their own tests. The key goes in before the first request reaches the app.
pub(crate) fn licensed(db: PgPool, router: Router) -> Router {
    let once = std::sync::Arc::new(tokio::sync::OnceCell::new());
    router.layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let (db, once) = (db.clone(), once.clone());
            async move {
                once.get_or_init(|| async {
                    let key = license_key(dbm_shared::plan::Edition::Enterprise, NEVER);
                    install_license(&db, &key).await;
                })
                .await;
                next.run(req).await
            }
        },
    ))
}

pub(crate) fn turnstile(url: String) -> Turnstile {
    Turnstile::new(
        "site".into(),
        "test-secret".into(),
        " DBM.example.com, ",
        url,
    )
    .unwrap()
}

pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    pub(crate) body: Value,
    pub(crate) cookie: Option<String>,
}

pub(crate) async fn call(
    app: &Router,
    method: &str,
    path: &str,
    cookie: Option<&str>,
    body: Option<Value>,
) -> Reply {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("x-dbm-csrf", "1");
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    let body = match body {
        Some(json) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(json.to_string())
        }
        None => Body::empty(),
    };
    send(app, request.body(body).unwrap()).await
}

pub(crate) async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .map(|v| v.to_str().unwrap().split(';').next().unwrap().to_owned());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Reply {
        status,
        body,
        cookie,
    }
}

pub(crate) async fn admin(app: &Router) -> String {
    let body = json!({ "name": "Admin", "email": "Admin@Example.com", "password": PASSWORD });
    let reply = call(app, "POST", "/api/auth/setup", None, Some(body)).await;
    assert_eq!(reply.status, StatusCode::OK);
    reply.cookie.unwrap()
}

pub(crate) async fn login(app: &Router, email: &str, password: &str) -> Reply {
    call(
        app,
        "POST",
        "/api/auth/login",
        None,
        Some(json!({ "email": email, "password": password })),
    )
    .await
}

/// What a client does: seal, send, open. Returns the inner status, body and any cookie.
#[allow(clippy::too_many_arguments)] // test client: every part of a request varies
pub(crate) async fn sealed(
    app: &Router,
    server: &Keypair,
    method: &str,
    path: &str,
    timestamp: i64,
    bearer: &str,
    body: &[u8],
    cookie: Option<&str>,
) -> (Reply, Option<Request<Body>>) {
    let aad = e2ee::request_aad(method, path, timestamp);
    let sealed = e2ee::seal_request(&server.public, &aad, bearer, body, false).unwrap();
    let make = || {
        let mut header = format!("1.{timestamp}.{}", e2ee::encode(&sealed.exchange.enc));
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("x-dbm-csrf", "1");
        if method == "GET" {
            header = format!("{header}.{}", e2ee::encode(&sealed.ciphertext));
        } else {
            request = request.header(header::CONTENT_TYPE, e2ee::CONTENT_TYPE);
        }
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        let body = if method == "GET" {
            Body::empty()
        } else {
            Body::from(sealed.ciphertext.clone())
        };
        request.header(e2ee::HEADER, header).body(body).unwrap()
    };
    let response = app.clone().oneshot(make()).await.unwrap();
    let encrypted = response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v == e2ee::CONTENT_TYPE);
    let set_cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .map(|v| v.to_str().unwrap().split(';').next().unwrap().to_owned());
    let outer = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let (status, plain) = if encrypted {
        let (status, plain) = e2ee::open_response(&sealed.exchange, &bytes).unwrap();
        // Nothing readable may be left in what travelled.
        assert!(!bytes.windows(6).any(|w| w == b"\"email" || w == b"passwo"));
        (StatusCode::from_u16(status).unwrap(), plain)
    } else {
        (outer, bytes.to_vec())
    };
    let body = serde_json::from_slice(&plain).unwrap_or(Value::Null);
    (
        Reply {
            status,
            body,
            cookie: set_cookie,
        },
        Some(make()),
    )
}

pub(crate) fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

pub(crate) struct Agent {
    pub(crate) id: String,
    pub(crate) bearer: String,
    pub(crate) keys: Keypair,
}

pub(crate) async fn enroll(app: &Router, cookie: &str, name: &str) -> Agent {
    let token = call(
        app,
        "POST",
        "/api/agents/tokens",
        Some(cookie),
        Some(json!({ "name": name })),
    )
    .await;
    // The install command asks for the agent image that matches this server.
    assert_eq!(token.body["version"], env!("CARGO_PKG_VERSION"));
    let keys = Keypair::generate();
    let body = json!({ "token": token.body["token"], "version": "1", "public_key": e2ee::encode(&keys.public) });
    let reply = call(app, "POST", "/api/agent/enroll", None, Some(body)).await;
    Agent {
        id: reply.body["agent_id"].as_str().unwrap().into(),
        bearer: format!("Bearer {}", reply.body["secret"].as_str().unwrap()),
        keys,
    }
}

pub(crate) async fn as_agent(app: &Router, agent: &Agent, path: &str, body: Value) -> Reply {
    let request = Request::post(path)
        .header(header::AUTHORIZATION, &agent.bearer)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(app, request).await
}

/// What the browser does: seal to the agent, bound to the record's id.
pub(crate) fn sealed_for(agent: &Agent, id: &str, kind: &str, plain: &str) -> String {
    let context = e2ee::SecretContext {
        agent_id: &agent.id,
        secret_id: id,
        kind,
        version: 1,
    };
    e2ee::encode(&e2ee::seal_secret(&agent.keys.public, &context, plain.as_bytes()).unwrap())
}

pub(crate) async fn add_resources(
    app: &Router,
    cookie: &str,
    agent: &Agent,
) -> (String, String, String) {
    let server = uuid::Uuid::new_v4().to_string();
    let destination = uuid::Uuid::new_v4().to_string();
    let body = json!({
        "id": server, "name": "Prod PG", "agent_id": agent.id, "host": "db", "port": 5432, "username": "u",
        "secret": sealed_for(agent, &server, "database", r#"{"password":"hunter2-very-secret"}"#),
    });
    assert_eq!(
        call(
            app,
            "POST",
            "/api/database-servers",
            Some(cookie),
            Some(body)
        )
        .await
        .status,
        StatusCode::CREATED
    );
    let body = json!({
        "id": destination, "name": "minio", "agent_id": agent.id, "endpoint": "http://s3", "bucket": "b", "prefix": "",
        "secret": sealed_for(agent, &destination, "destination", r#"{"secret_key":"s3-very-secret"}"#),
    });
    assert_eq!(
        call(app, "POST", "/api/destinations", Some(cookie), Some(body))
            .await
            .status,
        StatusCode::CREATED
    );
    let body = json!({
        "name": "nightly", "server_id": server, "database_name": "shop", "destination_id": destination,
        "compression": "zstd", "level": 3,
    });
    assert_eq!(
        call(app, "POST", "/api/backups", Some(cookie), Some(body))
            .await
            .status,
        StatusCode::CREATED
    );
    let backups = call(app, "GET", "/api/backups", Some(cookie), None).await;
    let backup = backups.body[0]["id"].as_str().unwrap().to_owned();
    (server, destination, backup)
}

pub(crate) fn state_for(db: PgPool, e2ee_required: bool, key: Keypair) -> AppState {
    let config = Config {
        cookie_secure: true,
        trust_proxy: None,
        turnstile: None,
        e2ee_required,
        extra_recipient: None,
        telegram_api: "http://127.0.0.1:9".into(),
        private_webhooks: true,
        smtp: None,
        public_url: None,
    };
    let master = MasterKey::parse("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    AppState::new(db.clone(), config, key, master).with_license_key(&license_keys().1)
}

/// The next chunk of a response that has not ended, or `None` once it has.
pub(crate) async fn chunk(body: &mut Body) -> Option<Vec<u8>> {
    let frame = tokio::time::timeout(std::time::Duration::from_secs(5), body.frame())
        .await
        .expect("a chunk within 5 s")?;
    Some(frame.unwrap().into_data().unwrap().to_vec())
}

// ---------------------------------------------------------------- schedules, retention, alerts

/// Claims the next job of `agent` and reports it done.
pub(crate) async fn finish_next(app: &Router, agent: &Agent, extra: Value) -> Value {
    let claimed = as_agent(app, agent, "/api/agent/jobs/claim", json!({})).await;
    let job = claimed.body["job"].clone();
    assert!(!job.is_null(), "a job is waiting");
    let mut done = json!({ "id": job["id"], "lease": job["lease"], "bytes": 10, "logs": [], "error": null,
        "sha256": "a".repeat(64) });
    for (key, value) in extra.as_object().unwrap() {
        done[key] = value.clone();
    }
    let reply = as_agent(app, agent, "/api/agent/jobs/finish", done).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    job
}

pub(crate) async fn count(db: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db).await.unwrap()
}

pub(crate) async fn add_telegram(app: &Router, cookie: &str) -> String {
    let body = json!({ "name": "dba", "events": ["backup_failed"],
        "secret": { "kind": "telegram", "bot_token": "123:very-secret-token", "chat_id": "-100" } });
    let channels = "/api/notification-channels";
    call(app, "POST", channels, Some(cookie), Some(body)).await;
    let list = call(app, "GET", channels, Some(cookie), None).await;
    list.body[0]["id"].as_str().unwrap().to_owned()
}

// ---------------------------------------------------------------- editing

/// The body of a backup entry, with `plan` fields added.
pub(crate) fn backup_body(server: &str, destination: &str, plan: Value) -> Value {
    let mut body = json!({ "name": "nightly", "server_id": server, "database_name": "shop",
        "destination_id": destination, "compression": "zstd", "level": 3 });
    for (key, value) in plan.as_object().unwrap() {
        body[key] = value.clone();
    }
    body
}

pub(crate) async fn put(app: &Router, cookie: &str, path: &str, body: Value) -> StatusCode {
    call(app, "PUT", path, Some(cookie), Some(body))
        .await
        .status
}

// ---------------------------------------------------------------- SSH tunnels and storage kinds

/// A MySQL server with a full entry keeping 7 days; returns (server, destination, full).
pub(crate) async fn chain_setup(
    app: &Router,
    cookie: &str,
    agent: &Agent,
) -> (String, String, String) {
    let (_, destination, _) = add_resources(app, cookie, agent).await;
    let server = uuid::Uuid::new_v4().to_string();
    let body = json!({ "id": server, "name": "shop-db", "engine": "mysql", "agent_id": agent.id, "host": "db",
        "port": 3306, "username": "u", "secret": sealed_for(agent, &server, "database", "{}") });
    let reply = call(
        app,
        "POST",
        "/api/database-servers",
        Some(cookie),
        Some(body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED);
    let body = json!({ "name": "full", "server_id": server, "database_name": "shop", "destination_id": destination,
        "compression": "zstd", "level": 3, "retention_unit": "days", "retention_value": 7 });
    let reply = call(app, "POST", "/api/backups", Some(cookie), Some(body)).await;
    assert_eq!(reply.status, StatusCode::CREATED);
    (server, destination, entry_id(app, cookie, "full").await)
}

pub(crate) async fn entry_id(app: &Router, cookie: &str, name: &str) -> String {
    let list = call(app, "GET", "/api/backups", Some(cookie), None).await;
    let entries = list.body.as_array().unwrap();
    let entry = entries.iter().find(|b| b["name"] == name).unwrap();
    entry["id"].as_str().unwrap().into()
}

/// Runs an entry and lets the agent finish it; returns the task it was given.
pub(crate) async fn run_and_finish(
    app: &Router,
    cookie: &str,
    agent: &Agent,
    entry: &str,
    extra: Value,
) -> Value {
    let reply = call(
        app,
        "POST",
        &format!("/api/backups/{entry}/run"),
        Some(cookie),
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    finish_next(app, agent, extra).await["task"].clone()
}

/// A request as the browser sends it when payload encryption is on.
pub(crate) async fn encrypted(
    app: &Router,
    key: &Keypair,
    method: &str,
    path: &str,
    cookie: Option<&str>,
    body: Option<Value>,
) -> Reply {
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    sealed(app, key, method, path, now(), "", body.as_bytes(), cookie)
        .await
        .0
}

/// A mail server that says yes to everything and remembers who the mail was for.
pub(crate) async fn fake_smtp() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let (port, seen, _) = fake_smtp_with_subjects().await;
    (port, seen)
}

/// Also keeps each mail's `To` and subject line, as `address: subject`.
pub(crate) async fn fake_smtp_with_subjects() -> (
    u16,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    let (port, seen, subjects, _) = fake_smtp_full().await;
    (port, seen, subjects)
}

/// Like `fake_smtp_with_subjects`, and a fourth list of the attachment headers it saw and the
/// first line of each body that starts with `%PDF`, plain or base64.
pub(crate) async fn fake_smtp_full() -> (
    u16,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    let subjects = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let subject_log = subjects.clone();
    let parts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let part_log = parts.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let log = log.clone();
            let subject_log = subject_log.clone();
            let part_log = part_log.clone();
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                write.write_all(b"220 fake\r\n").await.unwrap();
                let mut data = false;
                let mut to = String::new();
                while let Ok(Some(line)) = lines.next_line().await {
                    let reply: &[u8] = if data {
                        if line == "." {
                            data = false;
                            b"250 queued\r\n"
                        } else {
                            if let Some(subject) = line.strip_prefix("Subject: ") {
                                subject_log.lock().unwrap().push(format!("{to}: {subject}"));
                            }
                            if line.starts_with("Content-Disposition: attachment")
                                || line.starts_with("Content-Type: application/pdf")
                                || line.starts_with("JVBERi0")
                                || line.starts_with("%PDF-")
                            {
                                part_log.lock().unwrap().push(line.clone());
                            }
                            continue;
                        }
                    } else if line.starts_with("EHLO") {
                        b"250 fake\r\n"
                    } else if line.starts_with("DATA") {
                        data = true;
                        b"354 go on\r\n"
                    } else if line.starts_with("QUIT") {
                        b"221 bye\r\n"
                    } else {
                        if line.starts_with("RCPT") {
                            log.lock().unwrap().push(line.clone());
                            to = line.clone();
                        }
                        b"250 ok\r\n"
                    };
                    write.write_all(reply).await.unwrap();
                }
            });
        }
    });
    (port, seen, subjects, parts)
}

/// An app whose mail server is `smtp_port` (nothing listens on port 9) and that has a public address.
pub(crate) fn app_with_mail(
    db: &PgPool,
    smtp_port: u16,
    telegram_api: String,
) -> (AppState, Router) {
    mail_app(db, smtp_port, telegram_api, false, Keypair::generate())
}

pub(crate) fn mail_app(
    db: &PgPool,
    smtp_port: u16,
    telegram_api: String,
    e2ee_required: bool,
    key: Keypair,
) -> (AppState, Router) {
    let config = Config {
        cookie_secure: true,
        trust_proxy: None,
        turnstile: None,
        e2ee_required,
        extra_recipient: None,
        telegram_api,
        private_webhooks: true,
        smtp: Some(dbm_server::Smtp {
            transport: lettre::AsyncSmtpTransport::<lettre::Tokio1Executor>::builder_dangerous(
                "127.0.0.1",
            )
            .port(smtp_port)
            .build(),
            from: "KeepProven <alerts@dbm.example>".parse().unwrap(),
        }),
        public_url: Some("https://dbm.example".into()),
    };
    let master = MasterKey::parse("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    let state = AppState::new(db.clone(), config, key, master).with_license_key(&license_keys().1);
    let router = licensed(db.clone(), app(state.clone())).layer(MockConnectInfo(
        std::net::SocketAddr::from(([10, 0, 0, 1], 5000)),
    ));
    (state, router)
}

/// An installation with payload encryption on, one agent with a server, a destination and a
/// backup entry set up through sealed calls.
pub(crate) struct Sealed {
    pub(crate) app: Router,
    pub(crate) key: Keypair,
    pub(crate) owner: String,
    pub(crate) agent: Agent,
    pub(crate) backup: String,
}

impl Sealed {
    pub(crate) async fn new(db: &PgPool) -> Self {
        let key = Keypair::generate();
        let app = build(db.clone(), None, true, key.clone());
        let setup = json!({ "name": "A", "email": "a@example.com", "password": PASSWORD });
        let owner = encrypted(&app, &key, "POST", "/api/auth/setup", None, Some(setup))
            .await
            .cookie
            .unwrap();
        let this = Self {
            agent: Agent {
                id: String::new(),
                bearer: String::new(),
                keys: Keypair::generate(),
            },
            app,
            key,
            owner,
            backup: String::new(),
        };
        let token = this
            .call(
                "POST",
                "/api/agents/tokens",
                &this.owner,
                Some(json!({ "name": "a1" })),
            )
            .await;
        let keys = Keypair::generate();
        let enroll = json!({ "token": token.body["token"], "version": "1", "public_key": e2ee::encode(&keys.public) });
        let enrolled = encrypted(
            &this.app,
            &this.key,
            "POST",
            "/api/agent/enroll",
            None,
            Some(enroll),
        )
        .await;
        let agent = Agent {
            id: enrolled.body["agent_id"].as_str().unwrap().into(),
            bearer: format!("Bearer {}", enrolled.body["secret"].as_str().unwrap()),
            keys,
        };
        let server = uuid::Uuid::new_v4().to_string();
        let destination = uuid::Uuid::new_v4().to_string();
        let made = this
            .call(
                "POST",
                "/api/database-servers",
                &this.owner,
                Some(json!({ "id": server, "name": "Prod PG", "agent_id": agent.id, "host": "db", "port": 5432,
                    "username": "u", "secret": sealed_for(&agent, &server, "database", "{}") })),
            )
            .await;
        assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
        let made = this
            .call(
                "POST",
                "/api/destinations",
                &this.owner,
                Some(json!({ "id": destination, "name": "minio", "agent_id": agent.id, "endpoint": "http://s3",
                    "bucket": "b", "prefix": "", "secret": sealed_for(&agent, &destination, "destination", "{}") })),
            )
            .await;
        assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
        let entry = json!({ "name": "nightly", "server_id": server, "database_name": "shop",
            "destination_id": destination, "compression": "zstd", "level": 3 });
        this.call("POST", "/api/backups", &this.owner, Some(entry))
            .await;
        let backups = this.call("GET", "/api/backups", &this.owner, None).await;
        let backup = backups.body[0]["id"].as_str().unwrap().to_owned();
        Self {
            agent,
            backup,
            ..this
        }
    }

    pub(crate) async fn call(
        &self,
        method: &str,
        path: &str,
        cookie: &str,
        body: Option<Value>,
    ) -> Reply {
        encrypted(&self.app, &self.key, method, path, Some(cookie), body).await
    }

    pub(crate) async fn as_agent(&self, path: &str, body: Value) -> Reply {
        let body = body.to_string();
        sealed(
            &self.app,
            &self.key,
            "POST",
            path,
            now(),
            &self.agent.bearer,
            body.as_bytes(),
            None,
        )
        .await
        .0
    }

    /// Runs the backup entry to the end, as the agent would.
    pub(crate) async fn backed_up(&self) -> String {
        self.call(
            "POST",
            &format!("/api/backups/{}/run", self.backup),
            &self.owner,
            None,
        )
        .await;
        let claimed = self.as_agent("/api/agent/jobs/claim", json!({})).await;
        let job = &claimed.body["job"];
        let done = json!({ "id": job["id"], "lease": job["lease"], "bytes": 10, "logs": [], "error": null,
            "sha256": "a".repeat(64) });
        assert_eq!(
            self.as_agent("/api/agent/jobs/finish", done).await.status,
            StatusCode::NO_CONTENT
        );
        let snapshots = self.call("GET", "/api/snapshots", &self.owner, None).await;
        snapshots.body["items"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    pub(crate) async fn sign_in(&self, email: &str) -> String {
        let login = json!({ "email": email, "password": PASSWORD });
        encrypted(
            &self.app,
            &self.key,
            "POST",
            "/api/auth/login",
            None,
            Some(login),
        )
        .await
        .cookie
        .unwrap()
    }
}

pub(crate) fn user(email: &str, role: &str) -> Value {
    json!({ "name": "U", "email": email, "password": PASSWORD, "role": role })
}
