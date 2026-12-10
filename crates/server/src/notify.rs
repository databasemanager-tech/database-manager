//! Alerts to Telegram, Mattermost, Slack, JSON webhooks and e-mail. The token or URL is encrypted at rest,
//! and never appears in a response, a log or an error message.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use futures_util::StreamExt;
use reqwest::{Url, redirect::Policy};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    AppState, Error, audit,
    auth::{Auth, Ip},
    plan,
};

const TABLE: &str = "notification_channels";
const EVENTS: [&str; 5] = [
    "backup_failed",
    "restore_failed",
    "agent_offline",
    "backup_missed",
    "backup_corrupt",
];
const ATTEMPTS: i32 = 5;
/// Channels served at once.
const PARALLEL: usize = 4;

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Secret {
    Telegram {
        bot_token: String,
        chat_id: String,
    },
    Mattermost {
        webhook_url: String,
    },
    Slack {
        webhook_url: String,
    },
    /// Any URL that accepts a JSON POST (Discord, Teams, n8n).
    Webhook {
        webhook_url: String,
    },
    Email {
        to: String,
    },
}

impl Secret {
    /// Checked on the server: the values end up in an outgoing request.
    fn target(&self, private_ok: bool, mail_ok: bool) -> Result<(&'static str, String), Error> {
        let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        match self {
            Secret::Telegram { bot_token, chat_id } => {
                let token_ok = bot_token.len() <= 100
                    && bot_token.split_once(':').is_some_and(|(id, key)| {
                        !id.is_empty()
                            && id.bytes().all(|b| b.is_ascii_digit())
                            && !key.is_empty()
                            && key.chars().all(word)
                    });
                if !token_ok {
                    return Err(Error::Invalid("bot_token"));
                }
                let id = chat_id.strip_prefix('@').unwrap_or(chat_id);
                if id.is_empty() || chat_id.len() > 64 || !id.chars().all(word) {
                    return Err(Error::Invalid("chat_id"));
                }
                Ok(("telegram", format!("chat {chat_id}")))
            }
            Secret::Mattermost { webhook_url } | Secret::Webhook { webhook_url } => {
                let url = Url::parse(webhook_url)
                    .ok()
                    .filter(|u| matches!(u.scheme(), "http" | "https") && webhook_url.len() <= 500)
                    .ok_or(Error::Invalid("webhook_url"))?;
                let host = url.host_str().ok_or(Error::Invalid("webhook_url"))?;
                if !private_ok && !host_may_be_public(&url) {
                    return Err(Error::Invalid("webhook_url"));
                }
                let kind = if matches!(self, Secret::Webhook { .. }) {
                    "webhook"
                } else {
                    "mattermost"
                };
                Ok((kind, host.to_owned()))
            }
            Secret::Slack { webhook_url } => {
                // Slack's incoming webhooks live in one place, so nothing else is accepted.
                let ok = webhook_url.len() <= 500
                    && Url::parse(webhook_url).is_ok_and(|u| {
                        u.scheme() == "https"
                            && u.host_str() == Some("hooks.slack.com")
                            && u.path().starts_with("/services/")
                            && u.port().is_none()
                            && u.username().is_empty()
                    });
                if !ok {
                    return Err(Error::Invalid("webhook_url"));
                }
                Ok(("slack", "hooks.slack.com".to_owned()))
            }
            Secret::Email { to } => {
                if !mail_ok {
                    return Err(Error::Invalid("smtp_not_configured"));
                }
                let address = to
                    .parse::<lettre::Address>()
                    .ok()
                    .filter(|_| to.len() <= 254 && !to.contains(['<', '>', ',', ' ']))
                    .ok_or(Error::Invalid("email_to"))?;
                // Shown in the list: enough to recognise, not to read.
                let user = address.user();
                let shown: String = user.chars().take(1).collect();
                Ok(("email", format!("{shown}***@{}", address.domain())))
            }
        }
    }
}

/// Only an address on the public internet. Written out because `IpAddr::is_global` is unstable.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4 == Ipv4Addr::new(255, 255, 255, 255)
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b)))
        }
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_public(IpAddr::V4(v4)),
            None => {
                let first = v6.segments()[0];
                !(v6.is_loopback()
                    || v6 == Ipv6Addr::UNSPECIFIED
                    || first & 0xfe00 == 0xfc00
                    || first & 0xffc0 == 0xfe80)
            }
        },
    }
}

