//! Removes history older than the plan keeps: audit lines and finished jobs with their logs.
//! A backup that still exists keeps the job that made it, so its log stays readable.

use crate::{AppState, Error};

/// How long past the plan's window a row is kept, so a tenant that moves up again right after
/// a downgrade does not lose the edge of its history.
const GRACE_DAYS: i64 = 30;
/// Rows per statement: a long delete would hold locks and bloat the write-ahead log.
const BATCH: i64 = 5000;
/// Statements per plan and table in one pass; the rest waits for the next pass.
const BATCHES: usize = 20;

/// Rows removed in one pass.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pruned {
    pub audit: u64,
    pub jobs: u64,
    /// Sign-ups and password resets whose link has expired.
    pub pending: u64,
}

pub async fn run(app: &AppState) -> Result<Pruned, Error> {
    let mut done = Pruned::default();
    let windows = windows(app).await?;
    let longest = windows.iter().map(|w| w.1).max().unwrap_or_default();
    for (plan, days) in windows {
        let days = days + GRACE_DAYS;
        done.audit += prune_audit(app, Some(plan), days).await?;
        done.jobs += prune_jobs(app, plan, days).await?;
    }
    // Console and platform lines belong to no tenant: the longest window applies.
    done.audit += prune_audit(app, None, longest + GRACE_DAYS).await?;
    done.pending = expired_links(app).await?;
    if done.audit + done.jobs + done.pending > 0 {
        tracing::info!(
            "pruned {} audit lines, {} jobs, {} expired links",
            done.audit,
            done.jobs,
            done.pending
        );
    }
    Ok(done)
}

/// Self-hosted: every team keeps what the edition keeps, whatever plan column it carries.
async fn windows(app: &AppState) -> Result<[(&'static str, i64); 3], Error> {
    let days = crate::license::edition(app).await?.limits().audit_days;
    Ok(["lite", "plus", "max"].map(|p| (p, days)))
}

/// Links nobody opened. Small rows, but anyone can add them, so they do not pile up.
async fn expired_links(app: &AppState) -> Result<u64, Error> {
    let signups = sqlx::query("DELETE FROM signups WHERE expires_at <= now()")
        .execute(&app.sys)
        .await?
        .rows_affected();
    let resets = sqlx::query("DELETE FROM password_resets WHERE expires_at <= now()")
        .execute(&app.sys)
        .await?
        .rows_affected();
    Ok(signups + resets)
}

async fn prune_audit(app: &AppState, plan: Option<&str>, days: i64) -> Result<u64, Error> {
    let mut total = 0;
    for _ in 0..BATCHES {
        let mut tx = app.sys.begin().await?;
        sqlx::query("SELECT set_config('dbm.prune', 'on', true)")
            .execute(&mut *tx)
            .await?;
        let removed = sqlx::query(
            "DELETE FROM audit_logs WHERE id IN (
                 SELECT a.id FROM audit_logs a
                 WHERE a.created_at < now() - make_interval(days => $2::int)
                   AND CASE WHEN $1::text IS NULL THEN a.tenant_id IS NULL
                            ELSE a.tenant_id IN (SELECT id FROM tenants WHERE plan = $1) END
                 ORDER BY a.id LIMIT $3)",
        )
        .bind(plan)
        .bind(days as i32)
        .bind(BATCH)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        total += removed;
        if removed < BATCH as u64 {
            break;
        }
    }
    Ok(total)
}

async fn prune_jobs(app: &AppState, plan: &str, days: i64) -> Result<u64, Error> {
    let mut total = 0;
    for _ in 0..BATCHES {
        let removed = sqlx::query(
            "DELETE FROM jobs WHERE id IN (
                 SELECT j.id FROM jobs j
                 WHERE j.status IN ('completed', 'failed', 'cancelled', 'restarted')
                   AND j.finished_at < now() - make_interval(days => $2::int)
                   AND j.tenant_id IN (SELECT id FROM tenants WHERE plan = $1)
                   AND NOT EXISTS (SELECT 1 FROM snapshots s WHERE s.job_id = j.id)
                 ORDER BY j.finished_at LIMIT $3)",
        )
        .bind(plan)
        .bind(days as i32)
        .bind(BATCH)
        .execute(&app.sys)
        .await?
        .rows_affected();
        total += removed;
        if removed < BATCH as u64 {
            break;
        }
    }
    Ok(total)
}
