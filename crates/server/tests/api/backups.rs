use crate::common::*;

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
