//! Several teams for one account: invitations, switching between them, and new workspaces.
//! Every query here that crosses teams is keyed by the signed-in account.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use axum_extra::extract::cookie::CookieJar;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    AppState, Error, audit,
    auth::{Auth, Ip, Role, User, normalize_account, session_hash},
    plan,
    resources::named,
};

/// Teams one account may administer through memberships.
const MAX_WORKSPACES: i64 = 20;
const MAX_INVITATIONS: i64 = 50;

const PROVEN_ONLY: bool = false;

#[derive(Serialize, sqlx::FromRow)]
pub struct Team {
    id: Uuid,
    name: String,
    role: String,
    /// The team that owns the account; it cannot be left.
    home: bool,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct Invited {
    id: Uuid,
    team: String,
    role: String,
}

#[derive(Serialize)]
pub struct Mine {
    active: Uuid,
    teams: Vec<Team>,
    invitations: Vec<Invited>,
    /// Invitations wait for this account to prove its address.
    unproven: bool,
    can_create: bool,
}

pub async fn mine(State(app): State<AppState>, Auth(me): Auth) -> Result<Json<Mine>, Error> {
    let teams = sqlx::query_as(
        "SELECT t.id, t.name, u.role, true AS home FROM users u JOIN tenants t ON t.id = u.tenant_id
          WHERE u.id = $1
         UNION ALL
         SELECT t.id, t.name, m.role, false FROM memberships m JOIN tenants t ON t.id = m.tenant_id
          WHERE m.user_id = $1 AND t.suspended_at IS NULL
         ORDER BY home DESC, name",
    )
    .bind(me.id)
    .fetch_all(&app.sys)
    .await?;
    let proven = proven(&app, me.id).await?;
    let invitations: Vec<Invited> = sqlx::query_as(
        "SELECT i.id, t.name AS team, i.role FROM invitations i JOIN tenants t ON t.id = i.tenant_id
         WHERE i.email = $1 ORDER BY i.created_at LIMIT 50",
    )
    .bind(&me.email)
    .fetch_all(&app.sys)
    .await?;
    let can_create = me.role == "admin" && plan::limits(&app, me.tenant_id).await?.workspaces;
    Ok(Json(Mine {
        active: me.tenant_id,
        teams,
        unproven: !proven && !invitations.is_empty(),
        invitations: if proven { invitations } else { Vec::new() },
        can_create,
    }))
}

async fn proven(app: &AppState, user: Uuid) -> Result<bool, Error> {
    if !PROVEN_ONLY {
        return Ok(true);
    }
    Ok(
        sqlx::query_scalar("SELECT email_verified_at IS NOT NULL FROM users WHERE id = $1")
            .bind(user)
            .fetch_one(&app.sys)
            .await?,
    )
}

#[derive(Deserialize)]
pub struct Named {
    name: String,
}

#[derive(Serialize)]
pub struct Created {
    id: Uuid,
}

/// A new team for a client, on the smallest plan, with its creator as administrator.
pub async fn create(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Json(body): Json<Named>,
) -> Result<(StatusCode, Json<Created>), Error> {
    me.require_admin()?;
    plan::allow(
        plan::limits(&app, me.tenant_id).await?.workspaces,
        "plan_workspaces",
    )?;
    let name = named(&body.name, "name")?;
    let mut tx = app.sys.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('dbm-users'))")
        .execute(&mut *tx)
        .await?;
    let held: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM memberships WHERE user_id = $1 AND role = 'admin'",
    )
    .bind(me.id)
    .fetch_one(&mut *tx)
    .await?;
    if held >= MAX_WORKSPACES {
        return Err(Error::Conflict("too_many_workspaces"));
    }
    let slug = format!("w-{}", &Uuid::new_v4().simple().to_string()[..12]);
    let id: Uuid =
        sqlx::query_scalar("INSERT INTO tenants (name, slug) VALUES ($1, $2) RETURNING id")
            .bind(&name)
            .bind(&slug)
            .fetch_one(&mut *tx)
            .await?;
    sqlx::query("INSERT INTO memberships (user_id, tenant_id, role) VALUES ($1, $2, 'admin')")
        .bind(me.id)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    // Both teams get the line: the one it was made from, and the new one.
    let target = format!("workspace {name}");
    audit::record(&mut *tx, Some(&me), "create", &target, &ip, true).await?;
    let there = User {
        tenant_id: id,
        ..me
    };
    audit::record(&mut *tx, Some(&there), "create", &target, &ip, true).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(Created { id })))
}

