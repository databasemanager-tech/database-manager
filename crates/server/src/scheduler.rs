//! The server's own work: due backups, retention, silent agents and waiting alerts.

use std::time::Duration;

use time::OffsetDateTime;
use uuid::Uuid;

use crate::{AppState, Error, audit, jobs, notify, schedule, snapshots};

const EVERY: Duration = Duration::from_secs(10);
/// Passes between two prunings: one hour.
const PRUNE_EVERY: u32 = 360;
/// Longer than the page uses for "online", so a short hiccup raises no alert.
const OFFLINE_SECS: f64 = 120.0;

pub async fn run(app: AppState) {
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut pass = 0u32;
    loop {
        tick.tick().await;
        round(&app).await;
        // Hourly, and once at start.
        if pass == 0 {
            report("pruning history", crate::prune::run(&app).await.map(drop));
        }
        pass = (pass + 1) % PRUNE_EVERY;
    }
}

/// One pass. A failing step is logged and does not stop the others.
pub async fn round(app: &AppState) {
    report("expiring jobs", jobs::expire_stale(&app.sys).await);
    report("starting scheduled backups", due(app).await);
    report("copying backups", copies(app).await);
    report("applying retention", retention(app).await);
    report("checking agents", agents(app).await);
    report("checking missed backups", missed(app).await);
    report("verifying stored backups", verify(app).await);
    report("starting restore tests", restore_tests(app).await);
    report("sending alerts", notify::send_pending(app).await);
}

fn report(step: &str, result: Result<(), Error>) {
    if let Err(error) = result {
        tracing::warn!("{step} failed: {}", error.detail());
    }
}

async fn due(app: &AppState) -> Result<(), Error> {
    let mut tx = app.sys.begin().await?;
    let due: Vec<(Uuid, String, String, String, Uuid)> = sqlx::query_as(
        "SELECT id, name, schedule, timezone, tenant_id FROM backup_configs
         WHERE next_run_at <= now()
           AND tenant_id NOT IN (SELECT id FROM tenants WHERE suspended_at IS NOT NULL)
         FOR UPDATE SKIP LOCKED LIMIT 50",
    )
    .fetch_all(&mut *tx)
    .await?;
    // The next run is set first: runs missed while the server was off happen once, not once each.
    for (id, _, pattern, zone, _) in &due {
        let next = schedule::next_after(pattern, zone, OffsetDateTime::now_utc()).ok();
        sqlx::query("UPDATE backup_configs SET next_run_at = $2 WHERE id = $1")
            .bind(id)
            .bind(next)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;

    for (id, name, _, _, tenant) in due {
        match crate::tenant::run_as(tenant, snapshots::queue_backup(app, tenant, id, "schedule"))
            .await
        {
            Ok(_) => {}
            Err(error) => tracing::warn!("scheduled backup {name} not started: {}", error.detail()),
        }
    }
    Ok(())
}

/// First agent version that knows how to copy a backup.
pub const COPY_AGENT: &str = "ARRAY[0,5,0]";

/// Queues the copies that new backups still miss, one job per backup at a time. A failed or
/// cancelled copy is tried again after a day.
async fn copies(app: &AppState) -> Result<(), Error> {
    type Due = (Uuid, Uuid, Uuid, String, String, Uuid);
    let due: Vec<Due> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT DISTINCT ON (s.id) s.id, s.tenant_id, d.agent_id, s.server_name, s.object_key, r.destination_id
         FROM snapshots s
         JOIN backup_configs c ON c.id = s.backup_config_id
         JOIN backup_replicas r ON r.backup_config_id = coalesce(c.base_id, c.id)
         JOIN destinations p ON p.id = s.destination_id
         JOIN destinations d ON d.id = r.destination_id AND d.agent_id = p.agent_id
         JOIN agents a ON a.id = d.agent_id
         WHERE s.created_at >= r.created_at AND r.destination_id <> s.destination_id
           AND CASE WHEN a.version ~ '^[0-9]+\\.[0-9]+\\.[0-9]+$'
                    THEN string_to_array(a.version, '.')::int[] >= {COPY_AGENT}
                    ELSE false END
           AND s.tenant_id NOT IN (SELECT id FROM tenants WHERE suspended_at IS NOT NULL)
           AND NOT EXISTS (SELECT 1 FROM snapshot_copies x
                           WHERE x.snapshot_id = s.id AND x.destination_id = r.destination_id)
           AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.snapshot_id = s.id
                           AND (j.status IN ('pending', 'running')
                                OR (j.kind = 'delete_snapshot' AND j.created_at > now() - interval '6 hours')
                                OR (j.kind = 'copy_snapshot' AND j.destination_id = r.destination_id
                                    AND j.created_at > now() - interval '1 day')))
         ORDER BY s.id, r.destination_id
         LIMIT 50"
    )))
    .fetch_all(&app.sys)
    .await?;
    for (id, tenant, agent, server, object_key, destination) in due {
        // A team that moved to a plan without copies keeps the ones it has.
        let limits = crate::tenant::run_as(tenant, crate::plan::limits(app, tenant)).await?;
        if limits.replicas == 0 {
            continue;
        }
        let job = jobs::NewJob {
            destination_id: Some(destination),
            snapshot_id: Some(id),
            object_key: Some(object_key),
            ..jobs::NewJob::new("copy_snapshot", agent, server, "schedule")
        };
        if let Err(error) = crate::tenant::run_as(tenant, jobs::enqueue(&app.db, job)).await {
            tracing::warn!("backup copy not started: {}", error.detail());
        }
    }
    Ok(())
}

