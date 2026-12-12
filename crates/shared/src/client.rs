//! Calls to the server, encrypted when a server key is pinned. Used by the agent and the CLI.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use reqwest::{Client, Method, StatusCode, header};
use serde::Serialize;

use crate::{E2EE_PATH, E2eeInfo, e2ee};

pub use reqwest::Url;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Plain HTTP would expose the credential, so it is allowed only on loopback unless opted into.
pub fn server_url(raw: &str, allow_insecure: bool) -> Result<Url> {
    let url = Url::parse(raw)?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    match url.scheme() {
        "https" => Ok(url),
        "http" if loopback || allow_insecure => Ok(url),
        _ => Err("DBM_SERVER_URL must use https (set DBM_ALLOW_INSECURE=true for a trusted private network)".into()),
    }
}

pub struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn error_code(&self) -> Option<String> {
        let value: serde_json::Value = serde_json::from_slice(&self.body).ok()?;
        value.get("error")?.as_str().map(str::to_owned)
    }
}

pub struct Api {
    client: Client,
    server: Url,
    /// Whether the last encrypted reply said the server reads compressed requests.
    server_gzip: AtomicBool,
}

impl Api {
    pub fn new(server: Url) -> Result<Self> {
        // Redirects are off so the credential is never replayed elsewhere.
        let client = Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            client,
            server,
            server_gzip: AtomicBool::new(false),
        })
    }

    pub async fn e2ee_info(&self) -> Result<E2eeInfo> {
        let url = self.server.join(E2EE_PATH)?;
        Ok(self
            .client
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    pub async fn post(
        &self,
        path: &str,
        server_key: Option<&[u8]>,
        bearer: Option<&str>,
        body: &impl Serialize,
    ) -> Result<Reply> {
        let body = serde_json::to_vec(body)?;
        self.send(Method::POST, path, server_key, bearer, Some(body))
            .await
    }

    pub async fn put(
        &self,
        path: &str,
        server_key: Option<&[u8]>,
        bearer: Option<&str>,
        body: &impl Serialize,
    ) -> Result<Reply> {
        let body = serde_json::to_vec(body)?;
        self.send(Method::PUT, path, server_key, bearer, Some(body))
            .await
    }

    pub async fn get(
        &self,
        path: &str,
        server_key: Option<&[u8]>,
        bearer: Option<&str>,
    ) -> Result<Reply> {
        self.send(Method::GET, path, server_key, bearer, None).await
    }

    /// `server_key` encrypts the exchange; `None` sends it as ordinary TLS traffic. A POST
    /// without a body passes `None`.
    pub async fn send(
        &self,
        method: Method,
        path: &str,
        server_key: Option<&[u8]>,
        bearer: Option<&str>,
        body: Option<Vec<u8>>,
    ) -> Result<Reply> {
        let url = self.server.join(path)?;
        // A browser cannot send this to another origin; the server asks it of every change.
        let mut builder = self
            .client
            .request(method.clone(), url)
            .header("x-dbm-csrf", "1");
        let authorization = bearer.map_or_else(String::new, |token| format!("Bearer {token}"));

        let Some(server_key) = server_key else {
            if let Some(body) = body {
                builder = builder
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(body);
            }
            if !authorization.is_empty() {
                builder = builder.header(header::AUTHORIZATION, authorization);
            }
            let response = builder.send().await?;
            let status = response.status().as_u16();
            return Ok(Reply {
                status,
                body: response.bytes().await?.to_vec(),
            });
        };

        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        let aad = e2ee::request_aad(method.as_str(), path, timestamp);
        let gzip = self.server_gzip.load(Ordering::Relaxed);
        let sealed = e2ee::seal_request(
            server_key,
            &aad,
            &authorization,
            body.as_deref().unwrap_or_default(),
            gzip,
        )?;
        let mut value = format!("1.{timestamp}.{}", e2ee::encode(&sealed.exchange.enc));
        builder = builder.header(e2ee::GZIP_HEADER, "1");
        // Without a body (a GET) the envelope travels in the header.
        if body.is_some() {
            builder = builder
                .header(header::CONTENT_TYPE, e2ee::CONTENT_TYPE)
                .body(sealed.ciphertext);
        } else {
            value = format!("{value}.{}", e2ee::encode(&sealed.ciphertext));
        }
        let response = builder.header(e2ee::HEADER, value).send().await?;
        let encrypted = response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v.as_bytes() == e2ee::CONTENT_TYPE.as_bytes());
        let status = response.status();
        let gzip = response.headers().contains_key(e2ee::GZIP_HEADER);
        self.server_gzip.store(gzip, Ordering::Relaxed);
        let bytes = response.bytes().await?;
        if encrypted {
            let (status, body) = e2ee::open_response(&sealed.exchange, &bytes)?;
            return Ok(Reply { status, body });
        }
        // Rejected before decryption (or by a proxy). Never treat plain text as success.
        if status == StatusCode::OK || status == StatusCode::NO_CONTENT {
            return Err("server answered an encrypted request in plain text".into());
        }
        Ok(Reply {
            status: status.as_u16(),
            body: bytes.to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::e2ee::Keypair;
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Answers every request with `reply` and keeps the raw request head and body it got.
    async fn serve(reply: &'static str) -> (Url, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = stream.read(&mut chunk).await.unwrap();
                    raw.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&raw).to_string();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let length = head
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("content-length: ")
                                .map(str::to_owned)
                        })
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if body.len() >= length || n == 0 {
                        break;
                    }
                }
                log.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&raw).to_string());
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        (url, seen)
    }

    const OK: &str = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 11\r\nconnection: close\r\n\r\n{\"ok\":true}\n";
    const REFUSED: &str = "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: 25\r\nconnection: close\r\n\r\n{\"error\":\"e2ee_required\"}";

    // Payload encryption switched off: the agent sends ordinary JSON with its credential in
    // the usual header, and nothing of the envelope.
    #[tokio::test]
    async fn without_a_server_key_the_request_is_plain_json_with_a_bearer() {
        let (url, seen) = serve(OK).await;
        let api = Api::new(url).unwrap();
        let reply = api
            .post(
                "/api/agent/heartbeat",
                None,
                Some("tok"),
                &json!({ "version": "1" }),
            )
            .await
            .unwrap();
        assert_eq!(reply.status, 200);
        let raw = seen.lock().unwrap()[0].to_lowercase();
        assert!(raw.starts_with("post /api/agent/heartbeat "), "{raw}");
        assert!(raw.contains("authorization: bearer tok"));
        assert!(raw.contains("content-type: application/json"));
        assert!(!raw.contains(&e2ee::HEADER.to_lowercase()));
        assert!(raw.ends_with("{\"version\":\"1\"}"));
    }

    #[tokio::test]
    async fn without_a_credential_no_authorization_is_sent_and_errors_keep_their_code() {
        let (url, seen) = serve(REFUSED).await;
        let api = Api::new(url).unwrap();
        let reply = api
            .post("/api/agent/enroll", None, None, &json!({}))
            .await
            .unwrap();
        assert_eq!(reply.status, 400);
        assert_eq!(reply.error_code().as_deref(), Some("e2ee_required"));
        assert!(
            !seen.lock().unwrap()[0]
                .to_lowercase()
                .contains("authorization")
        );
    }

    // Encrypted, the credential goes inside the envelope, never in a header; a plain
    // success is never believed, a plain refusal is passed on.
    #[tokio::test]
    async fn with_a_server_key_the_credential_is_sealed_and_a_plain_answer_is_not_trusted() {
        let key = Keypair::generate();
        let (url, seen) = serve(OK).await;
        let api = Api::new(url).unwrap();
        let sent = api
            .post(
                "/api/agent/heartbeat",
                Some(&key.public),
                Some("tok"),
                &json!({}),
            )
            .await;
        assert!(sent.is_err(), "a plain 200 to an encrypted request");
        let raw = seen.lock().unwrap()[0].to_lowercase();
        assert!(raw.contains(&e2ee::HEADER.to_lowercase()));
        assert!(!raw.contains("authorization"));
        assert!(!raw.contains("bearer tok"));

        let (url, _) = serve(REFUSED).await;
        let api = Api::new(url).unwrap();
        let reply = api
            .post("/api/agent/heartbeat", Some(&key.public), None, &json!({}))
            .await
            .unwrap();
        assert_eq!(reply.error_code().as_deref(), Some("e2ee_required"));
    }

    #[test]
    fn an_answer_that_is_not_json_has_no_error_code() {
        let reply = Reply {
            status: 502,
            body: b"<html>bad gateway</html>".to_vec(),
        };
        assert_eq!(reply.error_code(), None);
        let reply = Reply {
            status: 200,
            body: b"{\"ok\":true}".to_vec(),
        };
        assert_eq!(reply.error_code(), None);
    }
}