/// A first look when the channel is saved. A name can still resolve to a private address,
/// so `send` checks what the name resolves to as well.
fn host_may_be_public(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    // The URL parser writes numeric hosts (2130706433, 0x7f.1) as dotted addresses.
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        return is_public(ip);
    }
    let name = host.to_ascii_lowercase();
    name != "localhost"
        && !["localhost", "local", "internal"]
            .iter()
            .any(|tld| name.ends_with(&format!(".{tld}")))
}

/// The addresses a webhook may be sent to, resolved once so that the connection uses exactly
/// these (a second lookup could answer differently).
async fn public_addresses(url: &Url) -> Result<Vec<SocketAddr>, String> {
    let host = url.host_str().ok_or("invalid address")?;
    let port = url.port_or_known_default().ok_or("invalid address")?;
    let found: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| "could not connect".to_owned())?
        .collect();
    if found.is_empty() || !found.iter().all(|a| is_public(a.ip())) {
        return Err("address not allowed".into());
    }
    Ok(found)
}

/// The error text is safe to store and show: it never contains an address or a password.
pub async fn mail(app: &AppState, to: &str, subject: &str, message: &str) -> Result<(), String> {
    mail_with(app, to, subject, message, None, None).await
}

/// `html` goes along as an alternative to `message`; `attachment` is a PDF: its file name and
/// bytes.
pub async fn mail_with(
    app: &AppState,
    to: &str,
    subject: &str,
    message: &str,
    html: Option<String>,
    attachment: Option<(String, Vec<u8>)>,
) -> Result<(), String> {
    use lettre::{
        AsyncTransport, Message,
        message::{Attachment, MultiPart, SinglePart, header::ContentType},
    };
    let smtp = app.config.smtp.as_ref().ok_or("e-mail is not set up")?;
    let builder = Message::builder()
        .from(smtp.from.clone())
        .to(to.parse().map_err(|_| "invalid address".to_owned())?)
        .subject(subject);
    let alternative = html.map(|html| MultiPart::alternative_plain_html(message.to_owned(), html));
    let mail = match (alternative, attachment) {
        (None, None) => builder
            .header(ContentType::TEXT_PLAIN)
            .body(message.to_owned()),
        (Some(body), None) => builder.multipart(body),
        (body, Some((name, bytes))) => {
            let pdf = Attachment::new(name).body(
                bytes,
                ContentType::parse("application/pdf").expect("a valid type"),
            );
            let mixed = MultiPart::mixed();
            builder.multipart(
                match body {
                    Some(body) => mixed.multipart(body),
                    None => mixed.singlepart(SinglePart::plain(message.to_owned())),
                }
                .singlepart(pdf),
            )
        }
    }
    .map_err(|_| "cannot build the message".to_owned())?;
    match smtp.transport.send(mail).await {
        Ok(_) => Ok(()),
        Err(error) if error.is_permanent() => Err("rejected by the mail server".into()),
        Err(_) => Err("could not connect".into()),
    }
}

/// The error text is safe to store and show: it never contains the URL.
async fn send(app: &AppState, secret: &Secret, message: &str) -> Result<(), String> {
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(Policy::none());
    if let (false, Secret::Mattermost { webhook_url } | Secret::Webhook { webhook_url }) =
        (app.config.private_webhooks, secret)
    {
        let url = Url::parse(webhook_url).map_err(|_| "invalid address".to_owned())?;
        let addresses = public_addresses(&url).await?;
        if let Some(host) = url.host_str() {
            builder = builder.resolve_to_addrs(host, &addresses);
        }
    }
    let client = builder
        .build()
        .map_err(|_| "cannot create the HTTP client".to_owned())?;
    let text = format!("DB Manager\n{message}");
    let request = match secret {
        Secret::Telegram { bot_token, chat_id } => client
            .post(format!(
                "{}/bot{bot_token}/sendMessage",
                app.config.telegram_api
            ))
            .json(&serde_json::json!({ "chat_id": chat_id, "text": text })),
        Secret::Mattermost { webhook_url } | Secret::Slack { webhook_url } => client
            .post(webhook_url)
            .json(&serde_json::json!({ "text": text })),
        // `text` for Slack-style receivers, `content` for Discord.
        Secret::Webhook { webhook_url } => client
            .post(webhook_url)
            .json(&serde_json::json!({ "text": text, "content": text })),
        Secret::Email { to } => return mail(app, to, "DB Manager", message).await,
    };
    match request.send().await {
        Ok(reply) if reply.status().is_success() => Ok(()),
        Ok(reply) => Err(format!("HTTP {}", reply.status().as_u16())),
        Err(error) if error.is_timeout() => Err("timed out".into()),
        Err(_) => Err("could not connect".into()),
    }
}

