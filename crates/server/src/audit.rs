use axum::{
    Json,
    extract::{Query, Request, State},
    http::header,
    middleware::Next,
    response::Response,
};
use serde::{Deserialize, Serialize};
use sqlx::{PgExecutor, Postgres, QueryBuilder};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    AppState, Error,
    auth::{Auth, Ip, User},
    plan,
};

const PAGE: i64 = 100;
/// Lines per request when exporting: well under the 1 MiB an encrypted response may hold.
const EXPORT_PAGE: i64 = 500;
/// Longest user agent kept; the caller chooses it.
const MAX_AGENT: usize = 300;

tokio::task_local! {
    static USER_AGENT: String;
}

/// Keeps what the caller says it is at hand for `record`, whichever handler calls it.
pub async fn remember_client(request: Request, next: Next) -> Response {
    let agent = request
        .headers()
        .get(header::USER_AGENT)
        .map(|v| String::from_utf8_lossy(v.as_bytes()))
        .map(|v| v.chars().take(MAX_AGENT).collect())
        .unwrap_or_default();
    USER_AGENT.scope(agent, next.run(request)).await
}

/// What the current caller says it is.
pub(crate) fn client_agent() -> String {
    USER_AGENT.try_with(Clone::clone).unwrap_or_default()
}

/// Never pass secrets in `target`. The line belongs to the account's tenant.
pub async fn record(
    db: impl PgExecutor<'_>,
    user: Option<&User>,
    action: &str,
    target: &str,
    ip: &str,
    ok: bool,
) -> Result<(), Error> {
    record_in(db, user.map(|u| u.tenant_id), user, action, target, ip, ok).await
}

/// For events with no signed-in account (the scheduler, an agent, the console). Without a
/// tenant the line is for the operator only.
pub async fn record_in(
    db: impl PgExecutor<'_>,
    tenant: Option<Uuid>,
    user: Option<&User>,
    action: &str,
    target: &str,
    ip: &str,
    ok: bool,
) -> Result<(), Error> {
    // Empty for the console and the scheduler, which no request starts.
    let agent = USER_AGENT.try_with(Clone::clone).unwrap_or_default();
    sqlx::query("INSERT INTO audit_logs (user_id, user_name, action, target, ip, ok, user_email, user_agent, tenant_id) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)")
        .bind(user.map(|u| u.id))
        .bind(user.map_or("-", |u| u.name.as_str()))
        .bind(action)
        .bind(target)
        .bind(ip)
        .bind(ok)
        .bind(user.map_or("", |u| u.email.as_str()))
        .bind(agent)
        .bind(tenant)
        .execute(db)
        .await?;
    Ok(())
}

#[derive(Serialize, sqlx::FromRow)]
pub struct Entry {
    pub(crate) id: i64,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    user_name: String,
    user_email: String,
    user_agent: String,
    action: String,
    target: String,
    ip: String,
    ok: bool,
}

#[derive(Deserialize)]
pub struct Filter {
    /// Instants chosen by the browser, so day bounds follow the user's timezone. `to` is exclusive.
    #[serde(default, with = "time::serde::rfc3339::option")]
    from: Option<OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    to: Option<OffsetDateTime>,
    user: Option<Uuid>,
    action: Option<String>,
    q: Option<String>,
    /// Keyset cursor: id of the last row already shown.
    pub(crate) before: Option<i64>,
}

/// Adds the filter's conditions, all but the cursor, to a query that already has a `WHERE`.
pub(crate) fn narrow(sql: &mut QueryBuilder<Postgres>, filter: &Filter) {
    if let Some(from) = filter.from {
        sql.push(" AND created_at >= ").push_bind(from);
    }
    if let Some(to) = filter.to {
        sql.push(" AND created_at < ").push_bind(to);
    }
    if let Some(user) = filter.user {
        sql.push(" AND user_id = ").push_bind(user);
    }
    if let Some(action) = filter.action.as_ref().filter(|a| !a.is_empty()) {
        sql.push(" AND action = ").push_bind(action.clone());
    }
    if let Some(q) = filter.q.as_ref().filter(|q| !q.is_empty()) {
        // strpos avoids LIKE wildcard escaping.
        let q = q.to_lowercase();
        sql.push(" AND (strpos(lower(target), ")
            .push_bind(q.clone())
            .push(") > 0 OR strpos(lower(user_email), ")
            .push_bind(q.clone())
            .push(") > 0 OR strpos(lower(user_agent), ")
            .push_bind(q.clone())
            .push(") > 0 OR strpos(ip, ")
            .push_bind(q)
            .push(") > 0)");
    }
}

#[derive(Serialize)]
pub struct Page {
    items: Vec<Entry>,
    next: Option<i64>,
}

pub async fn list(
    State(app): State<AppState>,
    Auth(me): Auth,
    Query(filter): Query<Filter>,
) -> Result<Json<Page>, Error> {
    me.require_admin()?;
    page(&app, &me, filter, PAGE).await.map(Json)
}

/// The same lines as `list`, in bigger pages, for a file the browser assembles. The first page
/// is logged as a download; the cursor is how the browser asks for the rest.
pub async fn export(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Query(filter): Query<Filter>,
) -> Result<Json<Page>, Error> {
    me.require_admin()?;
    plan::allow(
        plan::limits(&app, me.tenant_id).await?.audit_export,
        "plan_audit_export",
    )?;
    if filter.before.is_none() {
        record(&app.db, Some(&me), "download", "audit log", &ip, true).await?;
    }
    page(&app, &me, filter, EXPORT_PAGE).await.map(Json)
}

async fn page(app: &AppState, me: &User, filter: Filter, size: i64) -> Result<Page, Error> {
    let mut sql = QueryBuilder::<Postgres>::new(
        "SELECT id, created_at, user_name, user_email, user_agent, action, target, ip, ok FROM audit_logs WHERE tenant_id = ",
    );
    sql.push_bind(me.tenant_id);
    // Older lines stay stored; the plan decides how far back they can be read.
    let window = plan::limits(app, me.tenant_id).await?.audit_days;
    sql.push(" AND created_at > now() - make_interval(days => ")
        .push_bind(i32::try_from(window).unwrap_or(i32::MAX))
        .push(")");
    narrow(&mut sql, &filter);
    if let Some(before) = filter.before {
        sql.push(
            " AND (created_at, id) < (SELECT created_at, id FROM audit_logs WHERE tenant_id = ",
        )
        .push_bind(me.tenant_id)
        .push(" AND id = ")
        .push_bind(before)
        .push(")");
    }
    sql.push(" ORDER BY created_at DESC, id DESC LIMIT ")
        .push_bind(size + 1);

    let mut items: Vec<Entry> = sql.build_query_as().fetch_all(&app.db).await?;
    let more = items.len() as i64 > size;
    items.truncate(size as usize);
    let next = items.last().filter(|_| more).map(|e| e.id);
    Ok(Page { items, next })
}
