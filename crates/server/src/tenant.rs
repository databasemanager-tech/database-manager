//! Which tenant the current request works for, carried to the database so row-level
//! security (migration 0023) can refuse rows of any other tenant.
use axum::{extract::Request, middleware::Next, response::Response};
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::cell::Cell;
use uuid::Uuid;

tokio::task_local! {
    static CURRENT: Cell<Option<Uuid>>;
}

/// Runs `next` with an empty tenant; `Auth` and the agent check fill it in.
pub async fn layer(req: Request, next: Next) -> Response {
    CURRENT.scope(Cell::new(None), next.run(req)).await
}

/// Runs `work` for one tenant outside a request (the scheduler), under the same row-level rules.
pub async fn run_as<F: std::future::Future>(tenant: Uuid, work: F) -> F::Output {
    CURRENT.scope(Cell::new(Some(tenant)), work).await
}

/// From here on, the request's queries on the scoped pool see only this tenant.
pub fn enter(tenant: Uuid) {
    // Outside a request (a spawned task, the scheduler) there is no scope: stays closed.
    let _ = CURRENT.try_with(|c| c.set(Some(tenant)));
}

fn current() -> String {
    CURRENT
        .try_with(Cell::get)
        .ok()
        .flatten()
        .map_or_else(String::new, |t| t.to_string())
}

async fn stamp(conn: &mut sqlx::PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT set_config('app.tenant', $1, false)")
        .bind(current())
        .execute(conn)
        .await?;
    Ok(())
}

