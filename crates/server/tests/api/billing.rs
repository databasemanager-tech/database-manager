use crate::common::*;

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

const DAY: i64 = 86_400;

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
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
