use axum::{
    Router,
    body::Body,
    extract::connect_info::MockConnectInfo,
    http::{Request, StatusCode, header},
};
use dbm_server::{
    AppState, Config, MasterKey, Turnstile, app, hold_running_lock, load_transport_key,
    reset_password, rotate_master_key, rotate_transport_key,
};
use dbm_shared::e2ee::{self, Keypair};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const PASSWORD: &str = "test-password-123";

fn router(db: PgPool) -> Router {
    router_with(db, None)
}

fn router_with(db: PgPool, turnstile: Option<Turnstile>) -> Router {
    build(db, turnstile, false, Keypair::generate())
}

fn build(db: PgPool, turnstile: Option<Turnstile>, e2ee_required: bool, key: Keypair) -> Router {
    build_as(db, turnstile, e2ee_required, key, true)
}

/// `enterprise`: an Enterprise key goes in before the first request; else no key at all.
fn build_as(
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
fn license_keys() -> &'static (Vec<u8>, Vec<u8>) {
    static KEYS: std::sync::OnceLock<(Vec<u8>, Vec<u8>)> = std::sync::OnceLock::new();
    KEYS.get_or_init(|| dbm_shared::license::generate().unwrap())
}

fn license_key(edition: dbm_shared::plan::Edition, expires_at: i64) -> String {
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
const NEVER: i64 = 4_102_444_800;

async fn install_license(db: &PgPool, key: &str) {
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
fn licensed(db: PgPool, router: Router) -> Router {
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

/// Local stand-in for Cloudflare's siteverify. Tokens read "<action>@<hostname>".
async fn fake_siteverify() -> String {
    let handler = |axum::Form(form): axum::Form<std::collections::HashMap<String, String>>| async move {
        let (action, hostname) = form["response"].split_once('@').unwrap_or_default();
        let ok = !action.is_empty() && form["secret"] == "test-secret";
        axum::Json(json!({ "success": ok, "action": action, "hostname": hostname }))
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = Router::new().route("/", axum::routing::post(handler));
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    url
}

fn turnstile(url: String) -> Turnstile {
    Turnstile::new(
        "site".into(),
        "test-secret".into(),
        " DBM.example.com, ",
        url,
    )
    .unwrap()
}

struct Reply {
    status: StatusCode,
    body: Value,
    cookie: Option<String>,
}

async fn call(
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

async fn send(app: &Router, request: Request<Body>) -> Reply {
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

async fn admin(app: &Router) -> String {
    let body = json!({ "name": "Admin", "email": "Admin@Example.com", "password": PASSWORD });
    let reply = call(app, "POST", "/api/auth/setup", None, Some(body)).await;
    assert_eq!(reply.status, StatusCode::OK);
    reply.cookie.unwrap()
}

async fn login(app: &Router, email: &str, password: &str) -> Reply {
    call(
        app,
        "POST",
        "/api/auth/login",
        None,
        Some(json!({ "email": email, "password": password })),
    )
    .await
}

#[sqlx::test]
async fn setup_login_logout(db: PgPool) {
    let app = router(db);
    assert_eq!(
        call(&app, "GET", "/api/auth/state", None, None).await.body["setup_required"],
        true
    );
    admin(&app).await;

    let again = json!({ "name": "Other", "email": "o@example.com", "password": PASSWORD });
    assert_eq!(
        call(&app, "POST", "/api/auth/setup", None, Some(again))
            .await
            .status,
        StatusCode::CONFLICT
    );

    let reply = login(&app, "admin@example.com", PASSWORD).await;
    assert_eq!(reply.status, StatusCode::OK);
    let cookie = reply.cookie.unwrap();
    let state = call(&app, "GET", "/api/auth/state", Some(&cookie), None).await;
    assert_eq!(state.body["user"]["role"], "admin");
    assert!(state.body["user"].get("password_hash").is_none());

    assert_eq!(
        call(&app, "POST", "/api/auth/logout", Some(&cookie), None)
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(&app, "GET", "/api/agents", Some(&cookie), None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
}

#[sqlx::test]
async fn changes_need_the_csrf_header(db: PgPool) {
    let app = router(db);
    let request = Request::post("/api/auth/logout")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, request).await.status, StatusCode::FORBIDDEN);
}

#[sqlx::test]
async fn repeated_failures_lock_the_login_and_are_audited(db: PgPool) {
    let app = router(db);
    let cookie = admin(&app).await;
    for _ in 0..5 {
        assert_eq!(
            login(&app, "admin@example.com", "wrong-password-1")
                .await
                .status,
            StatusCode::UNAUTHORIZED
        );
    }
    // Even the right password is refused while locked.
    assert_eq!(
        login(&app, "admin@example.com", PASSWORD).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );

    let log = call(&app, "GET", "/api/audit?action=login", Some(&cookie), None).await;
    let items = log.body["items"].as_array().unwrap();
    assert_eq!(items.len(), 5);
    assert!(
        items
            .iter()
            .all(|e| e["ok"] == false && e["ip"] == "10.0.0.1")
    );
}

#[sqlx::test]
async fn one_address_cannot_try_account_after_account(db: PgPool) {
    let app = router(db);
    admin(&app).await;
    // Right passwords do not use up the address's allowance.
    for _ in 0..60 {
        let reply = login(&app, "admin@example.com", PASSWORD).await;
        assert_eq!(reply.status, StatusCode::OK);
    }
    for n in 0..50 {
        let reply = login(&app, &format!("nobody{n}@example.com"), "wrong-password-1").await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{n}");
    }
    for (email, password) in [
        ("nobody50@example.com", "wrong-password-1"),
        ("admin@example.com", PASSWORD),
    ] {
        let reply = login(&app, email, password).await;
        assert_eq!(reply.status, StatusCode::TOO_MANY_REQUESTS, "{email}");
    }
}

#[sqlx::test]
async fn roles_are_enforced(db: PgPool) {
    let app = router(db);
    let cookie = admin(&app).await;
    let viewer =
        json!({ "name": "V", "email": "v@example.com", "password": PASSWORD, "role": "viewer" });
    let created = call(
        &app,
        "POST",
        "/api/users",
        Some(&cookie),
        Some(viewer.clone()),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED);
    assert_eq!(
        call(&app, "POST", "/api/users", Some(&cookie), Some(viewer))
            .await
            .status,
        StatusCode::CONFLICT
    );

    let viewer_cookie = login(&app, "v@example.com", PASSWORD).await.cookie.unwrap();
    for path in ["/api/users", "/api/audit"] {
        assert_eq!(
            call(&app, "GET", path, Some(&viewer_cookie), None)
                .await
                .status,
            StatusCode::FORBIDDEN
        );
    }
    let token = call(
        &app,
        "POST",
        "/api/agents/tokens",
        Some(&viewer_cookie),
        Some(json!({ "name": "x" })),
    )
    .await;
    assert_eq!(token.status, StatusCode::FORBIDDEN);
    assert_eq!(
        call(&app, "GET", "/api/agents", Some(&viewer_cookie), None)
            .await
            .status,
        StatusCode::OK
    );

    // Deleting the account ends its sessions; admins cannot delete themselves.
    let id = created.body["id"].as_str().unwrap();
    let removed = call(
        &app,
        "DELETE",
        &format!("/api/users/{id}"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    assert_eq!(
        call(&app, "GET", "/api/agents", Some(&viewer_cookie), None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let me = call(&app, "GET", "/api/auth/state", Some(&cookie), None)
        .await
        .body["user"]["id"]
        .clone();
    let own = call(
        &app,
        "DELETE",
        &format!("/api/users/{}", me.as_str().unwrap()),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(own.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[sqlx::test]
async fn password_change_signs_out_other_sessions(db: PgPool) {
    let app = router(db);
    let first = admin(&app).await;
    let other = login(&app, "admin@example.com", PASSWORD)
        .await
        .cookie
        .unwrap();

    let body = json!({ "current": PASSWORD, "new": "another-password-456" });
    let reply = call(&app, "POST", "/api/auth/password", Some(&first), Some(body)).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);

    assert_eq!(
        call(&app, "GET", "/api/agents", Some(&other), None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&app, "GET", "/api/agents", reply.cookie.as_deref(), None)
            .await
            .status,
        StatusCode::OK
    );
}

#[sqlx::test]
async fn agent_enrolls_once_heartbeats_and_can_be_revoked(db: PgPool) {
    let app = router(db);
    let cookie = admin(&app).await;
    let token = call(
        &app,
        "POST",
        "/api/agents/tokens",
        Some(&cookie),
        Some(json!({ "name": "dc-1" })),
    )
    .await;
    let enroll = json!({
        "token": token.body["token"],
        "version": "0.1.0",
        "public_key": e2ee::encode(&Keypair::generate().public),
    });

    let first = call(
        &app,
        "POST",
        "/api/agent/enroll",
        None,
        Some(enroll.clone()),
    )
    .await;
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(
        call(&app, "POST", "/api/agent/enroll", None, Some(enroll))
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );

    let beat = |secret: String| {
        Request::post("/api/agent/heartbeat")
            .header(header::AUTHORIZATION, format!("Bearer {secret}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"version":"99.0.0"}"#))
            .unwrap()
    };
    let secret = first.body["secret"].as_str().unwrap().to_owned();
    assert_eq!(
        send(&app, beat(secret.clone())).await.status,
        StatusCode::NO_CONTENT
    );

    let list = call(&app, "GET", "/api/agents", Some(&cookie), None).await;
    assert_eq!(list.body[0]["online"], true);
    assert_eq!(list.body[0]["version"], "99.0.0");
    assert_eq!(list.body[0]["outdated"], false);

    let id = first.body["agent_id"].as_str().unwrap();
    call(
        &app,
        "DELETE",
        &format!("/api/agents/{id}"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(
        send(&app, beat(secret)).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[sqlx::test]
async fn audit_lines_name_the_account_and_the_client(db: PgPool) {
    let app = router(db);
    let cookie = admin(&app).await;
    let long = format!("TestBrowser/1.0 {}", "x".repeat(400));
    let request = Request::post("/api/auth/login")
        .header("x-dbm-csrf", "1")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::USER_AGENT, &long)
        .body(Body::from(
            json!({ "email": "nobody@example.com", "password": "wrong-password-1" }).to_string(),
        ))
        .unwrap();
    send(&app, request).await;
    let page = call(&app, "GET", "/api/audit", Some(&cookie), None).await;
    let items = page.body["items"].as_array().unwrap();
    assert_eq!(items[0]["user_agent"], long[..300]);
    assert_eq!(items[0]["user_email"], "");
    assert_eq!(items[0]["ip"], "10.0.0.1");
    let setup = items.last().unwrap();
    assert!(setup["user_email"].as_str().unwrap().contains('@'));
}

#[sqlx::test]
async fn audit_log_cannot_be_changed(db: PgPool) {
    let app = router(db.clone());
    admin(&app).await;
    assert!(
        sqlx::query("DELETE FROM audit_logs")
            .execute(&db)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("UPDATE audit_logs SET ok = false")
            .execute(&db)
            .await
            .is_err()
    );
}

#[sqlx::test]
async fn turnstile_guards_setup_and_login(db: PgPool) {
    let app = router_with(db.clone(), Some(turnstile(fake_siteverify().await)));
    let state = call(&app, "GET", "/api/auth/state", None, None).await;
    assert_eq!(state.body["turnstile_site_key"], "site");

    let mut setup = json!({ "name": "Admin", "email": "admin@example.com", "password": PASSWORD });
    let refused = call(&app, "POST", "/api/auth/setup", None, Some(setup.clone())).await;
    assert_eq!(refused.body["error"], "captcha");
    setup["turnstile_token"] = json!("setup@dbm.example.com");
    let created = call(&app, "POST", "/api/auth/setup", None, Some(setup)).await;
    assert_eq!(created.status, StatusCode::OK);

    let attempt = |token: &str| json!({ "email": "admin@example.com", "password": PASSWORD, "turnstile_token": token });
    // Rejected by Cloudflare, solved for another form, solved on another site.
    for token in ["bot", "setup@dbm.example.com", "login@evil.example.com"] {
        let reply = call(&app, "POST", "/api/auth/login", None, Some(attempt(token))).await;
        assert_eq!(reply.body["error"], "captcha", "{token}");
        assert!(reply.cookie.is_none());
    }
    let human = call(
        &app,
        "POST",
        "/api/auth/login",
        None,
        Some(attempt("login@dbm.example.com")),
    )
    .await;
    assert_eq!(human.status, StatusCode::OK);

    // An unreachable verifier refuses instead of letting the request through.
    let app = router_with(db, Some(turnstile("http://127.0.0.1:1/".into())));
    let reply = call(
        &app,
        "POST",
        "/api/auth/login",
        None,
        Some(attempt("login@dbm.example.com")),
    )
    .await;
    assert_eq!(reply.body["error"], "captcha_unavailable");
}

#[test]
fn turnstile_needs_a_hostname_allowlist() {
    assert!(Turnstile::new("s".into(), "k".into(), " , ", "http://x/".into()).is_none());
}

#[sqlx::test]
async fn console_reset_replaces_password_and_ends_sessions(db: PgPool) {
    let app = router(db.clone());
    let old_session = admin(&app).await;

    assert!(
        reset_password(&db, "admin@example.com", "short")
            .await
            .is_err()
    );
    let unknown = reset_password(&db, "nobody@example.com", "brand-new-password-9").await;
    assert!(unknown.unwrap_err().contains("admin@example.com"));

    reset_password(&db, " Admin@Example.com ", "brand-new-password-9")
        .await
        .unwrap();
    let stale = call(&app, "GET", "/api/agents", Some(&old_session), None).await;
    assert_eq!(stale.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        login(&app, "admin@example.com", PASSWORD).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        login(&app, "admin@example.com", "brand-new-password-9")
            .await
            .status,
        StatusCode::OK
    );
}

/// What a client does: seal, send, open. Returns the inner status, body and any cookie.
#[allow(clippy::too_many_arguments)] // test client: every part of a request varies
async fn sealed(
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

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

#[sqlx::test]
async fn payload_encryption_covers_browser_and_agent(db: PgPool) {
    let key = Keypair::generate();
    let app = build(db, None, true, key.clone());

    // Plain requests are refused; the key itself is public.
    let plain = call(&app, "GET", "/api/auth/state", None, None).await;
    assert_eq!(plain.body["error"], "e2ee_required");
    let info = call(&app, "GET", "/api/e2ee", None, None).await;
    assert_eq!(info.body["required"], true);
    assert_eq!(info.body["public_key"], e2ee::encode(&key.public));

    let setup = json!({ "name": "A", "email": "a@example.com", "password": PASSWORD }).to_string();
    let (reply, replay) = sealed(
        &app,
        &key,
        "POST",
        "/api/auth/setup",
        now(),
        "",
        setup.as_bytes(),
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body["email"], "a@example.com");
    let cookie = reply.cookie.unwrap();
    assert_eq!(
        send(&app, replay.unwrap()).await.body["error"],
        "e2ee_replay"
    );

    // A GET carries its own proof, and the query string is part of it.
    let (reply, _) = sealed(
        &app,
        &key,
        "GET",
        "/api/audit?action=create",
        now(),
        "",
        b"",
        Some(&cookie),
    )
    .await;
    assert_eq!(reply.body["items"].as_array().unwrap().len(), 1);
    // Errors come back encrypted with the real status.
    let (reply, _) = sealed(&app, &key, "GET", "/api/users", now(), "", b"", None).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);

    let (stale, _) = sealed(
        &app,
        &key,
        "GET",
        "/api/users",
        now() - 600,
        "",
        b"",
        Some(&cookie),
    )
    .await;
    assert_eq!(stale.body["error"], "e2ee_clock");
    let (wrong, _) = sealed(
        &app,
        &Keypair::generate(),
        "GET",
        "/api/users",
        now(),
        "",
        b"",
        Some(&cookie),
    )
    .await;
    assert_eq!(wrong.body["error"], "e2ee_invalid");

    // The agent's credential travels inside the envelope.
    let token = json!({ "name": "dc-1" }).to_string();
    let (token, _) = sealed(
        &app,
        &key,
        "POST",
        "/api/agents/tokens",
        now(),
        "",
        token.as_bytes(),
        Some(&cookie),
    )
    .await;
    let agent = Keypair::generate();
    let enroll = json!({ "token": token.body["token"], "version": "1", "public_key": e2ee::encode(&agent.public) }).to_string();
    let (enrolled, _) = sealed(
        &app,
        &key,
        "POST",
        "/api/agent/enroll",
        now(),
        "",
        enroll.as_bytes(),
        None,
    )
    .await;
    let bearer = format!("Bearer {}", enrolled.body["secret"].as_str().unwrap());
    let (beat, _) = sealed(
        &app,
        &key,
        "POST",
        "/api/agent/heartbeat",
        now(),
        &bearer,
        br#"{"version":"1"}"#,
        None,
    )
    .await;
    assert_eq!(beat.status, StatusCode::NO_CONTENT);

    let (list, _) = sealed(
        &app,
        &key,
        "GET",
        "/api/agents",
        now(),
        "",
        b"",
        Some(&cookie),
    )
    .await;
    assert_eq!(
        list.body[0]["fingerprint"],
        e2ee::fingerprint(&agent.public)
    );
}

#[sqlx::test]
async fn switched_off_it_still_accepts_pinned_clients(db: PgPool) {
    let key = Keypair::generate();
    let app = build(db, None, false, key.clone());
    assert_eq!(
        call(&app, "GET", "/api/auth/state", None, None)
            .await
            .status,
        StatusCode::OK
    );
    let (reply, _) = sealed(&app, &key, "GET", "/api/auth/state", now(), "", b"", None).await;
    assert_eq!(reply.body["setup_required"], true);
}

#[sqlx::test]
async fn the_server_key_needs_the_right_master_key(db: PgPool) {
    let master = MasterKey::parse("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    let first = load_transport_key(&db, &master).await.unwrap();
    let again = load_transport_key(&db, &master).await.unwrap();
    assert_eq!(first.public, again.public);
    assert_eq!(first.private, again.private);
    let stored: Vec<u8> = sqlx::query_scalar("SELECT secret FROM server_keys")
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(
        !stored
            .windows(first.private.len())
            .any(|w| w == first.private)
    );

    let other = MasterKey::parse("AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=").unwrap();
    assert!(load_transport_key(&db, &other).await.is_err());
    // A value cannot be moved to another row.
    let sealed = master.seal("t", "c", "row-1", b"secret").unwrap();
    assert!(master.open("t", "c", "row-2", &sealed).is_err());
    assert_eq!(master.open("t", "c", "row-1", &sealed).unwrap(), b"secret");
    assert!(MasterKey::parse("c2hvcnQ=").is_err());
}

struct Agent {
    id: String,
    bearer: String,
    keys: Keypair,
}

async fn enroll(app: &Router, cookie: &str, name: &str) -> Agent {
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

async fn as_agent(app: &Router, agent: &Agent, path: &str, body: Value) -> Reply {
    let request = Request::post(path)
        .header(header::AUTHORIZATION, &agent.bearer)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(app, request).await
}

/// What the browser does: seal to the agent, bound to the record's id.
fn sealed_for(agent: &Agent, id: &str, kind: &str, plain: &str) -> String {
    let context = e2ee::SecretContext {
        agent_id: &agent.id,
        secret_id: id,
        kind,
        version: 1,
    };
    e2ee::encode(&e2ee::seal_secret(&agent.keys.public, &context, plain.as_bytes()).unwrap())
}

async fn add_resources(app: &Router, cookie: &str, agent: &Agent) -> (String, String, String) {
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

#[sqlx::test]
async fn object_lock_is_set_per_destination_and_holds_a_backup_until_it_ends(db: PgPool) {
    let app = router(db.clone());
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let (_, destination, backup) = add_resources(&app, &cookie, &agent).await;

    // Only S3 can lock, with a mode and 1 to 3650 days.
    let make = |id: &str, kind: &str, mode: &str, days: i32| {
        json!({
            "id": id, "name": format!("lock-{id}"), "agent_id": agent.id, "endpoint": "http://s3",
            "bucket": "b", "prefix": "", "kind": kind, "lock_mode": mode, "lock_days": days,
            "secret": sealed_for(&agent, id, "destination", r#"{"secret_key":"x"}"#),
        })
    };
    for (kind, mode, days) in [
        ("sftp", "compliance", 30),
        ("s3", "compliance", 0),
        ("s3", "weird", 5),
        ("s3", "", 5),
    ] {
        let id = uuid::Uuid::new_v4().to_string();
        let reply = call(
            &app,
            "POST",
            "/api/destinations",
            Some(&cookie),
            Some(make(&id, kind, mode, days)),
        )
        .await;
        assert_eq!(
            reply.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{kind} {mode} {days}: {}",
            reply.body
        );
    }
    let id = uuid::Uuid::new_v4().to_string();
    let ok = call(
        &app,
        "POST",
        "/api/destinations",
        Some(&cookie),
        Some(make(&id, "s3", "governance", 30)),
    )
    .await;
    assert_eq!(ok.status, StatusCode::CREATED, "{}", ok.body);
    let listed = call(&app, "GET", "/api/destinations", Some(&cookie), None).await;
    let row = listed
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == id.as_str())
        .unwrap();
    assert_eq!(
        (&row["lock_mode"], &row["lock_days"]),
        (&json!("governance"), &json!(30))
    );

    // An agent from before Object Lock must not store a backup that should be locked.
    sqlx::query(
        "UPDATE destinations SET lock_mode = 'compliance', lock_days = 7 WHERE id = $1::uuid",
    )
    .bind(&destination)
    .execute(&db)
    .await
    .unwrap();
    let run = format!("/api/backups/{backup}/run");
    let refused = call(&app, "POST", &run, Some(&cookie), None).await;
    assert_eq!(
        refused.body["error"], "agent_lock_unsupported",
        "{}",
        refused.body
    );
    sqlx::query("UPDATE agents SET version = '0.4.13'")
        .execute(&db)
        .await
        .unwrap();
    let queued = call(&app, "POST", &run, Some(&cookie), None).await;
    assert_eq!(queued.status, StatusCode::OK, "{}", queued.body);
    let job_id = queued.body["job_id"].as_str().unwrap().to_owned();

    // The agent reports when the lock ends; the snapshot carries it.
    let claimed = as_agent(&app, &agent, "/api/agent/jobs/claim", json!({})).await;
    let until = (time::OffsetDateTime::now_utc() + time::Duration::days(7))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let done = json!({
        "id": job_id, "lease": claimed.body["job"]["lease"], "bytes": 10, "logs": [], "error": null,
        "sha256": "a".repeat(64), "locked_until": until,
    });
    assert_eq!(
        as_agent(&app, &agent, "/api/agent/jobs/finish", done)
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    let snapshots = call(&app, "GET", "/api/snapshots", Some(&cookie), None).await;
    let snapshot = &snapshots.body["items"][0];
    assert!(snapshot["locked_until"].is_string(), "{snapshot}");
    let path = format!("/api/snapshots/{}", snapshot["id"].as_str().unwrap());

    // Deleting is refused while locked, and retention leaves it alone.
    let locked = call(&app, "DELETE", &path, Some(&cookie), None).await;
    assert_eq!(locked.status, StatusCode::CONFLICT, "{}", locked.body);
    assert_eq!(locked.body["error"], "snapshot_locked");
    sqlx::query("UPDATE snapshots SET expires_at = now() - interval '1 day'")
        .execute(&db)
        .await
        .unwrap();
    // Once the lock has ended the delete goes through.
    sqlx::query("UPDATE snapshots SET locked_until = now() - interval '1 minute'")
        .execute(&db)
        .await
        .unwrap();
    let freed = call(&app, "DELETE", &path, Some(&cookie), None).await;
    assert_eq!(freed.status, StatusCode::OK, "{}", freed.body);
}

#[sqlx::test]
async fn backup_restore_and_delete_flow_through_the_agent(db: PgPool) {
    let app = router(db.clone());
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let (server, _, backup) = add_resources(&app, &cookie, &agent).await;

    // Only ciphertext is stored.
    let stored: Vec<u8> = sqlx::query_scalar("SELECT secret FROM database_servers")
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(!stored.windows(7).any(|w| w == b"hunter2"));

    let run = format!("/api/backups/{backup}/run");
    let queued = call(&app, "POST", &run, Some(&cookie), None).await;
    assert_eq!(queued.status, StatusCode::OK);
    let job_id = queued.body["job_id"].as_str().unwrap().to_owned();
    assert_eq!(
        call(&app, "POST", &run, Some(&cookie), None).await.body["error"],
        "already_running"
    );

    let claimed = as_agent(&app, &agent, "/api/agent/jobs/claim", json!({})).await;
    let job = &claimed.body["job"];
    assert_eq!(job["id"], job_id.as_str());
    assert_eq!(job["task"]["kind"], "backup");
    assert!(
        job["task"]["recipients"][0]
            .as_str()
            .unwrap()
            .starts_with("age1")
    );
    assert!(
        job["task"]["object_key"]
            .as_str()
            .unwrap()
            .starts_with("prod-pg/shop/")
    );
    // Nothing else is waiting, and another agent never sees this work.
    assert!(
        as_agent(&app, &agent, "/api/agent/jobs/claim", json!({}))
            .await
            .body["job"]
            .is_null()
    );

    let lease = job["lease"].clone();
    let report = json!({ "id": job_id, "lease": lease, "bytes": 10, "logs": [{ "level": "info", "message": "dumping" }] });
    let reply = as_agent(&app, &agent, "/api/agent/jobs/report", report).await;
    assert_eq!(reply.body["cancel"], false);
    // A stale attempt cannot write.
    let stale = json!({ "id": job_id, "lease": uuid::Uuid::new_v4(), "bytes": 1, "logs": [] });
    assert_eq!(
        as_agent(&app, &agent, "/api/agent/jobs/report", stale)
            .await
            .body["error"],
        "lease_lost"
    );

    let sha = "a".repeat(64);
    let done = json!({ "id": job_id, "lease": lease, "bytes": 1234, "logs": [], "error": null, "sha256": sha });
    assert_eq!(
        as_agent(&app, &agent, "/api/agent/jobs/finish", done)
            .await
            .status,
        StatusCode::NO_CONTENT
    );

    let detail = call(
        &app,
        "GET",
        &format!("/api/jobs/{job_id}?after=0"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(detail.body["status"], "completed");
    assert_eq!(detail.body["logs"][0]["message"], "dumping");
    assert_eq!(detail.body["logs_hidden"], false);
    // A viewer sees the job but not the output of the database tools.
    let viewer =
        json!({ "name": "V", "email": "v@example.com", "password": PASSWORD, "role": "viewer" });
    call(&app, "POST", "/api/users", Some(&cookie), Some(viewer)).await;
    let viewer_cookie = login(&app, "v@example.com", PASSWORD).await.cookie.unwrap();
    let seen = call(
        &app,
        "GET",
        &format!("/api/jobs/{job_id}?after=0"),
        Some(&viewer_cookie),
        None,
    )
    .await;
    assert_eq!(seen.body["status"], "completed");
    assert_eq!(seen.body["logs"], json!([]));
    assert_eq!(seen.body["logs_hidden"], true);
    let snapshots = call(&app, "GET", "/api/snapshots", Some(&cookie), None).await;
    let snapshot = &snapshots.body["items"][0];
    assert_eq!(
        (&snapshot["server_name"], &snapshot["size"]),
        (&json!("Prod PG"), &json!(1234))
    );
    let snapshot_id = snapshot["id"].as_str().unwrap().to_owned();

    // Restore: the private key arrives sealed so only this agent can open it, for this job.
    let restore = format!("/api/snapshots/{snapshot_id}/restore");
    let bad = json!({ "server_id": server, "database_name": "host=evil" });
    assert_eq!(
        call(&app, "POST", &restore, Some(&cookie), Some(bad))
            .await
            .body["error"],
        "database_name"
    );
    let body = json!({ "server_id": server, "database_name": "shop_restore" });
    assert_eq!(
        call(&app, "POST", &restore, Some(&cookie), Some(body))
            .await
            .status,
        StatusCode::OK
    );
    let claimed = as_agent(&app, &agent, "/api/agent/jobs/claim", json!({})).await;
    let identity = &claimed.body["job"]["task"]["identity"];
    let restore_job = claimed.body["job"]["id"].as_str().unwrap();
    let context = e2ee::SecretContext {
        agent_id: &agent.id,
        secret_id: restore_job,
        kind: "backup-key",
        version: 1,
    };
    let opened = e2ee::open_secret(
        &agent.keys.private,
        &context,
        &e2ee::decode(identity["data"].as_str().unwrap()).unwrap(),
    );
    assert!(opened.unwrap().starts_with(b"AGE-SECRET-KEY-"));

    // Records in use cannot be removed.
    let used = call(
        &app,
        "DELETE",
        &format!("/api/database-servers/{server}"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(used.body["error"], "in_use");
    let used = call(
        &app,
        "DELETE",
        &format!("/api/agents/{}", agent.id),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(used.body["error"], "in_use");

    // The record stays until the agent confirms the file is gone.
    call(
        &app,
        "DELETE",
        &format!("/api/snapshots/{snapshot_id}"),
        Some(&cookie),
        None,
    )
    .await;
    let claimed = as_agent(&app, &agent, "/api/agent/jobs/claim", json!({})).await;
    assert_eq!(claimed.body["job"]["task"]["kind"], "delete_snapshot");
    let done = json!({ "id": claimed.body["job"]["id"], "lease": claimed.body["job"]["lease"], "bytes": 0, "logs": [], "error": null, "sha256": null });
    as_agent(&app, &agent, "/api/agent/jobs/finish", done).await;
    let snapshots = call(&app, "GET", "/api/snapshots", Some(&cookie), None).await;
    assert_eq!(snapshots.body["items"].as_array().unwrap().len(), 0);
}

#[sqlx::test]
async fn viewers_read_only_and_key_export_needs_the_password(db: PgPool) {
    let app = router(db.clone());
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let (server, destination, backup) = add_resources(&app, &cookie, &agent).await;
    let other = enroll(&app, &cookie, "a2").await;

    let viewer =
        json!({ "name": "V", "email": "v@example.com", "password": PASSWORD, "role": "viewer" });
    call(&app, "POST", "/api/users", Some(&cookie), Some(viewer)).await;
    let viewer = login(&app, "v@example.com", PASSWORD).await.cookie.unwrap();
    for path in [
        "/api/database-servers",
        "/api/destinations",
        "/api/backups",
        "/api/snapshots",
        "/api/jobs",
    ] {
        assert_eq!(
            call(&app, "GET", path, Some(&viewer), None).await.status,
            StatusCode::OK,
            "{path}"
        );
    }
    for (method, path) in [
        ("POST", format!("/api/backups/{backup}/run")),
        ("POST", format!("/api/database-servers/{server}/test")),
        ("DELETE", format!("/api/destinations/{destination}")),
        ("DELETE", format!("/api/backups/{backup}")),
    ] {
        assert_eq!(
            call(&app, method, &path, Some(&viewer), None).await.status,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    let export = json!({ "password": PASSWORD });
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/backup-keys/export",
            Some(&viewer),
            Some(export.clone())
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );

    let wrong = json!({ "password": "not-the-password" });
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/backup-keys/export",
            Some(&cookie),
            Some(wrong)
        )
        .await
        .body["error"],
        "wrong_password"
    );
    let keys = call(
        &app,
        "POST",
        "/api/backup-keys/export",
        Some(&cookie),
        Some(export),
    )
    .await;
    assert!(
        keys.body[0]["identity"]
            .as_str()
            .unwrap()
            .starts_with("AGE-SECRET-KEY-")
    );
    let stored: Vec<u8> = sqlx::query_scalar("SELECT secret FROM backup_keys")
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(!stored.windows(14).any(|w| w == b"AGE-SECRET-KEY"));

    // Another agent gets none of this one's work.
    call(
        &app,
        "POST",
        &format!("/api/backups/{backup}/run"),
        Some(&cookie),
        None,
    )
    .await;
    assert!(
        as_agent(&app, &other, "/api/agent/jobs/claim", json!({}))
            .await
            .body["job"]
            .is_null()
    );
}

#[sqlx::test]
async fn silent_agents_lose_their_jobs_and_pending_jobs_cancel(db: PgPool) {
    let app = router(db.clone());
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let (server, _, backup) = add_resources(&app, &cookie, &agent).await;

    let test = call(
        &app,
        "POST",
        &format!("/api/database-servers/{server}/test"),
        Some(&cookie),
        None,
    )
    .await;
    let id = test.body["job_id"].as_str().unwrap().to_owned();
    call(
        &app,
        "POST",
        &format!("/api/jobs/{id}/cancel"),
        Some(&cookie),
        None,
    )
    .await;
    assert!(
        as_agent(&app, &agent, "/api/agent/jobs/claim", json!({}))
            .await
            .body["job"]
            .is_null()
    );

    let run = call(
        &app,
        "POST",
        &format!("/api/backups/{backup}/run"),
        Some(&cookie),
        None,
    )
    .await;
    let id = run.body["job_id"].as_str().unwrap().to_owned();
    as_agent(&app, &agent, "/api/agent/jobs/claim", json!({})).await;
    sqlx::query(
        "UPDATE jobs SET lease_expires_at = now() - interval '1 second' WHERE status = 'running'",
    )
    .execute(&db)
    .await
    .unwrap();
    let detail = call(&app, "GET", &format!("/api/jobs/{id}"), Some(&cookie), None).await;
    assert_eq!(detail.body["status"], "failed");
}

fn state_for(db: PgPool, e2ee_required: bool, key: Keypair) -> AppState {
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
async fn chunk(body: &mut Body) -> Option<Vec<u8>> {
    let frame = tokio::time::timeout(std::time::Duration::from_secs(5), body.frame())
        .await
        .expect("a chunk within 5 s")?;
    Some(frame.unwrap().into_data().unwrap().to_vec())
}

#[sqlx::test]
async fn events_announce_changes_to_signed_in_pages(db: PgPool) {
    let state = state_for(db.clone(), false, Keypair::generate());
    state.watch_changes().await.unwrap();
    let app = licensed(db.clone(), app(state.clone()));
    assert_eq!(
        call(&app, "GET", "/api/events", None, None).await.status,
        StatusCode::UNAUTHORIZED
    );

    let cookie = admin(&app).await;
    let viewer =
        json!({ "name": "V", "email": "v@example.com", "password": PASSWORD, "role": "viewer" });
    let created = call(&app, "POST", "/api/users", Some(&cookie), Some(viewer)).await;
    assert!(created.status.is_success());
    let viewer = login(&app, "v@example.com", PASSWORD).await.cookie.unwrap();

    let open = |cookie: String| {
        let app = app.clone();
        async move {
            let request = Request::get("/api/events")
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let mut body = response.into_body();
            assert_eq!(chunk(&mut body).await.unwrap(), b"*\n");
            body
        }
    };
    // Changes from before the streams may still be in flight.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let mut as_admin = open(cookie.clone()).await;
    let mut as_viewer = open(viewer).await;

    // An update that matches nothing is not a change.
    sqlx::query("UPDATE jobs SET bytes = 1")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET name = 'Renamed' WHERE email = 'v@example.com'")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(chunk(&mut as_admin).await.unwrap(), b"users\n");
    sqlx::query("INSERT INTO agents (name, token_hash, version, tenant_id) VALUES ('a', '\\x00', '1', (SELECT id FROM tenants LIMIT 1))")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(chunk(&mut as_admin).await.unwrap(), b"agents\n");
    // The viewer never hears about the users table.
    assert_eq!(chunk(&mut as_viewer).await.unwrap(), b"agents\n");

    state.close_streams();
    assert!(chunk(&mut as_admin).await.is_none());
}

#[sqlx::test]
async fn events_are_encrypted_chunk_by_chunk(db: PgPool) {
    let key = Keypair::generate();
    let plain = licensed(db.clone(), app(state_for(db.clone(), false, key.clone())));
    let cookie = admin(&plain).await;
    let state = state_for(db.clone(), true, key.clone());
    let app = licensed(db.clone(), app(state));

    let timestamp = time::OffsetDateTime::now_utc().unix_timestamp();
    let aad = e2ee::request_aad("GET", "/api/events", timestamp);
    let sealed = e2ee::seal_request(&key.public, &aad, "", b"", false).unwrap();
    let header_value = format!(
        "1.{timestamp}.{}.{}",
        e2ee::encode(&sealed.exchange.enc),
        e2ee::encode(&sealed.ciphertext)
    );
    let request = Request::get("/api/events")
        .header(header::COOKIE, cookie)
        .header(e2ee::HEADER, header_value)
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        e2ee::STREAM_CONTENT_TYPE
    );

    let mut body = response.into_body();
    let seed = chunk(&mut body).await.unwrap();
    let mut cipher = e2ee::StreamCipher::new(&sealed.exchange, &seed);
    let first = chunk(&mut body).await.unwrap();
    // Length prefix, two bytes of text and the authentication tag.
    assert_eq!(first.len(), 4 + 2 + 16);
    assert_eq!(cipher.open(&first[4..]).unwrap(), b"*\n");
}

#[sqlx::test]
async fn only_large_replies_to_a_get_that_asks_are_compressed(db: PgPool) {
    let key = Keypair::generate();
    let plain = licensed(db.clone(), app(state_for(db.clone(), false, key.clone())));
    let cookie = admin(&plain).await;
    // Enough audit lines to be worth compressing.
    for _ in 0..4 {
        for n in 0..4 {
            login(
                &plain,
                &format!("nobody{n}@example.com"),
                "wrong-password-1",
            )
            .await;
        }
    }
    let app = licensed(db.clone(), app(state_for(db.clone(), true, key.clone())));
    let read = async |path: &str, gzip: bool| {
        let aad = e2ee::request_aad("GET", path, now());
        let sealed = e2ee::seal_request(&key.public, &aad, "", b"", false).unwrap();
        let value = format!(
            "1.{}.{}.{}",
            now(),
            e2ee::encode(&sealed.exchange.enc),
            e2ee::encode(&sealed.ciphertext)
        );
        let mut request = Request::get(path)
            .header(header::COOKIE, &cookie)
            .header(e2ee::HEADER, value);
        if gzip {
            request = request.header(e2ee::GZIP_HEADER, "1");
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.headers()[e2ee::GZIP_HEADER], "1");
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let (status, body) = e2ee::open_response(&sealed.exchange, &bytes).unwrap();
        assert_eq!(status, 200);
        (bytes.len(), body)
    };
    let (whole, expected) = read("/api/audit", false).await;
    let (small, body) = read("/api/audit", true).await;
    assert!(expected.len() >= e2ee::GZIP_MIN);
    assert!(small < whole / 2, "{small} of {whole}");
    assert_eq!(body, expected);
}

// ---------------------------------------------------------------- schedules, retention, alerts

/// Claims the next job of `agent` and reports it done.
async fn finish_next(app: &Router, agent: &Agent, extra: Value) -> Value {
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

async fn count(db: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db).await.unwrap()
}

#[sqlx::test]
async fn schedules_run_when_due(db: PgPool) {
    let state = state_for(db.clone(), false, Keypair::generate());
    let app = licensed(db.clone(), app(state.clone()));
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let (server, destination, backup) = add_resources(&app, &cookie, &agent).await;
    let path = format!("/api/backups/{backup}");
    let entry = |plan: Value| backup_body(&server, &destination, plan);

    for bad in [
        json!({ "schedule": "every day" }),
        json!({ "schedule": "0 1 * * *", "timezone": "Nowhere" }),
        json!({ "retention_unit": "days", "retention_value": 0 }),
        json!({ "retention_unit": "gfs" }),
        json!({ "retention_unit": "forever" }),
    ] {
        let reply = call(&app, "PUT", &path, Some(&cookie), Some(entry(bad.clone()))).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
    let plan = json!({ "schedule": "0 1 * * *", "timezone": "Asia/Jakarta", "retention_unit": "days", "retention_value": 7 });
    let reply = call(&app, "PUT", &path, Some(&cookie), Some(entry(plan))).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    let list = call(&app, "GET", "/api/backups", Some(&cookie), None).await;
    assert!(list.body[0]["next_run_at"].is_string());

    state.schedule_once().await;
    assert_eq!(
        count(&db, "SELECT count(*) FROM jobs").await,
        0,
        "not due yet"
    );

    sqlx::query("UPDATE backup_configs SET next_run_at = now() - interval '3 days'")
        .execute(&db)
        .await
        .unwrap();
    state.schedule_once().await;
    state.schedule_once().await;
    // Missed runs are made up once, and the next one is in the future.
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM jobs WHERE created_by = 'schedule'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM backup_configs WHERE next_run_at > now()"
        )
        .await,
        1
    );

    finish_next(&app, &agent, json!({ "manifest": "tag" })).await;
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM snapshots WHERE manifest = 'tag'
                    AND expires_at BETWEEN now() + interval '6 days' AND now() + interval '8 days'"
        )
        .await,
        1
    );
}

/// Snapshots of one backup entry, `age` days old each.
async fn old_snapshots(db: &PgPool, ages: &[i32]) {
    for age in ages {
        sqlx::query(
            "INSERT INTO snapshots (job_id, backup_config_id, server_name, database_name, destination_id,
                 object_key, size, sha256, compression, key_id, created_at, expires_at, tenant_id)
             SELECT gen_random_uuid(), c.id, 'Prod PG', 'shop', c.destination_id, 'k' || $1, 1, 'x', 'none',
                 (SELECT max(id) FROM backup_keys), now() - make_interval(days => $1),
                 CASE c.retention_unit WHEN 'days' THEN now() - make_interval(days => $1 - c.retention_value) END,
                 c.tenant_id
             FROM backup_configs c",
        )
        .bind(age)
        .execute(db)
        .await
        .unwrap();
    }
}

async fn queued_deletes(db: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT object_key FROM jobs WHERE kind = 'delete_snapshot' ORDER BY object_key",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

#[sqlx::test]
async fn retention_deletes_the_old_but_never_the_last(db: PgPool) {
    let state = state_for(db.clone(), false, Keypair::generate());
    let app = licensed(db.clone(), app(state.clone()));
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let (server, destination, backup) = add_resources(&app, &cookie, &agent).await;
    sqlx::query("INSERT INTO backup_keys (recipient, secret, tenant_id) VALUES ('age1', '\\x00', (SELECT id FROM tenants LIMIT 1))")
        .execute(&db)
        .await
        .unwrap();
    let path = format!("/api/backups/{backup}");
    let plan = json!({ "retention_unit": "days", "retention_value": 7 });
    let body = backup_body(&server, &destination, plan);
    call(&app, "PUT", &path, Some(&cookie), Some(body)).await;

    // All expired: the newest one stays anyway.
    old_snapshots(&db, &[30, 20, 10]).await;
    state.schedule_once().await;
    state.schedule_once().await;
    assert_eq!(queued_deletes(&db).await, ["k20", "k30"]);
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM audit_logs WHERE action = 'delete' AND ip = 'system'"
        )
        .await,
        2
    );
}

#[sqlx::test]
async fn gfs_keeps_the_newest_of_each_period(db: PgPool) {
    let state = state_for(db.clone(), false, Keypair::generate());
    let app = licensed(db.clone(), app(state.clone()));
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    add_resources(&app, &cookie, &agent).await;
    sqlx::query("INSERT INTO backup_keys (recipient, secret, tenant_id) VALUES ('age1', '\\x00', (SELECT id FROM tenants LIMIT 1))")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE backup_configs SET retention_unit = 'gfs', keep_daily = 2, keep_weekly = 0,
                 keep_monthly = 0, retention_since = now() - interval '1 year'",
    )
    .execute(&db)
    .await
    .unwrap();
    old_snapshots(&db, &[0, 1, 2, 3]).await;
    state.schedule_once().await;
    assert_eq!(queued_deletes(&db).await, ["k2", "k3"]);

    // Older than the last change of the retention: left alone.
    sqlx::query("DELETE FROM jobs").execute(&db).await.unwrap();
    sqlx::query("UPDATE backup_configs SET retention_since = now()")
        .execute(&db)
        .await
        .unwrap();
    state.schedule_once().await;
    assert!(queued_deletes(&db).await.is_empty());
}

/// Stands in for Telegram and Mattermost; records what arrives.
async fn fake_chat() -> (
    String,
    std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
) {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    let server = Router::new().fallback(
        move |uri: axum::http::Uri, axum::Json(body): axum::Json<Value>| {
            let log = log.clone();
            async move {
                let text = body["text"].as_str().unwrap_or_default().to_owned();
                log.lock().unwrap().push((uri.path().to_owned(), text));
                StatusCode::OK
            }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    (url, seen)
}

#[sqlx::test]
async fn failures_and_silent_agents_raise_alerts(db: PgPool) {
    let (chat, seen) = fake_chat().await;
    let config = Config {
        cookie_secure: true,
        trust_proxy: None,
        turnstile: None,
        e2ee_required: false,
        extra_recipient: None,
        telegram_api: chat.clone(),
        private_webhooks: true,
        smtp: None,
        public_url: None,
    };
    let master = MasterKey::parse("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    let state = AppState::new(db.clone(), config, Keypair::generate(), master)
        .with_license_key(&license_keys().1);
    let app = licensed(db.clone(), app(state.clone()));
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let (_, _, backup) = add_resources(&app, &cookie, &agent).await;
    let channels = "/api/notification-channels";

    let telegram = json!({ "name": "dba", "events": ["backup_failed"], "lang": "id",
        "secret": { "kind": "telegram", "bot_token": "123:very-secret-token", "chat_id": "-100" } });
    let hook = format!("{chat}/hooks/very-secret-hook");
    let mattermost = json!({ "name": "ops", "events": ["agent_offline"],
        "secret": { "kind": "mattermost", "webhook_url": hook } });
    for body in [telegram, mattermost] {
        let reply = call(&app, "POST", channels, Some(&cookie), Some(body)).await;
        assert_eq!(reply.status, StatusCode::CREATED);
    }
    for bad in [
        json!({ "name": "x", "events": [], "secret": { "kind": "mattermost", "webhook_url": hook } }),
        json!({ "name": "x", "events": ["agent_offline"], "secret": { "kind": "mattermost", "webhook_url": "file:///etc/passwd" } }),
        json!({ "name": "x", "events": ["agent_offline"], "secret": { "kind": "telegram", "bot_token": "1:../..", "chat_id": "1" } }),
    ] {
        let reply = call(&app, "POST", channels, Some(&cookie), Some(bad)).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    // Secrets are neither listed nor stored readable.
    let list = call(&app, "GET", channels, Some(&cookie), None).await;
    assert!(!list.body.to_string().contains("very-secret"));
    assert_eq!(
        count(&db, "SELECT count(*) FROM notification_channels WHERE encode(secret, 'escape') LIKE '%very-secret%'").await,
        0
    );
    let viewer =
        json!({ "name": "V", "email": "v@example.com", "password": PASSWORD, "role": "operator" });
    call(&app, "POST", "/api/users", Some(&cookie), Some(viewer)).await;
    let operator = login(&app, "v@example.com", PASSWORD).await.cookie.unwrap();
    let reply = call(&app, "GET", channels, Some(&operator), None).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);

    let run = format!("/api/backups/{backup}/run");
    call(&app, "POST", &run, Some(&cookie), None).await;
    finish_next(
        &app,
        &agent,
        json!({ "error": "disk full", "sha256": null }),
    )
    .await;
    state.schedule_once().await;
    sqlx::query("UPDATE agents SET last_seen_at = now() - interval '1 hour'")
        .execute(&db)
        .await
        .unwrap();
    state.schedule_once().await;
    state.schedule_once().await;

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "one alert per event: {seen:?}");
    assert_eq!(seen[0].0, "/bot123:very-secret-token/sendMessage");
    assert!(seen[0].1.contains("Backup gagal") && seen[0].1.contains("disk full"));
    assert_eq!(seen[1].0, "/hooks/very-secret-hook");
    assert!(seen[1].1.contains("Agent offline: a1"));

    // An unreachable service is reported without leaking the address.
    sqlx::query("UPDATE notification_channels SET name = name")
        .execute(&db)
        .await
        .unwrap();
    let id = list.body[0]["id"].as_str().unwrap();
    let reply = call(
        &app,
        "POST",
        &format!("{channels}/{id}/test"),
        Some(&cookie),
        None,
    )
    .await;
    assert!(reply.body["error"].is_null());
    let log = call(&app, "GET", "/api/audit?action=update", Some(&cookie), None).await;
    assert!(
        log.body["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["target"]
                .as_str()
                .is_some_and(|t| t.ends_with("test message"))
                && e["ok"] == true),
        "the test message is in the audit log"
    );
}

/// A chat service that fails its first request with a 500 and accepts the rest.
async fn flaky_chat() -> String {
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server = Router::new().fallback(move || {
        let calls = calls.clone();
        async move {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                StatusCode::INTERNAL_SERVER_ERROR
            } else {
                StatusCode::OK
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    url
}

async fn add_telegram(app: &Router, cookie: &str) -> String {
    let body = json!({ "name": "dba", "events": ["backup_failed"],
        "secret": { "kind": "telegram", "bot_token": "123:very-secret-token", "chat_id": "-100" } });
    let channels = "/api/notification-channels";
    call(app, "POST", channels, Some(cookie), Some(body)).await;
    let list = call(app, "GET", channels, Some(cookie), None).await;
    list.body[0]["id"].as_str().unwrap().to_owned()
}

#[sqlx::test]
async fn a_failed_alert_test_is_shown_audited_and_cleared_by_the_next_success(db: PgPool) {
    let chat = flaky_chat().await;
    let config = Config {
        cookie_secure: true,
        trust_proxy: None,
        turnstile: None,
        e2ee_required: false,
        extra_recipient: None,
        telegram_api: chat,
        private_webhooks: true,
        smtp: None,
        public_url: None,
    };
    let master = MasterKey::parse("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    let app = licensed(
        db.clone(),
        app(
            AppState::new(db.clone(), config, Keypair::generate(), master)
                .with_license_key(&license_keys().1),
        ),
    );
    let cookie = admin(&app).await;
    let id = add_telegram(&app, &cookie).await;
    let test = format!("/api/notification-channels/{id}/test");

    let failed = call(&app, "POST", &test, Some(&cookie), None).await;
    assert_eq!(failed.body["error"], "HTTP 500");
    let list = call(
        &app,
        "GET",
        "/api/notification-channels",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(list.body[0]["last_error"], "HTTP 500");
    assert!(list.body[0]["last_sent_at"].is_null());
    let log = call(&app, "GET", "/api/audit?action=update", Some(&cookie), None).await;
    assert!(
        log.body["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["ok"] == false
                && e["target"]
                    .as_str()
                    .is_some_and(|t| t.ends_with("test message"))),
        "the failed test is in the audit log"
    );

    let sent = call(&app, "POST", &test, Some(&cookie), None).await;
    assert!(sent.body["error"].is_null());
    let list = call(
        &app,
        "GET",
        "/api/notification-channels",
        Some(&cookie),
        None,
    )
    .await;
    assert!(
        list.body[0]["last_error"].is_null(),
        "a success clears the error"
    );
    assert!(!list.body[0]["last_sent_at"].is_null());
}

#[sqlx::test]
async fn an_unreachable_chat_service_is_reported_without_its_address_or_token(db: PgPool) {
    // `router` points Telegram at a closed port.
    let app = router(db);
    let cookie = admin(&app).await;
    let id = add_telegram(&app, &cookie).await;
    let reply = call(
        &app,
        "POST",
        &format!("/api/notification-channels/{id}/test"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(reply.body["error"], "could not connect");
    let text = reply.body.to_string();
    assert!(!text.contains("127.0.0.1") && !text.contains("very-secret-token"));
    let list = call(
        &app,
        "GET",
        "/api/notification-channels",
        Some(&cookie),
        None,
    )
    .await;
    assert!(!list.body.to_string().contains("very-secret-token"));
}

#[sqlx::test]
async fn download_links_are_handed_out_once(db: PgPool) {
    let app = router(db.clone());
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let (_, _, backup) = add_resources(&app, &cookie, &agent).await;
    call(
        &app,
        "POST",
        &format!("/api/backups/{backup}/run"),
        Some(&cookie),
        None,
    )
    .await;
    finish_next(&app, &agent, json!({})).await;
    let snapshots = call(&app, "GET", "/api/snapshots", Some(&cookie), None).await;
    let snapshot = snapshots.body["items"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let queued = call(
        &app,
        "POST",
        &format!("/api/snapshots/{snapshot}/download"),
        Some(&cookie),
        None,
    )
    .await;
    let job = queued.body["job_id"].as_str().unwrap().to_owned();
    let link = format!("/api/downloads/{job}");
    let early = call(&app, "GET", &link, Some(&cookie), None).await;
    assert_eq!(early.status, StatusCode::NOT_FOUND);

    let url = "https://s3.example/file?X-Amz-Signature=very-secret";
    let claimed = finish_next(&app, &agent, json!({ "result": url, "sha256": null })).await;
    assert_eq!(claimed["task"]["kind"], "presign_snapshot");
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM jobs WHERE encode(result, 'escape') LIKE '%very-secret%'"
        )
        .await,
        0
    );
    let first = call(&app, "GET", &link, Some(&cookie), None).await;
    assert_eq!(first.body["url"], url);
    let second = call(&app, "GET", &link, Some(&cookie), None).await;
    assert_eq!(second.status, StatusCode::NOT_FOUND);

    let dashboard = call(
        &app,
        "GET",
        "/api/dashboard?timezone=Asia/Jakarta",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(dashboard.body["completed_24h"], 1);
    assert_eq!(dashboard.body["activity"].as_array().unwrap().len(), 14);
    assert_eq!(dashboard.body["volumes"][0]["bytes"], 10);
    let bad = call(
        &app,
        "GET",
        "/api/dashboard?timezone=x",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
    let preview = call(
        &app,
        "GET",
        "/api/schedule/preview?schedule=0+1+*+*+*&timezone=UTC",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(preview.body["runs"].as_array().unwrap().len(), 3);
}

// ---------------------------------------------------------------- editing

/// The body of a backup entry, with `plan` fields added.
fn backup_body(server: &str, destination: &str, plan: Value) -> Value {
    let mut body = json!({ "name": "nightly", "server_id": server, "database_name": "shop",
        "destination_id": destination, "compression": "zstd", "level": 3 });
    for (key, value) in plan.as_object().unwrap() {
        body[key] = value.clone();
    }
    body
}

async fn put(app: &Router, cookie: &str, path: &str, body: Value) -> StatusCode {
    call(app, "PUT", path, Some(cookie), Some(body))
        .await
        .status
}

#[sqlx::test]
async fn everything_configured_can_be_edited_by_the_right_role(db: PgPool) {
    let app = router(db.clone());
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    enroll(&app, &cookie, "taken").await;
    let (server, destination, backup) = add_resources(&app, &cookie, &agent).await;
    let viewer =
        json!({ "name": "V", "email": "v@example.com", "password": PASSWORD, "role": "viewer" });
    let created = call(&app, "POST", "/api/users", Some(&cookie), Some(viewer)).await;
    let viewer_id = created.body["id"].as_str().unwrap().to_owned();
    let viewer = login(&app, "v@example.com", PASSWORD).await.cookie.unwrap();
    let channel = json!({ "name": "ops", "events": ["agent_offline"],
        "secret": { "kind": "mattermost", "webhook_url": "https://chat.example.com/hooks/first" } });
    call(
        &app,
        "POST",
        "/api/notification-channels",
        Some(&cookie),
        Some(channel),
    )
    .await;
    let channels = call(
        &app,
        "GET",
        "/api/notification-channels",
        Some(&cookie),
        None,
    )
    .await;
    let channel = channels.body[0]["id"].as_str().unwrap().to_owned();

    let server_path = format!("/api/database-servers/{server}");
    let destination_path = format!("/api/destinations/{destination}");
    let backup_path = format!("/api/backups/{backup}");
    let channel_path = format!("/api/notification-channels/{channel}");
    let agent_path = format!("/api/agents/{}", agent.id);
    let user_path = format!("/api/users/{viewer_id}");
    let user = json!({ "name": "Op", "email": "OP@example.com", "role": "operator" });
    for (path, body) in [
        (&server_path, json!({ "name": "x" })),
        (&destination_path, json!({ "name": "x" })),
        (&backup_path, backup_body(&server, &destination, json!({}))),
        (
            &channel_path,
            json!({ "name": "x", "events": ["agent_offline"] }),
        ),
        (&agent_path, json!({ "name": "x" })),
        (&user_path, user.clone()),
    ] {
        assert_eq!(
            put(&app, &viewer, path, body).await,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }

    // A rename keeps the sealed secret; a new connection replaces it as a whole.
    let sealed_before: Vec<u8> = sqlx::query_scalar("SELECT secret FROM database_servers")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(
        put(&app, &cookie, &server_path, json!({ "name": "Renamed" })).await,
        StatusCode::NO_CONTENT
    );
    let sealed: Vec<u8> = sqlx::query_scalar("SELECT secret FROM database_servers")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(sealed, sealed_before);
    let secret = sealed_for(&agent, &server, "database", r#"{"password":"new"}"#);
    let connection = json!({ "host": "db2", "port": 6000, "username": "u2", "ssl_mode": "require", "secret": secret });
    assert_eq!(
        put(
            &app,
            &cookie,
            &server_path,
            json!({ "name": "Renamed", "connection": connection })
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let list = call(&app, "GET", "/api/database-servers", Some(&cookie), None).await;
    assert_eq!(
        (&list.body[0]["host"], &list.body[0]["ssl_mode"]),
        (&json!("db2"), &json!("require"))
    );
    // Host without a new secret is not accepted: the two would disagree.
    let partial = json!({ "name": "Renamed", "connection": { "host": "evil" } });
    assert_eq!(
        put(&app, &cookie, &server_path, partial).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let storage = |bucket: &str| {
        json!({ "name": "minio", "connection": { "endpoint": "http://s3-new", "bucket": bucket, "prefix": "",
        "public_endpoint": "http://localhost:9000", "virtual_host": false,
        "secret": sealed_for(&agent, &destination, "destination", "{}") } })
    };
    assert_eq!(
        put(&app, &cookie, &destination_path, storage("other")).await,
        StatusCode::NO_CONTENT
    );
    // With backups stored there, the place stays; the address may still change.
    call(
        &app,
        "POST",
        &format!("/api/backups/{backup}/run"),
        Some(&cookie),
        None,
    )
    .await;
    finish_next(&app, &agent, json!({})).await;
    assert_eq!(
        put(&app, &cookie, &destination_path, storage("moved")).await,
        StatusCode::CONFLICT
    );
    assert_eq!(
        put(&app, &cookie, &destination_path, storage("other")).await,
        StatusCode::NO_CONTENT
    );
    let list = call(&app, "GET", "/api/destinations", Some(&cookie), None).await;
    assert_eq!(list.body[0]["public_endpoint"], "http://localhost:9000");

    let mut changed = backup_body(&server, &destination, json!({ "schedule": "0 2 * * *" }));
    changed["name"] = json!("weekly");
    changed["database_name"] = json!("orders");
    assert_eq!(
        put(&app, &cookie, &backup_path, changed.clone()).await,
        StatusCode::NO_CONTENT
    );
    let list = call(&app, "GET", "/api/backups", Some(&cookie), None).await;
    assert_eq!(
        (&list.body[0]["name"], &list.body[0]["database_name"]),
        (&json!("weekly"), &json!("orders"))
    );
    changed["database_name"] = json!("bad name");
    assert_eq!(
        put(&app, &cookie, &backup_path, changed).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // The webhook stays unless a new one is given, and is never echoed.
    assert_eq!(
        put(
            &app,
            &cookie,
            &channel_path,
            json!({ "name": "ops2", "events": ["backup_failed"] })
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let list = call(
        &app,
        "GET",
        "/api/notification-channels",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(list.body[0]["target"], "chat.example.com");
    let replaced = json!({ "name": "ops2", "events": ["backup_failed"],
        "secret": { "kind": "telegram", "bot_token": "1:abc", "chat_id": "-5" } });
    assert_eq!(
        put(&app, &cookie, &channel_path, replaced).await,
        StatusCode::NO_CONTENT
    );
    let list = call(
        &app,
        "GET",
        "/api/notification-channels",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(
        (&list.body[0]["kind"], &list.body[0]["target"]),
        (&json!("telegram"), &json!("chat -5"))
    );

    let taken = call(
        &app,
        "PUT",
        &agent_path,
        Some(&cookie),
        Some(json!({ "name": "taken" })),
    )
    .await;
    assert_eq!(taken.body["error"], "agent_name_taken");
    assert_eq!(
        put(&app, &cookie, &agent_path, json!({ "name": "dc-1" })).await,
        StatusCode::NO_CONTENT
    );

    // A new role applies at once; nobody changes their own.
    assert_eq!(
        put(&app, &cookie, &user_path, user).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put(
            &app,
            &viewer,
            &server_path,
            json!({ "name": "By operator" })
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let me = call(&app, "GET", "/api/auth/state", Some(&cookie), None).await;
    let my_path = format!("/api/users/{}", me.body["user"]["id"].as_str().unwrap());
    let demote = json!({ "name": "Admin", "email": "admin@example.com", "role": "viewer" });
    assert_eq!(
        put(&app, &cookie, &my_path, demote).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let clash = json!({ "name": "Op", "email": "admin@example.com", "role": "operator" });
    let reply = call(&app, "PUT", &user_path, Some(&cookie), Some(clash)).await;
    assert_eq!(reply.body["error"], "email_taken");

    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM audit_logs WHERE action = 'update'"
        )
        .await,
        10
    );
}

// ---------------------------------------------------------------- engines

#[sqlx::test]
async fn a_backup_only_restores_into_its_own_engine(db: PgPool) {
    let app = router(db.clone());
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let (pg, destination, _) = add_resources(&app, &cookie, &agent).await;
    let add = |name: &str, engine: &str| {
        let id = uuid::Uuid::new_v4().to_string();
        let body = json!({ "id": id, "name": name, "engine": engine, "agent_id": agent.id, "host": "", "port": 0,
            "username": "", "secret": sealed_for(&agent, &id, "database", "{}") });
        (id, body)
    };
    let (_, bad) = add("x", "oracle");
    let reply = call(
        &app,
        "POST",
        "/api/database-servers",
        Some(&cookie),
        Some(bad),
    )
    .await;
    assert_eq!(reply.body["error"], "engine");
    let (lite, body) = add("files", "sqlite");
    let reply = call(
        &app,
        "POST",
        "/api/database-servers",
        Some(&cookie),
        Some(body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED);

    // A file name may carry an extension; a database name may not.
    let entry = |name: &str, server: &str, database: &str| {
        json!({ "name": name, "server_id": server, "database_name": database, "destination_id": destination,
            "compression": "gzip", "level": 3 })
    };
    let reply = call(
        &app,
        "POST",
        "/api/backups",
        Some(&cookie),
        Some(entry("p", &pg, "app.db")),
    )
    .await;
    assert_eq!(reply.body["error"], "database_name");
    for escaping in ["../app.db", ".env"] {
        let reply = call(
            &app,
            "POST",
            "/api/backups",
            Some(&cookie),
            Some(entry("e", &lite, escaping)),
        )
        .await;
        assert_eq!(reply.body["error"], "database_name", "{escaping}");
    }
    let reply = call(
        &app,
        "POST",
        "/api/backups",
        Some(&cookie),
        Some(entry("l", &lite, "app.db")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED);

    let backups = call(&app, "GET", "/api/backups", Some(&cookie), None).await;
    let id = backups
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "l")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    call(
        &app,
        "POST",
        &format!("/api/backups/{id}/run"),
        Some(&cookie),
        None,
    )
    .await;
    let job = finish_next(&app, &agent, json!({})).await;
    assert!(
        job["task"]["object_key"]
            .as_str()
            .unwrap()
            .ends_with(".sql.gz.age")
    );
    let snapshots = call(&app, "GET", "/api/snapshots", Some(&cookie), None).await;
    let snapshot = &snapshots.body["items"][0];
    assert_eq!(snapshot["engine"], "sqlite");

    let restore = format!(
        "/api/snapshots/{}/restore",
        snapshot["id"].as_str().unwrap()
    );
    let other = json!({ "server_id": pg, "database_name": "shop" });
    let reply = call(&app, "POST", &restore, Some(&cookie), Some(other)).await;
    assert_eq!(reply.body["error"], "different_engine");
    let same = json!({ "server_id": lite, "database_name": "copy.db" });
    let reply = call(&app, "POST", &restore, Some(&cookie), Some(same)).await;
    assert_eq!(reply.status, StatusCode::OK);
    let claimed = as_agent(&app, &agent, "/api/agent/jobs/claim", json!({})).await;
    assert_eq!(claimed.body["job"]["task"]["source"], "app.db");
}

// ---------------------------------------------------------------- SSH tunnels and storage kinds

/// A MySQL server with a full entry keeping 7 days; returns (server, destination, full).
async fn chain_setup(app: &Router, cookie: &str, agent: &Agent) -> (String, String, String) {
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

async fn entry_id(app: &Router, cookie: &str, name: &str) -> String {
    let list = call(app, "GET", "/api/backups", Some(cookie), None).await;
    let entries = list.body.as_array().unwrap();
    let entry = entries.iter().find(|b| b["name"] == name).unwrap();
    entry["id"].as_str().unwrap().into()
}

/// Runs an entry and lets the agent finish it; returns the task it was given.
async fn run_and_finish(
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

#[sqlx::test]
async fn an_increment_replaced_three_times_in_a_row_raises_one_alert(db: PgPool) {
    let state = state_for(db.clone(), false, Keypair::generate());
    let app = licensed(db.clone(), app(state.clone()));
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let (_, _, full) = chain_setup(&app, &cookie, &agent).await;
    let body = json!({ "name": "inc", "base_id": full, "schedule": "0 * * * *" });
    let reply = call(&app, "POST", "/api/backups", Some(&cookie), Some(body)).await;
    assert_eq!(reply.status, StatusCode::CREATED);
    let inc = entry_id(&app, &cookie, "inc").await;
    let channel = json!({ "name": "dba", "events": ["backup_failed"], "lang": "en",
        "secret": { "kind": "telegram", "bot_token": "123:token", "chat_id": "-100" } });
    let reply = call(
        &app,
        "POST",
        "/api/notification-channels",
        Some(&cookie),
        Some(channel),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED);
    let restarts = || async {
        let list = call(&app, "GET", "/api/backups", Some(&cookie), None).await;
        let rows = list.body.as_array().unwrap().clone();
        let of = |name: &str| rows.iter().find(|b| b["name"] == name).unwrap()["restarts"].as_i64();
        (of("full"), of("inc"))
    };
    let alerts = || {
        count(
            &db,
            "SELECT count(*) FROM notifications WHERE message LIKE '%3 times in a row%'",
        )
    };

    // The chain starts, then breaks again and again: each break runs a full backup.
    run_and_finish(
        &app,
        &cookie,
        &agent,
        &inc,
        json!({ "manifest": "m0", "position_to": "s|bin.1|1" }),
    )
    .await;
    for round in 1..=4 {
        run_and_finish(
            &app,
            &cookie,
            &agent,
            &inc,
            json!({ "error": "log gone", "chain_broken": true }),
        )
        .await;
        finish_next(
            &app,
            &agent,
            json!({ "manifest": format!("f{round}"), "position_to": "s|bin.2|1" }),
        )
        .await;
        assert_eq!(restarts().await, (Some(0), Some(round)));
        assert_eq!(alerts().await, i64::from(round >= 3), "round {round}");
    }
    // A failure is not a replacement, and a kept increment ends the run.
    run_and_finish(&app, &cookie, &agent, &inc, json!({ "error": "disk full" })).await;
    assert_eq!(restarts().await, (Some(0), Some(0)));
    run_and_finish(
        &app,
        &cookie,
        &agent,
        &inc,
        json!({ "error": "log gone", "chain_broken": true }),
    )
    .await;
    finish_next(
        &app,
        &agent,
        json!({ "manifest": "f5", "position_to": "s|bin.3|1" }),
    )
    .await;
    assert_eq!(restarts().await, (Some(0), Some(1)));
    assert_eq!(alerts().await, 1);
}

#[sqlx::test]
async fn increments_continue_a_chain_that_restores_and_expires_as_a_whole(db: PgPool) {
    let state = state_for(db.clone(), false, Keypair::generate());
    let app = licensed(db.clone(), app(state.clone()));
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let (server, destination, full) = chain_setup(&app, &cookie, &agent).await;

    let follow =
        |name: &str, base: &str| json!({ "name": name, "base_id": base, "schedule": "0 * * * *" });
    let create = |body: Value| call(&app, "POST", "/api/backups", Some(&cookie), Some(body));
    // Only MySQL and MariaDB entries that are full can be followed.
    let nightly = entry_id(&app, &cookie, "nightly").await;
    assert_eq!(create(follow("x", &nightly)).await.body["error"], "base");
    assert_eq!(
        create(follow("inc", &full)).await.status,
        StatusCode::CREATED
    );
    let inc = entry_id(&app, &cookie, "inc").await;
    assert_eq!(create(follow("y", &inc)).await.body["error"], "base");
    let list = call(&app, "GET", "/api/backups", Some(&cookie), None).await;
    let entry = list
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "inc")
        .unwrap()
        .clone();
    assert_eq!(
        (
            entry["base"].as_str(),
            entry["database_name"].as_str(),
            entry["retention_value"].as_i64()
        ),
        (Some("full"), Some("shop"), Some(7))
    );
    // Rotation by generations cannot expire chains, and a followed entry cannot go.
    let gfs = json!({ "name": "full", "server_id": server, "database_name": "shop", "destination_id": destination,
        "compression": "zstd", "level": 3, "retention_unit": "gfs", "keep_daily": 3 });
    let path = format!("/api/backups/{full}");
    let reply = call(&app, "PUT", &path, Some(&cookie), Some(gfs)).await;
    assert_eq!(reply.body["error"], "retention_chain");
    let reply = call(&app, "DELETE", &path, Some(&cookie), None).await;
    assert_eq!(reply.body["error"], "in_use");

    // Without a chain the increment takes the full backup, recording where it ends.
    let task = run_and_finish(
        &app,
        &cookie,
        &agent,
        &inc,
        json!({ "manifest": "m0", "position_to": "s|bin.1|100" }),
    )
    .await;
    assert_eq!(
        (task["track"].as_bool(), task["since"].as_str()),
        (Some(true), None)
    );
    let task = run_and_finish(
        &app,
        &cookie,
        &agent,
        &inc,
        json!({ "manifest": "m1", "position_from": "s|bin.1|100", "position_to": "s|bin.1|200" }),
    )
    .await;
    assert_eq!(
        (task["track"].as_bool(), task["since"].as_str()),
        (Some(false), Some("s|bin.1|100"))
    );
    assert!(
        task["object_key"]
            .as_str()
            .unwrap()
            .ends_with(".binlog.zst.age")
    );

    let snapshots = call(&app, "GET", "/api/snapshots", Some(&cookie), None).await;
    let rows = snapshots.body["items"].as_array().unwrap().clone();
    let (increment, first) = (&rows[0], &rows[1]);
    assert_eq!(increment["parent_id"], first["id"]);
    assert!(increment["chain_started_at"].is_string() && first["parent_id"].is_null());
    let id = increment["id"].as_str().unwrap();

    // The parent stays while something continues it.
    let reply = call(
        &app,
        "DELETE",
        &format!("/api/snapshots/{}", first["id"].as_str().unwrap()),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(reply.body["error"], "has_increments");

    let restore = format!("/api/snapshots/{id}/restore");
    let late =
        json!({ "server_id": server, "database_name": "copy", "until": "2999-01-01T00:00:00Z" });
    assert_eq!(
        call(&app, "POST", &restore, Some(&cookie), Some(late))
            .await
            .body["error"],
        "until"
    );
    let body =
        json!({ "server_id": server, "database_name": "copy", "until": increment["created_at"] });
    assert_eq!(
        call(&app, "POST", &restore, Some(&cookie), Some(body))
            .await
            .status,
        StatusCode::OK
    );
    let task = finish_next(&app, &agent, json!({})).await["task"].clone();
    assert_eq!(task["position"], "s|bin.1|100");
    assert_eq!(task["object_key"], first["object_key"]);
    assert_eq!(task["increments"].as_array().unwrap().len(), 1);
    assert_eq!(task["increments"][0]["from"], "s|bin.1|100");
    assert_eq!(task["until"].as_str().unwrap().len(), 19);

    // A log the agent can no longer read starts a new chain by itself.
    run_and_finish(
        &app,
        &cookie,
        &agent,
        &inc,
        json!({ "error": "log gone", "chain_broken": true }),
    )
    .await;
    // Replaced by a full backup, not a failure: no failure alert either.
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM jobs WHERE status = 'restarted' AND error = 'log gone'"
        )
        .await,
        1
    );
    let task = finish_next(
        &app,
        &agent,
        json!({ "manifest": "m2", "position_to": "s|bin.9|4" }),
    )
    .await["task"]
        .clone();
    assert_eq!(task["track"], true);

    // The old chain is expired but one link: nothing goes. Once all are, newest first.
    sqlx::query(
        "UPDATE snapshots SET expires_at = now() - interval '1 day' WHERE manifest IN ('m0', 'm2')",
    )
    .execute(&db)
    .await
    .unwrap();
    state.schedule_once().await;
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM jobs WHERE kind = 'delete_snapshot'"
        )
        .await,
        0
    );
    sqlx::query("UPDATE snapshots SET expires_at = now() - interval '1 day'")
        .execute(&db)
        .await
        .unwrap();
    state.schedule_once().await;
    finish_next(&app, &agent, json!({})).await;
    assert_eq!(
        count(&db, "SELECT count(*) FROM snapshots WHERE manifest = 'm1'").await,
        0
    );
    state.schedule_once().await;
    finish_next(&app, &agent, json!({})).await;
    // The newest chain stays, however old.
    assert_eq!(count(&db, "SELECT count(*) FROM snapshots").await, 1);
}

#[sqlx::test]
async fn only_a_whole_mongodb_instance_has_incrementals(db: PgPool) {
    let app = router(db.clone());
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let (_, destination, _) = add_resources(&app, &cookie, &agent).await;
    let server = uuid::Uuid::new_v4().to_string();
    let body = json!({ "id": server, "name": "mongo", "engine": "mongodb", "agent_id": agent.id, "host": "db",
        "port": 27017, "username": "u", "secret": sealed_for(&agent, &server, "database", "{}") });
    let reply = call(
        &app,
        "POST",
        "/api/database-servers",
        Some(&cookie),
        Some(body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED);
    for (name, database) in [("one", "shop"), ("whole", "_all")] {
        let body = json!({ "name": name, "server_id": server, "database_name": database,
            "destination_id": destination, "compression": "zstd", "level": 3 });
        let reply = call(&app, "POST", "/api/backups", Some(&cookie), Some(body)).await;
        assert_eq!(reply.status, StatusCode::CREATED);
    }
    let follow = |name: &str, base: &str| json!({ "name": name, "base_id": base });
    let one = entry_id(&app, &cookie, "one").await;
    let reply = call(
        &app,
        "POST",
        "/api/backups",
        Some(&cookie),
        Some(follow("a", &one)),
    )
    .await;
    assert_eq!(reply.body["error"], "base");
    let whole = entry_id(&app, &cookie, "whole").await;
    let reply = call(
        &app,
        "POST",
        "/api/backups",
        Some(&cookie),
        Some(follow("inc", &whole)),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED);

    let inc = entry_id(&app, &cookie, "inc").await;
    let task = run_and_finish(
        &app,
        &cookie,
        &agent,
        &inc,
        json!({ "manifest": "m", "position_to": "100:1" }),
    )
    .await;
    assert_eq!(task["track"], true);
    let task = run_and_finish(
        &app,
        &cookie,
        &agent,
        &inc,
        json!({ "manifest": "n", "position_from": "100:1", "position_to": "200:1" }),
    )
    .await;
    assert!(
        task["object_key"]
            .as_str()
            .unwrap()
            .ends_with(".oplog.zst.age")
    );

    let snapshots = call(&app, "GET", "/api/snapshots", Some(&cookie), None).await;
    let id = snapshots.body["items"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let restore = format!("/api/snapshots/{id}/restore");
    let renamed = json!({ "server_id": server, "database_name": "copy" });
    let reply = call(&app, "POST", &restore, Some(&cookie), Some(renamed)).await;
    assert_eq!(reply.body["error"], "instance");
    let whole = json!({ "server_id": server, "database_name": "_all" });
    let reply = call(&app, "POST", &restore, Some(&cookie), Some(whole)).await;
    assert_eq!(reply.status, StatusCode::OK);
}

#[sqlx::test]
async fn a_whole_postgresql_cluster_is_followed_and_restored_to_a_folder(db: PgPool) {
    let app = router(db.clone());
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    // `nightly` is a single database of this server: nothing can follow it.
    let (server, destination, one) = add_resources(&app, &cookie, &agent).await;
    let follow = |name: &str, base: &str| json!({ "name": name, "base_id": base });
    let reply = call(
        &app,
        "POST",
        "/api/backups",
        Some(&cookie),
        Some(follow("a", &one)),
    )
    .await;
    assert_eq!(reply.body["error"], "base");
    let body = json!({ "name": "cluster", "server_id": server, "database_name": "_all",
        "destination_id": destination, "compression": "zstd", "level": 3 });
    let reply = call(&app, "POST", "/api/backups", Some(&cookie), Some(body)).await;
    assert_eq!(reply.status, StatusCode::CREATED);
    let whole = entry_id(&app, &cookie, "cluster").await;
    let reply = call(
        &app,
        "POST",
        "/api/backups",
        Some(&cookie),
        Some(follow("inc", &whole)),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED);

    let inc = entry_id(&app, &cookie, "inc").await;
    let task = run_and_finish(
        &app,
        &cookie,
        &agent,
        &inc,
        json!({ "manifest": "m", "position_to": "k1" }),
    )
    .await;
    assert!(
        task["object_key"]
            .as_str()
            .unwrap()
            .ends_with(".tar.zst.age")
    );
    let task = run_and_finish(
        &app,
        &cookie,
        &agent,
        &inc,
        json!({ "manifest": "n", "position_from": "k1", "position_to": "k2" }),
    )
    .await;
    assert_eq!(task["since"], "k1");

    let snapshots = call(&app, "GET", "/api/snapshots", Some(&cookie), None).await;
    let increment = snapshots.body["items"][0].clone();
    let restore = format!(
        "/api/snapshots/{}/restore",
        increment["id"].as_str().unwrap()
    );
    // A cluster has no log to stop in the middle of.
    let timed = json!({ "server_id": server, "database_name": "restore-1", "until": increment["created_at"] });
    assert_eq!(
        call(&app, "POST", &restore, Some(&cookie), Some(timed))
            .await
            .body["error"],
        "until"
    );
    let escaping = json!({ "server_id": server, "database_name": "../x" });
    assert_eq!(
        call(&app, "POST", &restore, Some(&cookie), Some(escaping))
            .await
            .body["error"],
        "database_name"
    );
    let folder = json!({ "server_id": server, "database_name": "restore-1" });
    assert_eq!(
        call(&app, "POST", &restore, Some(&cookie), Some(folder))
            .await
            .status,
        StatusCode::OK
    );
}

#[sqlx::test]
async fn keys_rotate_only_with_the_right_key_and_the_server_stopped(db: PgPool) {
    let old = MasterKey::parse("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    let new = MasterKey::parse("AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=").unwrap();
    let key = load_transport_key(&db, &old).await.unwrap();
    let channel = uuid::Uuid::new_v4().to_string();
    let sealed = old
        .seal("notification_channels", "secret", &channel, b"token")
        .unwrap();
    sqlx::query("INSERT INTO notification_channels (id, name, kind, target, secret, events, tenant_id) VALUES ($1::uuid, 'c', 'telegram', 't', $2, '{}', (SELECT id FROM tenants LIMIT 1))")
        .bind(&channel)
        .bind(sealed)
        .execute(&db)
        .await
        .unwrap();

    {
        let _running = hold_running_lock(&db).await.unwrap();
        let refused = rotate_master_key(&db, &old, &new).await.unwrap_err();
        assert!(refused.contains("stop the server"), "{refused}");
        sqlx::query("SELECT pg_advisory_unlock_all()")
            .execute(&mut *{ _running })
            .await
            .unwrap();
    }
    assert!(
        rotate_master_key(&db, &new, &old).await.is_err(),
        "wrong old key"
    );
    assert!(
        load_transport_key(&db, &old).await.is_ok(),
        "nothing changed"
    );

    assert_eq!(rotate_master_key(&db, &old, &new).await.unwrap(), 2);
    assert!(load_transport_key(&db, &old).await.is_err());
    assert_eq!(
        load_transport_key(&db, &new).await.unwrap().public,
        key.public
    );
    let stored: Vec<u8> = sqlx::query_scalar("SELECT secret FROM notification_channels")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(
        new.open("notification_channels", "secret", &channel, &stored)
            .unwrap(),
        b"token"
    );

    assert!(rotate_transport_key(&db, &old).await.is_err());
    let fingerprint = rotate_transport_key(&db, &new).await.unwrap();
    let replaced = load_transport_key(&db, &new).await.unwrap();
    assert_ne!(replaced.public, key.public);
    assert_eq!(e2ee::fingerprint(&replaced.public), fingerprint);
    assert_eq!(
        count(&db, "SELECT count(*) FROM audit_logs WHERE ip = 'console'").await,
        2
    );
}

#[sqlx::test]
async fn a_revoked_agent_is_shut_out_until_linked_again_with_its_own_key(db: PgPool) {
    let app = router(db.clone());
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let (_, _, backup) = add_resources(&app, &cookie, &agent).await;
    call(
        &app,
        "POST",
        &format!("/api/backups/{backup}/run"),
        Some(&cookie),
        None,
    )
    .await;

    let path = format!("/api/agents/{}/revoke", agent.id);
    let reply = call(&app, "POST", &path, Some(&cookie), None).await;
    assert_eq!(reply.status, StatusCode::OK);
    let token = reply.body["token"].as_str().unwrap().to_owned();
    let refused = as_agent(&app, &agent, "/api/agent/jobs/claim", json!({})).await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        count(&db, "SELECT count(*) FROM jobs WHERE status = 'failed'").await,
        1
    );

    let link = |key: &[u8]| {
        let body = json!({ "token": token, "version": "2", "public_key": e2ee::encode(key) });
        call(&app, "POST", "/api/agent/enroll", None, Some(body))
    };
    // Someone else's key is refused and does not spend the token.
    assert_eq!(
        link(&Keypair::generate().public).await.body["error"],
        "public_key"
    );
    let linked = link(&agent.keys.public).await;
    assert_eq!(linked.status, StatusCode::OK);
    assert_eq!(linked.body["agent_id"], agent.id.as_str());
    let again = Agent {
        id: agent.id.clone(),
        bearer: format!("Bearer {}", linked.body["secret"].as_str().unwrap()),
        keys: Keypair::generate(),
    };
    let claimed = as_agent(&app, &again, "/api/agent/jobs/claim", json!({})).await;
    assert_eq!(claimed.status, StatusCode::OK);
    assert_eq!(
        link(&agent.keys.public).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[sqlx::test]
async fn each_person_has_their_own_place_in_the_notifications(db: PgPool) {
    let app = router(db.clone());
    let admin = admin(&app).await;
    let body =
        json!({ "name": "V", "email": "v@example.com", "role": "viewer", "password": PASSWORD });
    let reply = call(&app, "POST", "/api/users", Some(&admin), Some(body)).await;
    assert_eq!(reply.status, StatusCode::CREATED);
    let viewer = login(&app, "v@example.com", PASSWORD).await.cookie.unwrap();
    sqlx::query("UPDATE users SET notices_read_at = '2026-01-01T00:00:00Z'")
        .execute(&db)
        .await
        .unwrap();

    let path = "/api/notifications/read";
    let read = |cookie: &str| {
        let (app, cookie) = (&app, cookie.to_owned());
        async move { call(app, "GET", path, Some(&cookie), None).await.body["read_at"].clone() }
    };
    let mark = |cookie: &str, at: &str| {
        let (app, cookie, body) = (&app, cookie.to_owned(), json!({ "read_at": at }));
        async move { call(app, "POST", path, Some(&cookie), Some(body)).await }
    };

    assert_eq!(
        mark(&viewer, "2026-03-01T10:00:00Z").await.status,
        StatusCode::OK
    );
    assert_eq!(read(&viewer).await, "2026-03-01T10:00:00Z");
    assert_eq!(
        read(&admin).await,
        "2026-01-01T00:00:00Z",
        "the other account is untouched"
    );
    // It does not move back, and a far future value stops at the present.
    mark(&viewer, "2026-02-01T00:00:00Z").await;
    assert_eq!(read(&viewer).await, "2026-03-01T10:00:00Z");
    mark(&viewer, "2999-01-01T00:00:00Z").await;
    assert!(!read(&viewer).await.as_str().unwrap().starts_with("2999"));

    let reply = call(&app, "GET", path, None, None).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[sqlx::test]
async fn redis_and_search_engines_name_what_they_back_up(db: PgPool) {
    let app = router(db.clone());
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let (_, destination, _) = add_resources(&app, &cookie, &agent).await;
    for (engine, good, bad) in [
        ("redis", "all", "0"),
        ("elasticsearch", "_all", ".security"),
        ("opensearch", "logs-2026.11", "a/_search"),
    ] {
        let id = uuid::Uuid::new_v4().to_string();
        let body = json!({ "id": id, "name": engine, "engine": engine, "agent_id": agent.id, "host": "db", "port": 1,
            "username": "", "ssl_mode": "require", "secret": sealed_for(&agent, &id, "database", "{}") });
        let reply = call(
            &app,
            "POST",
            "/api/database-servers",
            Some(&cookie),
            Some(body),
        )
        .await;
        assert_eq!(reply.status, StatusCode::CREATED, "{engine}");
        let entry = |database: &str| {
            json!({ "name": format!("{engine}-b"), "server_id": id, "database_name": database,
                "destination_id": destination, "compression": "gzip", "level": 3 })
        };
        let reply = call(
            &app,
            "POST",
            "/api/backups",
            Some(&cookie),
            Some(entry(bad)),
        )
        .await;
        assert_eq!(reply.body["error"], "database_name", "{engine} {bad}");
        let reply = call(
            &app,
            "POST",
            "/api/backups",
            Some(&cookie),
            Some(entry(good)),
        )
        .await;
        assert_eq!(reply.status, StatusCode::CREATED, "{engine} {good}");
    }
}

#[sqlx::test]
async fn tunnels_belong_to_their_agent_and_go_with_the_job(db: PgPool) {
    let app = router(db.clone());
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let other = enroll(&app, &cookie, "a2").await;
    let tunnel = uuid::Uuid::new_v4().to_string();
    let body = json!({ "id": tunnel, "name": "bastion", "agent_id": agent.id, "host": "bastion", "port": 22,
        "username": "backup", "auth": "password",
        "secret": sealed_for(&agent, &tunnel, "ssh", r#"{"password":"very-secret"}"#) });
    let mut bad = body.clone();
    bad["host"] = json!("-oProxyCommand=x");
    let reply = call(&app, "POST", "/api/ssh-configs", Some(&cookie), Some(bad)).await;
    assert_eq!(reply.body["error"], "host");
    let reply = call(&app, "POST", "/api/ssh-configs", Some(&cookie), Some(body)).await;
    assert_eq!(reply.status, StatusCode::CREATED);

    let add = |name: &str, engine: &str, owner: &Agent| {
        let id = uuid::Uuid::new_v4().to_string();
        let body = json!({ "id": id, "name": name, "engine": engine, "agent_id": owner.id, "host": "db", "port": 5432,
            "username": "u", "ssh_config_id": tunnel, "secret": sealed_for(owner, &id, "database", "{}") });
        (id, body)
    };
    for (case, code) in [
        (add("x", "sqlite", &agent), "ssh_sqlite"),
        (add("y", "mysql", &other), "different_agent"),
    ] {
        let reply = call(
            &app,
            "POST",
            "/api/database-servers",
            Some(&cookie),
            Some(case.1),
        )
        .await;
        assert_eq!(reply.body["error"], code);
    }
    let (server, body) = add("through", "postgresql", &agent);
    let reply = call(
        &app,
        "POST",
        "/api/database-servers",
        Some(&cookie),
        Some(body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED);
    let reply = call(
        &app,
        "DELETE",
        &format!("/api/ssh-configs/{tunnel}"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(reply.body["error"], "in_use");

    // The job carries both secrets; neither is readable by the server's listing.
    call(
        &app,
        "POST",
        &format!("/api/database-servers/{server}/test"),
        Some(&cookie),
        None,
    )
    .await;
    let task = finish_next(&app, &agent, json!({ "sha256": null })).await;
    assert_eq!(task["task"]["ssh"]["id"], tunnel);
    call(
        &app,
        "POST",
        &format!("/api/ssh-configs/{tunnel}/test"),
        Some(&cookie),
        None,
    )
    .await;
    let task = finish_next(&app, &agent, json!({ "sha256": null })).await;
    assert_eq!(task["task"]["kind"], "test_ssh");
    let list = call(&app, "GET", "/api/ssh-configs", Some(&cookie), None).await;
    assert_eq!(list.body[0]["used"], 1);
    assert!(!list.body.to_string().contains("secret"));

    // The tunnel is sealed with the password, so taking it away needs the password again.
    let path = format!("/api/database-servers/{server}");
    let bare = json!({ "name": "through" });
    let reply = call(&app, "PUT", &path, Some(&cookie), Some(bare)).await;
    assert_eq!(reply.body["error"], "tunnel_password");
    let connection = json!({ "host": "db", "port": 5432, "username": "u", "ssl_mode": "disable",
        "secret": sealed_for(&agent, &server, "database", "{}") });
    let body = json!({ "name": "through", "connection": connection });
    let reply = call(&app, "PUT", &path, Some(&cookie), Some(body)).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    let list = call(&app, "GET", "/api/database-servers", Some(&cookie), None).await;
    assert!(list.body[0]["ssh_config_id"].is_null());
}

#[sqlx::test]
async fn only_s3_snapshots_can_be_downloaded(db: PgPool) {
    let app = router(db.clone());
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let (server, _, _) = add_resources(&app, &cookie, &agent).await;
    let nas = uuid::Uuid::new_v4().to_string();
    let mut body = json!({ "id": nas, "name": "nas", "kind": "nfs", "agent_id": agent.id, "endpoint": "smb://nas:445",
        "bucket": "share", "prefix": "", "username": "u", "secret": sealed_for(&agent, &nas, "destination", "{}") });
    let reply = call(
        &app,
        "POST",
        "/api/destinations",
        Some(&cookie),
        Some(body.clone()),
    )
    .await;
    assert_eq!(reply.body["error"], "kind");
    body["kind"] = json!("smb");
    let reply = call(&app, "POST", "/api/destinations", Some(&cookie), Some(body)).await;
    assert_eq!(reply.status, StatusCode::CREATED);
    let entry = json!({ "name": "to-nas", "server_id": server, "database_name": "shop", "destination_id": nas,
        "compression": "zstd", "level": 3 });
    call(&app, "POST", "/api/backups", Some(&cookie), Some(entry)).await;
    let list = call(&app, "GET", "/api/backups", Some(&cookie), None).await;
    let id = list
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "to-nas")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    call(
        &app,
        "POST",
        &format!("/api/backups/{id}/run"),
        Some(&cookie),
        None,
    )
    .await;
    finish_next(&app, &agent, json!({})).await;
    let snapshots = call(&app, "GET", "/api/snapshots", Some(&cookie), None).await;
    let snapshot = &snapshots.body["items"][0];
    assert_eq!(snapshot["storage"], "smb");
    let path = format!(
        "/api/snapshots/{}/download",
        snapshot["id"].as_str().unwrap()
    );
    let reply = call(&app, "POST", &path, Some(&cookie), None).await;
    assert_eq!(reply.body["error"], "download_unsupported");
}

/// A second customer on the same installation, signed in as its administrator.
async fn second_tenant(app: &Router, db: &PgPool) -> String {
    dbm_server::create_tenant(db, "acme", "Acme", "boss@acme.test", PASSWORD)
        .await
        .unwrap();
    // These tests are about isolation, not limits: the biggest plan keeps them out of the way.
    dbm_server::set_tenant_plan(db, "acme", "max")
        .await
        .unwrap();
    login(app, "boss@acme.test", PASSWORD).await.cookie.unwrap()
}

#[sqlx::test]
async fn tenants_never_reach_each_others_data(db: PgPool) {
    let app = router(db.clone());
    let a = admin(&app).await;
    let agent_a = enroll(&app, &a, "shared-name").await;
    let (server, destination, backup) = add_resources(&app, &a, &agent_a).await;
    let tunnel = uuid::Uuid::new_v4().to_string();
    let body = json!({ "id": tunnel, "name": "bastion", "agent_id": agent_a.id, "host": "bastion", "port": 22,
        "username": "backup", "auth": "password",
        "secret": sealed_for(&agent_a, &tunnel, "ssh", r#"{"password":"very-secret"}"#) });
    assert_eq!(
        call(&app, "POST", "/api/ssh-configs", Some(&a), Some(body))
            .await
            .status,
        StatusCode::CREATED
    );
    let channel = json!({ "name": "chat", "events": ["backup_failed"],
        "secret": { "kind": "telegram", "bot_token": "1:abc", "chat_id": "1" } });
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/notification-channels",
            Some(&a),
            Some(channel)
        )
        .await
        .status,
        StatusCode::CREATED
    );
    let viewer =
        json!({ "name": "V", "email": "v@example.com", "password": PASSWORD, "role": "viewer" });
    let viewer = call(&app, "POST", "/api/users", Some(&a), Some(viewer)).await;
    let user_a = viewer.body["id"].as_str().unwrap().to_owned();
    let queued = call(
        &app,
        "POST",
        &format!("/api/backups/{backup}/run"),
        Some(&a),
        None,
    )
    .await;
    let job = queued.body["job_id"].as_str().unwrap().to_owned();
    let claimed = finish_next(&app, &agent_a, json!({})).await;
    let recipients_a = claimed["task"]["recipients"].clone();
    let snapshot = call(&app, "GET", "/api/snapshots", Some(&a), None)
        .await
        .body["items"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let channel_id = call(&app, "GET", "/api/notification-channels", Some(&a), None)
        .await
        .body[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // The other customer starts empty: every list shows only its own.
    let b = second_tenant(&app, &db).await;
    for path in [
        "/api/agents",
        "/api/database-servers",
        "/api/destinations",
        "/api/backups",
        "/api/ssh-configs",
        "/api/notification-channels",
    ] {
        let reply = call(&app, "GET", path, Some(&b), None).await;
        assert_eq!(reply.body, json!([]), "{path}");
    }
    for path in ["/api/snapshots", "/api/jobs"] {
        let reply = call(&app, "GET", path, Some(&b), None).await;
        assert_eq!(reply.body["items"], json!([]), "{path}");
    }
    let users = call(&app, "GET", "/api/users", Some(&b), None).await;
    let emails: Vec<&str> = users
        .body
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["email"].as_str().unwrap())
        .collect();
    assert_eq!(emails, ["boss@acme.test"]);
    let audit = call(&app, "GET", "/api/audit", Some(&b), None).await;
    for line in audit.body["items"].as_array().unwrap() {
        let text = line.to_string();
        assert!(
            !text.contains("shared-name") && !text.contains("admin@example.com"),
            "{text}"
        );
    }
    let dashboard = call(&app, "GET", "/api/dashboard?timezone=UTC", Some(&b), None).await;
    assert_eq!(dashboard.body["agents"], json!([]));
    assert_eq!(dashboard.body["volumes"], json!([]));
    assert_eq!(dashboard.body["jobs"], json!([]));
    assert_eq!(dashboard.body["completed_24h"], 0);

    // A record's id is no key to it: every route says "not found" and changes nothing.
    let rename = json!({ "name": "stolen" });
    let edit = json!({ "name": "stolen", "events": ["backup_failed"] });
    let account = json!({ "name": "x", "email": "x@example.com", "role": "admin" });
    let restore = json!({ "server_id": server, "database_name": "shop" });
    let backup_body = backup_body(&server, &destination, json!({}));
    let attempts: Vec<(&str, String, Option<Value>)> = vec![
        ("GET", format!("/api/snapshots/{snapshot}"), None),
        ("DELETE", format!("/api/snapshots/{snapshot}"), None),
        (
            "POST",
            format!("/api/snapshots/{snapshot}/restore"),
            Some(restore),
        ),
        ("POST", format!("/api/snapshots/{snapshot}/download"), None),
        ("GET", format!("/api/downloads/{job}"), None),
        ("GET", format!("/api/jobs/{job}"), None),
        ("POST", format!("/api/jobs/{job}/cancel"), None),
        ("POST", format!("/api/backups/{backup}/run"), None),
        ("PUT", format!("/api/backups/{backup}"), Some(backup_body)),
        ("DELETE", format!("/api/backups/{backup}"), None),
        (
            "PUT",
            format!("/api/database-servers/{server}"),
            Some(rename.clone()),
        ),
        ("DELETE", format!("/api/database-servers/{server}"), None),
        ("POST", format!("/api/database-servers/{server}/test"), None),
        (
            "PUT",
            format!("/api/destinations/{destination}"),
            Some(rename.clone()),
        ),
        ("DELETE", format!("/api/destinations/{destination}"), None),
        (
            "POST",
            format!("/api/destinations/{destination}/test"),
            None,
        ),
        (
            "PUT",
            format!("/api/ssh-configs/{tunnel}"),
            Some(rename.clone()),
        ),
        ("DELETE", format!("/api/ssh-configs/{tunnel}"), None),
        ("POST", format!("/api/ssh-configs/{tunnel}/test"), None),
        ("PUT", format!("/api/agents/{}", agent_a.id), Some(rename)),
        ("POST", format!("/api/agents/{}/revoke", agent_a.id), None),
        ("DELETE", format!("/api/agents/{}", agent_a.id), None),
        (
            "PUT",
            format!("/api/notification-channels/{channel_id}"),
            Some(edit),
        ),
        (
            "POST",
            format!("/api/notification-channels/{channel_id}/test"),
            None,
        ),
        (
            "DELETE",
            format!("/api/notification-channels/{channel_id}"),
            None,
        ),
        ("PUT", format!("/api/users/{user_a}"), Some(account)),
        ("DELETE", format!("/api/users/{user_a}"), None),
    ];
    for (method, path, body) in attempts {
        let reply = call(&app, method, &path, Some(&b), body).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{method} {path}");
    }
    // Nothing of the first customer's changed.
    let a_agents = call(&app, "GET", "/api/agents", Some(&a), None).await;
    assert_eq!(a_agents.body[0]["name"], "shared-name");
    for (path, rows) in [
        ("/api/database-servers", 1),
        ("/api/destinations", 1),
        ("/api/backups", 1),
        ("/api/ssh-configs", 1),
        ("/api/notification-channels", 1),
    ] {
        assert_eq!(
            call(&app, "GET", path, Some(&a), None)
                .await
                .body
                .as_array()
                .unwrap()
                .len(),
            rows,
            "{path}"
        );
    }
    assert_eq!(
        call(&app, "GET", "/api/users", Some(&a), None)
            .await
            .body
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        call(
            &app,
            "GET",
            &format!("/api/snapshots/{snapshot}"),
            Some(&a),
            None
        )
        .await
        .status,
        StatusCode::OK
    );

    // Pointing a new record at the first customer's agent, server, destination or tunnel fails.
    let id = uuid::Uuid::new_v4().to_string();
    let foreign = json!({ "id": id, "name": "mine", "agent_id": agent_a.id, "host": "db", "port": 5432,
        "username": "u", "secret": sealed_for(&agent_a, &id, "database", "{}") });
    let reply = call(
        &app,
        "POST",
        "/api/database-servers",
        Some(&b),
        Some(foreign),
    )
    .await;
    assert_eq!(reply.body["error"], "agent");
    let reply = call(
        &app,
        "POST",
        "/api/backups",
        Some(&b),
        Some(backup_body_for(&server, &destination)),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    let reply = call(
        &app,
        "POST",
        "/api/agents/tokens",
        Some(&b),
        Some(json!({ "name": "shared-name" })),
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "names only collide inside one customer"
    );

    // The same names are free for the second customer, and its work is its own: another
    // agent, another encryption key, and the first customer's agent never sees its jobs.
    let agent_b = enroll(&app, &b, "b-agent").await;
    let (_, _, backup_b) = add_resources(&app, &b, &agent_b).await;
    let queued = call(
        &app,
        "POST",
        &format!("/api/backups/{backup_b}/run"),
        Some(&b),
        None,
    )
    .await;
    assert_eq!(queued.status, StatusCode::OK);
    let nothing = as_agent(&app, &agent_a, "/api/agent/jobs/claim", json!({})).await;
    assert!(nothing.body["job"].is_null());
    let theirs = as_agent(&app, &agent_b, "/api/agent/jobs/claim", json!({})).await;
    assert_eq!(theirs.body["job"]["task"]["kind"], "backup");
    assert_ne!(theirs.body["job"]["task"]["recipients"], recipients_a);
    assert_eq!(
        count(&db, "SELECT count(DISTINCT tenant_id) FROM backup_keys").await,
        2
    );
    // The keys one customer exports are its own.
    let exported = call(
        &app,
        "POST",
        "/api/backup-keys/export",
        Some(&b),
        Some(json!({ "password": PASSWORD })),
    )
    .await;
    assert_eq!(exported.body.as_array().unwrap().len(), 1);
    assert_eq!(count(&db, "SELECT count(*) FROM jobs WHERE tenant_id = (SELECT id FROM tenants WHERE slug = 'acme')").await, 1);
}

/// A backup entry body for the given records.
fn backup_body_for(server: &str, destination: &str) -> Value {
    backup_body(server, destination, json!({}))
}

#[sqlx::test]
async fn a_tenants_events_stay_with_it(db: PgPool) {
    let state = state_for(db.clone(), false, Keypair::generate());
    state.watch_changes().await.unwrap();
    let app = licensed(db.clone(), app(state.clone()));
    let a = admin(&app).await;
    let b = second_tenant(&app, &db).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let open = |cookie: String| {
        let app = app.clone();
        async move {
            let request = Request::get("/api/events")
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            let mut body = response.into_body();
            assert_eq!(chunk(&mut body).await.unwrap(), b"*\n");
            body
        }
    };
    let mut as_a = open(a).await;
    let mut as_b = open(b).await;

    // A change in the first customer's data reaches only the first customer.
    sqlx::query("INSERT INTO agents (name, token_hash, version, tenant_id) VALUES ('a', '\\x00', '1', (SELECT id FROM tenants WHERE slug = 'default'))")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(chunk(&mut as_a).await.unwrap(), b"agents\n");
    sqlx::query("INSERT INTO agents (name, token_hash, version, tenant_id) VALUES ('b', '\\x01', '1', (SELECT id FROM tenants WHERE slug = 'acme'))")
        .execute(&db)
        .await
        .unwrap();
    // The second customer's first message is its own change, not the first one's.
    assert_eq!(chunk(&mut as_b).await.unwrap(), b"agents\n");
    // ...and the first customer heard nothing about it.
    let quiet = tokio::time::timeout(std::time::Duration::from_millis(500), as_a.frame()).await;
    assert!(quiet.is_err(), "another tenant's change leaked");
    state.close_streams();
}

#[sqlx::test]
async fn alerts_go_only_to_the_channels_of_their_tenant(db: PgPool) {
    let app = router(db.clone());
    let a = admin(&app).await;
    let b = second_tenant(&app, &db).await;
    let channel = |name: &str| {
        json!({ "name": name, "events": ["agent_offline"],
            "secret": { "kind": "telegram", "bot_token": "1:abc", "chat_id": "1" } })
    };
    for (cookie, name) in [(&a, "chat-a"), (&b, "chat-b")] {
        let reply = call(
            &app,
            "POST",
            "/api/notification-channels",
            Some(cookie),
            Some(channel(name)),
        )
        .await;
        assert_eq!(reply.status, StatusCode::CREATED);
    }
    sqlx::query(
        "SELECT queue_alert((SELECT id FROM tenants WHERE slug = 'acme'), 'agent_offline', 'x', 'x')",
    )
    .execute(&db)
    .await
    .unwrap();
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT c.name FROM notifications n JOIN notification_channels c ON c.id = n.channel_id",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(names, ["chat-b"]);
}

#[sqlx::test]
async fn the_console_creates_tenants_and_sets_their_plan(db: PgPool) {
    let app = router(db.clone());
    let _ = admin(&app).await;
    dbm_server::create_tenant(&db, "acme", "Acme", "Boss@Acme.test", PASSWORD)
        .await
        .unwrap();
    let plan = |slug: &'static str| {
        let db = db.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT plan FROM tenants WHERE slug = $1")
                .bind(slug)
                .fetch_one(&db)
                .await
                .unwrap()
        }
    };
    assert_eq!(plan("acme").await, "lite");
    assert_eq!(plan("default").await, "max");
    assert_eq!(
        login(&app, "boss@acme.test", PASSWORD).await.status,
        StatusCode::OK
    );

    let again = dbm_server::create_tenant(&db, "acme", "Other", "other@acme.test", PASSWORD).await;
    assert!(again.unwrap_err().contains("exists"));
    let taken = dbm_server::create_tenant(&db, "beta", "Beta", "boss@acme.test", PASSWORD).await;
    assert!(taken.unwrap_err().contains("account"));
    assert_eq!(
        count(&db, "SELECT count(*) FROM tenants WHERE slug = 'beta'").await,
        0
    );
    for (slug, name, email, password) in [
        ("Bad Slug", "x", "x@x.test", PASSWORD),
        ("beta", "", "x@x.test", PASSWORD),
        ("beta", "x", "nobody", PASSWORD),
        ("beta", "x", "x@x.test", "short"),
    ] {
        assert!(
            dbm_server::create_tenant(&db, slug, name, email, password)
                .await
                .is_err()
        );
    }

    dbm_server::set_tenant_plan(&db, "acme", "plus")
        .await
        .unwrap();
    assert_eq!(plan("acme").await, "plus");
    assert!(
        dbm_server::set_tenant_plan(&db, "acme", "gold")
            .await
            .is_err()
    );
    assert!(
        dbm_server::set_tenant_plan(&db, "nobody", "max")
            .await
            .is_err()
    );
    let listed = dbm_server::list_tenants(&db).await.unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed[1].starts_with("acme\tplus\t1 accounts"));
}

fn is_plan_limit(reply: &Reply, code: &str) {
    assert_eq!(reply.status, StatusCode::PAYMENT_REQUIRED, "{code}");
    assert_eq!(reply.body["error"], code);
}

/// A request as the browser sends it when payload encryption is on.
async fn encrypted(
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

#[sqlx::test]
async fn tenants_stay_apart_with_payload_encryption_on(db: PgPool) {
    let key = Keypair::generate();
    let app = build(db.clone(), None, true, key.clone());
    let setup = json!({ "name": "A", "email": "a@example.com", "password": PASSWORD });
    let a = encrypted(&app, &key, "POST", "/api/auth/setup", None, Some(setup))
        .await
        .cookie
        .unwrap();
    dbm_server::create_tenant(&db, "acme", "Acme", "boss@acme.test", PASSWORD)
        .await
        .unwrap();
    dbm_server::set_tenant_plan(&db, "acme", "max")
        .await
        .unwrap();
    let login = json!({ "email": "boss@acme.test", "password": PASSWORD });
    let b = encrypted(&app, &key, "POST", "/api/auth/login", None, Some(login))
        .await
        .cookie
        .unwrap();

    let channel = json!({ "name": "chat", "events": ["backup_failed"],
        "secret": { "kind": "telegram", "bot_token": "1:abc", "chat_id": "1" } });
    let made = encrypted(
        &app,
        &key,
        "POST",
        "/api/notification-channels",
        Some(&a),
        Some(channel),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED);

    let channels = "/api/notification-channels";
    let mine = encrypted(&app, &key, "GET", channels, Some(&a), None).await;
    let id = mine.body[0]["id"].as_str().unwrap().to_owned();
    let theirs = encrypted(&app, &key, "GET", channels, Some(&b), None).await;
    assert_eq!(theirs.body, json!([]));
    let item = format!("{channels}/{id}");
    let delete = encrypted(&app, &key, "DELETE", &item, Some(&b), None).await;
    assert_eq!(delete.status, StatusCode::NOT_FOUND);
    let audit = encrypted(&app, &key, "GET", "/api/audit", Some(&b), None).await;
    assert!(!audit.body.to_string().contains("chat"));
    let plan = encrypted(&app, &key, "GET", "/api/plan", Some(&b), None).await;
    assert_eq!(plan.body["usage"]["agents"], 0);
    assert_eq!(
        encrypted(&app, &key, "GET", channels, Some(&a), None)
            .await
            .body
            .as_array()
            .map(Vec::len),
        Some(1)
    );
}

#[sqlx::test]
async fn webhooks_cannot_point_inside_when_private_addresses_are_off(db: PgPool) {
    let config = Config {
        cookie_secure: true,
        trust_proxy: None,
        turnstile: None,
        e2ee_required: false,
        extra_recipient: None,
        telegram_api: "http://127.0.0.1:9".into(),
        private_webhooks: false,
        smtp: None,
        public_url: None,
    };
    let master = MasterKey::parse("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    let app = licensed(
        db.clone(),
        app(
            AppState::new(db.clone(), config, Keypair::generate(), master)
                .with_license_key(&license_keys().1),
        ),
    )
    .layer(MockConnectInfo(std::net::SocketAddr::from((
        [10, 0, 0, 1],
        5000,
    ))));
    let cookie = admin(&app).await;
    let channels = "/api/notification-channels";
    let hook = |url: &str| {
        json!({ "name": "ops", "events": ["agent_offline"],
            "secret": { "kind": "mattermost", "webhook_url": url } })
    };
    let generic = |url: &str| {
        json!({ "name": "any", "events": ["agent_offline"],
            "secret": { "kind": "webhook", "webhook_url": url } })
    };
    for inside in [
        "http://127.0.0.1:8080/hooks/a",
        "http://localhost/hooks/a",
        "http://10.0.0.5/hooks/a",
        "http://[::1]/hooks/a",
        "http://169.254.169.254/latest/meta-data",
        "http://2130706433/hooks/a",
        "http://vault.internal/hooks/a",
    ] {
        let reply = call(&app, "POST", channels, Some(&cookie), Some(hook(inside))).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{inside}");
        let reply = call(&app, "POST", channels, Some(&cookie), Some(generic(inside))).await;
        assert_eq!(
            reply.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "webhook {inside}"
        );
    }
    let outside = "https://chat.example.com/hooks/a";
    let reply = call(&app, "POST", channels, Some(&cookie), Some(hook(outside))).await;
    assert_eq!(reply.status, StatusCode::CREATED);
    let reply = call(
        &app,
        "POST",
        channels,
        Some(&cookie),
        Some(generic(outside)),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED);
    let bad = generic("ftp://chat.example.com/x");
    let reply = call(&app, "POST", channels, Some(&cookie), Some(bad)).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
}

/// A mail server that says yes to everything and remembers who the mail was for.
async fn fake_smtp() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let (port, seen, _) = fake_smtp_with_subjects().await;
    (port, seen)
}

/// Also keeps each mail's `To` and subject line, as `address: subject`.
async fn fake_smtp_with_subjects() -> (
    u16,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    let (port, seen, subjects, _) = fake_smtp_full().await;
    (port, seen, subjects)
}

/// Like `fake_smtp_with_subjects`, and a fourth list of the attachment headers it saw and the
/// first line of each body that starts with `%PDF`, plain or base64.
async fn fake_smtp_full() -> (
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

#[sqlx::test]
async fn slack_accepts_only_its_own_webhooks_and_email_needs_a_mail_server(db: PgPool) {
    let app = router(db);
    let cookie = admin(&app).await;
    let channels = "/api/notification-channels";
    let slack = |url: &str| {
        json!({ "name": "s", "events": ["agent_offline"],
            "secret": { "kind": "slack", "webhook_url": url } })
    };
    for bad in [
        "http://hooks.slack.com/services/T/B/x",
        "https://hooks.slack.com.evil.example/services/T/B/x",
        "https://evil.example/services/T/B/x",
        "https://user:pw@hooks.slack.com/services/T/B/x",
        "https://hooks.slack.com:8443/services/T/B/x",
        "https://hooks.slack.com/other",
    ] {
        let reply = call(&app, "POST", channels, Some(&cookie), Some(slack(bad))).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
    let good = slack("https://hooks.slack.com/services/T000/B000/very-secret-slack");
    let reply = call(&app, "POST", channels, Some(&cookie), Some(good)).await;
    assert_eq!(reply.status, StatusCode::CREATED);
    let list = call(&app, "GET", channels, Some(&cookie), None).await;
    assert_eq!(list.body[0]["kind"], "slack");
    assert!(!list.body.to_string().contains("very-secret"));

    // This installation has no mail server.
    let mail = json!({ "name": "m", "events": ["agent_offline"],
        "secret": { "kind": "email", "to": "ops@example.com" } });
    let reply = call(&app, "POST", channels, Some(&cookie), Some(mail)).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.body["error"], "smtp_not_configured");
}

#[sqlx::test]
async fn email_alerts_go_out_through_the_operators_mail_server(db: PgPool) {
    let (port, seen) = fake_smtp().await;
    let config = Config {
        cookie_secure: true,
        trust_proxy: None,
        turnstile: None,
        e2ee_required: false,
        extra_recipient: None,
        telegram_api: "http://127.0.0.1:9".into(),
        private_webhooks: true,
        smtp: Some(dbm_server::Smtp {
            transport: lettre::AsyncSmtpTransport::<lettre::Tokio1Executor>::builder_dangerous(
                "127.0.0.1",
            )
            .port(port)
            .build(),
            from: "KeepProven <alerts@dbm.example>".parse().unwrap(),
        }),
        public_url: None,
    };
    let master = MasterKey::parse("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    let state = AppState::new(db.clone(), config, Keypair::generate(), master)
        .with_license_key(&license_keys().1);
    let app = licensed(db.clone(), app(state)).layer(MockConnectInfo(std::net::SocketAddr::from(
        ([10, 0, 0, 1], 5000),
    )));
    let cookie = admin(&app).await; // Max
    let channels = "/api/notification-channels";
    let mail = |name: &str, to: &str| {
        json!({ "name": name, "events": ["agent_offline"],
            "secret": { "kind": "email", "to": to } })
    };
    for bad in [
        "not-an-address",
        "a@b.c, d@e.f",
        "Ops <ops@example.com>",
        "",
    ] {
        let reply = call(&app, "POST", channels, Some(&cookie), Some(mail("x", bad))).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
    let made = call(
        &app,
        "POST",
        channels,
        Some(&cookie),
        Some(mail("ops", "ops@example.com")),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED);
    let list = call(&app, "GET", channels, Some(&cookie), None).await;
    let id = list.body[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(list.body[0]["target"], "o***@example.com");
    assert!(!list.body.to_string().contains("ops@example.com"));

    let tested = call(
        &app,
        "POST",
        &format!("{channels}/{id}/test"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(tested.body["error"], Value::Null);
    let rcpt = seen.lock().unwrap().clone();
    assert!(
        rcpt.iter().any(|l| l.contains("ops@example.com")),
        "{rcpt:?}"
    );

    // A few per tenant: the address typed is not proof it is theirs.
    for n in 0..2 {
        let to = format!("o{n}@example.com");
        let reply = call(&app, "POST", channels, Some(&cookie), Some(mail(&to, &to))).await;
        assert_eq!(reply.status, StatusCode::CREATED);
    }
    let fourth = call(
        &app,
        "POST",
        channels,
        Some(&cookie),
        Some(mail("four", "four@example.com")),
    )
    .await;
    assert_eq!(fourth.body["error"], "email_channels");

    let slack = json!({ "name": "s", "events": ["agent_offline"],
        "secret": { "kind": "slack", "webhook_url": "https://hooks.slack.com/services/T/B/x" } });
    assert_eq!(
        call(&app, "POST", channels, Some(&cookie), Some(slack))
            .await
            .status,
        StatusCode::CREATED
    );
}

/// A chat service that counts its calls and answers 503 while `down` is set.
async fn counting_chat() -> (
    String,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::Ordering::SeqCst;
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let down = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (c, d) = (calls.clone(), down.clone());
    let server = Router::new().fallback(move || {
        let (c, d) = (c.clone(), d.clone());
        async move {
            c.fetch_add(1, SeqCst);
            if d.load(SeqCst) {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::OK
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    (url, calls, down)
}

#[sqlx::test]
async fn a_queued_alert_is_retried_with_a_pause_and_given_up_after_five_tries(db: PgPool) {
    use std::sync::atomic::Ordering::SeqCst;
    let (chat, calls, down) = counting_chat().await;
    let config = Config {
        cookie_secure: true,
        trust_proxy: None,
        turnstile: None,
        e2ee_required: false,
        extra_recipient: None,
        telegram_api: chat,
        private_webhooks: true,
        smtp: None,
        public_url: None,
    };
    let master = MasterKey::parse("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    let state = AppState::new(db.clone(), config, Keypair::generate(), master)
        .with_license_key(&license_keys().1);
    let app = licensed(db.clone(), app(state.clone()));
    let cookie = admin(&app).await;
    let id = add_telegram(&app, &cookie).await;
    sqlx::query(
        "SELECT queue_alert(tenant_id, 'backup_failed', 'backup failed', 'backup failed') FROM notification_channels",
    )
        .execute(&db)
        .await
        .unwrap();
    let row = || async {
        sqlx::query_as::<_, (i32, bool)>(
            "SELECT attempts, sent_at IS NOT NULL FROM notifications ORDER BY id LIMIT 1",
        )
        .fetch_one(&db)
        .await
        .unwrap()
    };
    let due = || async {
        sqlx::query("UPDATE notifications SET next_attempt_at = now()")
            .execute(&db)
            .await
            .unwrap();
    };

    // A failure is counted and the next try waits: running again at once sends nothing.
    state.send_alerts().await.unwrap();
    assert_eq!((calls.load(SeqCst), row().await), (1, (1, false)));
    state.send_alerts().await.unwrap();
    assert_eq!(calls.load(SeqCst), 1, "the pause is kept");
    let shown = call(
        &app,
        "GET",
        "/api/notification-channels",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(shown.body[0]["last_error"], "HTTP 503");

    // Five tries in all, then the message is left alone.
    for _ in 0..6 {
        due().await;
        state.send_alerts().await.unwrap();
    }
    assert_eq!((calls.load(SeqCst), row().await), (5, (5, false)));

    // A message that gets through is marked sent, clears the error, and is not sent twice.
    sqlx::query("UPDATE notifications SET attempts = 2")
        .execute(&db)
        .await
        .unwrap();
    down.store(false, SeqCst);
    due().await;
    state.send_alerts().await.unwrap();
    assert_eq!((calls.load(SeqCst), row().await), (6, (3, true)));
    due().await;
    state.send_alerts().await.unwrap();
    assert_eq!(calls.load(SeqCst), 6, "a sent message stays sent");
    let shown = call(
        &app,
        "GET",
        "/api/notification-channels",
        Some(&cookie),
        None,
    )
    .await;
    assert!(shown.body[0]["last_error"].is_null());
    assert_eq!(shown.body[0]["id"], id);
}

#[sqlx::test]
async fn a_person_sets_only_their_own_mail_language(db: PgPool) {
    let app = router(db.clone());
    let cookie = admin(&app).await;
    let set = |cookie: Option<&str>, lang: &str| {
        let (cookie, lang) = (cookie.map(str::to_owned), lang.to_owned());
        let app = app.clone();
        async move {
            call(
                &app,
                "POST",
                "/api/auth/lang",
                cookie.as_deref(),
                Some(json!({ "lang": lang })),
            )
            .await
        }
    };
    let langs = || async {
        sqlx::query_scalar::<_, Option<String>>("SELECT lang FROM users ORDER BY email")
            .fetch_all(&db)
            .await
            .unwrap()
    };
    assert_eq!(set(None, "id").await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(langs().await, [None], "none until chosen");
    let state = || async {
        call(&app, "GET", "/api/auth/state", Some(&cookie), None)
            .await
            .body["lang"]
            .clone()
    };
    assert!(state().await.is_null());

    assert_eq!(
        set(Some(&cookie), "id").await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(langs().await, [Some("id".to_owned())]);
    assert_eq!(state().await, "id");
    // A value we do not have reads as English.
    assert_eq!(
        set(Some(&cookie), "fr").await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(langs().await, [Some("en".to_owned())]);

    // Another tenant's administrator keeps their own.
    dbm_server::create_tenant(&db, "acme", "Acme", "boss@acme.test", PASSWORD)
        .await
        .unwrap();
    set(Some(&cookie), "id").await;
    assert_eq!(
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT lang FROM users WHERE email = 'boss@acme.test'"
        )
        .fetch_one(&db)
        .await
        .unwrap(),
        None
    );
}

#[sqlx::test]
async fn alerts_go_out_in_the_language_of_each_channel(db: PgPool) {
    let (chat, calls, down) = counting_chat().await;
    down.store(false, std::sync::atomic::Ordering::SeqCst);
    let _ = calls;
    let config = Config {
        cookie_secure: true,
        trust_proxy: None,
        turnstile: None,
        e2ee_required: false,
        extra_recipient: None,
        telegram_api: chat,
        private_webhooks: true,
        smtp: None,
        public_url: None,
    };
    let master = MasterKey::parse("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    let app = licensed(
        db.clone(),
        app(
            AppState::new(db.clone(), config, Keypair::generate(), master)
                .with_license_key(&license_keys().1),
        ),
    );
    let cookie = admin(&app).await;
    let channels = "/api/notification-channels";
    let add = |name: &str, lang: Value| {
        let mut body = json!({ "name": name, "events": ["backup_failed"],
            "secret": { "kind": "telegram", "bot_token": "123:token", "chat_id": "-100" } });
        if !lang.is_null() {
            body["lang"] = lang;
        }
        call(&app, "POST", channels, Some(&cookie), Some(body))
    };
    assert_eq!(add("one", json!("en")).await.status, StatusCode::CREATED);
    assert_eq!(add("two", json!("id")).await.status, StatusCode::CREATED);
    // Not given: the creator's own language, and an unknown one reads as English.
    sqlx::query("UPDATE users SET lang = 'id'")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(add("three", Value::Null).await.status, StatusCode::CREATED);
    assert_eq!(add("four", json!("fr")).await.status, StatusCode::CREATED);
    let list = call(&app, "GET", channels, Some(&cookie), None).await;
    let lang_of = |name: &str| {
        list.body
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap()["lang"]
            .clone()
    };
    assert_eq!(
        ["one", "two", "three", "four"].map(lang_of),
        ["en", "id", "id", "en"]
    );

    // A failed job reaches each channel in its own language.
    let tenant: uuid::Uuid = sqlx::query_scalar("SELECT id FROM tenants LIMIT 1")
        .fetch_one(&db)
        .await
        .unwrap();
    let agent: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO agents (name, token_hash, version, tenant_id) VALUES ('a1', '\\x01', 'x', $1) RETURNING id",
    )
    .bind(tenant)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO jobs (kind, agent_id, target, created_by, tenant_id)
         VALUES ('backup', $1, 'shop', 'u', $2)",
    )
    .bind(agent)
    .bind(tenant)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("UPDATE jobs SET status = 'failed', error = 'disk full'")
        .execute(&db)
        .await
        .unwrap();
    let message = |name: &'static str| {
        let db = db.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT n.message FROM notifications n JOIN notification_channels c ON c.id = n.channel_id WHERE c.name = $1",
            )
            .bind(name)
            .fetch_one(&db)
            .await
            .unwrap()
        }
    };
    assert!(message("one").await.starts_with("Backup failed: shop"));
    assert!(message("two").await.starts_with("Backup gagal: shop"));

    // The channel's language can be changed, and is kept when an edit does not mention it.
    let id: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM notification_channels WHERE name = 'one'")
            .fetch_one(&db)
            .await
            .unwrap();
    let url = format!("{channels}/{id}");
    let edit = |lang: Value| {
        let mut body = json!({ "name": "one", "events": ["backup_failed"] });
        if !lang.is_null() {
            body["lang"] = lang;
        }
        let (app, url, cookie) = (app.clone(), url.clone(), cookie.clone());
        async move { call(&app, "PUT", &url, Some(&cookie), Some(body)).await }
    };
    assert_eq!(edit(json!("id")).await.status, StatusCode::NO_CONTENT);
    assert_eq!(edit(Value::Null).await.status, StatusCode::NO_CONTENT);
    let lang: String =
        sqlx::query_scalar("SELECT lang FROM notification_channels WHERE name = 'one'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(lang, "id");
    // The test button still works with it.
    let test = call(
        &app,
        "POST",
        &format!("{channels}/{id}/test"),
        Some(&cookie),
        None,
    )
    .await;
    assert!(test.body["error"].is_null());
}

#[sqlx::test]
async fn the_test_message_is_in_the_language_of_the_channel(db: PgPool) {
    let (chat, seen) = fake_chat().await;
    let config = Config {
        cookie_secure: true,
        trust_proxy: None,
        turnstile: None,
        e2ee_required: false,
        extra_recipient: None,
        telegram_api: chat,
        private_webhooks: true,
        smtp: None,
        public_url: None,
    };
    let master = MasterKey::parse("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    let app = licensed(
        db.clone(),
        app(
            AppState::new(db.clone(), config, Keypair::generate(), master)
                .with_license_key(&license_keys().1),
        ),
    );
    let cookie = admin(&app).await;
    let channels = "/api/notification-channels";
    for (name, lang) in [("english", "en"), ("indonesian", "id")] {
        let body = json!({ "name": name, "events": ["backup_failed"], "lang": lang,
            "secret": { "kind": "telegram", "bot_token": "123:token", "chat_id": "-100" } });
        let reply = call(&app, "POST", channels, Some(&cookie), Some(body)).await;
        assert_eq!(reply.status, StatusCode::CREATED);
    }
    let send = |name: &'static str| {
        let (app, db, cookie) = (app.clone(), db.clone(), cookie.clone());
        async move {
            let id: uuid::Uuid =
                sqlx::query_scalar("SELECT id FROM notification_channels WHERE name = $1")
                    .bind(name)
                    .fetch_one(&db)
                    .await
                    .unwrap();
            let url = format!("/api/notification-channels/{id}/test");
            call(&app, "POST", &url, Some(&cookie), None).await
        }
    };
    assert!(send("english").await.body["error"].is_null());
    assert!(send("indonesian").await.body["error"].is_null());
    let texts: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(_, t)| t.rsplit('\n').next().unwrap().to_owned()) // after the service's heading
        .collect();
    assert_eq!(
        texts,
        [
            "Test message: notifications are on.",
            "Pesan tes: notifikasi aktif."
        ]
    );
    // Changing the language changes the next test message.
    sqlx::query("UPDATE notification_channels SET lang = 'id' WHERE name = 'english'")
        .execute(&db)
        .await
        .unwrap();
    send("english").await;
    assert!(
        seen.lock()
            .unwrap()
            .last()
            .unwrap()
            .1
            .ends_with("Pesan tes: notifikasi aktif.")
    );
}

#[sqlx::test]
async fn a_person_keeps_their_own_display_time_zone_on_the_account(db: PgPool) {
    let app = router(db.clone());
    let cookie = admin(&app).await;
    let set = |cookie: Option<&str>, zone: &str| {
        let (app, cookie, zone) = (app.clone(), cookie.map(str::to_owned), zone.to_owned());
        async move {
            call(
                &app,
                "POST",
                "/api/auth/timezone",
                cookie.as_deref(),
                Some(json!({ "timezone": zone })),
            )
            .await
        }
    };
    let state = || async {
        call(&app, "GET", "/api/auth/state", Some(&cookie), None)
            .await
            .body["timezone"]
            .clone()
    };
    // Follows the device until a zone is chosen.
    assert_eq!(state().await, "");
    assert_eq!(
        set(None, "Asia/Jakarta").await.status,
        StatusCode::UNAUTHORIZED
    );

    assert_eq!(
        set(Some(&cookie), "Asia/Jakarta").await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(state().await, "Asia/Jakarta");
    // What is not a zone is refused and changes nothing.
    for bad in ["Mars/Base", "jakarta", "../etc", &"x".repeat(200)] {
        let reply = set(Some(&cookie), bad).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        assert_eq!(reply.body["error"], "timezone");
    }
    assert_eq!(state().await, "Asia/Jakarta");

    // Another person's choice is their own.
    dbm_server::create_tenant(&db, "acme", "Acme", "boss@acme.test", PASSWORD)
        .await
        .unwrap();
    let other = login(&app, "boss@acme.test", PASSWORD)
        .await
        .cookie
        .unwrap();
    let theirs = call(&app, "GET", "/api/auth/state", Some(&other), None).await;
    assert_eq!(theirs.body["timezone"], "");

    // Empty goes back to following the device.
    assert_eq!(set(Some(&cookie), "").await.status, StatusCode::NO_CONTENT);
    assert_eq!(state().await, "");
    // Signed out, the state names no zone.
    let out = call(&app, "GET", "/api/auth/state", None, None).await;
    assert_eq!(out.body["timezone"], "");
}

/// An app whose mail server is `smtp_port` (nothing listens on port 9) and that has a public address.
fn app_with_mail(db: &PgPool, smtp_port: u16, telegram_api: String) -> (AppState, Router) {
    mail_app(db, smtp_port, telegram_api, false, Keypair::generate())
}

fn mail_app(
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

#[sqlx::test]
async fn a_chat_service_that_never_answers_is_reported_as_timed_out(db: PgPool) {
    let hang = Router::new().fallback(|| async {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        StatusCode::OK
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, hang).await.unwrap() });
    let (_, app) = app_with_mail(&db, 9, url);
    let cookie = admin(&app).await;
    let id = add_telegram(&app, &cookie).await;

    let started = std::time::Instant::now();
    let reply = call(
        &app,
        "POST",
        &format!("/api/notification-channels/{id}/test"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(reply.body["error"], "timed out");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "the wait is bounded"
    );
    let list = call(
        &app,
        "GET",
        "/api/notification-channels",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(list.body[0]["last_error"], "timed out");
}

#[sqlx::test]
async fn a_slow_chat_service_does_not_hold_back_the_other_channels(db: PgPool) {
    let chat = Router::new().fallback(|uri: axum::http::Uri| async move {
        if uri.path().contains("slow") {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        }
        StatusCode::OK
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, chat).await.unwrap() });
    let (state, app) = app_with_mail(&db, 9, url);
    let cookie = admin(&app).await;
    for (name, token) in [("a-slow", "1:slow"), ("b-fast", "2:fast")] {
        let body = json!({ "name": name, "events": ["backup_failed"],
            "secret": { "kind": "telegram", "bot_token": token, "chat_id": "1" } });
        let made = call(
            &app,
            "POST",
            "/api/notification-channels",
            Some(&cookie),
            Some(body),
        )
        .await;
        assert_eq!(made.status, StatusCode::CREATED);
    }
    sqlx::query(
        "SELECT queue_alert(tenant_id, 'backup_failed', 'backup failed', 'backup failed') FROM notification_channels LIMIT 1",
    )
    .execute(&db)
    .await
    .unwrap();

    let sending = tokio::spawn({
        let state = state.clone();
        async move { state.send_alerts().await.unwrap() }
    });
    let sent = |name: &'static str| {
        let db = db.clone();
        async move {
            sqlx::query_scalar::<_, bool>(
                "SELECT n.sent_at IS NOT NULL FROM notifications n
                 JOIN notification_channels c ON c.id = n.channel_id WHERE c.name = $1",
            )
            .bind(name)
            .fetch_optional(&db)
            .await
            .unwrap()
        }
    };
    // Both channels get the message; the fast one is done while the slow one still waits.
    let mut fast = None;
    for _ in 0..20 {
        fast = sent("b-fast").await;
        if fast == Some(true) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(fast, Some(true), "the fast channel is not held back");
    assert_eq!(
        sent("a-slow").await,
        Some(false),
        "the slow one is still waiting"
    );
    sending.await.unwrap();
    assert_eq!(sent("a-slow").await, Some(true));
}

/// The agent's whole working loop with payload encryption on: its credential and every
/// answer travel inside the envelope, and refusals keep their real status and code.
#[sqlx::test]
async fn an_agent_runs_a_backup_and_a_restore_with_payload_encryption_on(db: PgPool) {
    let key = Keypair::generate();
    let app = build(db.clone(), None, true, key.clone());
    let setup = json!({ "name": "A", "email": "a@example.com", "password": PASSWORD });
    let cookie = encrypted(&app, &key, "POST", "/api/auth/setup", None, Some(setup))
        .await
        .cookie
        .unwrap();
    let browser = |method: &'static str, path: String, body: Option<Value>| {
        let (app, key, cookie) = (app.clone(), key.clone(), cookie.clone());
        async move { encrypted(&app, &key, method, &path, Some(&cookie), body).await }
    };

    let token = browser(
        "POST",
        "/api/agents/tokens".into(),
        Some(json!({ "name": "a1" })),
    )
    .await;
    let keys = Keypair::generate();
    let enroll = json!({ "token": token.body["token"], "version": "1", "public_key": e2ee::encode(&keys.public) });
    let enrolled = encrypted(&app, &key, "POST", "/api/agent/enroll", None, Some(enroll)).await;
    let agent = Agent {
        id: enrolled.body["agent_id"].as_str().unwrap().into(),
        bearer: format!("Bearer {}", enrolled.body["secret"].as_str().unwrap()),
        keys,
    };
    let as_agent = |path: &'static str, bearer: String, body: Value| {
        let (app, key) = (app.clone(), key.clone());
        async move {
            sealed(
                &app,
                &key,
                "POST",
                path,
                now(),
                &bearer,
                body.to_string().as_bytes(),
                None,
            )
            .await
            .0
        }
    };

    let server = uuid::Uuid::new_v4().to_string();
    let destination = uuid::Uuid::new_v4().to_string();
    let made = browser(
        "POST",
        "/api/database-servers".into(),
        Some(json!({ "id": server, "name": "Prod PG", "agent_id": agent.id, "host": "db", "port": 5432,
            "username": "u", "secret": sealed_for(&agent, &server, "database", r#"{"password":"hunter2"}"#) })),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let made = browser(
        "POST",
        "/api/destinations".into(),
        Some(json!({ "id": destination, "name": "minio", "agent_id": agent.id, "endpoint": "http://s3",
            "bucket": "b", "prefix": "",
            "secret": sealed_for(&agent, &destination, "destination", r#"{"secret_key":"s3"}"#) })),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let entry = json!({ "name": "nightly", "server_id": server, "database_name": "shop",
        "destination_id": destination, "compression": "zstd", "level": 3 });
    let made = browser("POST", "/api/backups".into(), Some(entry)).await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let backups = browser("GET", "/api/backups".into(), None).await;
    let backup = backups.body[0]["id"].as_str().unwrap().to_owned();

    let queued = browser("POST", format!("/api/backups/{backup}/run"), None).await;
    let job_id = queued.body["job_id"].as_str().unwrap().to_owned();

    // Without the envelope, or with a credential that is not an agent's, nothing is served.
    let request = Request::post("/api/agent/jobs/claim")
        .header(header::AUTHORIZATION, &agent.bearer)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    assert_eq!(send(&app, request).await.body["error"], "e2ee_required");
    let refused = as_agent("/api/agent/jobs/claim", "Bearer nope".into(), json!({})).await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);

    let claimed = as_agent("/api/agent/jobs/claim", agent.bearer.clone(), json!({})).await;
    let job = claimed.body["job"].clone();
    assert_eq!(job["id"], job_id.as_str());
    assert_eq!(job["task"]["kind"], "backup");
    let lease = job["lease"].clone();

    let report = json!({ "id": job_id, "lease": lease, "bytes": 10, "logs": [{ "level": "info", "message": "dumping" }] });
    let reply = as_agent("/api/agent/jobs/report", agent.bearer.clone(), report).await;
    assert_eq!(reply.body["cancel"], false);
    let stale = json!({ "id": job_id, "lease": uuid::Uuid::new_v4(), "bytes": 1, "logs": [] });
    let reply = as_agent("/api/agent/jobs/report", agent.bearer.clone(), stale).await;
    assert_eq!(reply.body["error"], "lease_lost");
    assert!(reply.status.is_client_error());

    let done = json!({ "id": job_id, "lease": lease, "bytes": 1234, "logs": [], "error": null, "sha256": "a".repeat(64) });
    let reply = as_agent("/api/agent/jobs/finish", agent.bearer.clone(), done).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    let detail = browser("GET", format!("/api/jobs/{job_id}?after=0"), None).await;
    assert_eq!(detail.body["status"], "completed");
    assert_eq!(detail.body["logs"][0]["message"], "dumping");

    // The restore hands the agent the backup key, sealed to it for this job alone.
    let snapshots = browser("GET", "/api/snapshots".into(), None).await;
    let snapshot = snapshots.body["items"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let body = json!({ "server_id": server, "database_name": "shop_restore" });
    let queued = browser(
        "POST",
        format!("/api/snapshots/{snapshot}/restore"),
        Some(body),
    )
    .await;
    assert_eq!(queued.status, StatusCode::OK, "{}", queued.body);
    let claimed = as_agent("/api/agent/jobs/claim", agent.bearer.clone(), json!({})).await;
    let restore_job = claimed.body["job"]["id"].as_str().unwrap();
    let context = e2ee::SecretContext {
        agent_id: &agent.id,
        secret_id: restore_job,
        kind: "backup-key",
        version: 1,
    };
    let identity = &claimed.body["job"]["task"]["identity"];
    let opened = e2ee::open_secret(
        &agent.keys.private,
        &context,
        &e2ee::decode(identity["data"].as_str().unwrap()).unwrap(),
    );
    assert!(opened.unwrap().starts_with(b"AGE-SECRET-KEY-"));
}

/// Revoking an agent in the middle of a job, with payload encryption on: the job fails, the
/// old credential and its lease are dead, only the same key can link the agent again, and
/// another tenant cannot reach it at all.
#[sqlx::test]
async fn revoking_a_working_agent_holds_with_payload_encryption_on(db: PgPool) {
    let key = Keypair::generate();
    let app = build(db.clone(), None, true, key.clone());
    let setup = json!({ "name": "A", "email": "a@example.com", "password": PASSWORD });
    let cookie = encrypted(&app, &key, "POST", "/api/auth/setup", None, Some(setup))
        .await
        .cookie
        .unwrap();
    let browser = |method: &'static str, path: String, body: Option<Value>| {
        let (app, key, cookie) = (app.clone(), key.clone(), cookie.clone());
        async move { encrypted(&app, &key, method, &path, Some(&cookie), body).await }
    };
    let as_agent = |path: &'static str, bearer: String, body: Value| {
        let (app, key) = (app.clone(), key.clone());
        async move {
            sealed(
                &app,
                &key,
                "POST",
                path,
                now(),
                &bearer,
                body.to_string().as_bytes(),
                None,
            )
            .await
            .0
        }
    };
    let link = |token: Value, public: Vec<u8>| {
        let (app, key) = (app.clone(), key.clone());
        async move {
            let body =
                json!({ "token": token, "version": "1", "public_key": e2ee::encode(&public) });
            encrypted(&app, &key, "POST", "/api/agent/enroll", None, Some(body)).await
        }
    };

    let token = browser(
        "POST",
        "/api/agents/tokens".into(),
        Some(json!({ "name": "a1" })),
    )
    .await;
    let keys = Keypair::generate();
    let enrolled = link(token.body["token"].clone(), keys.public.clone()).await;
    let agent = Agent {
        id: enrolled.body["agent_id"].as_str().unwrap().into(),
        bearer: format!("Bearer {}", enrolled.body["secret"].as_str().unwrap()),
        keys,
    };
    let server = uuid::Uuid::new_v4().to_string();
    let destination = uuid::Uuid::new_v4().to_string();
    let made = browser(
        "POST",
        "/api/database-servers".into(),
        Some(json!({ "id": server, "name": "Prod PG", "agent_id": agent.id, "host": "db", "port": 5432,
            "username": "u", "secret": sealed_for(&agent, &server, "database", "{}") })),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let made = browser(
        "POST",
        "/api/destinations".into(),
        Some(json!({ "id": destination, "name": "minio", "agent_id": agent.id, "endpoint": "http://s3",
            "bucket": "b", "prefix": "", "secret": sealed_for(&agent, &destination, "destination", "{}") })),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let entry = json!({ "name": "nightly", "server_id": server, "database_name": "shop",
        "destination_id": destination, "compression": "zstd", "level": 3 });
    browser("POST", "/api/backups".into(), Some(entry)).await;
    let backups = browser("GET", "/api/backups".into(), None).await;
    let backup = backups.body[0]["id"].as_str().unwrap().to_owned();
    let queued = browser("POST", format!("/api/backups/{backup}/run"), None).await;
    let job_id = queued.body["job_id"].as_str().unwrap().to_owned();
    let claimed = as_agent("/api/agent/jobs/claim", agent.bearer.clone(), json!({})).await;
    let lease = claimed.body["job"]["lease"].clone();

    // Another company's administrator does not even learn that the agent exists.
    dbm_server::create_tenant(&db, "acme", "Acme", "boss@acme.test", PASSWORD)
        .await
        .unwrap();
    let login = json!({ "email": "boss@acme.test", "password": PASSWORD });
    let other = encrypted(&app, &key, "POST", "/api/auth/login", None, Some(login))
        .await
        .cookie
        .unwrap();
    let path = format!("/api/agents/{}/revoke", agent.id);
    let foreign = encrypted(&app, &key, "POST", &path, Some(&other), None).await;
    assert_eq!(foreign.status, StatusCode::NOT_FOUND);
    let still = as_agent(
        "/api/agent/heartbeat",
        agent.bearer.clone(),
        json!({ "version": "1" }),
    )
    .await;
    assert_eq!(still.status, StatusCode::NO_CONTENT);

    // The owner revokes while the job runs.
    let revoked = browser("POST", path, None).await;
    assert_eq!(revoked.status, StatusCode::OK, "{}", revoked.body);
    let relink = revoked.body["token"].clone();
    let detail = browser("GET", format!("/api/jobs/{job_id}?after=0"), None).await;
    assert_eq!(detail.body["status"], "failed");
    for (path, body) in [
        ("/api/agent/heartbeat", json!({ "version": "1" })),
        ("/api/agent/jobs/claim", json!({})),
        (
            "/api/agent/jobs/report",
            json!({ "id": job_id, "lease": lease, "bytes": 1, "logs": [] }),
        ),
        (
            "/api/agent/jobs/finish",
            json!({ "id": job_id, "lease": lease, "bytes": 1, "logs": [],
            "error": null, "sha256": "a".repeat(64) }),
        ),
    ] {
        let reply = as_agent(path, agent.bearer.clone(), body).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{path}");
    }
    let detail = browser("GET", format!("/api/jobs/{job_id}?after=0"), None).await;
    assert_eq!(
        detail.body["status"], "failed",
        "a late finish changes nothing"
    );

    // Only the agent's own key links it again; the new credential works, the old one stays dead.
    let wrong = link(relink.clone(), Keypair::generate().public).await;
    assert_eq!(wrong.body["error"], "public_key");
    let linked = link(relink.clone(), agent.keys.public.clone()).await;
    assert_eq!(linked.status, StatusCode::OK, "{}", linked.body);
    assert_eq!(linked.body["agent_id"], agent.id.as_str());
    let fresh = format!("Bearer {}", linked.body["secret"].as_str().unwrap());
    let beat = as_agent("/api/agent/heartbeat", fresh, json!({ "version": "2" })).await;
    assert_eq!(beat.status, StatusCode::NO_CONTENT);
    let old = as_agent(
        "/api/agent/heartbeat",
        agent.bearer.clone(),
        json!({ "version": "1" }),
    )
    .await;
    assert_eq!(old.status, StatusCode::UNAUTHORIZED);
    let again = link(relink, agent.keys.public.clone()).await;
    assert_eq!(
        again.status,
        StatusCode::UNAUTHORIZED,
        "the relink token is spent"
    );
}

/// A download link is a secret the agent hands the server for one person to collect once.
/// With payload encryption on it travels sealed both ways, and nobody else can collect it.
#[sqlx::test]
async fn a_download_link_is_collected_once_by_its_owner_with_payload_encryption_on(db: PgPool) {
    let key = Keypair::generate();
    let app = build(db.clone(), None, true, key.clone());
    let setup = json!({ "name": "A", "email": "a@example.com", "password": PASSWORD });
    let owner = encrypted(&app, &key, "POST", "/api/auth/setup", None, Some(setup))
        .await
        .cookie
        .unwrap();
    let browser = |method: &'static str, path: String, cookie: &str, body: Option<Value>| {
        let (app, key, cookie) = (app.clone(), key.clone(), cookie.to_owned());
        async move { encrypted(&app, &key, method, &path, Some(&cookie), body).await }
    };
    let as_agent = |path: &'static str, bearer: String, body: Value| {
        let (app, key) = (app.clone(), key.clone());
        async move {
            sealed(
                &app,
                &key,
                "POST",
                path,
                now(),
                &bearer,
                body.to_string().as_bytes(),
                None,
            )
            .await
            .0
        }
    };
    let token = browser(
        "POST",
        "/api/agents/tokens".into(),
        &owner,
        Some(json!({ "name": "a1" })),
    )
    .await;
    let keys = Keypair::generate();
    let enroll = json!({ "token": token.body["token"], "version": "1", "public_key": e2ee::encode(&keys.public) });
    let enrolled = encrypted(&app, &key, "POST", "/api/agent/enroll", None, Some(enroll)).await;
    let agent = Agent {
        id: enrolled.body["agent_id"].as_str().unwrap().into(),
        bearer: format!("Bearer {}", enrolled.body["secret"].as_str().unwrap()),
        keys,
    };
    let server = uuid::Uuid::new_v4().to_string();
    let destination = uuid::Uuid::new_v4().to_string();
    browser(
        "POST",
        "/api/database-servers".into(),
        &owner,
        Some(json!({ "id": server, "name": "Prod PG", "agent_id": agent.id, "host": "db", "port": 5432,
            "username": "u", "secret": sealed_for(&agent, &server, "database", "{}") })),
    )
    .await;
    browser(
        "POST",
        "/api/destinations".into(),
        &owner,
        Some(json!({ "id": destination, "name": "minio", "agent_id": agent.id, "endpoint": "http://s3",
            "bucket": "b", "prefix": "", "secret": sealed_for(&agent, &destination, "destination", "{}") })),
    )
    .await;
    let entry = json!({ "name": "nightly", "server_id": server, "database_name": "shop",
        "destination_id": destination, "compression": "zstd", "level": 3 });
    browser("POST", "/api/backups".into(), &owner, Some(entry)).await;
    let backups = browser("GET", "/api/backups".into(), &owner, None).await;
    let backup = backups.body[0]["id"].as_str().unwrap().to_owned();
    browser("POST", format!("/api/backups/{backup}/run"), &owner, None).await;
    let claimed = as_agent("/api/agent/jobs/claim", agent.bearer.clone(), json!({})).await;
    let job = &claimed.body["job"];
    let done = json!({ "id": job["id"], "lease": job["lease"], "bytes": 10, "logs": [], "error": null,
        "sha256": "a".repeat(64) });
    let reply = as_agent("/api/agent/jobs/finish", agent.bearer.clone(), done).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    let snapshots = browser("GET", "/api/snapshots".into(), &owner, None).await;
    let snapshot = snapshots.body["items"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // A second operator and a viewer in the same company; another company's administrator.
    for (name, role) in [("op", "operator"), ("view", "viewer")] {
        let user = json!({ "name": name, "email": format!("{name}@example.com"), "password": PASSWORD, "role": role });
        let made = browser("POST", "/api/users".into(), &owner, Some(user)).await;
        assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    }
    dbm_server::create_tenant(&db, "acme", "Acme", "boss@acme.test", PASSWORD)
        .await
        .unwrap();
    let mut cookies = Vec::new();
    for email in ["op@example.com", "view@example.com", "boss@acme.test"] {
        let login = json!({ "email": email, "password": PASSWORD });
        let reply = encrypted(&app, &key, "POST", "/api/auth/login", None, Some(login)).await;
        cookies.push(reply.cookie.unwrap());
    }

    let queued = browser(
        "POST",
        format!("/api/snapshots/{snapshot}/download"),
        &owner,
        None,
    )
    .await;
    assert_eq!(queued.status, StatusCode::OK, "{}", queued.body);
    let link = format!("/api/downloads/{}", queued.body["job_id"].as_str().unwrap());
    // The agent has not answered yet.
    assert_eq!(
        browser("GET", link.clone(), &owner, None).await.status,
        StatusCode::NOT_FOUND
    );
    let claimed = as_agent("/api/agent/jobs/claim", agent.bearer.clone(), json!({})).await;
    let job = &claimed.body["job"];
    assert_eq!(job["task"]["kind"], "presign_snapshot");
    let url = "https://s3.example/file?X-Amz-Signature=very-secret";
    let done = json!({ "id": job["id"], "lease": job["lease"], "bytes": 0, "logs": [], "error": null,
        "result": url, "sha256": null });
    let reply = as_agent("/api/agent/jobs/finish", agent.bearer.clone(), done).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    // At rest the link is sealed, and in the clear nobody is answered.
    let plain = count(
        &db,
        "SELECT count(*) FROM jobs WHERE encode(result, 'escape') LIKE '%very-secret%'",
    )
    .await;
    assert_eq!(plain, 0);
    let bare = call(&app, "GET", &link, Some(&owner), None).await;
    assert_eq!(bare.body["error"], "e2ee_required");

    // Not another operator, not a viewer, not another company: the link is not theirs, and
    // their tries leave it for its owner.
    assert_eq!(
        browser("GET", link.clone(), &cookies[0], None).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        browser("GET", link.clone(), &cookies[1], None).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        browser("GET", link.clone(), &cookies[2], None).await.status,
        StatusCode::NOT_FOUND
    );
    let first = browser("GET", link.clone(), &owner, None).await;
    assert_eq!(first.body["url"], url);
    assert_eq!(
        browser("GET", link, &owner, None).await.status,
        StatusCode::NOT_FOUND
    );

    // A viewer cannot ask for a link at all.
    let asked = browser(
        "POST",
        format!("/api/snapshots/{snapshot}/download"),
        &cookies[1],
        None,
    )
    .await;
    assert_eq!(asked.status, StatusCode::FORBIDDEN);
}

/// An installation with payload encryption on, one agent with a server, a destination and a
/// backup entry set up through sealed calls.
struct Sealed {
    app: Router,
    key: Keypair,
    owner: String,
    agent: Agent,
    backup: String,
}

impl Sealed {
    async fn new(db: &PgPool) -> Self {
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

    async fn call(&self, method: &str, path: &str, cookie: &str, body: Option<Value>) -> Reply {
        encrypted(&self.app, &self.key, method, path, Some(cookie), body).await
    }

    async fn as_agent(&self, path: &str, body: Value) -> Reply {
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
    async fn backed_up(&self) -> String {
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

    async fn sign_in(&self, email: &str) -> String {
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

/// Removing a backup and reading the keys that open it are the two things that cannot be
/// undone; with payload encryption on they stay with the right people and leave a trail.
#[sqlx::test]
async fn deleting_a_snapshot_and_exporting_keys_hold_with_payload_encryption_on(db: PgPool) {
    let world = Sealed::new(&db).await;
    let snapshot = world.backed_up().await;
    let viewer =
        json!({ "name": "V", "email": "v@example.com", "password": PASSWORD, "role": "viewer" });
    let made = world
        .call("POST", "/api/users", &world.owner, Some(viewer))
        .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    dbm_server::create_tenant(&db, "acme", "Acme", "boss@acme.test", PASSWORD)
        .await
        .unwrap();
    let viewer = world.sign_in("v@example.com").await;
    let acme = world.sign_in("boss@acme.test").await;
    let path = format!("/api/snapshots/{snapshot}");

    // In the clear nothing is answered; sealed, only an administrator of this company may delete.
    let bare = call(&world.app, "DELETE", &path, Some(&world.owner), None).await;
    assert_eq!(bare.body["error"], "e2ee_required");
    assert_eq!(
        world.call("DELETE", &path, &viewer, None).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        world.call("DELETE", &path, &acme, None).await.status,
        StatusCode::NOT_FOUND
    );
    let missing = format!("/api/snapshots/{}", uuid::Uuid::new_v4());
    assert_eq!(
        world
            .call("DELETE", &missing, &world.owner, None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );

    // The record stays until the agent confirms the file is gone, and the deletion is audited.
    let queued = world.call("DELETE", &path, &world.owner, None).await;
    assert_eq!(queued.status, StatusCode::OK, "{}", queued.body);
    let listed = world
        .call("GET", "/api/snapshots", &world.owner, None)
        .await;
    assert_eq!(listed.body["items"].as_array().unwrap().len(), 1);
    let claimed = world.as_agent("/api/agent/jobs/claim", json!({})).await;
    assert_eq!(claimed.body["job"]["task"]["kind"], "delete_snapshot");
    let job = &claimed.body["job"];
    let done = json!({ "id": job["id"], "lease": job["lease"], "bytes": 0, "logs": [], "error": null, "sha256": null });
    assert_eq!(
        world.as_agent("/api/agent/jobs/finish", done).await.status,
        StatusCode::NO_CONTENT
    );
    let listed = world
        .call("GET", "/api/snapshots", &world.owner, None)
        .await;
    assert_eq!(listed.body["items"].as_array().unwrap().len(), 0);
    let log = world
        .call("GET", "/api/audit?action=delete", &world.owner, None)
        .await;
    assert_eq!(
        log.body["items"].as_array().unwrap().len(),
        1,
        "{}",
        log.body
    );

    // The keys come out only for an administrator who proves the password, sealed both ways.
    let export = "/api/backup-keys/export";
    let right = json!({ "password": PASSWORD });
    let bare = call(
        &world.app,
        "POST",
        export,
        Some(&world.owner),
        Some(right.clone()),
    )
    .await;
    assert_eq!(bare.body["error"], "e2ee_required");
    let denied = world
        .call("POST", export, &viewer, Some(right.clone()))
        .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    let wrong = world
        .call(
            "POST",
            export,
            &world.owner,
            Some(json!({ "password": "not-the-password" })),
        )
        .await;
    assert_eq!(wrong.body["error"], "wrong_password");
    let keys = world
        .call("POST", export, &world.owner, Some(right.clone()))
        .await;
    assert_eq!(keys.status, StatusCode::OK, "{}", keys.body);
    assert!(
        keys.body[0]["identity"]
            .as_str()
            .unwrap()
            .starts_with("AGE-SECRET-KEY-")
    );
    // Another company's administrator gets their own keys, never this company's.
    let theirs = world.call("POST", export, &acme, Some(right)).await;
    assert_ne!(theirs.body[0]["identity"], keys.body[0]["identity"]);
}

/// People and their passwords with payload encryption on: only administrators manage them,
/// a changed role or password takes hold at once, and a removed person is out everywhere.
#[sqlx::test]
async fn people_and_passwords_are_managed_with_payload_encryption_on(db: PgPool) {
    let key = Keypair::generate();
    let app = build(db.clone(), None, true, key.clone());
    let setup = json!({ "name": "A", "email": "a@example.com", "password": PASSWORD });
    let boss = encrypted(&app, &key, "POST", "/api/auth/setup", None, Some(setup))
        .await
        .cookie
        .unwrap();
    let sealed_call = |method: &'static str, path: String, cookie: &str, body: Option<Value>| {
        let (app, key, cookie) = (app.clone(), key.clone(), cookie.to_owned());
        async move { encrypted(&app, &key, method, &path, Some(&cookie), body).await }
    };
    let sign_in = |email: &'static str, password: &'static str| {
        let (app, key) = (app.clone(), key.clone());
        async move {
            let login = json!({ "email": email, "password": password });
            encrypted(&app, &key, "POST", "/api/auth/login", None, Some(login)).await
        }
    };
    let person = |name: &str, role: &str| json!({ "name": name, "email": format!("{name}@example.com"), "password": PASSWORD, "role": role });

    let bare = call(&app, "GET", "/api/users", Some(&boss), None).await;
    assert_eq!(bare.body["error"], "e2ee_required");
    let made = sealed_call(
        "POST",
        "/api/users".into(),
        &boss,
        Some(person("op", "operator")),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let op_id = made.body["id"].as_str().unwrap().to_owned();
    let made = sealed_call(
        "POST",
        "/api/users".into(),
        &boss,
        Some(person("view", "viewer")),
    )
    .await;
    let view_id = made.body["id"].as_str().unwrap().to_owned();
    let dup = sealed_call(
        "POST",
        "/api/users".into(),
        &boss,
        Some(person("op", "viewer")),
    )
    .await;
    assert_eq!(dup.body["error"], "email_taken");
    let mut weak = person("weak", "viewer");
    weak["password"] = json!("short");
    let refused = sealed_call("POST", "/api/users".into(), &boss, Some(weak)).await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);

    let op = sign_in("op@example.com", PASSWORD).await.cookie.unwrap();
    let view = sign_in("view@example.com", PASSWORD).await.cookie.unwrap();
    // Only an administrator sees or changes people.
    for cookie in [&op, &view] {
        assert_eq!(
            sealed_call("GET", "/api/users".into(), cookie, None)
                .await
                .status,
            StatusCode::FORBIDDEN
        );
        let made = sealed_call(
            "POST",
            "/api/users".into(),
            cookie,
            Some(person("x", "viewer")),
        )
        .await;
        assert_eq!(made.status, StatusCode::FORBIDDEN);
    }
    let listed = sealed_call("GET", "/api/users".into(), &boss, None).await;
    assert_eq!(listed.body.as_array().unwrap().len(), 3);
    assert!(!listed.body.to_string().contains("password"));

    // Not your own role, not a taken address, not another company's person.
    let me = listed
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["email"] == "a@example.com")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let edit =
        |name: &str, email: &str, role: &str| json!({ "name": name, "email": email, "role": role });
    let own = sealed_call(
        "PUT",
        format!("/api/users/{me}"),
        &boss,
        Some(edit("A", "a@example.com", "viewer")),
    )
    .await;
    assert_eq!(own.body["error"], "cannot_change_own_role");
    let taken = sealed_call(
        "PUT",
        format!("/api/users/{op_id}"),
        &boss,
        Some(edit("op", "view@example.com", "operator")),
    )
    .await;
    assert_eq!(taken.body["error"], "email_taken");
    dbm_server::create_tenant(&db, "acme", "Acme", "boss@acme.test", PASSWORD)
        .await
        .unwrap();
    let acme = sign_in("boss@acme.test", PASSWORD).await.cookie.unwrap();
    let foreign = sealed_call(
        "PUT",
        format!("/api/users/{op_id}"),
        &acme,
        Some(edit("op", "op@example.com", "admin")),
    )
    .await;
    assert_eq!(foreign.status, StatusCode::NOT_FOUND);
    let foreign = sealed_call("DELETE", format!("/api/users/{view_id}"), &acme, None).await;
    assert_eq!(foreign.status, StatusCode::NOT_FOUND);

    // A demotion is felt on the next request, without signing in again.
    let before = sealed_call("GET", "/api/auth/state".into(), &op, None).await;
    assert_eq!(before.body["user"]["role"], "operator");
    let demoted = sealed_call(
        "PUT",
        format!("/api/users/{op_id}"),
        &boss,
        Some(edit("op", "op@example.com", "viewer")),
    )
    .await;
    assert_eq!(demoted.status, StatusCode::NO_CONTENT);
    let after = sealed_call("GET", "/api/auth/state".into(), &op, None).await;
    assert_eq!(after.body["user"]["role"], "viewer");

    // A new password ends the other sessions; the old one stops working.
    let other = sign_in("view@example.com", PASSWORD).await.cookie.unwrap();
    let wrong = json!({ "current": "not-the-password", "new": "another-password-456" });
    let reply = sealed_call("POST", "/api/auth/password".into(), &view, Some(wrong)).await;
    assert_eq!(reply.body["error"], "wrong_password");
    let right = json!({ "current": PASSWORD, "new": "another-password-456" });
    let changed = sealed_call("POST", "/api/auth/password".into(), &view, Some(right)).await;
    assert_eq!(changed.status, StatusCode::NO_CONTENT);
    assert_eq!(
        sealed_call("GET", "/api/snapshots".into(), &other, None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        sign_in("view@example.com", PASSWORD).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        sign_in("view@example.com", "another-password-456")
            .await
            .status,
        StatusCode::OK
    );

    // Removed, a person is out of every session; nobody removes themselves.
    let myself = sealed_call("DELETE", format!("/api/users/{me}"), &boss, None).await;
    assert_eq!(myself.body["error"], "cannot_delete_self");
    let gone = sealed_call("DELETE", format!("/api/users/{view_id}"), &boss, None).await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT);
    assert_eq!(
        sealed_call("GET", "/api/snapshots".into(), &view, None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        sign_in("view@example.com", "another-password-456")
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );

    // The trail names who and what, never a password.
    let log = sealed_call("GET", "/api/audit".into(), &boss, None)
        .await
        .body
        .to_string();
    assert!(
        log.contains("user view@example.com") && log.contains("role viewer"),
        "{log}"
    );
    assert!(!log.contains(PASSWORD) && !log.contains("another-password-456"));
}

/// SSH tunnels and alert channels hold secrets: with payload encryption on they arrive sealed,
/// are never sent back, stay with the roles and plans that may use them, and with their company.
#[sqlx::test]
async fn tunnels_and_alert_channels_keep_their_secrets_with_payload_encryption_on(db: PgPool) {
    let world = Sealed::new(&db).await;
    let viewer =
        json!({ "name": "V", "email": "v@example.com", "password": PASSWORD, "role": "viewer" });
    world
        .call("POST", "/api/users", &world.owner, Some(viewer))
        .await;
    let operator =
        json!({ "name": "O", "email": "o@example.com", "password": PASSWORD, "role": "operator" });
    world
        .call("POST", "/api/users", &world.owner, Some(operator))
        .await;
    dbm_server::create_tenant(&db, "acme", "Acme", "boss@acme.test", PASSWORD)
        .await
        .unwrap();
    let viewer = world.sign_in("v@example.com").await;
    let operator = world.sign_in("o@example.com").await;
    let acme = world.sign_in("boss@acme.test").await;

    let tunnel = uuid::Uuid::new_v4().to_string();
    let tunnel_body = json!({ "id": tunnel, "name": "bastion", "agent_id": world.agent.id, "host": "bastion",
        "port": 22, "username": "backup", "auth": "password",
        "secret": sealed_for(&world.agent, &tunnel, "ssh", r#"{"password":"very-secret"}"#) });
    let channel = json!({ "name": "ops", "events": ["backup_failed"],
        "secret": { "kind": "telegram", "bot_token": "1:chat-token", "chat_id": "1" } });

    // In the clear nothing is answered; on the smallest plan neither feature is for sale yet.
    let bare = call(
        &world.app,
        "POST",
        "/api/ssh-configs",
        Some(&world.owner),
        Some(tunnel_body.clone()),
    )
    .await;
    assert_eq!(bare.body["error"], "e2ee_required");
    let bare = call(
        &world.app,
        "POST",
        "/api/notification-channels",
        Some(&world.owner),
        Some(channel.clone()),
    )
    .await;
    assert_eq!(bare.body["error"], "e2ee_required");
    dbm_server::set_tenant_plan(&db, "acme", "plus")
        .await
        .unwrap();

    // Tunnels: operators and up; bad input is refused with its code.
    let mut bad = tunnel_body.clone();
    bad["host"] = json!("-oProxyCommand=x");
    let reply = world
        .call("POST", "/api/ssh-configs", &world.owner, Some(bad))
        .await;
    assert_eq!(reply.body["error"], "host");
    let denied = world
        .call(
            "POST",
            "/api/ssh-configs",
            &viewer,
            Some(tunnel_body.clone()),
        )
        .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    let made = world
        .call(
            "POST",
            "/api/ssh-configs",
            &operator,
            Some(tunnel_body.clone()),
        )
        .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let path = format!("/api/ssh-configs/{tunnel}");
    let listed = world
        .call("GET", "/api/ssh-configs", &world.owner, None)
        .await;
    assert_eq!(listed.body.as_array().unwrap().len(), 1);
    assert!(
        !listed.body.to_string().contains("very-secret")
            && !listed.body.to_string().contains("secret")
    );
    let stored: Vec<u8> = sqlx::query_scalar("SELECT secret FROM ssh_configs")
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(!stored.windows(11).any(|w| w == b"very-secret"));
    let rename = json!({ "name": "jump" });
    assert_eq!(
        world
            .call("PUT", &path, &viewer, Some(rename.clone()))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        world
            .call("PUT", &path, &acme, Some(rename.clone()))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        world
            .call("PUT", &path, &operator, Some(rename))
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        world
            .call("POST", &format!("{path}/test"), &acme, None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        world.call("DELETE", &path, &acme, None).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        world.call("DELETE", &path, &viewer, None).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        world
            .call("GET", "/api/ssh-configs", &acme, None)
            .await
            .body,
        json!([])
    );

    // Alert channels: administrators only; the token is sealed and never read back.
    for cookie in [&viewer, &operator] {
        let denied = world
            .call(
                "POST",
                "/api/notification-channels",
                cookie,
                Some(channel.clone()),
            )
            .await;
        assert_eq!(denied.status, StatusCode::FORBIDDEN);
        assert_eq!(
            world
                .call("GET", "/api/notification-channels", cookie, None)
                .await
                .status,
            StatusCode::FORBIDDEN
        );
    }
    for (body, code) in [
        (
            json!({ "name": " ", "events": ["backup_failed"], "secret": channel["secret"] }),
            "name",
        ),
        (
            json!({ "name": "x", "events": [], "secret": channel["secret"] }),
            "events",
        ),
        (
            json!({ "name": "x", "events": ["nothing"], "secret": channel["secret"] }),
            "events",
        ),
        (
            json!({ "name": "x", "events": ["backup_failed"], "secret": { "kind": "telegram" } }),
            "secret",
        ),
    ] {
        let reply = world
            .call(
                "POST",
                "/api/notification-channels",
                &world.owner,
                Some(body),
            )
            .await;
        assert_eq!(reply.body["error"], code);
        assert!(!reply.body.to_string().contains("chat-token"));
    }
    let made = world
        .call(
            "POST",
            "/api/notification-channels",
            &world.owner,
            Some(channel),
        )
        .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let listed = world
        .call("GET", "/api/notification-channels", &world.owner, None)
        .await;
    let id = listed.body[0]["id"].as_str().unwrap().to_owned();
    assert!(!listed.body.to_string().contains("chat-token"));
    let stored: Vec<u8> = sqlx::query_scalar("SELECT secret FROM notification_channels")
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(!stored.windows(10).any(|w| w == b"chat-token"));
    let path = format!("/api/notification-channels/{id}");
    let keep = json!({ "name": "ops2", "events": ["backup_failed", "agent_offline"] });
    assert_eq!(
        world
            .call("PUT", &path, &world.owner, Some(keep.clone()))
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        world.call("PUT", &path, &acme, Some(keep)).await.status,
        StatusCode::NOT_FOUND
    );
    let broken =
        json!({ "name": "ops2", "events": ["backup_failed"], "secret": { "kind": "telegram" } });
    assert_eq!(
        world
            .call("PUT", &path, &world.owner, Some(broken))
            .await
            .body["error"],
        "secret"
    );
    assert_eq!(
        world
            .call("POST", &format!("{path}/test"), &acme, None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    // The test message goes nowhere here, and its error never carries the token.
    let tried = world
        .call("POST", &format!("{path}/test"), &world.owner, None)
        .await;
    assert_eq!(tried.status, StatusCode::OK);
    assert!(tried.body["error"].is_string());
    assert!(!tried.body.to_string().contains("chat-token"));
    assert_eq!(
        world.call("DELETE", &path, &acme, None).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        world.call("DELETE", &path, &world.owner, None).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        world
            .call(
                "DELETE",
                &format!("/api/ssh-configs/{tunnel}"),
                &world.owner,
                None
            )
            .await
            .status,
        StatusCode::NO_CONTENT
    );

    // The trail shows what changed, never a secret.
    let log = world
        .call("GET", "/api/audit", &world.owner, None)
        .await
        .body
        .to_string();
    assert!(
        log.contains("SSH tunnel") && log.contains("notification ops2"),
        "{log}"
    );
    assert!(!log.contains("very-secret") && !log.contains("chat-token"));
}

/// Database servers, storage and backup entries: with payload encryption on, secrets arrive
/// sealed and are never sent back, plan limits and roles hold, and each company sees its own.
#[sqlx::test]
async fn databases_storage_and_backup_entries_hold_with_payload_encryption_on(db: PgPool) {
    let world = Sealed::new(&db).await;
    let snapshot = world.backed_up().await;
    assert!(!snapshot.is_empty());
    for (name, role) in [("v", "viewer"), ("o", "operator")] {
        let user = json!({ "name": name, "email": format!("{name}@example.com"),
            "password": PASSWORD, "role": role });
        world
            .call("POST", "/api/users", &world.owner, Some(user))
            .await;
    }
    dbm_server::create_tenant(&db, "acme", "Acme", "boss@acme.test", PASSWORD)
        .await
        .unwrap();
    let viewer = world.sign_in("v@example.com").await;
    let operator = world.sign_in("o@example.com").await;
    let acme = world.sign_in("boss@acme.test").await;

    let servers = world
        .call("GET", "/api/database-servers", &world.owner, None)
        .await;
    let server = servers.body[0]["id"].as_str().unwrap().to_owned();
    let destinations = world
        .call("GET", "/api/destinations", &world.owner, None)
        .await;
    let destination = destinations.body[0]["id"].as_str().unwrap().to_owned();
    for listed in [&servers.body, &destinations.body] {
        assert!(!listed.to_string().contains("secret"));
    }

    let new_server = |id: &str, name: &str| {
        json!({ "id": id, "name": name, "agent_id": world.agent.id, "host": "db2", "port": 5432,
            "username": "u", "secret": sealed_for(&world.agent, id, "database", r#"{"password":"very-secret"}"#) })
    };
    let id = uuid::Uuid::new_v4().to_string();
    let extra = new_server(&id, "Reports");

    // In the clear nothing is answered; the smallest plan has no MongoDB and only S3.
    for (path, body) in [
        ("/api/database-servers", extra.clone()),
        ("/api/destinations", json!({})),
        ("/api/backups", json!({})),
    ] {
        let bare = call(&world.app, "POST", path, Some(&world.owner), Some(body)).await;
        assert_eq!(bare.body["error"], "e2ee_required", "{path}");
    }
    let mut mongo = extra.clone();
    mongo["engine"] = json!("elasticsearch");
    let sftp = |id: &str, kind: &str| {
        json!({ "id": id, "name": "files", "agent_id": world.agent.id, "endpoint": "host:22", "bucket": "b",
            "prefix": "p", "kind": kind, "username": "u",
            "secret": sealed_for(&world.agent, id, "destination", "{}") })
    };
    let other = uuid::Uuid::new_v4().to_string();

    // Bad input is refused with its code.
    for (field, value, code) in [
        ("engine", json!("oracle"), "engine"),
        ("host", json!("h".repeat(300)), "host"),
        ("ssl_mode", json!("bogus"), "ssl_mode"),
        ("name", json!(" "), "name"),
    ] {
        let mut bad = extra.clone();
        bad[field] = value;
        let reply = world
            .call("POST", "/api/database-servers", &world.owner, Some(bad))
            .await;
        assert_eq!(reply.body["error"], code, "{field}");
    }
    let reply = world
        .call(
            "POST",
            "/api/destinations",
            &world.owner,
            Some(sftp(&other, "gcs")),
        )
        .await;
    assert_eq!(reply.body["error"], "kind");

    // Roles and companies: viewers read, operators change, others never see them.
    let denied = world
        .call(
            "POST",
            "/api/database-servers",
            &viewer,
            Some(extra.clone()),
        )
        .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    let denied = world
        .call(
            "POST",
            "/api/destinations",
            &viewer,
            Some(sftp(&other, "s3")),
        )
        .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    let made = world
        .call("POST", "/api/database-servers", &operator, Some(extra))
        .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let stored: Vec<u8> =
        sqlx::query_scalar("SELECT secret FROM database_servers WHERE name = 'Reports'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(!stored.windows(11).any(|w| w == b"very-secret"));
    let made = world
        .call(
            "POST",
            "/api/destinations",
            &operator,
            Some(sftp(&other, "sftp")),
        )
        .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);

    let rename = json!({ "name": "Renamed" });
    for path in [
        format!("/api/database-servers/{id}"),
        format!("/api/destinations/{other}"),
    ] {
        assert_eq!(
            world
                .call("PUT", &path, &viewer, Some(rename.clone()))
                .await
                .status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            world
                .call("PUT", &path, &acme, Some(rename.clone()))
                .await
                .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            world.call("DELETE", &path, &viewer, None).await.status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            world.call("DELETE", &path, &acme, None).await.status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            world
                .call("POST", &format!("{path}/test"), &acme, None)
                .await
                .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            world
                .call("PUT", &path, &operator, Some(rename.clone()))
                .await
                .status,
            StatusCode::NO_CONTENT
        );
    }
    for path in ["/api/database-servers", "/api/destinations", "/api/backups"] {
        assert_eq!(
            world.call("GET", path, &acme, None).await.body,
            json!([]),
            "{path}"
        );
    }

    // New connection details replace the old ones; a tunnel change needs them again.
    let path = format!("/api/database-servers/{id}");
    let connection = |mode: &str| {
        json!({ "name": "Renamed", "connection": { "host": "db3", "port": 5433, "username": "w",
            "ssl_mode": mode, "secret": sealed_for(&world.agent, &id, "database", "{}") } })
    };
    let reply = world
        .call("PUT", &path, &world.owner, Some(connection("bogus")))
        .await;
    assert_eq!(reply.body["error"], "ssl_mode");
    let reply = world
        .call("PUT", &path, &world.owner, Some(connection("require")))
        .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);
    let tunnel = uuid::Uuid::new_v4().to_string();
    let made = world
        .call(
            "POST",
            "/api/ssh-configs",
            &world.owner,
            Some(json!({ "id": tunnel, "name": "bastion", "agent_id": world.agent.id, "host": "bastion",
                "port": 22, "username": "backup", "auth": "password",
                "secret": sealed_for(&world.agent, &tunnel, "ssh", "{}") })),
        )
        .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let reply = world
        .call(
            "PUT",
            &path,
            &world.owner,
            Some(json!({ "name": "Renamed", "ssh_config_id": tunnel })),
        )
        .await;
    assert_eq!(reply.body["error"], "tunnel_password");

    // Backups are found by their place: it cannot move while any exist, but keys can change.
    let path = format!("/api/destinations/{destination}");
    let storage = |bucket: &str| {
        json!({ "name": "minio", "connection": { "endpoint": "http://s3-new", "bucket": bucket,
            "prefix": "", "secret": sealed_for(&world.agent, &destination, "destination", "{}") } })
    };
    let reply = world
        .call("PUT", &path, &world.owner, Some(storage("elsewhere")))
        .await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(reply.body["error"], "has_snapshots");
    let reply = world
        .call("PUT", &path, &world.owner, Some(storage("b")))
        .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);

    // Entries: what to back up, how it is packed, when, and how long it is kept.
    let entry = |name: &str| {
        json!({ "name": name, "server_id": server, "database_name": "shop",
            "destination_id": destination, "compression": "zstd", "level": 3 })
    };
    let with = |name: &str, extra: Value| {
        let mut body = entry(name);
        for (key, value) in extra.as_object().unwrap() {
            body[key] = value.clone();
        }
        body
    };
    for (body, code) in [
        (with("x", json!({ "compression": "rar" })), "compression"),
        (with("x", json!({ "level": 99 })), "compression"),
        (with("x", json!({ "timezone": "Mars/Base" })), "timezone"),
        (
            with(
                "x",
                json!({ "retention_unit": "days", "retention_value": 0 }),
            ),
            "retention",
        ),
        (with("x", json!({ "retention_unit": "years" })), "retention"),
        (with("x", json!({ "database_name": "" })), "database_name"),
    ] {
        let reply = world
            .call("POST", "/api/backups", &world.owner, Some(body))
            .await;
        assert_eq!(reply.body["error"], code, "{code}");
    }
    let nightly = with(
        "weekly",
        json!({ "schedule": "0 3 * * *", "timezone": "Asia/Jakarta",
            "retention_unit": "days", "retention_value": 7 }),
    );
    assert_eq!(
        world
            .call("POST", "/api/backups", &viewer, Some(nightly.clone()))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        world
            .call("POST", "/api/backups", &acme, Some(nightly.clone()))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let made = world
        .call("POST", "/api/backups", &operator, Some(nightly.clone()))
        .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let listed = world.call("GET", "/api/backups", &world.owner, None).await;
    let weekly = listed
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "weekly")
        .unwrap();
    assert!(weekly["next_run_at"].is_string() && weekly["retention_value"] == 7);
    let weekly = weekly["id"].as_str().unwrap().to_owned();
    let path = format!("/api/backups/{weekly}");
    let changed = with(
        "weekly",
        json!({ "retention_unit": "days", "retention_value": 14 }),
    );
    assert_eq!(
        world
            .call("PUT", &path, &viewer, Some(changed.clone()))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        world
            .call("PUT", &path, &acme, Some(changed.clone()))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        world
            .call("PUT", &path, &operator, Some(changed))
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        world.call("DELETE", &path, &acme, None).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        world.call("DELETE", &path, &viewer, None).await.status,
        StatusCode::FORBIDDEN
    );

    // What entries use cannot be deleted from under them.
    for path in [
        format!("/api/database-servers/{server}"),
        format!("/api/destinations/{destination}"),
    ] {
        let reply = world.call("DELETE", &path, &world.owner, None).await;
        assert_eq!(reply.status, StatusCode::CONFLICT, "{path}");
        assert_eq!(reply.body["error"], "in_use");
    }
    assert_eq!(
        world.call("DELETE", &path, &world.owner, None).await.status,
        StatusCode::NO_CONTENT
    );

    // The trail shows what changed, never a secret.
    let log = world
        .call("GET", "/api/audit", &world.owner, None)
        .await
        .body
        .to_string();
    assert!(
        log.contains("database Renamed")
            && log.contains("destination Renamed")
            && log.contains("backup weekly"),
        "{log}"
    );
    assert!(!log.contains("very-secret"));
}

/// Incremental entries, their chain and a point-in-time restore: with payload encryption on they
/// keep the rules on who may follow what, what the agent is told, and which plan may restore.
#[sqlx::test]
async fn incremental_chains_hold_with_payload_encryption_on(db: PgPool) {
    let world = Sealed::new(&db).await;
    let w = &world;
    let viewer =
        json!({ "name": "V", "email": "v@example.com", "password": PASSWORD, "role": "viewer" });
    world
        .call("POST", "/api/users", &world.owner, Some(viewer))
        .await;
    dbm_server::create_tenant(&db, "acme", "Acme", "boss@acme.test", PASSWORD)
        .await
        .unwrap();
    let viewer = world.sign_in("v@example.com").await;
    let acme = world.sign_in("boss@acme.test").await;

    // A MySQL server with a full entry, which incremental entries may follow.
    let destination = world
        .call("GET", "/api/destinations", &world.owner, None)
        .await
        .body[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let server = uuid::Uuid::new_v4().to_string();
    let made = world
        .call(
            "POST",
            "/api/database-servers",
            &world.owner,
            Some(json!({ "id": server, "name": "shop-db", "engine": "mysql", "agent_id": world.agent.id,
                "host": "db", "port": 3306, "username": "u",
                "secret": sealed_for(&world.agent, &server, "database", "{}") })),
        )
        .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let full = json!({ "name": "full", "server_id": server, "database_name": "shop",
        "destination_id": destination, "compression": "zstd", "level": 3,
        "retention_unit": "days", "retention_value": 7 });
    world
        .call("POST", "/api/backups", &world.owner, Some(full.clone()))
        .await;
    let id_of = |name: &'static str| async move {
        let list = w.call("GET", "/api/backups", &w.owner, None).await;
        list.body
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["name"] == name)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let base = id_of("full").await;
    let nightly = id_of("nightly").await;

    let follow =
        |name: &str, base: &str| json!({ "name": name, "base_id": base, "schedule": "0 * * * *" });
    let bare = call(
        &world.app,
        "POST",
        "/api/backups",
        Some(&world.owner),
        Some(follow("inc", &base)),
    )
    .await;
    assert_eq!(bare.body["error"], "e2ee_required");
    let denied = world
        .call("POST", "/api/backups", &viewer, Some(follow("inc", &base)))
        .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    let denied = world
        .call("POST", "/api/backups", &acme, Some(follow("inc", &base)))
        .await;
    assert_eq!(denied.body["error"], "base");
    // Only a full entry of an engine that keeps a log can be followed.
    let reply = world
        .call(
            "POST",
            "/api/backups",
            &world.owner,
            Some(follow("x", &nightly)),
        )
        .await;
    assert_eq!(reply.body["error"], "base");
    let made = world
        .call(
            "POST",
            "/api/backups",
            &world.owner,
            Some(follow("inc", &base)),
        )
        .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let inc = id_of("inc").await;
    let reply = world
        .call(
            "POST",
            "/api/backups",
            &world.owner,
            Some(follow("y", &inc)),
        )
        .await;
    assert_eq!(reply.body["error"], "base");

    // The followed entry keeps to what chains can express and stays while followed.
    let path = format!("/api/backups/{base}");
    let mut gfs = full.clone();
    gfs["retention_unit"] = json!("gfs");
    gfs["keep_daily"] = json!(3);
    let reply = world.call("PUT", &path, &world.owner, Some(gfs)).await;
    assert_eq!(reply.body["error"], "retention_chain");
    let reply = world.call("DELETE", &path, &world.owner, None).await;
    assert_eq!(reply.body["error"], "in_use");
    let path = format!("/api/backups/{inc}");
    let renamed = json!({ "name": "inc2", "base_id": base, "schedule": "30 * * * *" });
    assert_eq!(
        world
            .call("PUT", &path, &viewer, Some(renamed.clone()))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        world
            .call("PUT", &path, &acme, Some(renamed.clone()))
            .await
            .status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        world
            .call("PUT", &path, &world.owner, Some(renamed))
            .await
            .status,
        StatusCode::NO_CONTENT
    );

    // What the agent is told: the first run takes the full backup, later ones the log since.
    let finish = |extra: Value| async move {
        let claimed = w.as_agent("/api/agent/jobs/claim", json!({})).await;
        let job = claimed.body["job"].clone();
        assert!(!job.is_null(), "a job is waiting");
        let mut done = json!({ "id": job["id"], "lease": job["lease"], "bytes": 10, "logs": [],
            "error": null, "sha256": "a".repeat(64) });
        for (key, value) in extra.as_object().unwrap() {
            done[key] = value.clone();
        }
        let reply = w.as_agent("/api/agent/jobs/finish", done).await;
        assert_eq!(reply.status, StatusCode::NO_CONTENT);
        job["task"].clone()
    };
    let run = format!("/api/backups/{inc}/run");
    world.call("POST", &run, &world.owner, None).await;
    let task = finish(json!({ "manifest": "m0", "position_to": "s|bin.1|100" })).await;
    assert_eq!(
        (task["track"].as_bool(), task["since"].as_str()),
        (Some(true), None)
    );
    world.call("POST", &run, &world.owner, None).await;
    let task = finish(
        json!({ "manifest": "m1", "position_from": "s|bin.1|100", "position_to": "s|bin.1|200" }),
    )
    .await;
    assert_eq!(
        (task["track"].as_bool(), task["since"].as_str()),
        (Some(false), Some("s|bin.1|100"))
    );
    assert!(
        task["object_key"]
            .as_str()
            .unwrap()
            .ends_with(".binlog.zst.age")
    );

    // The parent stays while something continues it.
    let snapshots = world
        .call("GET", "/api/snapshots", &world.owner, None)
        .await;
    let rows = snapshots.body["items"].as_array().unwrap().clone();
    let (increment, first) = (&rows[0], &rows[1]);
    assert_eq!(increment["parent_id"], first["id"]);
    let reply = world
        .call(
            "DELETE",
            &format!("/api/snapshots/{}", first["id"].as_str().unwrap()),
            &world.owner,
            None,
        )
        .await;
    assert_eq!(reply.body["error"], "has_increments");

    // Point in time: not past the chain, and the agent gets the base and the logs to replay.
    let restore = format!(
        "/api/snapshots/{}/restore",
        increment["id"].as_str().unwrap()
    );
    let late =
        json!({ "server_id": server, "database_name": "copy", "until": "2999-01-01T00:00:00Z" });
    assert_eq!(
        world
            .call("POST", &restore, &world.owner, Some(late))
            .await
            .body["error"],
        "until"
    );
    let at =
        json!({ "server_id": server, "database_name": "copy", "until": increment["created_at"] });
    assert_eq!(
        world
            .call("POST", &restore, &viewer, Some(at.clone()))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        world
            .call("POST", &restore, &acme, Some(at.clone()))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let reply = world
        .call("POST", &restore, &world.owner, Some(at.clone()))
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let task = finish(json!({})).await;
    assert_eq!(task["position"], "s|bin.1|100");
    assert_eq!(task["object_key"], first["object_key"]);
    assert_eq!(task["increments"].as_array().unwrap().len(), 1);

    let log = world
        .call("GET", "/api/audit", &world.owner, None)
        .await
        .body
        .to_string();
    assert!(log.contains("incremental backup inc"), "{log}");
}

/// What the scheduler starts and expires runs through the same sealed agent channel: a missed
/// schedule is made up once, old backups go oldest first, and the newest stays however old.
#[sqlx::test]
async fn schedules_and_expiry_work_with_payload_encryption_on(db: PgPool) {
    let world = Sealed::new(&db).await;
    let state = state_for(db.clone(), true, world.key.clone());

    // A missed schedule is made up once, and what the agent is told about the database stays sealed.
    sqlx::query(
        "UPDATE backup_configs SET schedule = '0 1 * * *', next_run_at = now() - interval '3 days'",
    )
    .execute(&db)
    .await
    .unwrap();
    state.schedule_once().await;
    state.schedule_once().await;
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM jobs WHERE created_by = 'schedule'"
        )
        .await,
        1
    );
    let claimed = world.as_agent("/api/agent/jobs/claim", json!({})).await;
    let job = &claimed.body["job"];
    assert!(job["task"]["database"]["data"].is_string(), "{job}");
    let done = json!({ "id": job["id"], "lease": job["lease"], "bytes": 10, "logs": [], "error": null,
        "sha256": "a".repeat(64) });
    assert_eq!(
        world.as_agent("/api/agent/jobs/finish", done).await.status,
        StatusCode::NO_CONTENT
    );
    let next: bool = sqlx::query_scalar("SELECT next_run_at > now() FROM backup_configs")
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(next, "the next run is in the future");

    // Two more by hand, then everything is past its time: the newest stays, the rest go.
    world.backed_up().await;
    let newest = world.backed_up().await;
    assert_eq!(count(&db, "SELECT count(*) FROM snapshots").await, 3);
    sqlx::query("UPDATE snapshots SET expires_at = now() - interval '1 day'")
        .execute(&db)
        .await
        .unwrap();
    state.schedule_once().await;
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM jobs WHERE kind = 'delete_snapshot'"
        )
        .await,
        2
    );
    for _ in 0..2 {
        let claimed = world.as_agent("/api/agent/jobs/claim", json!({})).await;
        let job = &claimed.body["job"];
        assert!(job["task"]["object_key"].is_string(), "{job}");
        let done = json!({ "id": job["id"], "lease": job["lease"], "bytes": 0, "logs": [], "error": null });
        assert_eq!(
            world.as_agent("/api/agent/jobs/finish", done).await.status,
            StatusCode::NO_CONTENT
        );
    }
    let left = world
        .call("GET", "/api/snapshots", &world.owner, None)
        .await;
    let items = left.body["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], newest.as_str());
    state.schedule_once().await;
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM jobs WHERE kind = 'delete_snapshot'"
        )
        .await,
        2,
        "the newest stays, however old"
    );

    // The trail names who did it and never carries a secret.
    let log = world
        .call("GET", "/api/audit", &world.owner, None)
        .await
        .body
        .to_string();
    assert!(
        log.contains("(retention)") && log.contains("system"),
        "{log}"
    );
}

/// Rotation by day and a chain that expires as a whole, both started by the scheduler and
/// carried out through the sealed agent channel.
#[sqlx::test]
async fn rotation_and_chain_expiry_work_with_payload_encryption_on(db: PgPool) {
    let world = Sealed::new(&db).await;
    let w = &world;
    let state = state_for(db.clone(), true, world.key.clone());
    let finish = || async move {
        let claimed = w.as_agent("/api/agent/jobs/claim", json!({})).await;
        let job = claimed.body["job"].clone();
        assert!(!job.is_null(), "a job is waiting");
        let done = json!({ "id": job["id"], "lease": job["lease"], "bytes": 10, "logs": [], "error": null,
            "sha256": "a".repeat(64) });
        assert_eq!(
            w.as_agent("/api/agent/jobs/finish", done).await.status,
            StatusCode::NO_CONTENT
        );
    };
    let deleting = || async {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT snapshot_id::text FROM jobs WHERE kind = 'delete_snapshot' ORDER BY snapshot_id",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        ids
    };

    // Keep the newest of each of the last 2 days: four backups on four days lose the older two.
    let entry = json!({ "name": "nightly", "server_id": world.call("GET", "/api/database-servers", &world.owner, None).await.body[0]["id"],
        "database_name": "shop", "destination_id": world.call("GET", "/api/destinations", &world.owner, None).await.body[0]["id"],
        "compression": "zstd", "level": 3, "retention_unit": "gfs", "keep_daily": 2 });
    let path = format!("/api/backups/{}", world.backup);
    let reply = world.call("PUT", &path, &world.owner, Some(entry)).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);
    let mut ids = Vec::new();
    for _ in 0..4 {
        ids.push(world.backed_up().await);
    }
    for (age, id) in ids.iter().rev().enumerate() {
        sqlx::query("UPDATE snapshots SET created_at = now() - make_interval(days => $2) WHERE id = $1::uuid")
            .bind(id)
            .bind(age as i32)
            .execute(&db)
            .await
            .unwrap();
    }
    // Backups from before the retention was last changed are left alone.
    sqlx::query("UPDATE snapshots SET verified_at = now()")
        .execute(&db)
        .await
        .unwrap(); // keep the integrity check out of this test
    state.schedule_once().await;
    assert!(deleting().await.is_empty());
    sqlx::query("UPDATE backup_configs SET retention_since = now() - interval '1 year'")
        .execute(&db)
        .await
        .unwrap();
    state.schedule_once().await;
    let mut gone: Vec<String> = ids[..2].to_vec();
    gone.sort();
    assert_eq!(deleting().await, gone, "the two oldest go");
    // Neither rotation nor another round touches the newest two.
    state.schedule_once().await;
    assert_eq!(deleting().await.len(), 2);
    finish().await;
    finish().await;
    assert_eq!(count(&db, "SELECT count(*) FROM snapshots").await, 2);

    // A chain goes as a whole, newest link first, and only when all of it has expired.
    let destination = world
        .call("GET", "/api/destinations", &world.owner, None)
        .await
        .body[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let server = uuid::Uuid::new_v4().to_string();
    let made = world
        .call(
            "POST",
            "/api/database-servers",
            &world.owner,
            Some(json!({ "id": server, "name": "shop-db", "engine": "mysql", "agent_id": world.agent.id,
                "host": "db", "port": 3306, "username": "u",
                "secret": sealed_for(&world.agent, &server, "database", "{}") })),
        )
        .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let full = json!({ "name": "full", "server_id": server, "database_name": "shop",
        "destination_id": destination, "compression": "zstd", "level": 3,
        "retention_unit": "days", "retention_value": 7 });
    world
        .call("POST", "/api/backups", &world.owner, Some(full))
        .await;
    let list = world.call("GET", "/api/backups", &world.owner, None).await;
    let base = list
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "full")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let made = world
        .call(
            "POST",
            "/api/backups",
            &world.owner,
            Some(json!({ "name": "inc", "base_id": base, "schedule": "0 * * * *" })),
        )
        .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let list = world.call("GET", "/api/backups", &world.owner, None).await;
    let inc = list
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "inc")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    for extra in [
        json!({ "manifest": "m0", "position_to": "s|bin.1|100" }),
        json!({ "manifest": "m1", "position_from": "s|bin.1|100", "position_to": "s|bin.1|200" }),
    ] {
        world
            .call(
                "POST",
                &format!("/api/backups/{inc}/run"),
                &world.owner,
                None,
            )
            .await;
        let claimed = world.as_agent("/api/agent/jobs/claim", json!({})).await;
        let job = &claimed.body["job"];
        let mut done = json!({ "id": job["id"], "lease": job["lease"], "bytes": 10, "logs": [],
            "error": null, "sha256": "a".repeat(64) });
        for (key, value) in extra.as_object().unwrap() {
            done[key] = value.clone();
        }
        assert_eq!(
            world.as_agent("/api/agent/jobs/finish", done).await.status,
            StatusCode::NO_CONTENT
        );
    }
    // A newer full backup of the same database, so this chain is not the newest.
    world
        .call(
            "POST",
            &format!("/api/backups/{base}/run"),
            &world.owner,
            None,
        )
        .await;
    finish().await;
    sqlx::query("DELETE FROM jobs WHERE kind = 'delete_snapshot'")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE snapshots SET created_at = created_at - interval '10 days' WHERE manifest IN ('m0', 'm1')")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE snapshots SET expires_at = now() - interval '1 day' WHERE manifest = 'm0'")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE snapshots SET verified_at = now()")
        .execute(&db)
        .await
        .unwrap(); // keep the integrity check out of this test
    state.schedule_once().await;
    assert!(
        deleting().await.is_empty(),
        "one expired link keeps the chain"
    );
    sqlx::query("UPDATE snapshots SET expires_at = now() - interval '1 day' WHERE manifest = 'm1'")
        .execute(&db)
        .await
        .unwrap();
    state.schedule_once().await;
    let newest: String = sqlx::query_scalar("SELECT id::text FROM snapshots WHERE manifest = 'm1'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(deleting().await, [newest], "the newest link goes first");
    finish().await;
    state.schedule_once().await;
    finish().await;
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM snapshots WHERE manifest IN ('m0', 'm1')"
        )
        .await,
        0
    );
}

/// A restore goes only where the agent that holds the storage can reach: with payload
/// encryption on, a server on another agent, of another engine or another company is refused.
#[sqlx::test]
async fn restores_stay_with_their_agent_and_company_with_payload_encryption_on(db: PgPool) {
    let world = Sealed::new(&db).await;
    let snapshot = world.backed_up().await;
    let viewer =
        json!({ "name": "V", "email": "v@example.com", "password": PASSWORD, "role": "viewer" });
    world
        .call("POST", "/api/users", &world.owner, Some(viewer))
        .await;
    dbm_server::create_tenant(&db, "acme", "Acme", "boss@acme.test", PASSWORD)
        .await
        .unwrap();
    let viewer = world.sign_in("v@example.com").await;
    let acme = world.sign_in("boss@acme.test").await;

    // A second agent with its own database server, and a MySQL server on the first.
    let token = world
        .call(
            "POST",
            "/api/agents/tokens",
            &world.owner,
            Some(json!({ "name": "a2" })),
        )
        .await;
    let keys = Keypair::generate();
    let enroll = json!({ "token": token.body["token"], "version": "1", "public_key": e2ee::encode(&keys.public) });
    let enrolled = encrypted(
        &world.app,
        &world.key,
        "POST",
        "/api/agent/enroll",
        None,
        Some(enroll),
    )
    .await;
    let second = Agent {
        id: enrolled.body["agent_id"].as_str().unwrap().into(),
        bearer: format!("Bearer {}", enrolled.body["secret"].as_str().unwrap()),
        keys,
    };
    let mut ids = Vec::new();
    for (name, engine, agent) in [
        ("far", "postgresql", &second),
        ("mysql", "mysql", &world.agent),
        ("near", "postgresql", &world.agent),
    ] {
        let id = uuid::Uuid::new_v4().to_string();
        let made = world
            .call(
                "POST",
                "/api/database-servers",
                &world.owner,
                Some(json!({ "id": id, "name": name, "engine": engine, "agent_id": agent.id, "host": "db",
                    "port": 5432, "username": "u", "secret": sealed_for(agent, &id, "database", "{}") })),
            )
            .await;
        assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
        ids.push(id);
    }
    let [far, mysql, near]: [String; 3] = ids.try_into().unwrap();

    let restore = format!("/api/snapshots/{snapshot}/restore");
    let to =
        |server: &str, database: &str| json!({ "server_id": server, "database_name": database });
    let bare = call(
        &world.app,
        "POST",
        &restore,
        Some(&world.owner),
        Some(to(&near, "copy")),
    )
    .await;
    assert_eq!(bare.body["error"], "e2ee_required");
    for (server, database, code) in [
        (&far, "copy", "different_agent"),
        (&mysql, "copy", "different_engine"),
        (&near, "bad name;", "database_name"),
    ] {
        let reply = world
            .call("POST", &restore, &world.owner, Some(to(server, database)))
            .await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{code}");
        assert_eq!(reply.body["error"], code);
    }
    let until =
        json!({ "server_id": near, "database_name": "copy", "until": "2999-01-01T00:00:00Z" });
    let reply = world
        .call("POST", &restore, &world.owner, Some(until))
        .await;
    assert_eq!(reply.body["error"], "until");
    assert_eq!(
        world
            .call(
                "POST",
                &restore,
                &world.owner,
                Some(to(&uuid::Uuid::new_v4().to_string(), "copy"))
            )
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        world
            .call("POST", &restore, &viewer, Some(to(&near, "copy")))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    // Another company sees neither the snapshot nor, with its own, the other's servers.
    assert_eq!(
        world
            .call("POST", &restore, &acme, Some(to(&near, "copy")))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        count(&db, "SELECT count(*) FROM jobs WHERE kind = 'restore'").await,
        0
    );

    // A backup entry cannot join storage and a server of different agents either.
    let destination = world
        .call("GET", "/api/destinations", &world.owner, None)
        .await
        .body[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let entry = json!({ "name": "split", "server_id": far, "database_name": "shop",
        "destination_id": destination, "compression": "zstd", "level": 3 });
    let reply = world
        .call("POST", "/api/backups", &world.owner, Some(entry))
        .await;
    assert_eq!(reply.body["error"], "different_agent");

    // Where it fits, only the agent that holds the storage is asked.
    let made = world
        .call("POST", &restore, &world.owner, Some(to(&near, "copy")))
        .await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.body);
    let claimed = world.as_agent("/api/agent/jobs/claim", json!({})).await;
    let task = &claimed.body["job"]["task"];
    assert!(task["object_key"].is_string(), "{}", claimed.body);
    let other = as_agent_of(&world, &second, "/api/agent/jobs/claim").await;
    assert!(other.body["job"].is_null(), "the other agent gets nothing");

    let log = world
        .call("GET", "/api/audit", &world.owner, None)
        .await
        .body
        .to_string();
    assert!(log.contains("near/copy"), "{log}");
}

async fn as_agent_of(world: &Sealed, agent: &Agent, path: &str) -> Reply {
    sealed(
        &world.app,
        &world.key,
        "POST",
        path,
        now(),
        &agent.bearer,
        b"{}",
        None,
    )
    .await
    .0
}

/// The front page, the job list and the bell with payload encryption on: they answer only in
/// sealed form, show each company its own, and cancelling stays with operators.
#[sqlx::test]
async fn dashboard_jobs_and_bell_hold_with_payload_encryption_on(db: PgPool) {
    let world = Sealed::new(&db).await;
    world.backed_up().await;
    let viewer =
        json!({ "name": "V", "email": "v@example.com", "password": PASSWORD, "role": "viewer" });
    world
        .call("POST", "/api/users", &world.owner, Some(viewer))
        .await;
    dbm_server::create_tenant(&db, "acme", "Acme", "boss@acme.test", PASSWORD)
        .await
        .unwrap();
    let viewer = world.sign_in("v@example.com").await;
    let acme = world.sign_in("boss@acme.test").await;
    // One backup waits for the agent.
    let run = format!("/api/backups/{}/run", world.backup);
    let queued = world.call("POST", &run, &world.owner, None).await;
    assert_eq!(queued.status, StatusCode::OK, "{}", queued.body);
    let waiting = queued.body["job_id"].as_str().unwrap().to_owned();

    for path in [
        "/api/jobs",
        "/api/dashboard?timezone=UTC",
        "/api/notifications/read",
    ] {
        let bare = call(&world.app, "GET", path, Some(&world.owner), None).await;
        assert_eq!(bare.body["error"], "e2ee_required", "{path}");
    }

    // The list: everyone in the company reads it, filters narrow it, others see nothing.
    let all = world.call("GET", "/api/jobs", &viewer, None).await;
    assert_eq!(
        all.body["items"].as_array().unwrap().len(),
        2,
        "{}",
        all.body
    );
    let only = world
        .call("GET", "/api/jobs?status=pending", &world.owner, None)
        .await;
    assert_eq!(only.body["items"].as_array().unwrap().len(), 1);
    assert_eq!(only.body["items"][0]["id"], waiting.as_str());
    let past = world
        .call(
            "GET",
            "/api/jobs?to=2000-01-01T00:00:00Z",
            &world.owner,
            None,
        )
        .await;
    assert_eq!(past.body["items"], json!([]));
    let older = world
        .call(
            "GET",
            &format!("/api/jobs?before={waiting}"),
            &world.owner,
            None,
        )
        .await;
    assert_eq!(older.body["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        world.call("GET", "/api/jobs", &acme, None).await.body["items"],
        json!([])
    );
    let detail = world
        .call("GET", &format!("/api/jobs/{waiting}"), &viewer, None)
        .await;
    assert_eq!(detail.status, StatusCode::OK);
    assert!(detail.body["logs"].is_array());
    assert_eq!(
        world
            .call("GET", &format!("/api/jobs/{waiting}"), &acme, None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );

    // Cancelling is for operators of the same company, and only while it has not finished.
    let cancel = format!("/api/jobs/{waiting}/cancel");
    assert_eq!(
        world.call("POST", &cancel, &viewer, None).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        world.call("POST", &cancel, &acme, None).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        world.call("POST", &cancel, &world.owner, None).await.status,
        StatusCode::NO_CONTENT
    );
    let after = world
        .call("GET", &format!("/api/jobs/{waiting}"), &world.owner, None)
        .await;
    assert_eq!(after.body["status"], "cancelled");
    assert_eq!(
        world.call("POST", &cancel, &world.owner, None).await.status,
        StatusCode::NOT_FOUND
    );

    // The front page counts the company's own work and bad input is refused.
    let page = world
        .call("GET", "/api/dashboard?timezone=Asia/Jakarta", &viewer, None)
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(page.body["completed_24h"], 1);
    assert_eq!(page.body["jobs"].as_array().unwrap().len(), 2);
    assert_eq!(page.body["agents"].as_array().unwrap().len(), 1);
    let bad = world
        .call(
            "GET",
            "/api/dashboard?timezone=Mars/Base",
            &world.owner,
            None,
        )
        .await;
    assert_eq!(bad.body["error"], "timezone");
    let theirs = world
        .call("GET", "/api/dashboard?timezone=UTC", &acme, None)
        .await;
    assert_eq!(theirs.body["completed_24h"], 0);
    assert_eq!(theirs.body["jobs"], json!([]));
    assert_eq!(theirs.body["agents"], json!([]));

    // The bell remembers how far each person has read; it never goes back or into the future.
    let now = time::OffsetDateTime::now_utc();
    let at = |t: time::OffsetDateTime| json!({ "read_at": t.format(&time::format_description::well_known::Rfc3339).unwrap() });
    let first = world
        .call("GET", "/api/notifications/read", &viewer, None)
        .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let future = world
        .call(
            "POST",
            "/api/notifications/read",
            &viewer,
            Some(at(now + time::Duration::days(30))),
        )
        .await;
    let marked = time::OffsetDateTime::parse(
        future.body["read_at"].as_str().unwrap(),
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    assert!(
        marked <= time::OffsetDateTime::now_utc(),
        "not in the future"
    );
    let back = world
        .call(
            "POST",
            "/api/notifications/read",
            &viewer,
            Some(at(now - time::Duration::days(30))),
        )
        .await;
    assert_eq!(
        back.body["read_at"], future.body["read_at"],
        "never goes back"
    );
    let other = world
        .call("GET", "/api/notifications/read", &world.owner, None)
        .await;
    assert_ne!(
        other.body["read_at"], future.body["read_at"],
        "each person has their own"
    );
    let log = world
        .call("GET", "/api/audit", &world.owner, None)
        .await
        .body
        .to_string();
    assert!(log.contains("cancel job for"), "{log}");
}

/// The last routes and corners that only had plain-text tests: signing out, the schedule
/// preview, the audit download, jobs of a silent agent and a long job list.
#[sqlx::test]
async fn the_remaining_routes_hold_with_payload_encryption_on(db: PgPool) {
    let world = Sealed::new(&db).await;
    let operator =
        json!({ "name": "O", "email": "o@example.com", "password": PASSWORD, "role": "operator" });
    world
        .call("POST", "/api/users", &world.owner, Some(operator))
        .await;
    dbm_server::create_tenant(&db, "acme", "Acme", "boss@acme.test", PASSWORD)
        .await
        .unwrap();
    let operator = world.sign_in("o@example.com").await;

    // Signing out ends that session only.
    let other = world.sign_in("a@example.com").await;
    assert_eq!(
        world.call("GET", "/api/agents", &other, None).await.status,
        StatusCode::OK
    );
    let bare = call(&world.app, "POST", "/api/auth/logout", Some(&other), None).await;
    assert_eq!(bare.body["error"], "e2ee_required");
    assert_eq!(
        world
            .call("POST", "/api/auth/logout", &other, None)
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        world.call("GET", "/api/agents", &other, None).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        world
            .call("GET", "/api/agents", &world.owner, None)
            .await
            .status,
        StatusCode::OK
    );

    // The schedule preview shows the next three runs, and refuses what is not a schedule.
    let preview = "/api/schedule/preview?schedule=0+1+*+*+*&timezone=UTC";
    let bare = call(&world.app, "GET", preview, Some(&world.owner), None).await;
    assert_eq!(bare.body["error"], "e2ee_required");
    let runs = world.call("GET", preview, &operator, None).await;
    assert_eq!(
        runs.body["runs"].as_array().unwrap().len(),
        3,
        "{}",
        runs.body
    );
    let bad = world
        .call(
            "GET",
            "/api/schedule/preview?schedule=every+day&timezone=UTC",
            &operator,
            None,
        )
        .await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        world
            .call(
                "GET",
                "/api/schedule/preview?schedule=0+1+*+*+*&timezone=UTC",
                "dbm_session=none",
                None
            )
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );

    // The audit download: administrators on a plan with export, in pages, logged once.
    sqlx::query(
        "INSERT INTO audit_logs (user_name, action, target, ip, ok, tenant_id)
         SELECT 'x', 'create', 'line ' || n, '1.1.1.1', true, (SELECT id FROM tenants WHERE slug = 'default')
         FROM generate_series(1, 600) n",
    )
    .execute(&db)
    .await
    .unwrap();
    let bare = call(
        &world.app,
        "GET",
        "/api/audit/export",
        Some(&world.owner),
        None,
    )
    .await;
    assert_eq!(bare.body["error"], "e2ee_required");
    assert_eq!(
        world
            .call("GET", "/api/audit/export", &operator, None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    let first = world
        .call("GET", "/api/audit/export", &world.owner, None)
        .await;
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(first.body["items"].as_array().unwrap().len(), 500);
    let next = first.body["next"].as_i64().unwrap();
    let second = world
        .call(
            "GET",
            &format!("/api/audit/export?before={next}"),
            &world.owner,
            None,
        )
        .await;
    assert!(second.body["items"].as_array().unwrap().len() > 100 && second.body["next"].is_null());
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM audit_logs WHERE action = 'download' AND target = 'audit log'"
        )
        .await,
        1
    );

    // A job whose agent went silent is failed, not retried, and its lease no longer counts.
    world
        .call(
            "POST",
            &format!("/api/backups/{}/run", world.backup),
            &world.owner,
            None,
        )
        .await;
    let claimed = world.as_agent("/api/agent/jobs/claim", json!({})).await;
    let job = claimed.body["job"].clone();
    assert!(!job.is_null());
    sqlx::query(
        "UPDATE jobs SET lease_expires_at = now() - interval '1 minute' WHERE status = 'running'",
    )
    .execute(&db)
    .await
    .unwrap();
    let stale = world
        .call(
            "GET",
            &format!("/api/jobs/{}", job["id"].as_str().unwrap()),
            &world.owner,
            None,
        )
        .await;
    assert_eq!(stale.body["status"], "failed", "{}", stale.body);
    assert_eq!(stale.body["error"], "the agent stopped responding");
    let done = json!({ "id": job["id"], "lease": job["lease"], "bytes": 10, "logs": [], "error": null,
        "sha256": "a".repeat(64) });
    let late = world.as_agent("/api/agent/jobs/finish", done).await;
    assert_ne!(late.status, StatusCode::NO_CONTENT, "{}", late.body);
    assert_eq!(count(&db, "SELECT count(*) FROM snapshots").await, 0);

    // A long list comes in pages of a hundred that follow the cursor to the end.
    sqlx::query(
        "INSERT INTO jobs (kind, agent_id, target, created_by, status, tenant_id, finished_at)
         SELECT 'test_database', a.id, 't' || n, 'x', 'completed', a.tenant_id, now()
         FROM agents a, generate_series(1, 150) n WHERE a.tenant_id = (SELECT id FROM tenants WHERE slug = 'default')",
    )
    .execute(&db)
    .await
    .unwrap();
    let total = count(&db, "SELECT count(*) FROM jobs").await as usize;
    let page = world.call("GET", "/api/jobs", &world.owner, None).await;
    assert_eq!(page.body["items"].as_array().unwrap().len(), 100);
    let mut seen = 100;
    let mut cursor = page.body["next"].as_str().map(str::to_owned);
    while let Some(before) = cursor {
        let page = world
            .call(
                "GET",
                &format!("/api/jobs?before={before}"),
                &world.owner,
                None,
            )
            .await;
        seen += page.body["items"].as_array().unwrap().len();
        cursor = page.body["next"].as_str().map(str::to_owned);
    }
    assert_eq!(seen, total, "every job is reached exactly once");
}

const DAY: i64 = 86_400;

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn user(email: &str, role: &str) -> Value {
    json!({ "name": "U", "email": email, "password": PASSWORD, "role": role })
}

/// Self-hosted: no key means Community; a key opens its edition, warns before it ends, is
/// honoured for a grace period after, and only the first team's administrators change it.
#[sqlx::test]
async fn the_license_key_decides_the_edition(db: PgPool) {
    use dbm_shared::plan::Edition;
    let app = build_as(db.clone(), None, false, Keypair::generate(), false);
    let cookie = admin(&app).await;
    let license = |cookie: &str| {
        let cookie = cookie.to_owned();
        let app = app.clone();
        async move { call(&app, "GET", "/api/license", Some(&cookie), None).await }
    };
    let put = |key: String| {
        let (app, cookie) = (app.clone(), cookie.clone());
        async move {
            let body = json!({ "key": key });
            call(&app, "PUT", "/api/license", Some(&cookie), Some(body)).await
        }
    };

    let shown = license(&cookie).await;
    assert_eq!(
        shown.body,
        json!({ "edition": "community", "license": null })
    );
    let plan = call(&app, "GET", "/api/plan", Some(&cookie), None).await;
    assert_eq!(plan.body["plan"], Value::Null);
    assert_eq!(plan.body["license"]["edition"], "community");
    assert_eq!(plan.body["limits"]["users"], 3);

    // Community: three people, no audit export.
    for email in ["o1@example.com", "o2@example.com"] {
        let made = call(
            &app,
            "POST",
            "/api/users",
            Some(&cookie),
            Some(user(email, "operator")),
        )
        .await;
        assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    }
    let more = user("o3@example.com", "operator");
    is_plan_limit(
        &call(
            &app,
            "POST",
            "/api/users",
            Some(&cookie),
            Some(more.clone()),
        )
        .await,
        "plan_users",
    );
    is_plan_limit(
        &call(&app, "GET", "/api/audit/export", Some(&cookie), None).await,
        "plan_audit_export",
    );

    // Keys that are not the vendor's, junk, a Community key and an ended key are refused.
    let (other, _) = dbm_shared::license::generate().unwrap();
    let foreign = dbm_shared::license::sign(
        &other,
        &dbm_shared::license::License {
            id: uuid::Uuid::new_v4(),
            customer: "X".into(),
            edition: Edition::Enterprise,
            issued_at: 0,
            expires_at: NEVER,
        },
    )
    .unwrap();
    for (key, code) in [
        (foreign, "license_invalid"),
        ("dbm1.junk".to_owned(), "license_invalid"),
        (license_key(Edition::Community, NEVER), "license_edition"),
        (
            license_key(Edition::Starter, unix_now() - 15 * DAY),
            "license_expired",
        ),
    ] {
        let reply = put(key).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{code}");
        assert_eq!(reply.body["error"], code);
    }

    // Only an administrator of the first team.
    let operator = login(&app, "o1@example.com", PASSWORD)
        .await
        .cookie
        .unwrap();
    let starter = license_key(Edition::Starter, unix_now() + 365 * DAY);
    let denied = call(
        &app,
        "PUT",
        "/api/license",
        Some(&operator),
        Some(json!({ "key": starter })),
    )
    .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    dbm_server::create_tenant(&db, "acme", "Acme", "boss@acme.test", PASSWORD)
        .await
        .unwrap();
    let other_team = login(&app, "boss@acme.test", PASSWORD)
        .await
        .cookie
        .unwrap();
    let denied = call(
        &app,
        "PUT",
        "/api/license",
        Some(&other_team),
        Some(json!({ "key": starter })),
    )
    .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    let denied = call(&app, "DELETE", "/api/license", Some(&other_team), None).await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    assert!(
        !dbm_server::may_add_tenant(&db, &license_keys().1)
            .await
            .unwrap()
    );

    // Starter: more people, still no export; every team gets it, and it is audited.
    assert_eq!(
        put(format!("  {starter}\n")).await.status,
        StatusCode::NO_CONTENT
    );
    let shown = license(&operator).await;
    assert_eq!(shown.body["edition"], "starter");
    assert_eq!(shown.body["license"]["status"], "active");
    assert_eq!(shown.body["license"]["customer"], "Test Customer");
    assert_eq!(license(&other_team).await.body["edition"], "starter");
    let made = call(&app, "POST", "/api/users", Some(&cookie), Some(more)).await;
    assert_eq!(made.status, StatusCode::CREATED);
    is_plan_limit(
        &call(&app, "GET", "/api/audit/export", Some(&cookie), None).await,
        "plan_audit_export",
    );
    let log = call(&app, "GET", "/api/audit", Some(&cookie), None)
        .await
        .body
        .to_string();
    assert!(log.contains("license starter Test Customer until"), "{log}");
    assert!(
        !log.contains("dbm1."),
        "the key itself stays out of the log"
    );

    // Ending soon, just ended (grace), ended for good.
    for (end, status, edition) in [
        (unix_now() + 10 * DAY, "expiring", "starter"),
        (unix_now() - DAY, "grace", "starter"),
        (unix_now() - 15 * DAY, "expired", "community"),
    ] {
        install_license(&db, &license_key(Edition::Starter, end)).await;
        let shown = license(&cookie).await;
        assert_eq!(shown.body["license"]["status"], status);
        assert_eq!(shown.body["edition"], edition);
    }

    // Enterprise opens more teams; removing the key goes back to Community.
    assert_eq!(
        put(license_key(Edition::Enterprise, NEVER)).await.status,
        StatusCode::NO_CONTENT
    );
    assert!(
        dbm_server::may_add_tenant(&db, &license_keys().1)
            .await
            .unwrap()
    );
    let export = call(&app, "GET", "/api/audit/export", Some(&cookie), None).await;
    assert_eq!(export.status, StatusCode::OK);
    let gone = call(&app, "DELETE", "/api/license", Some(&cookie), None).await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT);
    assert_eq!(license(&cookie).await.body["edition"], "community");
    let again = call(&app, "DELETE", "/api/license", Some(&cookie), None).await;
    assert_eq!(again.status, StatusCode::NOT_FOUND);
    // A key the server cannot verify counts as none.
    install_license(&db, "dbm1.tampered.key").await;
    assert_eq!(license(&cookie).await.body["edition"], "community");
}

#[sqlx::test]
async fn the_license_works_with_payload_encryption_on(db: PgPool) {
    use dbm_shared::plan::Edition;
    let key = Keypair::generate();
    let app = build_as(db.clone(), None, true, key.clone(), false);
    let setup = json!({ "name": "A", "email": "a@example.com", "password": PASSWORD });
    let cookie = encrypted(&app, &key, "POST", "/api/auth/setup", None, Some(setup))
        .await
        .cookie
        .unwrap();
    let cookie = Some(cookie.as_str());

    let bare = call(&app, "GET", "/api/license", cookie, None).await;
    assert_eq!(bare.body["error"], "e2ee_required");
    let refused = encrypted(&app, &key, "GET", "/api/audit/export", cookie, None).await;
    is_plan_limit(&refused, "plan_audit_export");
    let junk = json!({ "key": "nope" });
    let reply = encrypted(&app, &key, "PUT", "/api/license", cookie, Some(junk)).await;
    assert_eq!(reply.body["error"], "license_invalid");
    let enterprise = json!({ "key": license_key(Edition::Enterprise, NEVER) });
    let reply = encrypted(&app, &key, "PUT", "/api/license", cookie, Some(enterprise)).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    let shown = encrypted(&app, &key, "GET", "/api/license", cookie, None).await;
    assert_eq!(shown.body["edition"], "enterprise");
    let export = encrypted(&app, &key, "GET", "/api/audit/export", cookie, None).await;
    assert_eq!(export.status, StatusCode::OK);
    let reply = encrypted(&app, &key, "DELETE", "/api/license", cookie, None).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
}

#[sqlx::test]
async fn a_scheduled_backup_no_agent_picked_up_is_told_once(db: PgPool) {
    let (chat, seen) = fake_chat().await;
    let config = Config {
        cookie_secure: true,
        trust_proxy: None,
        turnstile: None,
        e2ee_required: false,
        extra_recipient: None,
        telegram_api: chat.clone(),
        private_webhooks: true,
        smtp: None,
        public_url: None,
    };
    let master = MasterKey::parse("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    let state = AppState::new(db.clone(), config, Keypair::generate(), master)
        .with_license_key(&license_keys().1);
    let app = licensed(db.clone(), app(state.clone()));
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let (_, _, backup) = add_resources(&app, &cookie, &agent).await;
    let hook = json!({ "name": "ops", "events": ["backup_missed"], "lang": "en",
        "secret": { "kind": "mattermost", "webhook_url": format!("{chat}/hooks/ops") } });
    let made = call(
        &app,
        "POST",
        "/api/notification-channels",
        Some(&cookie),
        Some(hook),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);

    let queue = |minutes: i32, by: &'static str| {
        let (db, agent, backup) = (db.clone(), agent.id.clone(), backup.clone());
        async move {
            sqlx::query(
                "INSERT INTO jobs (kind, agent_id, target, created_by, tenant_id, backup_config_id, created_at)
                 SELECT 'backup', $1::uuid, 'shop on db1', $3, tenant_id, id, now() - make_interval(mins => $2)
                 FROM backup_configs WHERE id = $4::uuid",
            )
            .bind(agent)
            .bind(minutes)
            .bind(by)
            .bind(backup)
            .execute(&db)
            .await
            .unwrap();
        }
    };
    let told = || {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(_, t)| t.contains("has not run"))
            .count()
    };

    // Recently queued, or started by a person: nothing to say.
    queue(5, "schedule").await;
    state.schedule_once().await;
    assert_eq!(told(), 0);
    sqlx::query("DELETE FROM jobs").execute(&db).await.unwrap();
    queue(90, "admin@example.com").await;
    state.schedule_once().await;
    assert_eq!(told(), 0);
    sqlx::query("DELETE FROM jobs").execute(&db).await.unwrap();

    // Long waiting and scheduled: told once, however many passes follow.
    queue(90, "schedule").await;
    state.schedule_once().await;
    state.schedule_once().await;
    assert_eq!(told(), 1);
    let text = seen
        .lock()
        .unwrap()
        .iter()
        .find(|(_, t)| t.contains("has not run"))
        .unwrap()
        .1
        .clone();
    assert!(
        text.contains("shop on db1") && text.contains("a1"),
        "{text}"
    );
}

#[sqlx::test]
async fn stored_backups_are_read_back_and_a_bad_one_is_told(db: PgPool) {
    let state = state_for(db.clone(), false, Keypair::generate());
    let app = licensed(db.clone(), app(state.clone()));
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    add_resources(&app, &cookie, &agent).await;
    sqlx::query(
        "INSERT INTO notification_channels (name, kind, target, secret, events, tenant_id)
         SELECT 'c', 'telegram', 't', '\\x01', '{backup_corrupt}', id FROM tenants",
    )
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO backup_keys (recipient, secret, tenant_id) VALUES ('age1', '\\x00', (SELECT id FROM tenants LIMIT 1))")
        .execute(&db)
        .await
        .unwrap();
    let snapshot: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO snapshots (job_id, backup_config_id, server_name, database_name, destination_id,
             object_key, size, sha256, compression, key_id, created_at, tenant_id)
         SELECT gen_random_uuid(), c.id, 's', 'd', c.destination_id, 'backups/k.age', 1, 'abc', 'none',
             (SELECT max(id) FROM backup_keys), now() - interval '2 hours', c.tenant_id FROM backup_configs c
         RETURNING id",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let queued = "SELECT count(*) FROM jobs WHERE kind = 'verify_snapshot'";

    // A young backup waits; an older one is queued once, not once per pass.
    sqlx::query("UPDATE snapshots SET created_at = now()")
        .execute(&db)
        .await
        .unwrap();
    state.schedule_once().await;
    assert_eq!(count(&db, queued).await, 0);
    sqlx::query("UPDATE snapshots SET created_at = now() - interval '2 hours'")
        .execute(&db)
        .await
        .unwrap();
    state.schedule_once().await;
    state.schedule_once().await;
    assert_eq!(count(&db, queued).await, 1);

    let (app_ref, agent_ref) = (&app, &agent);
    let finish = |error: Option<&'static str>| {
        let (app, agent) = (app_ref, agent_ref);
        async move {
            let claimed = as_agent(app, agent, "/api/agent/jobs/claim", json!({})).await;
            let task = &claimed.body["job"]["task"];
            assert_eq!(task["kind"], "verify_snapshot");
            assert_eq!(task["sha256"], "abc");
            assert_eq!(task["object_key"], "backups/k.age");
            let done = json!({ "id": claimed.body["job"]["id"], "lease": claimed.body["job"]["lease"],
                "bytes": 0, "logs": [], "error": error, "sha256": null });
            as_agent(app, agent, "/api/agent/jobs/finish", done).await;
        }
    };
    finish(Some("checksum mismatch")).await;
    let failed: bool = sqlx::query_scalar(
        "SELECT verify_failed_at IS NOT NULL AND verified_at IS NULL FROM snapshots WHERE id = $1",
    )
    .bind(snapshot)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(failed);
    assert_eq!(count(&db, "SELECT count(*) FROM notifications").await, 1);
    // A failed check is not retried for a day.
    state.schedule_once().await;
    assert_eq!(count(&db, queued).await, 1);

    sqlx::query("UPDATE snapshots SET verify_failed_at = now() - interval '2 days'")
        .execute(&db)
        .await
        .unwrap();
    state.schedule_once().await;
    assert_eq!(count(&db, queued).await, 2);
    finish(None).await;
    let ok: bool = sqlx::query_scalar(
        "SELECT verify_failed_at IS NULL AND verified_at IS NOT NULL FROM snapshots WHERE id = $1",
    )
    .bind(snapshot)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(ok);
    // Checked this week: left alone.
    state.schedule_once().await;
    assert_eq!(count(&db, queued).await, 2);
    assert_eq!(count(&db, "SELECT count(*) FROM notifications").await, 1);
}

#[sqlx::test]
async fn a_backup_can_ask_for_a_weekly_restore_test(db: PgPool) {
    let state = state_for(db.clone(), false, Keypair::generate());
    let app = licensed(db.clone(), app(state.clone()));
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let (server, destination, backup) = add_resources(&app, &cookie, &agent).await;
    let entry = |database: &str, test: bool| {
        json!({ "name": "nightly", "server_id": server, "database_name": database,
            "destination_id": destination, "compression": "zstd", "level": 3, "restore_test": test })
    };
    let path = format!("/api/backups/{backup}");
    // A whole instance has no scratch database to make.
    let bad = call(&app, "PUT", &path, Some(&cookie), Some(entry("_all", true))).await;
    assert_eq!(bad.body["error"], "restore_test");
    let ok = call(&app, "PUT", &path, Some(&cookie), Some(entry("shop", true))).await;
    assert_eq!(ok.status, StatusCode::NO_CONTENT, "{}", ok.body);

    // Nothing to restore yet.
    let scratch = "SELECT count(*) FROM jobs WHERE kind = 'restore' AND scratch";
    state.schedule_once().await;
    assert_eq!(count(&db, scratch).await, 0);

    call(
        &app,
        "POST",
        &format!("/api/backups/{backup}/run"),
        Some(&cookie),
        None,
    )
    .await;
    let made = as_agent(&app, &agent, "/api/agent/jobs/claim", json!({})).await;
    let done = json!({ "id": made.body["job"]["id"], "lease": made.body["job"]["lease"], "bytes": 10,
        "logs": [], "error": null, "sha256": "a".repeat(64) });
    as_agent(&app, &agent, "/api/agent/jobs/finish", done).await;
    // An agent from before the scratch database was dropped is not asked to test.
    sqlx::query("UPDATE agents SET version = '0.4.2'")
        .execute(&db)
        .await
        .unwrap();
    state.schedule_once().await;
    assert_eq!(
        count(&db, scratch).await,
        0,
        "old agent waits for an upgrade"
    );
    sqlx::query("UPDATE agents SET version = '0.4.3'")
        .execute(&db)
        .await
        .unwrap();
    state.schedule_once().await;
    state.schedule_once().await;
    assert_eq!(
        count(&db, scratch).await,
        1,
        "queued once, not once per pass"
    );
    let name: String =
        sqlx::query_scalar("SELECT database_name FROM jobs WHERE kind = 'restore' AND scratch")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(name.starts_with("dbm_rt_") && name.len() == 19, "{name}");

    let claimed = as_agent(&app, &agent, "/api/agent/jobs/claim", json!({})).await;
    let task = &claimed.body["job"]["task"];
    assert_eq!(task["kind"], "restore");
    assert_eq!(task["scratch"], true);
    assert_eq!(task["name"], name);
    let finish = |error: Option<&'static str>| {
        let done = json!({ "id": claimed.body["job"]["id"], "lease": claimed.body["job"]["lease"],
            "bytes": 0, "logs": [], "error": error, "sha256": null });
        as_agent(&app, &agent, "/api/agent/jobs/finish", done)
    };
    finish(Some("restored, but could not remove it")).await;
    let state_of = || async {
        let row: (bool, Option<bool>) = sqlx::query_as(
            "SELECT restore_tested_at IS NOT NULL, restore_test_ok FROM backup_configs",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        row
    };
    assert_eq!(state_of().await, (true, Some(false)));
    // A failed test waits a day; a later pass does not start another.
    state.schedule_once().await;
    assert_eq!(count(&db, scratch).await, 1);

    sqlx::query("UPDATE backup_configs SET restore_tested_at = now() - interval '2 days'")
        .execute(&db)
        .await
        .unwrap();
    state.schedule_once().await;
    assert_eq!(count(&db, scratch).await, 2);
    let claimed = as_agent(&app, &agent, "/api/agent/jobs/claim", json!({})).await;
    let done = json!({ "id": claimed.body["job"]["id"], "lease": claimed.body["job"]["lease"],
        "bytes": 0, "logs": [], "error": null, "sha256": null });
    as_agent(&app, &agent, "/api/agent/jobs/finish", done).await;
    assert_eq!(state_of().await, (true, Some(true)));
    // Passed this week: left alone.
    state.schedule_once().await;
    assert_eq!(count(&db, scratch).await, 2);

    // A restore the user starts is never a test.
    let listed = call(&app, "GET", "/api/backups", Some(&cookie), None).await;
    assert_eq!(listed.body[0]["restore_test"], true);
    assert_eq!(listed.body[0]["restore_test_ok"], true);
}

#[sqlx::test]
async fn the_recovery_report_reads_the_gaps_between_backups_and_the_restore_times(db: PgPool) {
    let state = state_for(db.clone(), false, Keypair::generate());
    let app = licensed(db.clone(), app(state));
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let (_, _, backup) = add_resources(&app, &cookie, &agent).await;

    assert_eq!(
        call(&app, "GET", "/api/reports/recovery", None, None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let bad = call(
        &app,
        "GET",
        "/api/reports/recovery?days=0",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(bad.body["error"], "days");

    // No backup yet: nothing to measure.
    let empty = call(&app, "GET", "/api/reports/recovery", Some(&cookie), None).await;
    assert_eq!(empty.body[0]["backups"], 0, "{}", empty.body);
    assert!(empty.body[0]["rpo_secs"].is_null());

    for _ in 0..3 {
        call(
            &app,
            "POST",
            &format!("/api/backups/{backup}/run"),
            Some(&cookie),
            None,
        )
        .await;
        let made = as_agent(&app, &agent, "/api/agent/jobs/claim", json!({})).await;
        let done = json!({ "id": made.body["job"]["id"], "lease": made.body["job"]["lease"], "bytes": 10,
            "logs": [], "error": null, "sha256": "a".repeat(64) });
        as_agent(&app, &agent, "/api/agent/jobs/finish", done).await;
    }
    // Backups 30 h, 10 h and 1 h ago: the longest gap is 20 h, the newest is 1 h old.
    sqlx::query(
        "UPDATE snapshots s SET created_at = now() - make_interval(hours => x.h)
         FROM (SELECT id, (ARRAY[30, 10, 1])[row_number() OVER (ORDER BY created_at, id)] AS h
               FROM snapshots) x WHERE s.id = x.id",
    )
    .execute(&db)
    .await
    .unwrap();
    // Two restores of 90 s and 30 s, and one that failed.
    sqlx::query(
        "INSERT INTO jobs (kind, agent_id, target, created_by, tenant_id, status, snapshot_id, started_at, finished_at)
         SELECT 'restore', a.id, 't', 'u', a.tenant_id, v.status, (SELECT id FROM snapshots LIMIT 1),
                now() - make_interval(secs => v.secs), now()
         FROM agents a, (VALUES ('completed', 90), ('completed', 30), ('failed', 500)) v (status, secs)",
    )
    .execute(&db)
    .await
    .unwrap();

    let report = call(&app, "GET", "/api/reports/recovery", Some(&cookie), None).await;
    let row = &report.body[0];
    assert_eq!(row["backups"], 3);
    let hours = |key: &str| row[key].as_i64().unwrap() as f64 / 3600.0;
    assert!((hours("rpo_secs") - 20.0).abs() < 0.01, "{row}");
    assert!((hours("age_secs") - 1.0).abs() < 0.01, "{row}");
    assert_eq!(row["restores"], 2);
    assert_eq!(row["max_restore_secs"], 90);
    assert_eq!(row["avg_restore_secs"], 60);

    // A one-day window drops the oldest backup, so the gap that remains is 9 h.
    let short = call(
        &app,
        "GET",
        "/api/reports/recovery?days=1",
        Some(&cookie),
        None,
    )
    .await;
    assert!((short.body[0]["rpo_secs"].as_i64().unwrap() as f64 / 3600.0 - 9.0).abs() < 0.01);

    // Targets: set, shown, refused when out of range or unknown, removed with nulls.
    let path = format!("/api/reports/recovery/{backup}/targets");
    let put = |body: Value| call(&app, "PUT", &path, Some(&cookie), Some(body));
    let anonymous = call(&app, "PUT", &path, None, Some(json!({}))).await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    let bad = put(json!({ "rpo_mins": 0 })).await;
    assert_eq!(bad.body["error"], "target");
    let set = put(json!({ "rpo_mins": 60, "rto_mins": 15 })).await;
    assert_eq!(set.status, StatusCode::NO_CONTENT);
    let read = || {
        call(
            &app,
            "GET",
            "/api/reports/recovery?export=true",
            Some(&cookie),
            None,
        )
    };
    let with = read().await;
    assert_eq!(with.body[0]["rpo_target_mins"], 60);
    assert_eq!(with.body[0]["rto_target_mins"], 15);
    put(json!({ "rpo_mins": null, "rto_mins": null })).await;
    assert!(read().await.body[0]["rpo_target_mins"].is_null());
    let exports: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_logs WHERE action = 'download'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(exports, 2);
    let missing = format!("/api/reports/recovery/{}/targets", uuid::Uuid::new_v4());
    let missing = call(&app, "PUT", &missing, Some(&cookie), Some(json!({}))).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn a_backup_is_copied_to_other_storage_and_removed_from_every_one(db: PgPool) {
    let state = state_for(db.clone(), false, Keypair::generate());
    let app = licensed(db.clone(), app(state.clone()));
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let (server, primary, backup) = add_resources(&app, &cookie, &agent).await;
    let second = uuid::Uuid::new_v4().to_string();
    let body = json!({
        "id": second, "name": "offsite", "agent_id": agent.id, "endpoint": "http://s3b", "bucket": "b2", "prefix": "",
        "secret": sealed_for(&agent, &second, "destination", r#"{"secret_key":"other"}"#),
    });
    let made = call(&app, "POST", "/api/destinations", Some(&cookie), Some(body)).await;
    assert_eq!(made.status, StatusCode::CREATED);
    sqlx::query(
        "INSERT INTO notification_channels (name, kind, target, secret, events, tenant_id)
         SELECT 'c', 'telegram', 't', '\\x01', '{backup_failed}', id FROM tenants",
    )
    .execute(&db)
    .await
    .unwrap();

    let entry = |copies: Vec<&str>| {
        json!({ "name": "nightly", "server_id": server, "database_name": "shop", "destination_id": primary,
            "compression": "zstd", "level": 3, "replica_ids": copies })
    };
    let save = |copies: Vec<&str>| {
        let body = entry(copies);
        let path = format!("/api/backups/{backup}");
        let (app, cookie) = (&app, &cookie);
        async move { call(app, "PUT", &path, Some(cookie), Some(body)).await }
    };
    // An agent that cannot copy, the main destination again, or an unknown one.
    assert_eq!(
        save(vec![&second]).await.body["error"],
        "agent_copy_unsupported"
    );
    sqlx::query("UPDATE agents SET version = '0.5.0'")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(save(vec![&primary]).await.body["error"], "replicas");
    let unknown = uuid::Uuid::new_v4().to_string();
    assert_eq!(save(vec![&unknown]).await.body["error"], "replicas");
    assert_eq!(save(vec![&second]).await.status, StatusCode::NO_CONTENT);
    let listed = call(&app, "GET", "/api/backups", Some(&cookie), None).await;
    assert_eq!(listed.body[0]["replica_ids"], json!([second]));

    let run = format!("/api/backups/{backup}/run");
    assert_eq!(
        call(&app, "POST", &run, Some(&cookie), None).await.status,
        StatusCode::OK
    );
    finish_next(&app, &agent, json!({ "manifest": "m" })).await;
    let copies = "SELECT count(*) FROM jobs WHERE kind = 'copy_snapshot'";
    state.schedule_once().await;
    state.schedule_once().await;
    assert_eq!(count(&db, copies).await, 1);

    // A failed copy is told and waits a day.
    let job = finish_next(&app, &agent, json!({ "error": "no route", "sha256": null })).await;
    assert_eq!(job["task"]["kind"], "copy_snapshot");
    assert_eq!(job["task"]["source"]["id"], primary.as_str());
    assert_eq!(job["task"]["destination"]["id"], second.as_str());
    assert_eq!(count(&db, "SELECT count(*) FROM notifications").await, 1);
    state.schedule_once().await;
    assert_eq!(count(&db, copies).await, 1);
    sqlx::query("UPDATE jobs SET created_at = now() - interval '2 days'")
        .execute(&db)
        .await
        .unwrap();
    state.schedule_once().await;
    finish_next(&app, &agent, json!({ "sha256": null })).await;
    assert_eq!(count(&db, "SELECT count(*) FROM snapshot_copies").await, 1);
    state.schedule_once().await;
    assert_eq!(count(&db, copies).await, 2);

    let listed = call(&app, "GET", "/api/snapshots", Some(&cookie), None).await;
    let snapshot = listed.body["items"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(listed.body["items"][0]["copy_names"], json!(["offsite"]));

    // Restored from the copy; nowhere that holds no copy.
    let restore = format!("/api/snapshots/{snapshot}/restore");
    let from = |id: &str| json!({ "server_id": server, "database_name": "shop_copy", "destination_id": id });
    let refused = call(&app, "POST", &restore, Some(&cookie), Some(from(&unknown))).await;
    assert_eq!(refused.body["error"], "copy");
    let accepted = call(&app, "POST", &restore, Some(&cookie), Some(from(&second))).await;
    assert_eq!(accepted.status, StatusCode::OK, "{}", accepted.body);
    let job = finish_next(&app, &agent, json!({ "sha256": null })).await;
    assert_eq!(job["task"]["destination"]["id"], second.as_str());

    // The copy goes first, then the main file, then the record.
    let path = format!("/api/snapshots/{snapshot}");
    let deleted = call(&app, "DELETE", &path, Some(&cookie), None).await;
    assert_eq!(deleted.status, StatusCode::OK);
    let job = finish_next(&app, &agent, json!({ "sha256": null })).await;
    assert_eq!(job["task"]["destination"]["id"], second.as_str());
    assert_eq!(count(&db, "SELECT count(*) FROM snapshots").await, 1);
    let job = finish_next(&app, &agent, json!({ "sha256": null })).await;
    assert_eq!(job["task"]["destination"]["id"], primary.as_str());
    assert_eq!(count(&db, "SELECT count(*) FROM snapshots").await, 0);

    // A plan without copies refuses them.
    let lower = "DELETE FROM license";
    sqlx::query(lower).execute(&db).await.unwrap();
    assert_eq!(save(vec![&second]).await.body["error"], "plan_replicas");
}

#[sqlx::test]
async fn a_cluster_followed_by_its_log_can_be_restored_to_a_moment(db: PgPool) {
    let state = state_for(db.clone(), false, Keypair::generate());
    let app = licensed(db.clone(), app(state.clone()));
    let cookie = admin(&app).await;
    let agent = enroll(&app, &cookie, "a1").await;
    let (server, destination, _) = add_resources(&app, &cookie, &agent).await;
    let body = json!({ "name": "cluster", "server_id": server, "database_name": "_all",
        "destination_id": destination, "compression": "zstd", "level": 3 });
    let made = call(&app, "POST", "/api/backups", Some(&cookie), Some(body)).await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let listed = call(&app, "GET", "/api/backups", Some(&cookie), None).await;
    let id_of = |listed: &Value, name: &str| {
        let found = listed
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["name"] == name);
        found.unwrap()["id"].as_str().unwrap().to_owned()
    };
    let full = id_of(&listed.body, "cluster");
    let follow =
        |name: &str, base: &str, wal: bool| json!({ "name": name, "base_id": base, "wal": wal });

    // Only a whole PostgreSQL cluster has a log to follow; `shop` is one database.
    let other = id_of(&listed.body, "nightly");
    let body = follow("no", &other, true);
    let refused = call(&app, "POST", "/api/backups", Some(&cookie), Some(body)).await;
    assert_eq!(refused.body["error"], "base");

    let body = follow("log", &full, true);
    let made = call(&app, "POST", "/api/backups", Some(&cookie), Some(body)).await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    // Changed blocks and log cannot share a chain.
    for wal in [false, true] {
        let body = follow("second", &full, wal);
        let refused = call(&app, "POST", "/api/backups", Some(&cookie), Some(body)).await;
        assert_eq!(refused.body["error"], "wal_follower");
    }
    let listed = call(&app, "GET", "/api/backups", Some(&cookie), None).await;
    let log = id_of(&listed.body, "log");
    let slot = format!("dbm_{}", log.replace('-', ""));

    let run = format!("/api/backups/{log}/run");
    let old = call(&app, "POST", &run, Some(&cookie), None).await;
    assert_eq!(old.body["error"], "agent_wal_unsupported");
    sqlx::query("UPDATE agents SET version = '0.5.0'")
        .execute(&db)
        .await
        .unwrap();

    // With no chain yet the full backup runs, and is told which slot keeps the log.
    let queued = call(&app, "POST", &run, Some(&cookie), None).await;
    assert_eq!(queued.status, StatusCode::OK, "{}", queued.body);
    let job = finish_next(
        &app,
        &agent,
        json!({ "manifest": "m", "position_to": "7|0/10" }),
    )
    .await;
    assert_eq!(job["task"]["wal"], slot.as_str());
    assert!(job["task"]["since"].is_null());

    call(&app, "POST", &run, Some(&cookie), None).await;
    let job = finish_next(
        &app,
        &agent,
        json!({ "manifest": "m", "position_from": "7|0/10", "position_to": "7|0/20",
            "covered_until": "2000-01-01T00:00:00Z" }),
    )
    .await;
    assert_eq!(job["task"]["since"], "7|0/10");
    let key = job["task"]["object_key"].as_str().unwrap();
    assert!(key.contains(".wal."), "{key}");
    // The increment is dated by what it can restore.
    let covered = "SELECT count(*) FROM snapshots WHERE created_at = '2000-01-01Z'";
    assert_eq!(count(&db, covered).await, 1);
    sqlx::query("UPDATE snapshots SET created_at = '1999-01-01Z' WHERE parent_id IS NULL")
        .execute(&db)
        .await
        .unwrap();

    let snapshot: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM snapshots WHERE parent_id IS NOT NULL")
            .fetch_one(&db)
            .await
            .unwrap();
    let restore = format!("/api/snapshots/{snapshot}/restore");
    let at = |until: &str| json!({ "server_id": server, "database_name": "back", "until": until });
    let outside = at("2001-01-01T00:00:00Z");
    let refused = call(&app, "POST", &restore, Some(&cookie), Some(outside)).await;
    assert_eq!(refused.body["error"], "until");
    let inside = at("1999-06-01T12:30:00Z");
    let accepted = call(&app, "POST", &restore, Some(&cookie), Some(inside)).await;
    assert_eq!(accepted.status, StatusCode::OK, "{}", accepted.body);
    let job = finish_next(&app, &agent, json!({ "sha256": null })).await;
    assert_eq!(job["task"]["until"], "1999-06-01 12:30:00");

    // Removing the entry lets the database server go of its log.
    let path = format!("/api/backups/{log}");
    let removed = call(&app, "DELETE", &path, Some(&cookie), None).await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT, "{}", removed.body);
    let job = finish_next(&app, &agent, json!({ "sha256": null })).await;
    assert_eq!(job["task"]["kind"], "drop_slot");
    assert_eq!(job["task"]["slot"], slot.as_str());

    // A plan without point-in-time recovery refuses it.
    let lower = "DELETE FROM license";
    sqlx::query(lower).execute(&db).await.unwrap();
    let body = follow("again", &full, true);
    let refused = call(&app, "POST", "/api/backups", Some(&cookie), Some(body)).await;
    let error = refused.body["error"].as_str().unwrap();
    assert!(error.starts_with("plan_"), "{error}");
}

#[sqlx::test]
async fn an_api_token_acts_as_its_owner_on_the_listed_routes_only(db: PgPool) {
    let state = state_for(db.clone(), false, Keypair::generate());
    let app = licensed(db.clone(), app(state.clone()));
    let cookie = admin(&app).await;
    let make = |days: i64| json!({ "name": "ci", "days": days });
    let refused = call(
        &app,
        "POST",
        "/api/api-tokens",
        Some(&cookie),
        Some(make(400)),
    )
    .await;
    assert_eq!(refused.body["error"], "days");
    let made = call(
        &app,
        "POST",
        "/api/api-tokens",
        Some(&cookie),
        Some(make(30)),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let token = made.body["token"].as_str().unwrap().to_owned();
    assert!(token.starts_with("dbm_"));
    // Only the hash is kept.
    let stored = "SELECT count(*) FROM api_tokens WHERE encode(token_hash, 'escape') LIKE '%dbm_%'";
    assert_eq!(count(&db, stored).await, 0);

    let with = |method: &str, path: &str, token: &str| {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("x-dbm-csrf", "1")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let app = &app;
        async move { send(app, request).await }
    };
    assert_eq!(
        with("GET", "/api/backups", &token).await.status,
        StatusCode::OK
    );
    assert_eq!(
        with("GET", "/api/backups", "dbm_wrong").await.status,
        StatusCode::UNAUTHORIZED
    );
    // Accounts, keys and tokens themselves are for signed-in people.
    for (method, path) in [
        ("GET", "/api/users"),
        ("GET", "/api/api-tokens"),
        ("POST", "/api/api-tokens"),
        ("POST", "/api/backup-keys/export"),
        ("POST", "/api/auth/password"),
        ("GET", "/api/audit"),
    ] {
        let reply = with(method, path, &token).await;
        assert!(
            matches!(
                reply.status,
                StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED
            ),
            "{method} {path}: {}",
            reply.status
        );
    }
    // The role is the owner's, as it is now.
    sqlx::query("UPDATE users SET role = 'viewer'")
        .execute(&db)
        .await
        .unwrap();
    let id = uuid::Uuid::new_v4();
    let run = with("POST", &format!("/api/backups/{id}/run"), &token).await;
    assert_eq!(run.status, StatusCode::FORBIDDEN);
    sqlx::query("UPDATE users SET role = 'admin'")
        .execute(&db)
        .await
        .unwrap();

    // A request limit per token.
    let mut limited = false;
    for _ in 0..130 {
        limited |= with("GET", "/api/jobs", &token).await.status == StatusCode::TOO_MANY_REQUESTS;
    }
    assert!(limited);

    sqlx::query("UPDATE api_tokens SET expires_at = now()")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        with("GET", "/api/backups", &token).await.status,
        StatusCode::UNAUTHORIZED
    );

    // A changed password takes the tokens with it.
    let body = json!({ "current": PASSWORD, "new": "another-password-456" });
    let changed = call(
        &app,
        "POST",
        "/api/auth/password",
        Some(&cookie),
        Some(body),
    )
    .await;
    assert_eq!(changed.status, StatusCode::NO_CONTENT, "{}", changed.body);
    assert_eq!(count(&db, "SELECT count(*) FROM api_tokens").await, 0);
    let cookie = changed.cookie.unwrap();

    // A plan without the API refuses new tokens.
    let lower = "DELETE FROM license";
    sqlx::query(lower).execute(&db).await.unwrap();
    let refused = call(
        &app,
        "POST",
        "/api/api-tokens",
        Some(&cookie),
        Some(make(30)),
    )
    .await;
    assert_eq!(refused.body["error"], "plan_api");
}

#[sqlx::test]
async fn one_account_works_in_several_teams_without_mixing_them(db: PgPool) {
    let app = licensed(db.clone(), router(db.clone()));
    let owner = admin(&app).await;
    let destination = json!({ "name": "home-only", "kind": "local", "path": "/backups" });
    let _ = call(
        &app,
        "POST",
        "/api/destinations",
        Some(&owner),
        Some(destination),
    )
    .await;
    let bob = json!({ "name": "Bob", "email": "bob@example.com", "password": PASSWORD, "role": "operator" });
    let made = call(&app, "POST", "/api/users", Some(&owner), Some(bob)).await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let bob_id = made.body["id"].as_str().unwrap().to_owned();
    // The hosted service wants the address proven before an invitation can be taken.
    sqlx::query("UPDATE users SET email_verified_at = now()")
        .execute(&db)
        .await
        .unwrap();

    let name = json!({ "name": "Client" });
    let created = call(&app, "POST", "/api/me/teams", Some(&owner), Some(name)).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);
    let client = created.body["id"].clone();
    let switch = json!({ "tenant_id": client });
    let moved = call(
        &app,
        "POST",
        "/api/me/teams/active",
        Some(&owner),
        Some(switch.clone()),
    )
    .await;
    assert_eq!(moved.status, StatusCode::NO_CONTENT, "{}", moved.body);
    let users = call(&app, "GET", "/api/users", Some(&owner), None).await;
    assert_eq!(users.body.as_array().unwrap().len(), 1, "{}", users.body);
    assert_eq!(users.body[0]["guest"], true);
    let there = call(&app, "GET", "/api/destinations", Some(&owner), None).await;
    assert!(
        !there.body.to_string().contains("home-only"),
        "{}",
        there.body
    );
    // One's own settings work from a team that does not own the account.
    let zone = json!({ "timezone": "Asia/Jakarta" });
    let set = call(&app, "POST", "/api/auth/timezone", Some(&owner), Some(zone)).await;
    assert_eq!(set.status, StatusCode::NO_CONTENT, "{}", set.body);
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM users WHERE timezone = 'Asia/Jakarta'"
        )
        .await,
        1
    );
    let bell = call(&app, "GET", "/api/notifications/read", Some(&owner), None).await;
    assert_eq!(bell.status, StatusCode::OK, "{}", bell.body);

    // The same answer for an address with an account and one without.
    for email in ["bob@example.com", "nobody@example.com"] {
        let invite = json!({ "email": email, "role": "viewer" });
        let sent = call(&app, "POST", "/api/invitations", Some(&owner), Some(invite)).await;
        assert_eq!(sent.status, StatusCode::CREATED, "{}", sent.body);
    }
    let bob = login(&app, "bob@example.com", PASSWORD)
        .await
        .cookie
        .unwrap();
    // Not before saying yes.
    let early = call(
        &app,
        "POST",
        "/api/me/teams/active",
        Some(&bob),
        Some(switch.clone()),
    )
    .await;
    assert_eq!(early.status, StatusCode::NOT_FOUND);
    let mine = call(&app, "GET", "/api/me/teams", Some(&bob), None).await;
    let invitation = mine.body["invitations"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let path = format!("/api/me/invitations/{invitation}");
    let other = call(&app, "POST", &path, Some(&owner), None).await;
    assert_eq!(other.status, StatusCode::NOT_FOUND);
    let joined = call(&app, "POST", &path, Some(&bob), None).await;
    assert_eq!(joined.status, StatusCode::NO_CONTENT, "{}", joined.body);
    call(
        &app,
        "POST",
        "/api/me/teams/active",
        Some(&bob),
        Some(switch),
    )
    .await;
    // The role is the one of this team, not of the account's own.
    let invite = json!({ "email": "x@example.com", "role": "admin" });
    let refused = call(&app, "POST", "/api/invitations", Some(&bob), Some(invite)).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let me = call(&app, "GET", "/api/auth/state", Some(&bob), None).await;
    assert_eq!(me.body["user"]["role"], "viewer", "{}", me.body);

    // A guest's account is not this team's to edit.
    let path = format!("/api/users/{bob_id}");
    let takeover = json!({ "name": "Bob", "email": "owner-of-bob@example.com", "role": "viewer" });
    let refused = call(&app, "PUT", &path, Some(&owner), Some(takeover)).await;
    assert_eq!(refused.body["error"], "guest_account");
    let gone = call(&app, "DELETE", &path, Some(&owner), None).await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT, "{}", gone.body);
    let out = call(&app, "GET", "/api/destinations", Some(&bob), None).await;
    assert_eq!(out.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        login(&app, "bob@example.com", PASSWORD).await.status,
        StatusCode::OK
    );

    // The only administrator cannot walk away.
    let path = format!("/api/me/teams/{}", client.as_str().unwrap());
    let stuck = call(&app, "DELETE", &path, Some(&owner), None).await;
    assert_eq!(stuck.body["error"], "sole_admin");

    // Branding: a picture by its bytes, never SVG, and only where the plan has it.
    let png = json!({ "name": "Acme", "logo": "data:image/png;base64,iVBORw0KGgo=" });
    let saved = call(&app, "PUT", "/api/branding", Some(&owner), Some(png)).await;
    // Hosted: a new workspace starts on Lite. Self-hosted: the licence covers every team.
    let expected = StatusCode::NO_CONTENT;
    assert_eq!(saved.status, expected, "{}", saved.body);
    let home: uuid::Uuid =
        sqlx::query_scalar("SELECT tenant_id FROM users WHERE email = 'admin@example.com'")
            .fetch_one(&db)
            .await
            .unwrap();
    let back = json!({ "tenant_id": home });
    call(
        &app,
        "POST",
        "/api/me/teams/active",
        Some(&owner),
        Some(back),
    )
    .await;
    let svg = json!({ "name": "Acme", "logo": "data:image/png;base64,PHN2Zz4=" });
    let refused = call(&app, "PUT", "/api/branding", Some(&owner), Some(svg)).await;
    assert_eq!(refused.body["error"], "logo");
    let png = json!({ "name": "Acme", "logo": "data:image/png;base64,iVBORw0KGgo=" });
    let saved = call(&app, "PUT", "/api/branding", Some(&owner), Some(png)).await;
    assert_eq!(saved.status, StatusCode::NO_CONTENT, "{}", saved.body);
    let shown = call(&app, "GET", "/api/branding", Some(&owner), None).await;
    assert_eq!(shown.body["logo"], "data:image/png;base64,iVBORw0KGgo=");
}