fn open(app: &AppState, id: Uuid, sealed: &[u8]) -> Result<Secret, Error> {
    let plain = app
        .master
        .open(TABLE, "secret", &id.to_string(), sealed)
        .map_err(Error::Internal)?;
    serde_json::from_slice(&plain).map_err(|e| Error::Internal(e.to_string()))
}

/// The due messages of one channel.
struct Group {
    channel: Uuid,
    #[allow(dead_code)] // read by the hosted build only
    tenant: Uuid,
    sealed: Vec<u8>,
    messages: Vec<(i64, String)>,
}

/// Sends what is due. Claiming first means a slow service never causes a double send.
pub async fn send_pending(app: &AppState) -> Result<(), Error> {
    let due: Vec<(i64, String, Uuid, Uuid, Vec<u8>)> = sqlx::query_as(
        "UPDATE notifications n SET attempts = attempts + 1,
                next_attempt_at = now() + make_interval(mins => attempts + 1)
         FROM notification_channels c
         WHERE c.id = n.channel_id AND n.id IN (
             SELECT id FROM notifications
             WHERE sent_at IS NULL AND attempts < $1 AND next_attempt_at <= now()
             ORDER BY id LIMIT 20 FOR UPDATE SKIP LOCKED)
         RETURNING n.id, n.message, c.id, c.tenant_id, c.secret",
    )
    .bind(ATTEMPTS)
    .fetch_all(&app.sys)
    .await?;
    // One slow service holds up only its own channel: channels go in parallel (a few at a
    // time), messages of one channel stay in order.
    let mut by_channel: Vec<Group> = Vec::new();
    for (id, message, channel, tenant, sealed) in due {
        match by_channel.iter_mut().find(|g| g.channel == channel) {
            Some(group) => group.messages.push((id, message)),
            None => by_channel.push(Group {
                channel,
                tenant,
                sealed,
                messages: vec![(id, message)],
            }),
        }
    }
    let results: Vec<Result<(), Error>> = futures_util::stream::iter(by_channel)
        .map(
            |Group {
                 channel,
                 tenant,
                 sealed,
                 messages,
             }| async move {
                let target = open(app, channel, &sealed)?;
                let _ = tenant;
                for (id, message) in messages {
                    let result = send(app, &target, &message).await;
                    if result.is_ok() {
                        sqlx::query("UPDATE notifications SET sent_at = now() WHERE id = $1")
                            .bind(id)
                            .execute(&app.sys)
                            .await?;
                    }
                    record(app, channel, result.err()).await?;
                }
                Ok(())
            },
        )
        .buffer_unordered(PARALLEL)
        .collect()
        .await;
    results.into_iter().collect::<Result<(), Error>>()?;
    sqlx::query("DELETE FROM notifications WHERE created_at < now() - interval '30 days'")
        .execute(&app.sys)
        .await?;
    Ok(())
}

async fn record(app: &AppState, channel: Uuid, error: Option<String>) -> Result<(), Error> {
    sqlx::query(
        "UPDATE notification_channels SET last_error = $2,
                last_sent_at = CASE WHEN $2::text IS NULL THEN now() ELSE last_sent_at END
         WHERE id = $1",
    )
    .bind(channel)
    .bind(error)
    .execute(&app.sys)
    .await?;
    Ok(())
}

#[derive(Serialize, sqlx::FromRow)]
pub struct Channel {
    id: Uuid,
    name: String,
    kind: String,
    target: String,
    events: Vec<String>,
    lang: String,
    last_error: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    last_sent_at: Option<OffsetDateTime>,
}

pub async fn list(
    State(app): State<AppState>,
    Auth(me): Auth,
) -> Result<Json<Vec<Channel>>, Error> {
    me.require_admin()?;
    let rows = sqlx::query_as(
        "SELECT id, name, kind, target, events, lang, last_error, last_sent_at
         FROM notification_channels WHERE tenant_id = $1 ORDER BY name LIMIT 100",
    )
    .bind(me.tenant_id)
    .fetch_all(&app.db)
    .await?;
    Ok(Json(rows))
}

#[derive(Deserialize)]
pub struct NewChannel {
    name: String,
    events: Vec<String>,
    secret: serde_json::Value,
    /// Language of the alerts; absent takes the creator's own.
    lang: Option<String>,
}

