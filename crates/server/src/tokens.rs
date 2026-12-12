//! API tokens: a signed-in person creates one for a script or the CLI. It acts as that
//! person, with their role, on the few routes listed here and nowhere else.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::{MatchedPath, Path, State},
    http::{Method, StatusCode, header, request::Parts},
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    AppState, Error, audit,
    auth::{Auth, Ip, User, new_token, token_hash},
    plan,
    resources::named,
};

/// Marks a value as a token of this product, so scanners can find one that leaked.
const PREFIX: &str = "dbm_";
const MAX_DAYS: i64 = 365;
const MAX_PER_USER: i64 = 20;
const PER_MINUTE: u32 = 120;

/// Everything a token may call. Accounts, passwords, keys, licenses, billing, secrets and
/// deleting are for signed-in people only.
const ALLOWED: &[(Method, &str)] = &[
    (Method::GET, "/api/database-servers"),
    (Method::GET, "/api/destinations"),
    (Method::GET, "/api/backups"),
    (Method::POST, "/api/backups/{id}/run"),
    (Method::GET, "/api/snapshots"),
    (Method::GET, "/api/snapshots/{id}"),
    (Method::POST, "/api/snapshots/{id}/restore"),
    (Method::GET, "/api/jobs"),
    (Method::GET, "/api/jobs/{id}"),
    (Method::POST, "/api/jobs/{id}/cancel"),
];

/// Added for a token made to set things up, such as for an AI assistant: backup entries, their
/// schedules and retention. Still nothing that carries a secret and nothing that deletes.
const CONFIGURE: &[(Method, &str)] = &[
    (Method::POST, "/api/backups"),
    (Method::PUT, "/api/backups/{id}"),
];

/// Requests per token in the current minute.
#[derive(Default)]
pub struct Rate(Mutex<HashMap<Uuid, (Instant, u32)>>);

impl Rate {
    fn allow(&self, token: Uuid) -> bool {
        let mut map = self.0.lock().unwrap();
        map.retain(|_, (since, _)| since.elapsed() < Duration::from_secs(60));
        let (_, count) = map.entry(token).or_insert((Instant::now(), 0));
        *count += 1;
        *count <= PER_MINUTE
    }
}