/// A pool that runs as `dbm_app` and stamps every checked-out connection with the current
/// tenant, or with none. Lazy: connections open on first use.
pub fn scoped(system: &PgPool) -> PgPool {
    PgPoolOptions::new()
        .max_connections(8)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("SET ROLE dbm_app").execute(&mut *conn).await?;
                // A web request never needs long: a runaway query or a forgotten transaction
                // must not keep one of the few connections.
                sqlx::query("SET statement_timeout = '30s'")
                    .execute(&mut *conn)
                    .await?;
                sqlx::query("SET idle_in_transaction_session_timeout = '60s'")
                    .execute(&mut *conn)
                    .await?;
                // A new connection skips `before_acquire`, and opens inside the caller's task.
                stamp(conn).await
            })
        })
        .before_acquire(|conn, _| {
            Box::pin(async move {
                stamp(conn).await?;
                Ok(true)
            })
        })
        .connect_lazy_with((*system.connect_options()).clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn agents(pool: &PgPool) -> Vec<String> {
        sqlx::query_scalar("SELECT name FROM agents ORDER BY name")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    // The unrestricted pool bypasses row-level security, so only reviewed modules may use it.
    // A new file that needs `.sys` must be reviewed, then added here.
    #[test]
    fn only_reviewed_modules_use_the_system_pool() {
        const REVIEWED: &[&str] = &[
            "addons.rs",
            "agents.rs",
            "auth.rs",
            "billing.rs",
            "lib.rs",
            "license.rs",
            "licenses.rs",
            // Sign-in work, before the session may reach a tenant; every query names the user.
            "mfa.rs",
            "notices.rs",
            "notify.rs",
            "oauth.rs",
            "paddle.rs",
            "plan.rs",
            "platform.rs",
            "prices.rs",
            // A person's own row and sessions; every query names the signed-in user.
            "profile.rs",
            "prune.rs",
            "reset.rs",
            "scheduler.rs",
            "signup.rs",
            "stats.rs",
            "teams.rs",
            "tenant.rs",
            "tokens.rs",
        ];
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stray = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if !name.ends_with(".rs") || REVIEWED.contains(&name.as_str()) {
                continue;
            }
            let code = std::fs::read_to_string(&path).unwrap();
            if code
                .lines()
                .any(|l| !l.trim_start().starts_with("//") && l.contains(".sys"))
            {
                stray.push(name);
            }
        }
        assert!(
            stray.is_empty(),
            "unreviewed use of the system pool: {stray:?}"
        );
    }

    // A query that forgets its tenant filter still sees only its own rows, sees nothing
    // without a tenant, and cannot write a row for another tenant.
    #[sqlx::test]
    async fn the_database_refuses_rows_of_other_tenants(db: PgPool) {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "INSERT INTO tenants (name, slug) VALUES ('A', 'a'), ('B', 'b') RETURNING id",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        for (i, id) in ids.iter().enumerate() {
            sqlx::query("INSERT INTO agents (name, token_hash, version, tenant_id) VALUES ($1, $2, 'x', $3)")
                .bind(format!("agent-{i}"))
                .bind(vec![i as u8])
                .bind(id)
                .execute(&db)
                .await
                .unwrap();
        }
        let scoped = scoped(&db);

        assert!(agents(&scoped).await.is_empty(), "no tenant, no rows");
        assert_eq!(run_as(ids[0], agents(&scoped)).await, ["agent-0"]);
        assert_eq!(run_as(ids[1], agents(&scoped)).await, ["agent-1"]);

        let forged = run_as(
            ids[0],
            sqlx::query("INSERT INTO agents (name, token_hash, version, tenant_id) VALUES ('x', '\\x09', 'x', $1)")
                .bind(ids[1])
                .execute(&scoped),
        )
        .await;
        assert!(forged.is_err(), "a row for another tenant is refused");

        let moved = run_as(
            ids[0],
            sqlx::query("UPDATE agents SET name = 'taken' WHERE tenant_id = $1")
                .bind(ids[1])
                .execute(&scoped),
        )
        .await
        .unwrap();
        assert_eq!(
            moved.rows_affected(),
            0,
            "another tenant's row is invisible to updates"
        );
    }

    // Tables without a tenant_id follow their parent; tenants show only their own row;
    // keys and pending sign-ups are closed to requests altogether.
    #[sqlx::test]
    async fn child_tables_follow_their_parent(db: PgPool) {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "INSERT INTO tenants (name, slug) VALUES ('A', 'a'), ('B', 'b') RETURNING id",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        let mut channels = Vec::new();
        let mut jobs = Vec::new();
        for (i, id) in ids.iter().enumerate() {
            let user: Uuid = sqlx::query_scalar(
                "INSERT INTO users (name, email, password_hash, role, tenant_id)
                 VALUES ('u', $1, 'x', 'admin', $2) RETURNING id",
            )
            .bind(format!("u{i}@example.com"))
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
            sqlx::query("INSERT INTO sessions (token_hash, user_id, expires_at) VALUES ($1, $2, now() + interval '1 day')")
                .bind(vec![i as u8])
                .bind(user)
                .execute(&db)
                .await
                .unwrap();
            let channel: Uuid = sqlx::query_scalar(
                "INSERT INTO notification_channels (name, kind, target, secret, events, tenant_id)
                 VALUES ('c', 'telegram', 't', '\\x01', '{}', $1) RETURNING id",
            )
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
            sqlx::query("INSERT INTO notifications (channel_id, message) VALUES ($1, 'm')")
                .bind(channel)
                .execute(&db)
                .await
                .unwrap();
            channels.push(channel);
            let agent: Uuid = sqlx::query_scalar(
                "INSERT INTO agents (name, token_hash, version, tenant_id) VALUES ('a', $1, 'x', $2) RETURNING id",
            )
            .bind(vec![i as u8 + 10])
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
            let job: Uuid = sqlx::query_scalar(
                "INSERT INTO jobs (kind, agent_id, target, created_by, tenant_id)
                 VALUES ('backup', $1, 't', 'u', $2) RETURNING id",
            )
            .bind(agent)
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
            sqlx::query("INSERT INTO job_logs (job_id, level, message) VALUES ($1, 'info', 'm')")
                .bind(job)
                .execute(&db)
                .await
                .unwrap();
            jobs.push(job);
        }
        sqlx::query(
            "INSERT INTO server_keys (name, public_key, secret) VALUES ('k', '\\x01', '\\x02')",
        )
        .execute(&db)
        .await
        .unwrap();
        let scoped = scoped(&db);
        let count = |table: &'static str| {
            let pool = scoped.clone();
            async move {
                sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
                    "SELECT count(*) FROM {table}"
                )))
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };

        for table in ["notifications", "sessions", "tenants", "job_logs"] {
            assert_eq!(count(table).await, 0, "{table}: no tenant, no rows");
            assert_eq!(
                run_as(ids[0], count(table)).await,
                1,
                "{table}: own rows only"
            );
        }
        for table in ["server_keys", "signups", "password_resets", "mail_sends"] {
            assert_eq!(
                run_as(ids[0], count(table)).await,
                0,
                "{table} is closed to requests"
            );
        }

        let forged = run_as(
            ids[0],
            sqlx::query("INSERT INTO notifications (channel_id, message) VALUES ($1, 'x')")
                .bind(channels[1])
                .execute(&scoped),
        )
        .await;
        assert!(
            forged.is_err(),
            "a message for another tenant's channel is refused"
        );

        let forged_log = run_as(
            ids[0],
            sqlx::query("INSERT INTO job_logs (job_id, level, message) VALUES ($1, 'info', 'x')")
                .bind(jobs[1])
                .execute(&scoped),
        )
        .await;
        assert!(
            forged_log.is_err(),
            "a log line for another tenant's job is refused"
        );
        let read = run_as(
            ids[0],
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM job_logs WHERE job_id = $1")
                .bind(jobs[1])
                .fetch_one(&scoped),
        )
        .await
        .unwrap();
        assert_eq!(read, 0, "another tenant's log lines are invisible");

        let plan = run_as(
            ids[0],
            sqlx::query("UPDATE tenants SET plan = 'max'").execute(&scoped),
        )
        .await
        .unwrap();
        assert_eq!(plan.rows_affected(), 0, "a request cannot change a plan");
    }
}
