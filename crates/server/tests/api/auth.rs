use crate::common::*;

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
