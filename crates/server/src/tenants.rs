//! Customers (tenants) from the server console. The operator creates them and sets their
//! plan; whoever can run this already controls the server and its database.

use argon2::{Argon2, PasswordHasher, password_hash::phc::PasswordHash};
use sqlx::PgPool;

use crate::{
    Error, audit,
    auth::{check_password_rules, normalize_account},
};

pub const PLANS: [&str; 3] = ["lite", "plus", "max"];

fn fail(error: sqlx::Error) -> String {
    error.to_string()
}

fn audited(error: Error) -> String {
    match error {
        Error::Internal(detail) => detail,
        _ => "could not write the audit log".into(),
    }
}

fn check_slug(slug: &str) -> Result<(), String> {
    let ok = !slug.is_empty()
        && slug.len() <= 63
        && !slug.starts_with('-')
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if ok {
        Ok(())
    } else {
        Err("the short name uses lowercase letters, digits and -, at most 63 characters".into())
    }
}

/// A tenant with its first administrator. Everything else the tenant adds itself.
pub async fn create(
    db: &PgPool,
    slug: &str,
    name: &str,
    admin_email: &str,
    password: &str,
) -> Result<(), String> {
    check_slug(slug)?;
    let name = name.trim();
    if name.is_empty() || name.len() > 100 {
        return Err("the tenant name must be 1 to 100 characters".into());
    }
    let (admin, email) = normalize_account("Administrator", admin_email)
        .map_err(|_| "the administrator needs an e-mail address".to_owned())?;
    check_password_rules(password).map_err(|_| "the password must be 12 to 256 characters")?;
    let hash = Argon2::default()
        .hash_password(password.as_bytes())
        .map(|h: PasswordHash| h.to_string())
        .map_err(|e| e.to_string())?;

    let mut tx = db.begin().await.map_err(fail)?;
    let tenant: Option<uuid::Uuid> = sqlx::query_scalar(
        "INSERT INTO tenants (name, slug) VALUES ($1, $2) ON CONFLICT (slug) DO NOTHING RETURNING id",
    )
    .bind(name)
    .bind(slug)
    .fetch_optional(&mut *tx)
    .await
    .map_err(fail)?;
    let tenant = tenant.ok_or_else(|| format!("a tenant {slug} exists already"))?;
    let created = sqlx::query(
        "INSERT INTO users (name, email, password_hash, role, tenant_id)
         VALUES ($1, $2, $3, 'admin', $4) ON CONFLICT (email) DO NOTHING",
    )
    .bind(admin)
    .bind(&email)
    .bind(hash)
    .bind(tenant)
    .execute(&mut *tx)
    .await
    .map_err(fail)?;
    if created.rows_affected() == 0 {
        return Err(format!("{email} belongs to an account already"));
    }
    let target = format!("tenant {slug} created from the server console, plan lite");
    audit::record_in(
        &mut *tx,
        Some(tenant),
        None,
        "create",
        &target,
        "console",
        true,
    )
    .await
    .map_err(audited)?;
    tx.commit().await.map_err(fail)
}

pub async fn set_plan(db: &PgPool, slug: &str, plan: &str) -> Result<(), String> {
    if !PLANS.contains(&plan) {
        return Err(format!("the plan is one of {}", PLANS.join(", ")));
    }
    let mut tx = db.begin().await.map_err(fail)?;
    let tenant: uuid::Uuid =
        sqlx::query_scalar("UPDATE tenants SET plan = $2 WHERE slug = $1 RETURNING id")
            .bind(slug)
            .bind(plan)
            .fetch_optional(&mut *tx)
            .await
            .map_err(fail)?
            .ok_or_else(|| format!("no tenant {slug}"))?;
    let target = format!("plan of tenant {slug} set to {plan} from the server console");
    audit::record_in(
        &mut *tx,
        Some(tenant),
        None,
        "update",
        &target,
        "console",
        true,
    )
    .await
    .map_err(audited)?;
    tx.commit().await.map_err(fail)
}

/// One line per tenant: short name, plan, accounts, name.
pub async fn list(db: &PgPool) -> Result<Vec<String>, String> {
    let rows: Vec<(String, String, String, i64)> = sqlx::query_as(
        "SELECT t.slug, t.plan, t.name, (SELECT count(*) FROM users u WHERE u.tenant_id = t.id)
         FROM tenants t ORDER BY t.created_at, t.slug",
    )
    .fetch_all(db)
    .await
    .map_err(fail)?;
    Ok(rows
        .into_iter()
        .map(|(slug, plan, name, users)| format!("{slug}\t{plan}\t{users} accounts\t{name}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::check_slug;

    #[test]
    fn short_names_are_url_safe() {
        assert!(check_slug("acme-2").is_ok());
        for bad in ["", "-acme", "Acme", "a b", "a/b", &"a".repeat(64)] {
            assert!(check_slug(bad).is_err(), "{bad}");
        }
    }
}
