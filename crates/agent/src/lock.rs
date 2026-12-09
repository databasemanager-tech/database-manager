//! S3 Object Lock for new backups. OpenDAL cannot set retention, so the few requests this
//! needs are signed here (AWS Signature V4) and sent with `reqwest`: the bucket's lock
//! configuration (to refuse a bucket that has none) and the retention of each stored file.
//! The mode and days come from the sealed destination, so the server cannot lower them.

use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use dbm_shared::jobs::StorageSecret;
use hmac::{Hmac, KeyInit, Mac};
use jiff::{SignedDuration, Timestamp};
use sha2::{Digest, Sha256};

use crate::Result;

pub struct Lock {
    mode: &'static str,
    days: u32,
}

/// The lock a destination asks for, `None` when it asks for none.
pub fn wanted(secret: &StorageSecret) -> Result<Option<Lock>> {
    let mode = match secret.lock_mode.as_str() {
        "" => return Ok(None),
        "governance" => "GOVERNANCE",
        "compliance" => "COMPLIANCE",
        _ => return Err("unknown Object Lock mode".into()),
    };
    if !matches!(secret.kind.as_str(), "" | "s3") {
        return Err("Object Lock needs an S3 destination".into());
    }
    if !(1..=3650).contains(&secret.lock_days) {
        return Err("Object Lock days must be between 1 and 3650".into());
    }
    Ok(Some(Lock {
        mode,
        days: secret.lock_days,
    }))
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("any key length works");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The Signature V4 signature of a string to sign.
fn signature(secret_key: &str, date: &str, region: &str, to_sign: &str) -> String {
    let key = hmac(format!("AWS4{secret_key}").as_bytes(), date);
    let key = hmac(&key, region);
    let key = hmac(&key, "s3");
    let key = hmac(&key, "aws4_request");
    hex(&hmac(&key, to_sign))
}

/// Where a request for `key` goes: the URL, its `Host` header and the path that is signed.
fn target(secret: &StorageSecret, key: &str) -> Result<(String, String, String)> {
    let region = region(secret);
    // An empty key is the bucket itself.
    let object = if key.is_empty() {
        String::new()
    } else {
        format!("{}/{key}", secret.prefix.trim_matches('/'))
            .trim_start_matches('/')
            .to_owned()
    };
    let endpoint = if secret.endpoint.is_empty() {
        format!("https://s3.{region}.amazonaws.com")
    } else {
        secret.endpoint.trim_end_matches('/').to_owned()
    };
    let (scheme, host) = endpoint
        .split_once("://")
        .ok_or("the S3 endpoint is not a URL")?;
    let virtual_host = secret.virtual_host || secret.endpoint.is_empty();
    let (host, path) = if virtual_host {
        (format!("{}.{host}", secret.bucket), format!("/{object}"))
    } else {
        let path = format!("/{}/{object}", secret.bucket);
        (host.to_owned(), path.trim_end_matches('/').to_owned())
    };
    Ok((format!("{scheme}://{host}"), host, path))
}

fn region(secret: &StorageSecret) -> &str {
    if secret.region.is_empty() {
        "us-east-1"
    } else {
        &secret.region
    }
}

/// Sends one signed request and returns its status and body.
async fn send(
    secret: &StorageSecret,
    method: reqwest::Method,
    key: &str,
    query: &str,
    body: Option<&str>,
) -> Result<(u16, String)> {
    let (base, host, path) = target(secret, key)?;
    let now = Timestamp::now();
    let stamp = now.strftime("%Y%m%dT%H%M%SZ").to_string();
    let date = &stamp[..8];
    let payload = hex(&Sha256::digest(body.unwrap_or("").as_bytes()));
    // The checksum is what lets S3 accept the retention body (it asks for Content-MD5 or a
    // checksum on these requests).
    let checksum = body.map(|b| STANDARD.encode(Sha256::digest(b.as_bytes())));
    let mut headers = vec![
        ("host", host.clone()),
        ("x-amz-content-sha256", payload.clone()),
        ("x-amz-date", stamp.clone()),
    ];
    if let Some(sum) = &checksum {
        headers.push(("x-amz-checksum-sha256", sum.clone()));
        headers.push(("x-amz-sdk-checksum-algorithm", "SHA256".into()));
    }
    headers.sort_by_key(|(name, _)| *name);
    let canonical_headers: String = headers.iter().map(|(n, v)| format!("{n}:{v}\n")).collect();
    let signed: Vec<&str> = headers.iter().map(|(n, _)| *n).collect();
    let signed = signed.join(";");
    let canonical = format!(
        "{}\n{path}\n{query}\n{canonical_headers}\n{signed}\n{payload}",
        method.as_str()
    );
    let scope = format!("{date}/{}/s3/aws4_request", region(secret));
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
        hex(&Sha256::digest(canonical.as_bytes()))
    );
    let signature = signature(&secret.secret_key, date, region(secret), &to_sign);
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}",
        secret.access_key
    );
    let url = if query.is_empty() {
        format!("{base}{path}")
    } else {
        format!("{base}{path}?{query}")
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()?;
    let mut request = client
        .request(method, url)
        .header("authorization", authorization);
    for (name, value) in headers.iter().filter(|(n, _)| *n != "host") {
        request = request.header(*name, value);
    }
    if let Some(body) = body {
        request = request.body(body.to_owned());
    }
    let reply = request.send().await?;
    let status = reply.status().as_u16();
    Ok((status, reply.text().await.unwrap_or_default()))
}

