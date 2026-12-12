use crate::common::*;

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
    // Changing backup entries is its own permission, off unless asked for.
    let id = uuid::Uuid::new_v4();
    let edits = [
        ("POST", "/api/backups".to_owned()),
        ("PUT", format!("/api/backups/{id}")),
    ];
    for (method, path) in &edits {
        assert_eq!(
            with(method, path, &token).await.status,
            StatusCode::FORBIDDEN,
            "{method} {path}"
        );
    }
    let body = json!({ "name": "assistant", "days": 30, "configure": true });
    let made = call(&app, "POST", "/api/api-tokens", Some(&cookie), Some(body)).await;
    let setter = made.body["token"].as_str().unwrap().to_owned();
    for (method, path) in &edits {
        // Past the token check: the handler now reads the (empty) body.
        let status = with(method, path, &setter).await.status;
        assert!(
            !matches!(status, StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED),
            "{method} {path}: {status}"
        );
    }
    // It still cannot delete, and never reaches secrets.
    for (method, path) in [
        ("DELETE", format!("/api/backups/{id}")),
        ("POST", "/api/destinations".to_owned()),
        ("POST", "/api/database-servers".to_owned()),
    ] {
        let status = with(method, &path, &setter).await.status;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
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
