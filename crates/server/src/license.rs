//! The self-hosted license key. Checked offline on every use, so a key that ends returns the
//! installation to Community by itself, and a key the server cannot verify counts as none.
//! Only an administrator of the first team may install or remove it: on an installation with
//! several teams the others must not be able to change what everyone gets.

use axum::{Json, extract::State, http::StatusCode};
use dbm_shared::{
    license::{self, Invalid, License, Status},
    plan::Edition,
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::{
    AppState, Error, audit,
    auth::{Auth, Ip, User},
};

fn now() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

/// The installed key, if there is one and it carries the vendor's signature.
pub async fn installed(app: &AppState) -> Result<Option<License>, Error> {
    let key: Option<String> = sqlx::query_scalar("SELECT key FROM license WHERE id = 1")
        .fetch_optional(&app.db)
        .await?;
    Ok(key.and_then(|key| license::verify(&app.license_key, &key).ok()))
}

/// The edition in force now.
pub async fn edition(app: &AppState) -> Result<Edition, Error> {
    Ok(installed(app)
        .await?
        .map_or(Edition::Community, |l| l.edition_at(now())))
}

/// Parses and checks a key as given by a person; the error codes are shown in the UI.
fn check(public_key: &[u8], text: &str) -> Result<License, Error> {
    let found = license::verify(public_key, text).map_err(|e| match e {
        Invalid::Malformed | Invalid::Signature => Error::Invalid("license_invalid"),
        Invalid::Edition => Error::Invalid("license_edition"),
    })?;
    if found.status(now()) == Status::Expired {
        return Err(Error::Invalid("license_expired"));
    }
    Ok(found)
}

async fn require_owner(app: &AppState, me: &User) -> Result<(), Error> {
    me.require_admin()?;
    let first: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM tenants ORDER BY created_at, id LIMIT 1")
            .fetch_one(&app.sys)
            .await?;
    if me.tenant_id == first {
        Ok(())
    } else {
        Err(Error::Forbidden)
    }
}

fn describe(l: &License) -> String {
    let until = OffsetDateTime::from_unix_timestamp(l.expires_at)
        .map(|t| t.date().to_string())
        .unwrap_or_default();
    format!(
        "license {} {} until {until}",
        l.edition.as_str(),
        l.customer
    )
}

#[derive(Serialize)]
pub struct Details {
    customer: String,
    edition: Edition,
    issued_at: i64,
    expires_at: i64,
    status: Status,
}

#[derive(Serialize)]
pub struct View {
    edition: Edition,
    license: Option<Details>,
}

pub async fn view(app: &AppState) -> Result<View, Error> {
    let found = installed(app).await?;
    let now = now();
    Ok(View {
        edition: found
            .as_ref()
            .map_or(Edition::Community, |l| l.edition_at(now)),
        license: found.map(|l| Details {
            status: l.status(now),
            customer: l.customer,
            edition: l.edition,
            issued_at: l.issued_at,
            expires_at: l.expires_at,
        }),
    })
}

pub async fn get(State(app): State<AppState>, Auth(_me): Auth) -> Result<Json<View>, Error> {
    Ok(Json(view(&app).await?))
}

#[derive(Deserialize)]
pub struct Input {
    key: String,
}

/// Installs a key, replacing the one before.
pub async fn put(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Json(body): Json<Input>,
) -> Result<StatusCode, Error> {
    require_owner(&app, &me).await?;
    let found = check(&app.license_key, &body.key)?;
    let mut tx = app.sys.begin().await?;
    install(&mut tx, body.key.trim(), Some(me.id)).await?;
    audit::record(&mut *tx, Some(&me), "update", &describe(&found), &ip, true).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
) -> Result<StatusCode, Error> {
    require_owner(&app, &me).await?;
    let mut tx = app.sys.begin().await?;
    let removed = sqlx::query("DELETE FROM license WHERE id = 1")
        .execute(&mut *tx)
        .await?;
    if removed.rows_affected() == 0 {
        return Err(Error::NotFound);
    }
    audit::record(&mut *tx, Some(&me), "delete", "license", &ip, true).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn install(
    db: &mut sqlx::PgConnection,
    key: &str,
    by: Option<uuid::Uuid>,
) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO license (id, key, installed_by) VALUES (1, $1, $2)
         ON CONFLICT (id) DO UPDATE SET key = $1, installed_by = $2, installed_at = now()",
    )
    .bind(key)
    .bind(by)
    .execute(db)
    .await?;
    Ok(())
}

/// The vendor's key that production licenses are signed with.
pub fn vendor_key() -> Vec<u8> {
    license::decode(license::PUBLIC_KEY).unwrap_or_default()
}

/// `dbm-server license install <file>`: for an installation nobody can sign in to yet.
pub async fn install_from_cli(sys: &sqlx::PgPool, text: &str) -> Result<String, Error> {
    let found = check(&vendor_key(), text)?;
    let mut tx = sys.begin().await?;
    install(&mut tx, text.trim(), None).await?;
    audit::record_in(&mut *tx, None, None, "update", &describe(&found), "", true).await?;
    tx.commit().await?;
    Ok(describe(&found))
}

/// Whether another team may be created: the first always, more only on Enterprise.
pub async fn may_add_tenant(sys: &sqlx::PgPool, public_key: &[u8]) -> Result<bool, String> {
    let (tenants, key): (i64, Option<String>) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM tenants), (SELECT key FROM license WHERE id = 1)",
    )
    .fetch_one(sys)
    .await
    .map_err(|e| e.to_string())?;
    let edition = key
        .and_then(|key| license::verify(public_key, &key).ok())
        .map_or(Edition::Community, |l| l.edition_at(now()));
    Ok(tenants == 0 || edition.multi_tenant())
}