/// What S3 said went wrong: its `<Message>` when there is one.
fn reason(status: u16, body: &str) -> String {
    let message = body
        .split_once("<Message>")
        .and_then(|(_, rest)| rest.split_once("</Message>"))
        .map_or("", |(text, _)| text);
    format!(
        "S3 answered {status}: {}",
        message.chars().take(200).collect::<String>()
    )
}

/// Fails when the bucket was not created with Object Lock: retention cannot be set there.
pub async fn bucket_ready(secret: &StorageSecret) -> Result<()> {
    let (status, body) = send(secret, reqwest::Method::GET, "", "object-lock=", None).await?;
    if status == 200 && body.contains("<ObjectLockEnabled>Enabled</ObjectLockEnabled>") {
        return Ok(());
    }
    if status == 404 || status == 200 {
        return Err("the bucket does not have Object Lock turned on; it can only be enabled when the bucket is created".into());
    }
    Err(format!(
        "cannot read the bucket's Object Lock setting. {}",
        reason(status, &body)
    )
    .into())
}

/// Locks the stored file and returns when the lock ends (RFC 3339).
pub async fn protect(secret: &StorageSecret, key: &str, lock: &Lock) -> Result<String> {
    let until = Timestamp::now() + SignedDuration::from_hours(i64::from(lock.days) * 24);
    let until = until.strftime("%Y-%m-%dT%H:%M:%SZ").to_string();
    let body = format!(
        "<Retention xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Mode>{}</Mode><RetainUntilDate>{until}</RetainUntilDate></Retention>",
        lock.mode
    );
    let (status, reply) =
        send(secret, reqwest::Method::PUT, key, "retention=", Some(&body)).await?;
    if status != 200 {
        return Err(format!("cannot lock the backup. {}", reason(status, &reply)).into());
    }
    Ok(until)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_signature_matches_the_one_aws_documents() {
        // From "Examples of how to derive a signing key" in the AWS documentation, with its
        // service ("iam") swapped in by hand: the chain is the same, only the service differs.
        let key = hmac(b"AWS4wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY", "20150830");
        let key = hmac(&key, "us-east-1");
        let key = hmac(&key, "iam");
        let key = hmac(&key, "aws4_request");
        let to_sign = "AWS4-HMAC-SHA256\n20150830T123600Z\n20150830/us-east-1/iam/aws4_request\nf536975d06c0309214f805bb90ccff089219ecd68b2577efef23edd43b7e1a59";
        assert_eq!(
            hex(&hmac(&key, to_sign)),
            "5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7"
        );
    }

    #[test]
    fn addresses_follow_the_endpoint_style() {
        let mut secret = StorageSecret {
            endpoint: "http://minio:9000".into(),
            bucket: "b".into(),
            prefix: "/dbm/".into(),
            ..Default::default()
        };
        let (url, host, path) = target(&secret, "x/y.age").unwrap();
        assert_eq!(
            (url.as_str(), host.as_str(), path.as_str()),
            ("http://minio:9000", "minio:9000", "/b/dbm/x/y.age")
        );
        secret.endpoint.clear();
        let (url, host, path) = target(&secret, "x.age").unwrap();
        assert_eq!(
            (url.as_str(), host.as_str(), path.as_str()),
            (
                "https://b.s3.us-east-1.amazonaws.com",
                "b.s3.us-east-1.amazonaws.com",
                "/dbm/x.age"
            )
        );
    }

    #[test]
    fn a_lock_needs_s3_and_sensible_days() {
        let mut secret = StorageSecret::default();
        assert!(wanted(&secret).unwrap().is_none());
        secret.lock_mode = "compliance".into();
        assert!(wanted(&secret).is_err());
        secret.lock_days = 30;
        assert!(wanted(&secret).unwrap().is_some());
        secret.kind = "sftp".into();
        assert!(wanted(&secret).is_err());
        secret.kind = "s3".into();
        secret.lock_mode = "weird".into();
        assert!(wanted(&secret).is_err());
    }

    /// Needs two MinIO buckets, one made with Object Lock:
    /// `DBM_TEST_S3=endpoint|access|secret|locked-bucket|plain-bucket cargo test -p dbm-agent -- --ignored lock`.
    #[tokio::test]
    #[ignore = "needs a MinIO server"]
    async fn minio_locks_a_stored_backup_and_refuses_a_bucket_without_lock() {
        let Ok(config) = std::env::var("DBM_TEST_S3") else {
            return;
        };
        let parts: Vec<&str> = config.split('|').collect();
        let make = |bucket: &str| StorageSecret {
            endpoint: parts[0].into(),
            access_key: parts[1].into(),
            secret_key: parts[2].into(),
            bucket: bucket.into(),
            prefix: "dbm".into(),
            lock_mode: "compliance".into(),
            lock_days: 2,
            ..Default::default()
        };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        opendal::install_default();
        let (locked, plain) = (make(parts[3]), make(parts[4]));
        bucket_ready(&locked).await.unwrap();
        let refused = bucket_ready(&plain).await.unwrap_err().to_string();
        assert!(refused.contains("Object Lock"), "{refused}");

        let store = crate::storage::open(&locked, "t").await.unwrap();
        let key = format!("srv/db/{}.age", uuid::Uuid::new_v4().simple());
        let mut sink = store.sink(&key).await.unwrap();
        sink.write(b"backup".to_vec()).await.unwrap();
        sink.commit().await.unwrap();
        let until = protect(&locked, &key, &wanted(&locked).unwrap().unwrap())
            .await
            .unwrap();
        let (status, body) = send(&locked, reqwest::Method::GET, &key, "retention=", None)
            .await
            .unwrap();
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("<Mode>COMPLIANCE</Mode>"), "{body}");
        assert!(body.contains(&until[..10]), "{body} {until}");
    }
}