/// Snapshots nothing is working on, and that were not just given up on.
const IDLE: &str = "NOT EXISTS (SELECT 1 FROM jobs j WHERE j.snapshot_id = s.id
    AND (j.status IN ('pending', 'running')
         OR (j.kind = 'delete_snapshot' AND j.created_at > now() - interval '6 hours')))";

/// No Object Lock still holds the snapshot, so the storage will let it go.
const UNLOCKED: &str = "(s.locked_until IS NULL OR s.locked_until <= now())
    AND NOT EXISTS (SELECT 1 FROM snapshot_copies l WHERE l.snapshot_id = s.id AND l.locked_until > now())";

async fn retention(app: &AppState) -> Result<(), Error> {
    // Days and months. The newest backup of a database in a destination always stays. A chain
    // goes only as a whole, newest increment first, and the newest chain never.
    let expired: Vec<(Uuid, Uuid)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT s.id, s.tenant_id FROM snapshots s WHERE s.expires_at <= now()
         AND EXISTS (SELECT 1 FROM snapshots n WHERE n.server_name = s.server_name
                     AND n.database_name = s.database_name AND n.destination_id = s.destination_id
                     AND (n.created_at, n.id) > (s.created_at, s.id)
                     AND (s.chain_id IS NULL OR n.chain_id IS DISTINCT FROM s.chain_id))
         AND NOT EXISTS (SELECT 1 FROM snapshots c WHERE c.chain_id = s.chain_id
                         AND (c.expires_at IS NULL OR c.expires_at > now()))
         AND NOT EXISTS (SELECT 1 FROM snapshots c WHERE c.parent_id = s.id)
         AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.parent_id = s.id AND j.status IN ('pending', 'running'))
         AND {IDLE} AND {UNLOCKED} LIMIT 100"
    )))
    .fetch_all(&app.sys)
    .await?;

    // Grandfather-father-son: the newest backup of each of the last N days, weeks and months.
    let rotated: Vec<(Uuid, Uuid)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "WITH s AS (
             SELECT s.id, s.tenant_id, s.created_at, s.locked_until, s.created_at AT TIME ZONE c.timezone AS local, c.id AS config,
                    c.keep_daily, c.keep_weekly, c.keep_monthly
             FROM snapshots s JOIN backup_configs c ON c.id = s.backup_config_id
             -- Chains cannot use this rotation.
             WHERE c.retention_unit = 'gfs' AND s.created_at >= c.retention_since AND s.chain_id IS NULL
         ), r AS (
             SELECT *,
                 row_number() OVER (PARTITION BY config ORDER BY created_at DESC) AS newest,
                 row_number() OVER (PARTITION BY config, date_trunc('day', local) ORDER BY created_at DESC) AS in_day,
                 dense_rank() OVER (PARTITION BY config ORDER BY date_trunc('day', local) DESC) AS day,
                 row_number() OVER (PARTITION BY config, date_trunc('week', local) ORDER BY created_at DESC) AS in_week,
                 dense_rank() OVER (PARTITION BY config ORDER BY date_trunc('week', local) DESC) AS week,
                 row_number() OVER (PARTITION BY config, date_trunc('month', local) ORDER BY created_at DESC) AS in_month,
                 dense_rank() OVER (PARTITION BY config ORDER BY date_trunc('month', local) DESC) AS month
             FROM s
         )
         SELECT s.id, s.tenant_id FROM r s WHERE s.newest > 1
             AND NOT (s.in_day = 1 AND s.day <= s.keep_daily)
             AND NOT (s.in_week = 1 AND s.week <= s.keep_weekly)
             AND NOT (s.in_month = 1 AND s.month <= s.keep_monthly)
             AND {IDLE} AND {UNLOCKED} LIMIT 100"
    )))
    .fetch_all(&app.sys)
    .await?;

    for (id, tenant) in expired.into_iter().chain(rotated) {
        let (_, object_key) = crate::tenant::run_as(
            tenant,
            snapshots::queue_delete(app, tenant, id, "retention"),
        )
        .await?;
        let target = format!("snapshot {object_key} (retention)");
        audit::record_in(
            &app.sys,
            Some(tenant),
            None,
            "delete",
            &target,
            "system",
            true,
        )
        .await?;
    }
    // Download links that were never fetched.
    sqlx::query("UPDATE jobs SET result = NULL WHERE result IS NOT NULL AND finished_at < now() - interval '10 minutes'")
        .execute(&app.sys)
        .await?;
    Ok(())
}