fn described<'a>(name: &'a str, events: &[String]) -> Result<&'a str, Error> {
    let name = name.trim();
    if name.is_empty() || name.len() > 64 {
        return Err(Error::Invalid("name"));
    }
    if events.is_empty() || !events.iter().all(|e| EVENTS.contains(&e.as_str())) {
        return Err(Error::Invalid("events"));
    }
    Ok(name)
}

/// Checks a new secret and encrypts it for the channel `id`: kind, label and ciphertext.
fn seal(
    app: &AppState,
    id: Uuid,
    secret: serde_json::Value,
) -> Result<(&'static str, String, Vec<u8>), Error> {
    // Parsed by hand: a serde error could echo the secret back.
    let secret: Secret = serde_json::from_value(secret).map_err(|_| Error::Invalid("secret"))?;
    let (kind, target) = secret.target(app.config.private_webhooks, app.config.smtp.is_some())?;
    let plain = serde_json::to_vec(&secret).map_err(|e| Error::Internal(e.to_string()))?;
    let sealed = app
        .master
        .seal(TABLE, "secret", &id.to_string(), &plain)
        .map_err(Error::Internal)?;
    Ok((kind, target, sealed))
}

/// Anyone can type an address that is not theirs, so each tenant gets only a few.
const MAIL_CHANNELS: i64 = 3;

async fn too_many_mail(app: &AppState, tenant: Uuid) -> Result<(), Error> {
    let have: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notification_channels WHERE tenant_id = $1 AND kind = 'email'",
    )
    .bind(tenant)
    .fetch_one(&app.db)
    .await?;
    if have >= MAIL_CHANNELS {
        return Err(Error::Invalid("email_channels"));
    }
    Ok(())
}

/// A plan without alerts may keep a few e-mail, Slack or Telegram channels, so a failed backup
/// is never silent.
async fn failure_alert_only(
    app: &AppState,
    tenant: Uuid,
    limits: &dbm_shared::plan::Limits,
    kind: &str,
    ignoring: Option<Uuid>,
) -> Result<(), Error> {
    if limits.alerts {
        return Ok(());
    }
    if !["email", "slack", "telegram"].contains(&kind) || limits.failure_alerts == 0 {
        return Err(Error::PlanLimit("plan_alerts"));
    }
    let have: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notification_channels WHERE tenant_id = $1 AND id IS DISTINCT FROM $2",
    )
    .bind(tenant)
    .bind(ignoring)
    .fetch_one(&app.db)
    .await?;
    if have >= limits.failure_alerts {
        return Err(Error::PlanLimit("plan_alerts"));
    }
    Ok(())
}

pub async fn create(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Json(body): Json<NewChannel>,
) -> Result<StatusCode, Error> {
    me.require_admin()?;
    let limits = plan::limits(&app, me.tenant_id).await?;
    let name = described(&body.name, &body.events)?;
    let id = Uuid::new_v4();
    let (kind, target, sealed) = seal(&app, id, body.secret)?;
    failure_alert_only(&app, me.tenant_id, &limits, kind, None).await?;
    if kind == "email" {
        plan::allow(limits.email_alerts, "plan_email")?;
        too_many_mail(&app, me.tenant_id).await?;
    }
    sqlx::query(
        "INSERT INTO notification_channels (id, name, kind, target, secret, events, tenant_id, lang)
         VALUES ($1, $2, $3, $4, $5, $6, $7,
                 coalesce($8, (SELECT lang FROM users WHERE id = $9), 'id'))",
    )
    .bind(id)
    .bind(name)
    .bind(kind)
    .bind(target)
    .bind(sealed)
    .bind(&body.events)
    .bind(me.tenant_id)
    .bind(body.lang.as_deref().map(|l| crate::lang::pick(Some(l))))
    .bind(me.id)
    .execute(&app.db)
    .await?;
    let target = format!("notification {name}");
    audit::record(&app.db, Some(&me), "create", &target, &ip, true).await?;
    Ok(StatusCode::CREATED)
}

#[derive(Deserialize)]
pub struct ChannelEdit {
    name: String,
    events: Vec<String>,
    /// Absent keeps the stored token or URL, which is never sent back.
    secret: Option<serde_json::Value>,
    /// Absent keeps the stored language.
    lang: Option<String>,
}

