//! The company name and logo a team puts on the reports it hands to others.

use axum::{Json, extract::State, http::StatusCode};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

use crate::{
    AppState, Error, audit,
    auth::{Auth, Ip},
    plan,
    resources::named,
};

const MAX_LOGO: usize = 200 * 1024;

#[derive(Serialize)]
pub struct Branding {
    name: String,
    /// A `data:` URL.
    logo: Option<String>,
}

/// `null` when nothing is set, or the plan no longer includes it.
pub async fn get(
    State(app): State<AppState>,
    Auth(me): Auth,
) -> Result<Json<Option<Branding>>, Error> {
    if !plan::limits(&app, me.tenant_id).await?.workspaces {
        return Ok(Json(None));
    }
    let found: Option<(String, Option<Vec<u8>>, Option<String>)> =
        sqlx::query_as("SELECT name, logo, logo_type FROM tenant_branding WHERE tenant_id = $1")
            .bind(me.tenant_id)
            .fetch_optional(&app.db)
            .await?;
    Ok(Json(found.map(|(name, logo, kind)| {
        Branding {
            name,
            logo: logo
                .zip(kind)
                .map(|(bytes, kind)| format!("data:{kind};base64,{}", STANDARD.encode(bytes))),
        }
    })))
}

#[derive(Deserialize)]
pub struct Edit {
    name: String,
    /// A new logo as a `data:` URL; absent keeps the stored one.
    logo: Option<String>,
    #[serde(default)]
    remove_logo: bool,
}

/// PNG or JPEG by their first bytes, not by what the sender calls them. SVG can hold script.
pub(crate) fn image(
    data_url: &str,
    max: usize,
    code: &'static str,
) -> Result<(Vec<u8>, &'static str), Error> {
    let bytes = data_url
        .split_once(";base64,")
        .and_then(|(_, data)| STANDARD.decode(data).ok())
        .filter(|bytes| bytes.len() <= max)
        .ok_or(Error::Invalid(code))?;
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Ok((bytes, "image/png"))
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Ok((bytes, "image/jpeg"))
    } else {
        Err(Error::Invalid(code))
    }
}

pub async fn put(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Json(body): Json<Edit>,
) -> Result<StatusCode, Error> {
    me.require_admin()?;
    plan::allow(
        plan::limits(&app, me.tenant_id).await?.workspaces,
        "plan_branding",
    )?;
    let name = named(&body.name, "name")?;
    let (logo, kind) = body
        .logo
        .as_deref()
        .map(|url| image(url, MAX_LOGO, "logo"))
        .transpose()?
        .unzip();
    sqlx::query(
        "INSERT INTO tenant_branding (tenant_id, name, logo, logo_type) VALUES ($1, $2, $3, $4)
         ON CONFLICT (tenant_id) DO UPDATE SET name = excluded.name, updated_at = now(),
             logo = CASE WHEN $5 THEN NULL ELSE coalesce(excluded.logo, tenant_branding.logo) END,
             logo_type = CASE WHEN $5 THEN NULL ELSE coalesce(excluded.logo_type, tenant_branding.logo_type) END",
    )
    .bind(me.tenant_id)
    .bind(&name)
    .bind(logo)
    .bind(kind)
    .bind(body.remove_logo)
    .execute(&app.db)
    .await?;
    audit::record(&app.db, Some(&me), "update", "report branding", &ip, true).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn remove(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
) -> Result<StatusCode, Error> {
    me.require_admin()?;
    sqlx::query("DELETE FROM tenant_branding WHERE tenant_id = $1")
        .bind(me.tenant_id)
        .execute(&app.db)
        .await?;
    audit::record(&app.db, Some(&me), "delete", "report branding", &ip, true).await?;
    Ok(StatusCode::NO_CONTENT)
}
