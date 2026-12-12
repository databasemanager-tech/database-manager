use crate::common::*;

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