pub async fn rename(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Json(body): Json<Named>,
) -> Result<StatusCode, Error> {
    me.require_admin()?;
    let name = named(&body.name, "name")?;
    sqlx::query("UPDATE tenants SET name = $2 WHERE id = $1")
        .bind(me.tenant_id)
        .bind(&name)
        .execute(&app.sys)
        .await?;
    let target = format!("team name {name}");
    audit::record(&app.db, Some(&me), "update", &target, &ip, true).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct Switch {
    tenant_id: Uuid,
}

pub async fn switch(
    State(app): State<AppState>,
    Auth(me): Auth,
    jar: CookieJar,
    Json(body): Json<Switch>,
) -> Result<StatusCode, Error> {
    let session = session_hash(&jar).ok_or(Error::Unauthorized)?;
    // NULL for the account's own team.
    let changed = sqlx::query(
        "UPDATE sessions s SET tenant_id = nullif($3, u.tenant_id) FROM users u
         WHERE s.token_hash = $1 AND u.id = s.user_id AND u.id = $2
           AND EXISTS (SELECT 1 FROM tenants t WHERE t.id = $3 AND t.suspended_at IS NULL
               AND (t.id = u.tenant_id OR EXISTS
                   (SELECT 1 FROM memberships m WHERE m.user_id = u.id AND m.tenant_id = t.id)))",
    )
    .bind(session)
    .bind(me.id)
    .bind(body.tenant_id)
    .execute(&app.sys)
    .await?;
    if changed.rows_affected() == 0 {
        return Err(Error::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Whether taking `user` out of every team but `keep` would leave one without an administrator.
pub async fn sole_admin_elsewhere(app: &AppState, user: Uuid, keep: Uuid) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM memberships m WHERE m.user_id = $1 AND m.role = 'admin' AND m.tenant_id <> $2
               AND NOT EXISTS (SELECT 1 FROM memberships o
                   WHERE o.tenant_id = m.tenant_id AND o.role = 'admin' AND o.user_id <> $1)
               AND NOT EXISTS (SELECT 1 FROM users h
                   WHERE h.tenant_id = m.tenant_id AND h.role = 'admin' AND h.id <> $1))",
    )
    .bind(user)
    .bind(keep)
    .fetch_one(&app.sys)
    .await?)
}

