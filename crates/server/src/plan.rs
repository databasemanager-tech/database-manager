//! What the tenant's plan allows, checked where something is created or changed. A tenant
//! that moves to a smaller plan keeps what it has: only new or edited things are refused.

use axum::{Json, extract::State};
use dbm_shared::plan::Limits;
use serde::Serialize;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::{AppState, Error, auth::Auth, schedule};

/// Self-hosted: the installation's edition, the same for every team.
pub async fn limits(app: &AppState, _tenant: Uuid) -> Result<Limits, Error> {
    Ok(crate::license::edition(app).await?.limits())
}

/// `Ok` when `allowed`, else a 402 with the stable `code`.
pub fn allow(allowed: bool, code: &'static str) -> Result<(), Error> {
    if allowed {
        Ok(())
    } else {
        Err(Error::PlanLimit(code))
    }
}

#[derive(Serialize, Default)]
pub struct Usage {
    pub agents: i64,
    pub databases: i64,
    pub destinations: i64,
    pub users: i64,
}

/// Agents include the ones whose token is still waiting to be used.
pub async fn usage(app: &AppState, tenant: Uuid) -> Result<Usage, Error> {
    let (agents, databases, destinations, users) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM agents WHERE tenant_id = $1)
                  + (SELECT count(*) FROM enrollment_tokens
                     WHERE tenant_id = $1 AND agent_id IS NULL AND used_at IS NULL AND expires_at > now()),
                (SELECT count(*) FROM database_servers WHERE tenant_id = $1),
                (SELECT count(*) FROM destinations WHERE tenant_id = $1),
                (SELECT count(*) FROM users WHERE tenant_id = $1)
                  + (SELECT count(*) FROM memberships WHERE tenant_id = $1)",
    )
    .bind(tenant)
    .fetch_one(&app.db)
    .await?;
    Ok(Usage {
        agents,
        databases,
        destinations,
        users,
    })
}

/// A schedule may not run more often than the plan allows. Every run of the next year is
/// compared, so a pattern that is sparse now and dense later is caught too. The loop ends at
/// the first run too close to its predecessor, and a passing schedule has at most
/// `525600 / floor` runs, so it stays short.
pub fn check_schedule(limits: &Limits, pattern: &str, timezone: &str) -> Result<(), Error> {
    // A day shortened by daylight saving time is still a daily schedule.
    let floor = match limits.min_interval_minutes {
        m if m >= 24 * 60 => m - 60,
        m => m,
    };
    let now = OffsetDateTime::now_utc();
    let mut next = schedule::next_after(pattern, timezone, now)?;
    if floor <= 1 {
        return Ok(());
    }
    let end = now + Duration::days(366);
    while next < end {
        let after = schedule::next_after(pattern, timezone, next)?;
        if after - next < Duration::minutes(floor) {
            return Err(Error::PlanLimit("plan_schedule"));
        }
        next = after;
    }
    Ok(())
}

/// Days and months are capped, rotation needs the plan, "keep everything" is the user's
/// storage and never limited.
pub fn check_retention(
    limits: &Limits,
    unit: Option<&str>,
    value: Option<i32>,
) -> Result<(), Error> {
    let days = match (unit, value) {
        (Some("days"), Some(v)) => i64::from(v),
        (Some("months"), Some(v)) => i64::from(v) * 30,
        (Some("gfs"), _) => return allow(limits.gfs, "plan_retention"),
        _ => return Ok(()),
    };
    allow(days <= limits.max_retention_days, "plan_retention")
}

#[derive(Serialize)]
pub struct Current {
    /// The cloud plan; `None` on a self-hosted installation, which has `license` instead.
    plan: Option<&'static str>,
    license: Option<crate::license::View>,
    limits: Limits,
    usage: Usage,
}

pub async fn get(State(app): State<AppState>, Auth(me): Auth) -> Result<Json<Current>, Error> {
    let (plan, license) = (None, Some(crate::license::view(&app).await?));
    Ok(Json(Current {
        plan,
        license,
        limits: limits(&app, me.tenant_id).await?,
        usage: usage(&app, me.tenant_id).await?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbm_shared::plan::Plan;

    #[test]
    fn schedules_and_retention_follow_the_plan() {
        let (lite, plus, max) = (Plan::Lite.limits(), Plan::Plus.limits(), Plan::Max.limits());
        assert!(check_schedule(&lite, "0 3 * * *", "Europe/Berlin").is_ok());
        assert!(check_schedule(&lite, "0 3 * * 1", "UTC").is_ok());
        assert!(check_schedule(&lite, "0 */6 * * *", "UTC").is_err());
        assert!(check_schedule(&plus, "0 * * * *", "UTC").is_ok());
        assert!(check_schedule(&plus, "*/30 * * * *", "UTC").is_err());
        assert!(check_schedule(&plus, "0,20 * * * *", "UTC").is_err());
        // Sparse at first, dense later: only the whole year shows it.
        assert!(check_schedule(&plus, "0,10 0 31 12 *", "UTC").is_err());
        assert!(check_schedule(&lite, "0 0 * * *", "America/New_York").is_ok());
        assert!(check_schedule(&max, "* * * * *", "UTC").is_ok());

        assert!(check_retention(&lite, Some("days"), Some(30)).is_ok());
        assert!(check_retention(&lite, Some("days"), Some(31)).is_err());
        assert!(check_retention(&lite, Some("months"), Some(2)).is_err());
        assert!(check_retention(&lite, None, None).is_ok());
        assert!(check_retention(&plus, Some("months"), Some(12)).is_ok());
        assert!(check_retention(&plus, Some("months"), Some(13)).is_err());
        assert!(check_retention(&plus, Some("gfs"), Some(1)).is_err());
        assert!(check_retention(&max, Some("gfs"), None).is_ok());
    }
}
