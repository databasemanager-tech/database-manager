//! What a signed-in person changes about their own account. An invited member working in
//! another team cannot write their own row under that team's row-level security, so these
//! use the system pool; every query names the signed-in user.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use axum_extra::extract::cookie::CookieJar;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    AppState, Error, audit,
    auth::{Auth, Ip, session_hash},
    branding,
};

/// The browser sends a 256 px square; this is far more than that needs.
const MAX_AVATAR: usize = 128 * 1024;

#[derive(Serialize)]
pub struct Profile {
    job_title: String,
    phone: String,
    /// A `data:` URL.
    avatar: Option<String>,
}

pub async fn get(State(app): State<AppState>, Auth(me): Auth) -> Result<Json<Profile>, Error> {
    let (job_title, phone, avatar, kind): (String, String, Option<Vec<u8>>, Option<String>) =
        sqlx::query_as("SELECT job_title, phone, avatar, avatar_type FROM users WHERE id = $1")
            .bind(me.id)
            .fetch_one(&app.sys)
            .await?;
    Ok(Json(Profile {
        job_title,
        phone,
        avatar: avatar
            .zip(kind)
            .map(|(bytes, kind)| format!("data:{kind};base64,{}", STANDARD.encode(bytes))),
    }))
}

#[derive(Deserialize)]
pub struct Edit {
    name: String,
    job_title: String,
    phone: String,
    /// A new picture as a `data:` URL; absent keeps the stored one.
    avatar: Option<String>,
    #[serde(default)]
    remove_avatar: bool,
}

/// One line of text, trimmed, at most `max` characters.
fn line(value: &str, max: usize, code: &'static str) -> Result<String, Error> {
    let value = value.trim();
    if value.chars().count() > max || value.chars().any(char::is_control) {
        return Err(Error::Invalid(code));
    }
    Ok(value.to_owned())
}

pub async fn update(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Json(body): Json<Edit>,
) -> Result<StatusCode, Error> {
    let name = line(&body.name, 100, "name")?;
    if name.is_empty() {
        return Err(Error::Invalid("name"));
    }
    let job_title = line(&body.job_title, 80, "job_title")?;
    let phone = line(&body.phone, 32, "phone")?;
    if !phone
        .chars()
        .all(|c| c.is_ascii_digit() || "+-(). ".contains(c))
    {
        return Err(Error::Invalid("phone"));
    }
    let (avatar, kind) = body
        .avatar
        .as_deref()
        .map(|url| branding::image(url, MAX_AVATAR, "avatar"))
        .transpose()?
        .unzip();
    sqlx::query(
        "UPDATE users SET name = $2, job_title = $3, phone = $4,
             avatar = CASE WHEN $7 THEN NULL ELSE coalesce($5, avatar) END,
             avatar_type = CASE WHEN $7 THEN NULL ELSE coalesce($6, avatar_type) END,
             avatar_at = CASE WHEN $7 THEN NULL WHEN $5::bytea IS NULL THEN avatar_at ELSE now() END
         WHERE id = $1",
    )
    .bind(me.id)
    .bind(name)
    .bind(job_title)
    .bind(phone)
    .bind(avatar)
    .bind(kind)
    .bind(body.remove_avatar)
    .execute(&app.sys)
    .await?;
    audit::record(&app.sys, Some(&me), "update", "own profile", &ip, true).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct Look {
    appearance: Option<String>,
    accent: Option<String>,
}

/// Colours follow the account to other devices; language and time zone have their own routes.
pub async fn set_look(
    State(app): State<AppState>,
    Auth(me): Auth,
    Json(body): Json<Look>,
) -> Result<StatusCode, Error> {
    let known =
        |value: &Option<String>, list: &[&str]| value.as_deref().is_none_or(|v| list.contains(&v));
    if !known(&body.appearance, &["system", "light", "dark"]) {
        return Err(Error::Invalid("appearance"));
    }
    if !known(&body.accent, &["indigo", "emerald", "rose", "amber"]) {
        return Err(Error::Invalid("accent"));
    }
    sqlx::query(
        "UPDATE users SET appearance = coalesce($2, appearance), accent = coalesce($3, accent)
         WHERE id = $1",
    )
    .bind(me.id)
    .bind(body.appearance)
    .bind(body.accent)
    .execute(&app.sys)
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, sqlx::FromRow)]
pub struct Device {
    id: Uuid,
    current: bool,
    #[serde(with = "time::serde::rfc3339")]
    created_at: time::OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    seen_at: Option<time::OffsetDateTime>,
    ip: String,
    user_agent: String,
}

/// Where this account is signed in. Sessions still waiting for a second step are not.
pub async fn sessions(
    State(app): State<AppState>,
    Auth(me): Auth,
    jar: CookieJar,
) -> Result<Json<Vec<Device>>, Error> {
    let devices = sqlx::query_as(
        "SELECT s.id, coalesce(s.token_hash = $2, false) AS current, s.created_at, s.seen_at,
                s.ip, s.user_agent
         FROM sessions s JOIN users u ON u.id = s.user_id
         WHERE s.user_id = $1 AND s.expires_at > now()
           AND (s.mfa_at IS NOT NULL OR (u.mfa_at IS NULL AND NOT $3))
         ORDER BY current DESC, coalesce(s.seen_at, s.created_at) DESC LIMIT 50",
    )
    .bind(me.id)
    .bind(session_hash(&jar))
    .bind(app.mfa_required())
    .fetch_all(&app.sys)
    .await?;
    Ok(Json(devices))
}

/// Signs one other device out. This one leaves through the usual sign-out.
pub async fn sign_out(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    jar: CookieJar,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Error> {
    let gone = sqlx::query(
        "DELETE FROM sessions WHERE id = $1 AND user_id = $2 AND token_hash IS DISTINCT FROM $3",
    )
    .bind(id)
    .bind(me.id)
    .bind(session_hash(&jar))
    .execute(&app.sys)
    .await?;
    if gone.rows_affected() == 0 {
        return Err(Error::NotFound);
    }
    audit::record(&app.sys, Some(&me), "delete", "own session", &ip, true).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn sign_out_others(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    jar: CookieJar,
) -> Result<StatusCode, Error> {
    sqlx::query("DELETE FROM sessions WHERE user_id = $1 AND token_hash IS DISTINCT FROM $2")
        .bind(me.id)
        .bind(session_hash(&jar))
        .execute(&app.sys)
        .await?;
    audit::record(
        &app.sys,
        Some(&me),
        "delete",
        "own other sessions",
        &ip,
        true,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