pub async fn update(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Path(id): Path<Uuid>,
    Json(body): Json<ChannelEdit>,
) -> Result<StatusCode, Error> {
    me.require_admin()?;
    let limits = plan::limits(&app, me.tenant_id).await?;
    let name = described(&body.name, &body.events)?;
    let replaced = body
        .secret
        .map(|secret| seal(&app, id, secret))
        .transpose()?;
    if let Some((kind, ..)) = &replaced {
        failure_alert_only(&app, me.tenant_id, &limits, kind, Some(id)).await?;
    } else if !limits.alerts {
        // Without a new secret the channel keeps its kind; a plan without alerts only edits its failure kinds.
        let kind: Option<String> = sqlx::query_scalar(
            "SELECT kind FROM notification_channels WHERE id = $1 AND tenant_id = $2",
        )
        .bind(id)
        .bind(me.tenant_id)
        .fetch_optional(&app.db)
        .await?;
        failure_alert_only(
            &app,
            me.tenant_id,
            &limits,
            kind.as_deref().ok_or(Error::NotFound)?,
            Some(id),
        )
        .await?;
    }
    if replaced.as_ref().is_some_and(|(kind, ..)| *kind == "email") {
        plan::allow(limits.email_alerts, "plan_email")?;
    }
    let mut tx = app.db.begin().await?;
    let found = sqlx::query(
        "UPDATE notification_channels SET name = $2, events = $3, lang = coalesce($5, lang)
         WHERE id = $1 AND tenant_id = $4",
    )
    .bind(id)
    .bind(name)
    .bind(&body.events)
    .bind(me.tenant_id)
    .bind(body.lang.as_deref().map(|l| crate::lang::pick(Some(l))))
    .execute(&mut *tx)
    .await?;
    if found.rows_affected() == 0 {
        return Err(Error::NotFound);
    }
    if let Some((kind, target, sealed)) = &replaced {
        sqlx::query(
            "UPDATE notification_channels SET kind = $2, target = $3, secret = $4, last_error = NULL
             WHERE id = $1",
        )
        .bind(id)
        .bind(kind)
        .bind(target)
        .bind(sealed)
        .execute(&mut *tx)
        .await?;
    }
    let what = if replaced.is_some() {
        " and secret"
    } else {
        ""
    };
    let target = format!("notification {name}{what}");
    audit::record(&mut *tx, Some(&me), "update", &target, &ip, true).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Error> {
    me.require_admin()?;
    let name: String = sqlx::query_scalar(
        "DELETE FROM notification_channels WHERE id = $1 AND tenant_id = $2 RETURNING name",
    )
    .bind(id)
    .bind(me.tenant_id)
    .fetch_optional(&app.db)
    .await?
    .ok_or(Error::NotFound)?;
    let target = format!("notification {name}");
    audit::record(&app.db, Some(&me), "delete", &target, &ip, true).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses_pass() {
        for ok in ["8.8.8.8", "1.1.1.1", "2606:4700::1111"] {
            assert!(is_public(ok.parse().unwrap()), "{ok}");
        }
        for bad in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "::",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
        ] {
            assert!(!is_public(bad.parse().unwrap()), "{bad}");
        }
        for (url, ok) in [
            ("https://chat.example.com/hooks/a", true),
            ("http://localhost/hooks/a", false),
            ("http://vault.internal/a", false),
            ("http://[::1]/a", false),
            ("http://169.254.169.254/latest", false),
            ("http://2130706433/a", false),
        ] {
            assert_eq!(host_may_be_public(&Url::parse(url).unwrap()), ok, "{url}");
        }
    }
}

#[derive(Serialize)]
pub struct Tested {
    /// `None` when the message was accepted.
    error: Option<String>,
}

pub async fn test(
    State(app): State<AppState>,
    Auth(me): Auth,
    Ip(ip): Ip,
    Path(id): Path<Uuid>,
) -> Result<Json<Tested>, Error> {
    me.require_admin()?;
    let (name, sealed, lang): (String, Vec<u8>, String) = sqlx::query_as(
        "SELECT name, secret, lang FROM notification_channels WHERE id = $1 AND tenant_id = $2",
    )
    .bind(id)
    .bind(me.tenant_id)
    .fetch_optional(&app.db)
    .await?
    .ok_or(Error::NotFound)?;
    let secret = open(&app, id, &sealed)?;
    // The address may be a stranger's, and free accounts can send too: the daily cap per
    // address keeps this button from flooding an inbox.
    let result = send(&app, &secret, crate::lang::alert_test(&lang)).await;
    let error = result.err();
    record(&app, id, error.clone()).await?;
    let target = format!("notification {name} test message");
    audit::record(&app.db, Some(&me), "update", &target, &ip, error.is_none()).await?;
    Ok(Json(Tested { error }))
}