pub fn bearer(parts: &Parts) -> Option<&str> {
    parts
        .headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

/// The owner of a token, then the token itself and whether it may change backup entries.
type Found = (Uuid, String, String, String, Uuid, Uuid, String, bool);

/// Who a token stands for, if it may make this request.
pub async fn user(state: &AppState, parts: &Parts, token: &str) -> Result<User, Error> {
    let found: Option<Found> = sqlx::query_as(
        "SELECT u.id, u.name, u.email, coalesce(m.role, u.role), k.tenant_id, k.id, k.name, k.configure
         FROM api_tokens k JOIN users u ON u.id = k.user_id
         JOIN tenants t ON t.id = k.tenant_id
         JOIN tenants home ON home.id = u.tenant_id
         LEFT JOIN memberships m ON m.user_id = u.id AND m.tenant_id = k.tenant_id
         WHERE k.token_hash = $1 AND k.expires_at > now() AND t.suspended_at IS NULL
           AND home.suspended_at IS NULL
           AND (u.tenant_id = k.tenant_id OR m.tenant_id IS NOT NULL)",
    )
    .bind(token_hash(token))
    .fetch_optional(&state.sys)
    .await?;
    let (id, name, email, role, tenant_id, key, key_name, configure) =
        found.ok_or(Error::Unauthorized)?;
    let route = parts
        .extensions
        .get::<MatchedPath>()
        .map(MatchedPath::as_str);
    let listed = ALLOWED
        .iter()
        .chain(if configure { CONFIGURE } else { &[] })
        .any(|(method, path)| *method == parts.method && Some(*path) == route);
    if !listed {
        return Err(Error::Forbidden);
    }
    if !state.token_rate.allow(key) {
        return Err(Error::TooManyAttempts);
    }
    crate::tenant::enter(tenant_id);
    plan::allow(plan::limits(state, tenant_id).await?.api, "plan_api")?;
    sqlx::query(
        "UPDATE api_tokens SET last_used_at = now()
         WHERE id = $1 AND (last_used_at IS NULL OR last_used_at < now() - interval '1 minute')",
    )
    .bind(key)
    .execute(&state.db)
    .await?;
    Ok(User {
        id,
        // The audit log and job list show which token acted.
        name: format!("{name} (token {key_name})"),
        email,
        role,
        tenant_id,
    })
}

#[derive(Serialize, sqlx::FromRow)]
pub struct Token {
    id: Uuid,
    name: String,
    owner: String,
    configure: bool,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    expires_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    last_used_at: Option<OffsetDateTime>,
}

/// One's own tokens; an administrator sees the whole team's, to be able to remove them.
pub async fn list(State(app): State<AppState>, Auth(me): Auth) -> Result<Json<Vec<Token>>, Error> {
    let rows = sqlx::query_as(
        "SELECT k.id, k.name, u.name AS owner, k.configure, k.created_at, k.expires_at, k.last_used_at
         FROM api_tokens k JOIN users u ON u.id = k.user_id
         WHERE k.tenant_id = $1 AND ($2 OR k.user_id = $3)
         ORDER BY k.created_at DESC LIMIT 200",
    )
    .bind(me.tenant_id)
    .bind(me.role == "admin")
    .bind(me.id)
    .fetch_all(&app.db)
    .await?;
    Ok(Json(rows))
}

#[derive(Deserialize)]
pub struct NewToken {
    name: String,
    days: i64,
    /// May also create and edit backup entries.
    #[serde(default)]
    configure: bool,
}

#[derive(Serialize)]
pub struct Created {
    /// Shown once; only its hash is stored.
    token: String,
}

pub async fn create(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Json(body): Json<NewToken>,
) -> Result<(StatusCode, Json<Created>), Error> {
    plan::allow(plan::limits(&app, me.tenant_id).await?.api, "plan_api")?;
    let name = named(&body.name, "name")?;
    if !(1..=MAX_DAYS).contains(&body.days) {
        return Err(Error::Invalid("days"));
    }
    let held: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM api_tokens WHERE tenant_id = $1 AND user_id = $2 AND expires_at > now()",
    )
    .bind(me.tenant_id)
    .bind(me.id)
    .fetch_one(&app.db)
    .await?;
    if held >= MAX_PER_USER {
        return Err(Error::Conflict("too_many_tokens"));
    }
    let token = format!("{PREFIX}{}", new_token());
    sqlx::query(
        "INSERT INTO api_tokens (tenant_id, user_id, name, token_hash, expires_at, configure)
         VALUES ($1, $2, $3, $4, now() + make_interval(days => $5), $6)",
    )
    .bind(me.tenant_id)
    .bind(me.id)
    .bind(&name)
    .bind(token_hash(&token))
    .bind(body.days as i32)
    .bind(body.configure)
    .execute(&app.db)
    .await?;
    let target = match body.configure {
        true => format!("API token {name} that may change backup entries"),
        false => format!("API token {name}"),
    };
    audit::record(&app.db, Some(&me), "create", &target, &ip, true).await?;
    Ok((StatusCode::CREATED, Json(Created { token })))
}

pub async fn remove(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Error> {
    let name: String = sqlx::query_scalar(
        "DELETE FROM api_tokens WHERE id = $1 AND tenant_id = $2 AND ($3 OR user_id = $4) RETURNING name",
    )
    .bind(id)
    .bind(me.tenant_id)
    .bind(me.role == "admin")
    .bind(me.id)
    .fetch_optional(&app.db)
    .await?
    .ok_or(Error::NotFound)?;
    let target = format!("API token {name}");
    audit::record(&app.db, Some(&me), "delete", &target, &ip, true).await?;
    Ok(StatusCode::NO_CONTENT)
}
