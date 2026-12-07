//! How much data a backup entry could lose (RPO) and how long a restore takes (RTO), read
//! from the backups and restores that really happened.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{AppState, Error, audit, auth::Auth, auth::Ip};

#[derive(Deserialize)]
pub struct Window {
    days: Option<i32>,
    /// The page is about to save these rows to a file.
    #[serde(default)]
    export: bool,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct Entry {
    id: Uuid,
    name: String,
    server: String,
    database_name: String,
    schedule: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    last_backup_at: Option<OffsetDateTime>,
    /// Seconds since the newest backup: what a failure right now would lose.
    age_secs: Option<i64>,
    /// The longest time between two backups in the window, or the age if that is longer.
    rpo_secs: Option<i64>,
    backups: i64,
    /// Restores that finished in the window, for this entry's backups.
    restores: i64,
    last_restore_secs: Option<i64>,
    avg_restore_secs: Option<i64>,
    max_restore_secs: Option<i64>,
    restore_test: bool,
    #[serde(with = "time::serde::rfc3339::option")]
    restore_tested_at: Option<OffsetDateTime>,
    restore_test_ok: Option<bool>,
    rpo_target_mins: Option<i32>,
    rto_target_mins: Option<i32>,
}

pub async fn recovery(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Query(window): Query<Window>,
) -> Result<Json<Vec<Entry>>, Error> {
    let days = window.days.unwrap_or(30);
    if !(1..=365).contains(&days) {
        return Err(Error::Invalid("days"));
    }
    let rows = sqlx::query_as(
        "SELECT b.id, b.name, s.name AS server, b.database_name, b.schedule,
                last.at AS last_backup_at,
                extract(epoch FROM now() - last.at)::bigint AS age_secs,
                CASE WHEN last.at IS NULL THEN NULL
                     ELSE GREATEST(COALESCE(g.worst, 0), extract(epoch FROM now() - last.at))::bigint END AS rpo_secs,
                COALESCE(g.n, 0) AS backups,
                COALESCE(r.n, 0) AS restores, r.last_secs AS last_restore_secs,
                r.avg_secs AS avg_restore_secs, r.max_secs AS max_restore_secs,
                b.restore_test, b.restore_tested_at, b.restore_test_ok,
                b.rpo_target_mins, b.rto_target_mins
         FROM backup_configs b
         JOIN database_servers s ON s.id = b.server_id
         LEFT JOIN LATERAL (SELECT max(created_at) AS at FROM snapshots WHERE backup_config_id = b.id) last ON true
         LEFT JOIN LATERAL (
             SELECT count(*) AS n, max(gap)::bigint AS worst FROM (
                 SELECT created_at, extract(epoch FROM created_at - lag(created_at) OVER (ORDER BY created_at)) AS gap
                 FROM snapshots WHERE backup_config_id = b.id
                 AND created_at > now() - make_interval(days => $2)) x) g ON true
         LEFT JOIN LATERAL (
             SELECT count(*) AS n,
                    (array_agg(secs ORDER BY finished_at DESC))[1]::bigint AS last_secs,
                    avg(secs)::bigint AS avg_secs, max(secs)::bigint AS max_secs
             FROM (SELECT j.finished_at, extract(epoch FROM j.finished_at - j.started_at) AS secs
                   FROM jobs j JOIN snapshots sn ON sn.id = j.snapshot_id
                   WHERE sn.backup_config_id = b.id AND j.kind = 'restore' AND j.status = 'completed'
                     AND j.started_at IS NOT NULL
                     AND j.finished_at > now() - make_interval(days => $2)) x) r ON true
         WHERE b.tenant_id = $1
         ORDER BY b.name LIMIT 500",
    )
    .bind(me.tenant_id)
    .bind(days)
    .fetch_all(&app.db)
    .await?;
    if window.export {
        let target = format!("recovery report, {days} days");
        audit::record(&app.db, Some(&me), "download", &target, &ip, true).await?;
    }
    Ok(Json(rows))
}

#[derive(Deserialize)]
pub struct Targets {
    rpo_mins: Option<i32>,
    rto_mins: Option<i32>,
}

/// Sets, changes or (with nulls) removes an entry's targets.
pub async fn set_targets(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Path(id): Path<Uuid>,
    Json(body): Json<Targets>,
) -> Result<StatusCode, Error> {
    me.require_operator()?;
    let valid = |v: Option<i32>| v.is_none_or(|m| (1..=525_600).contains(&m));
    if !valid(body.rpo_mins) || !valid(body.rto_mins) {
        return Err(Error::Invalid("target"));
    }
    let name: String = sqlx::query_scalar(
        "UPDATE backup_configs SET rpo_target_mins = $3, rto_target_mins = $4
         WHERE id = $1 AND tenant_id = $2 RETURNING name",
    )
    .bind(id)
    .bind(me.tenant_id)
    .bind(body.rpo_mins)
    .bind(body.rto_mins)
    .fetch_optional(&app.db)
    .await?
    .ok_or(Error::NotFound)?;
    let target = format!("recovery targets of backup {name}");
    audit::record(&app.db, Some(&me), "update", &target, &ip, true).await?;
    Ok(StatusCode::NO_CONTENT)
}