/// How often a stored backup is read back, and how long a failed one waits before the next try.
const VERIFY_DAYS: i32 = 7;

/// Reads stored backups back, one per team at a time, so a damaged file is found early without
/// flooding the agent or the storage. New backups are checked first, then the longest unchecked.
async fn verify(app: &AppState) -> Result<(), Error> {
    let due: Vec<(Uuid, Uuid, Uuid, String, String, Uuid)> = sqlx::query_as(
        // Team by team, so each branch reads one index range instead of every stored backup.
        "SELECT s.id, t.id, d.agent_id, s.server_name, s.object_key, s.destination_id
         FROM tenants t
         CROSS JOIN LATERAL (
             SELECT * FROM (
               (SELECT s.id, s.server_name, s.object_key, s.destination_id, s.verified_at, s.created_at
                FROM snapshots s
                WHERE s.tenant_id = t.id AND s.verified_at IS NULL AND s.created_at < now() - interval '1 hour'
                  AND (s.verify_failed_at IS NULL OR s.verify_failed_at < now() - interval '1 day')
                  AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.snapshot_id = s.id
                                  AND (j.status IN ('pending', 'running')
                                       OR (j.kind = 'delete_snapshot' AND j.created_at > now() - interval '6 hours')))
                ORDER BY s.verified_at NULLS FIRST, s.created_at DESC LIMIT 1)
               UNION ALL
               (SELECT s.id, s.server_name, s.object_key, s.destination_id, s.verified_at, s.created_at
                FROM snapshots s
                WHERE s.tenant_id = t.id AND s.verified_at < now() - make_interval(days => $1)
                  AND (s.verify_failed_at IS NULL OR s.verify_failed_at < now() - interval '1 day')
                  AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.snapshot_id = s.id
                                  AND (j.status IN ('pending', 'running')
                                       OR (j.kind = 'delete_snapshot' AND j.created_at > now() - interval '6 hours')))
                ORDER BY s.verified_at NULLS FIRST, s.created_at DESC LIMIT 1)
               UNION ALL
               (SELECT s.id, s.server_name, s.object_key, c.destination_id, c.verified_at, c.created_at
                FROM snapshot_copies c JOIN snapshots s ON s.id = c.snapshot_id
                WHERE c.tenant_id = t.id AND c.verified_at IS NULL AND c.created_at < now() - interval '1 hour'
                  AND (c.verify_failed_at IS NULL OR c.verify_failed_at < now() - interval '1 day')
                  AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.snapshot_id = s.id
                                  AND (j.status IN ('pending', 'running')
                                       OR (j.kind = 'delete_snapshot' AND j.created_at > now() - interval '6 hours')))
                ORDER BY c.verified_at NULLS FIRST, c.created_at DESC LIMIT 1)
               UNION ALL
               (SELECT s.id, s.server_name, s.object_key, c.destination_id, c.verified_at, c.created_at
                FROM snapshot_copies c JOIN snapshots s ON s.id = c.snapshot_id
                WHERE c.tenant_id = t.id AND c.verified_at < now() - make_interval(days => $1)
                  AND (c.verify_failed_at IS NULL OR c.verify_failed_at < now() - interval '1 day')
                  AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.snapshot_id = s.id
                                  AND (j.status IN ('pending', 'running')
                                       OR (j.kind = 'delete_snapshot' AND j.created_at > now() - interval '6 hours')))
                ORDER BY c.verified_at NULLS FIRST, c.created_at DESC LIMIT 1)
             ) stored
             ORDER BY verified_at NULLS FIRST, created_at DESC LIMIT 1
         ) s
         JOIN destinations d ON d.id = s.destination_id
         WHERE t.suspended_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.tenant_id = t.id
                           AND j.kind = 'verify_snapshot' AND j.status IN ('pending', 'running'))
         ORDER BY t.id
         LIMIT 50",
    )
    .bind(VERIFY_DAYS)
    .fetch_all(&app.sys)
    .await?;
    for (id, tenant, agent, server, object_key, destination) in due {
        let job = jobs::NewJob {
            destination_id: Some(destination),
            snapshot_id: Some(id),
            object_key: Some(object_key),
            ..jobs::NewJob::new("verify_snapshot", agent, server, "schedule")
        };
        if let Err(error) = crate::tenant::run_as(tenant, jobs::enqueue(&app.db, job)).await {
            tracing::warn!("backup check not started: {}", error.detail());
        }
    }
    Ok(())
}

