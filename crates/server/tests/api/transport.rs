use crate::common::*;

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