/// Leaving a team one was invited to.
pub async fn leave(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Error> {
    // A team nobody can administer any more could never be changed or paid for again.
    if sole_admin_elsewhere(&app, me.id, Uuid::nil()).await? {
        let only_here: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT 1 FROM memberships
                 WHERE tenant_id = $1 AND role = 'admin' AND user_id <> $2)
             AND NOT EXISTS (SELECT 1 FROM users WHERE tenant_id = $1 AND role = 'admin' AND id <> $2)
             AND EXISTS (SELECT 1 FROM memberships
                 WHERE tenant_id = $1 AND user_id = $2 AND role = 'admin')",
        )
        .bind(id)
        .bind(me.id)
        .fetch_one(&app.sys)
        .await?;
        if only_here {
            return Err(Error::Conflict("sole_admin"));
        }
    }
    let found = sqlx::query("DELETE FROM memberships WHERE user_id = $1 AND tenant_id = $2")
        .bind(me.id)
        .bind(id)
        .execute(&app.sys)
        .await?;
    if found.rows_affected() == 0 {
        return Err(Error::NotFound);
    }
    sqlx::query("DELETE FROM api_tokens WHERE user_id = $1 AND tenant_id = $2")
        .bind(me.id)
        .bind(id)
        .execute(&app.sys)
        .await?;
    // Sessions working there go back to the account's own team.
    sqlx::query("UPDATE sessions SET tenant_id = NULL WHERE user_id = $1 AND tenant_id = $2")
        .bind(me.id)
        .bind(id)
        .execute(&app.sys)
        .await?;
    let gone = User {
        tenant_id: id,
        ..me
    };
    audit::record(&app.sys, Some(&gone), "delete", "own membership", &ip, true).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn accept(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Error> {
    if !proven(&app, me.id).await? {
        return Err(Error::Invalid("oauth_unverified"));
    }
    let found: Option<(Uuid, String)> =
        sqlx::query_as("SELECT tenant_id, role FROM invitations WHERE id = $1 AND email = $2")
            .bind(id)
            .bind(&me.email)
            .fetch_optional(&app.sys)
            .await?;
    let (tenant, role) = found.ok_or(Error::NotFound)?;
    // The limit is the inviting team's.
    crate::tenant::enter(tenant);
    let limits = plan::limits(&app, tenant).await?;
    let _creating = app.creating.lock().await;
    let used = plan::usage(&app, tenant).await?.users;
    plan::allow(used < limits.users, "plan_users")?;
    let mut tx = app.sys.begin().await?;
    let taken = sqlx::query("DELETE FROM invitations WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    if taken.rows_affected() == 0 {
        return Err(Error::NotFound);
    }
    sqlx::query(
        "INSERT INTO memberships (user_id, tenant_id, role) VALUES ($1, $2, $3)
         ON CONFLICT (user_id, tenant_id) DO NOTHING",
    )
    .bind(me.id)
    .bind(tenant)
    .bind(&role)
    .execute(&mut *tx)
    .await?;
    let joined = User {
        tenant_id: tenant,
        role,
        ..me
    };
    let target = format!("user {}, invitation accepted", joined.email);
    audit::record(&mut *tx, Some(&joined), "create", &target, &ip, true).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn decline(
    State(app): State<AppState>,
    Auth(me): Auth,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Error> {
    let found = sqlx::query("DELETE FROM invitations WHERE id = $1 AND email = $2")
        .bind(id)
        .bind(&me.email)
        .execute(&app.sys)
        .await?;
    if found.rows_affected() == 0 {
        return Err(Error::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, sqlx::FromRow)]
pub struct Invitation {
    id: Uuid,
    email: String,
    role: String,
}

pub async fn invitations(
    State(app): State<AppState>,
    Auth(me): Auth,
) -> Result<Json<Vec<Invitation>>, Error> {
    me.require_admin()?;
    let rows = sqlx::query_as(
        "SELECT id, email, role FROM invitations WHERE tenant_id = $1 ORDER BY created_at LIMIT 50",
    )
    .bind(me.tenant_id)
    .fetch_all(&app.db)
    .await?;
    Ok(Json(rows))
}

#[derive(Deserialize)]
pub struct Invite {
    email: String,
    role: Role,
}

/// Answers the same whether or not an account has that address.
pub async fn invite(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Json(body): Json<Invite>,
) -> Result<StatusCode, Error> {
    me.require_admin()?;
    let (_, email) = normalize_account("invited", &body.email)?;
    let limits = plan::limits(&app, me.tenant_id).await?;
    let used = plan::usage(&app, me.tenant_id).await?.users;
    plan::allow(used < limits.users, "plan_users")?;
    // Only this team's own accounts are visible here.
    let member: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM users u WHERE u.email = $1 AND (u.tenant_id = $2 OR EXISTS
             (SELECT 1 FROM memberships m WHERE m.user_id = u.id AND m.tenant_id = $2)))",
    )
    .bind(&email)
    .bind(me.tenant_id)
    .fetch_one(&app.db)
    .await?;
    if member {
        return Err(Error::Conflict("already_member"));
    }
    let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM invitations WHERE tenant_id = $1")
        .bind(me.tenant_id)
        .fetch_one(&app.db)
        .await?;
    if pending >= MAX_INVITATIONS {
        return Err(Error::TooManyAttempts);
    }
    sqlx::query(
        "INSERT INTO invitations (tenant_id, email, role) VALUES ($1, $2, $3)
         ON CONFLICT (tenant_id, email) DO UPDATE SET role = excluded.role",
    )
    .bind(me.tenant_id)
    .bind(&email)
    .bind(body.role.as_str())
    .execute(&app.db)
    .await?;
    let target = format!("invitation {email}, role {}", body.role.as_str());
    audit::record(&app.db, Some(&me), "create", &target, &ip, true).await?;
    Ok(StatusCode::CREATED)
}

pub async fn withdraw(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Error> {
    me.require_admin()?;
    let email: String = sqlx::query_scalar(
        "DELETE FROM invitations WHERE id = $1 AND tenant_id = $2 RETURNING email",
    )
    .bind(id)
    .bind(me.tenant_id)
    .fetch_optional(&app.db)
    .await?
    .ok_or(Error::NotFound)?;
    let target = format!("invitation {email}");
    audit::record(&app.db, Some(&me), "delete", &target, &ip, true).await?;
    Ok(StatusCode::NO_CONTENT)
}