/// First agent version that drops a restore test's scratch database. An older one would
/// restore into it, report success and leave it behind, so its tests wait for an upgrade.
/// Versions that are not `x.y.z` have no order and are let through, as on the Agents page.
const SCRATCH_AGENT: &str = "ARRAY[0,4,3]";

/// Entries that ask for it get their newest backup restored into a scratch database once a week
/// (a failed test is tried again after a day). One test per team at a time. The agent drops
/// the database again; a failure raises the usual restore alert.
async fn restore_tests(app: &AppState) -> Result<(), Error> {
    type Due = (Uuid, Uuid, Uuid, Uuid, Uuid, Uuid, String, String, String);
    let due: Vec<Due> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT DISTINCT ON (c.tenant_id) c.id, c.tenant_id, d.agent_id, c.server_id, s.id,
                s.destination_id, s.object_key, d.name, c.database_name
         FROM backup_configs c
         JOIN database_servers d ON d.id = c.server_id
         JOIN agents a ON a.id = d.agent_id
         JOIN LATERAL (SELECT x.id, x.destination_id, x.object_key, x.locked_until FROM snapshots x
                       WHERE x.backup_config_id = c.id ORDER BY x.created_at DESC, x.id DESC LIMIT 1) s ON true
         WHERE c.restore_test
           AND CASE WHEN a.version ~ '^[0-9]+\\.[0-9]+\\.[0-9]+$'
                    THEN string_to_array(a.version, '.')::int[] >= {SCRATCH_AGENT}
                    ELSE true END
           AND (c.restore_tested_at IS NULL OR c.restore_tested_at < now() - interval '7 days'
                OR (NOT c.restore_test_ok AND c.restore_tested_at < now() - interval '1 day'))
           AND c.tenant_id NOT IN (SELECT id FROM tenants WHERE suspended_at IS NOT NULL)
           AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.tenant_id = c.tenant_id AND j.scratch
                           AND j.status IN ('pending', 'running'))
           AND {IDLE}
         ORDER BY c.tenant_id, c.restore_tested_at NULLS FIRST
         LIMIT 50"
    )))
    .fetch_all(&app.sys)
    .await?;
    for (config, tenant, agent, server, snapshot, destination, object_key, server_name, database) in
        due
    {
        let scratch = format!("dbm_rt_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let job = jobs::NewJob {
            backup_config_id: Some(config),
            server_id: Some(server),
            destination_id: Some(destination),
            snapshot_id: Some(snapshot),
            database_name: Some(scratch),
            object_key: Some(object_key),
            scratch: true,
            ..jobs::NewJob::new(
                "restore",
                agent,
                format!("restore test: {database} on {server_name}"),
                "schedule",
            )
        };
        if let Err(error) = crate::tenant::run_as(tenant, jobs::enqueue(&app.db, job)).await {
            tracing::warn!("restore test not started: {}", error.detail());
        }
    }
    Ok(())
}

