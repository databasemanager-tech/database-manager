use crate::common::*;

/// The smallest thing the server takes for a PNG: it looks only at the first bytes.
const PNG: &str = "data:image/png;base64,iVBORw0KGgo=";

fn edit(name: &str, phone: &str, avatar: Option<&str>) -> Value {
    json!({ "name": name, "job_title": "DBA", "phone": phone, "avatar": avatar })
}

async fn get(app: &Router, path: &str, cookie: &str) -> Value {
    let reply = call(app, "GET", path, Some(cookie), None).await;
    assert_eq!(reply.status, StatusCode::OK);
    reply.body
}

async fn put(app: &Router, cookie: &str, body: Value) -> StatusCode {
    call(app, "PUT", "/api/auth/profile", Some(cookie), Some(body))
        .await
        .status
}

#[sqlx::test]
async fn own_name_details_and_picture(db: PgPool) {
    let app = router(db);
    let cookie = admin(&app).await;

    let saved = put(&app, &cookie, edit(" Indra ", "+62 812-3456", Some(PNG))).await;
    assert_eq!(saved, StatusCode::NO_CONTENT);
    let state = get(&app, "/api/auth/state", &cookie).await;
    assert_eq!(state["user"]["name"], "Indra");
    assert!(state["avatar"].is_i64());
    let profile = get(&app, "/api/auth/profile", &cookie).await;
    assert_eq!(profile["job_title"], "DBA");
    assert_eq!(profile["avatar"], PNG);
    let users = get(&app, "/api/users", &cookie).await;
    assert_eq!(users[0]["phone"], "+62 812-3456");

    // Without a new picture the stored one stays; asked to, it goes.
    let saved = put(&app, &cookie, edit("Indra", "", None)).await;
    assert_eq!(saved, StatusCode::NO_CONTENT);
    assert_eq!(get(&app, "/api/auth/profile", &cookie).await["avatar"], PNG);
    let mut gone = edit("Indra", "", None);
    gone["remove_avatar"] = json!(true);
    assert_eq!(put(&app, &cookie, gone).await, StatusCode::NO_CONTENT);
    assert!(get(&app, "/api/auth/profile", &cookie).await["avatar"].is_null());
    assert!(get(&app, "/api/auth/state", &cookie).await["avatar"].is_null());
}

#[sqlx::test]
async fn bad_input_and_strangers_are_refused(db: PgPool) {
    let app = router(db);
    let cookie = admin(&app).await;
    let svg = "data:image/svg+xml;base64,PHN2Zy8+";
    let huge = format!("data:image/png;base64,{}", "A".repeat(200_000));
    for body in [
        edit("  ", "", None),
        edit(&"a".repeat(101), "", None),
        edit("a\nb", "", None),
        edit("Indra", "call me", None),
        edit("Indra", "", Some(svg)),
        edit("Indra", "", Some(&huge)),
    ] {
        assert_eq!(
            put(&app, &cookie, body).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    let look = json!({ "appearance": "neon" });
    let reply = call(&app, "POST", "/api/auth/look", Some(&cookie), Some(look)).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    for path in ["/api/auth/profile", "/api/auth/sessions"] {
        let reply = call(&app, "GET", path, None, None).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    }
}

#[sqlx::test]
async fn colours_follow_the_account(db: PgPool) {
    let app = router(db);
    let cookie = admin(&app).await;
    for body in [json!({ "appearance": "dark" }), json!({ "accent": "rose" })] {
        let reply = call(&app, "POST", "/api/auth/look", Some(&cookie), Some(body)).await;
        assert_eq!(reply.status, StatusCode::NO_CONTENT);
    }
    let state = get(&app, "/api/auth/state", &cookie).await;
    assert_eq!(state["appearance"], "dark");
    assert_eq!(state["accent"], "rose");
}

#[sqlx::test]
async fn other_devices_are_listed_and_signed_out(db: PgPool) {
    let app = router(db);
    let here = admin(&app).await;
    let there = login(&app, "admin@example.com", PASSWORD)
        .await
        .cookie
        .unwrap();
    let third = login(&app, "admin@example.com", PASSWORD)
        .await
        .cookie
        .unwrap();

    let list = get(&app, "/api/auth/sessions", &here).await;
    let list = list.as_array().unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(list[0]["current"], true);
    assert!(list[0].get("token_hash").is_none());
    // The one in use cannot be ended from the list.
    let own = format!("/api/auth/sessions/{}", list[0]["id"].as_str().unwrap());
    let reply = call(&app, "DELETE", &own, Some(&here), None).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);

    let theirs = get(&app, "/api/auth/sessions", &there).await;
    let theirs = format!("/api/auth/sessions/{}", theirs[0]["id"].as_str().unwrap());
    let reply = call(&app, "DELETE", &theirs, Some(&here), None).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    let reply = call(&app, "GET", "/api/auth/profile", Some(&there), None).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);

    let reply = call(&app, "DELETE", "/api/auth/sessions", Some(&here), None).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    let reply = call(&app, "GET", "/api/auth/profile", Some(&third), None).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    let list = get(&app, "/api/auth/sessions", &here).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
}

#[sqlx::test]
async fn nobody_reaches_another_account(db: PgPool) {
    let app = router(db);
    let admin = admin(&app).await;
    let body =
        json!({ "name": "V", "email": "v@example.com", "password": PASSWORD, "role": "viewer" });
    let reply = call(&app, "POST", "/api/users", Some(&admin), Some(body)).await;
    assert_eq!(reply.status, StatusCode::CREATED);
    let viewer = login(&app, "v@example.com", PASSWORD).await.cookie.unwrap();

    // A viewer may still keep their own profile.
    let saved = put(&app, &viewer, edit("Vera", "", None)).await;
    assert_eq!(saved, StatusCode::NO_CONTENT);
    assert_eq!(
        get(&app, "/api/auth/state", &admin).await["user"]["name"],
        "Admin"
    );

    let list = get(&app, "/api/auth/sessions", &admin).await;
    let path = format!("/api/auth/sessions/{}", list[0]["id"].as_str().unwrap());
    let reply = call(&app, "DELETE", &path, Some(&viewer), None).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}
