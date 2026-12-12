use crate::common::*;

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