/// One alert per outage.
/// How long a scheduled backup may wait for its agent before it counts as missed.
const MISSED_MINUTES: i32 = 30;

/// Scheduled backups still waiting for an agent long after their time: the agent is offline,
/// stuck on another job, or gone. One alert per job; the backup still runs when the agent returns.
async fn missed(app: &AppState) -> Result<(), Error> {
    sqlx::query(
        "WITH late AS (
             UPDATE jobs j SET missed_alerted = true
             WHERE j.status = 'pending' AND j.kind = 'backup' AND j.created_by = 'schedule'
               AND NOT j.missed_alerted AND j.created_at < now() - make_interval(mins => $1)
             RETURNING j.tenant_id, j.target, j.agent_id, j.created_at
         )
         SELECT queue_alert(l.tenant_id, 'backup_missed',
                    format(E'Backup terjadwal belum berjalan: %s\nSejak %s UTC, agent %s belum mengambilnya.',
                           l.target, to_char(l.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI'), a.name),
                    format(E'Scheduled backup has not run: %s\nWaiting since %s UTC; agent %s has not picked it up.',
                           l.target, to_char(l.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI'), a.name))
         FROM late l JOIN agents a ON a.id = l.agent_id",
    )
    .bind(MISSED_MINUTES)
    .execute(&app.sys)
    .await?;
    Ok(())
}

async fn agents(app: &AppState) -> Result<(), Error> {
    sqlx::query(
        "WITH gone AS (
             UPDATE agents SET offline_alerted = true
             WHERE NOT offline_alerted AND last_seen_at < now() - make_interval(secs => $1)
             RETURNING tenant_id, name
         )
         SELECT queue_alert(tenant_id, 'agent_offline',
                    format('Agent offline: %s', name), format('Agent offline: %s', name)) FROM gone",
    )
    .bind(OFFLINE_SECS)
    .execute(&app.sys)
    .await?;
    sqlx::query(
        "UPDATE agents SET offline_alerted = false
         WHERE offline_alerted AND last_seen_at >= now() - make_interval(secs => $1)",
    )
    .bind(OFFLINE_SECS)
    .execute(&app.sys)
    .await?;
    Ok(())
}
