use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    AppState, Error, audit,
    auth::{Auth, Ip, Role, User, check_password_rules, hash_password, normalize_account},
    plan, teams,
};

/// Under the lock, so two admins removing each other cannot leave a team with none.
async fn lock_as_admin(tx: &mut sqlx::PgConnection, me: &User) -> Result<(), Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('dbm-users'))")
        .execute(&mut *tx)
        .await?;
    let still: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM users WHERE id = $1 AND tenant_id = $2 AND role = 'admin')
             OR EXISTS (SELECT 1 FROM memberships WHERE user_id = $1 AND tenant_id = $2 AND role = 'admin')",
    )
    .bind(me.id)
    .bind(me.tenant_id)
    .fetch_one(tx)
    .await?;
    if still { Ok(()) } else { Err(Error::Forbidden) }
}

#[derive(Serialize, sqlx::FromRow)]
pub struct Person {
    id: Uuid,
    name: String,
    email: String,
    role: String,
    /// Invited from another team: only the role here can be changed.
    guest: bool,
    /// Whether two-step verification is on.
    mfa: bool,
    /// Empty for a guest: those belong to the account, not to this team.
    job_title: String,
    phone: String,
}

pub async fn list(State(app): State<AppState>, Auth(me): Auth) -> Result<Json<Vec<Person>>, Error> {
    me.require_admin()?;
    let users = sqlx::query_as(
        "SELECT u.id, u.name, u.email, coalesce(m.role, u.role) AS role, m.user_id IS NOT NULL AS guest,
                u.mfa_at IS NOT NULL AS mfa,
                CASE WHEN m.user_id IS NULL THEN u.job_title ELSE '' END AS job_title,
                CASE WHEN m.user_id IS NULL THEN u.phone ELSE '' END AS phone
         FROM users u LEFT JOIN memberships m ON m.user_id = u.id AND m.tenant_id = $1
         WHERE u.tenant_id = $1 OR m.tenant_id IS NOT NULL ORDER BY u.name LIMIT 500",
    )
    .bind(me.tenant_id)
    .fetch_all(&app.db)
        .await?;
    Ok(Json(users))
}

#[derive(Deserialize)]
pub struct NewUser {
    name: String,
    email: String,
    password: String,
    role: Role,
}

pub async fn create(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Json(body): Json<NewUser>,
) -> Result<(StatusCode, Json<User>), Error> {
    me.require_admin()?;
    let (name, email) = normalize_account(&body.name, &body.email)?;
    check_password_rules(&body.password)?;
    let hash = hash_password(&app, body.password).await?;
    let limits = plan::limits(&app, me.tenant_id).await?;
    let _creating = app.creating.lock().await;
    let used = plan::usage(&app, me.tenant_id).await?.users;
    plan::allow(used < limits.users, "plan_users")?;
    let user = sqlx::query_as::<_, User>(
        "INSERT INTO users (name, email, password_hash, role, tenant_id) VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (email) DO NOTHING RETURNING id, name, email, role, tenant_id",
    )
    .bind(name)
    .bind(email)
    .bind(hash)
    .bind(body.role.as_str())
    .bind(me.tenant_id)
    .fetch_optional(&app.db)
    .await?
    .ok_or(Error::Conflict("email_taken"))?;
    audit::record(
        &app.db,
        Some(&me),
        "create",
        &format!("user {}", user.email),
        &ip,
        true,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(user)))
}

#[derive(Deserialize)]
pub struct UserEdit {
    name: String,
    email: String,
    role: Role,
}

pub async fn update(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Path(id): Path<Uuid>,
    Json(body): Json<UserEdit>,
) -> Result<StatusCode, Error> {
    me.require_admin()?;
    let (name, email) = normalize_account(&body.name, &body.email)?;
    // Nobody changes their own role: that is how the last admin would disappear.
    if id == me.id && body.role.as_str() != "admin" {
        return Err(Error::Invalid("cannot_change_own_role"));
    }
    let mut tx = app.db.begin().await?;
    lock_as_admin(&mut tx, &me).await?;
    let guest: Option<(String, String)> = sqlx::query_as(
        "SELECT u.name, u.email FROM memberships m JOIN users u ON u.id = m.user_id
         WHERE m.user_id = $1 AND m.tenant_id = $2",
    )
    .bind(id)
    .bind(me.tenant_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((old_name, old_email)) = guest {
        // The account belongs to another team.
        if old_name != name || old_email != email {
            return Err(Error::Invalid("guest_account"));
        }
        sqlx::query("UPDATE memberships SET role = $3 WHERE user_id = $1 AND tenant_id = $2")
            .bind(id)
            .bind(me.tenant_id)
            .bind(body.role.as_str())
            .execute(&mut *tx)
            .await?;
        let target = format!("user {email}, role {}", body.role.as_str());
        audit::record(&mut *tx, Some(&me), "update", &target, &ip, true).await?;
        tx.commit().await?;
        return Ok(StatusCode::NO_CONTENT);
    }
    // Changing an address hands the account to whoever reads it, with all it can do.
    if id != me.id {
        let shared: Option<bool> = sqlx::query_scalar(
            "SELECT email <> $2 AND reaches_beyond_home(id) FROM users
             WHERE id = $1 AND tenant_id = $3",
        )
        .bind(id)
        .bind(&email)
        .bind(me.tenant_id)
        .fetch_optional(&mut *tx)
        .await?;
        if shared == Some(true) {
            return Err(Error::Invalid("email_shared"));
        }
    }
    let found = sqlx::query(
        "UPDATE users SET name = $2, email = $3, role = $4 WHERE id = $1 AND tenant_id = $5",
    )
    .bind(id)
    .bind(name)
    .bind(&email)
    .bind(body.role.as_str())
    .bind(me.tenant_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| match Error::from(e) {
        Error::Conflict("duplicate") => Error::Conflict("email_taken"),
        other => other,
    })?;
    if found.rows_affected() == 0 {
        return Err(Error::NotFound);
    }
    let target = format!("user {email}, role {}", body.role.as_str());
    audit::record(&mut *tx, Some(&me), "update", &target, &ip, true).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn remove(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Error> {
    me.require_admin()?;
    if id == me.id {
        return Err(Error::Invalid("cannot_delete_self"));
    }
    let mut tx = app.db.begin().await?;
    lock_as_admin(&mut tx, &me).await?;
    let guest: Option<String> = sqlx::query_scalar(
        "DELETE FROM memberships m USING users u
         WHERE m.user_id = $1 AND m.tenant_id = $2 AND u.id = m.user_id RETURNING u.email",
    )
    .bind(id)
    .bind(me.tenant_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(email) = guest {
        // Their account stays; what it could do here ends.
        sqlx::query("DELETE FROM api_tokens WHERE user_id = $1 AND tenant_id = $2")
            .bind(id)
            .bind(me.tenant_id)
            .execute(&mut *tx)
            .await?;
        let target = format!("user {email}");
        audit::record(&mut *tx, Some(&me), "delete", &target, &ip, true).await?;
        tx.commit().await?;
        return Ok(StatusCode::NO_CONTENT);
    }
    // Deleting an account takes it out of every team.
    if teams::sole_admin_elsewhere(&app, id, me.tenant_id).await? {
        return Err(Error::Conflict("sole_admin"));
    }
    let email: String =
        sqlx::query_scalar("DELETE FROM users WHERE id = $1 AND tenant_id = $2 RETURNING email")
            .bind(id)
            .bind(me.tenant_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::NotFound)?;
    audit::record(
        &mut *tx,
        Some(&me),
        "delete",
        &format!("user {email}"),
        &ip,
        true,
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
