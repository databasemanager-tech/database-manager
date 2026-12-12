//! `dbm`: the command line of KeepProven. It signs in with an API token and talks to the
//! server the way the web app does, encrypted when the server's key is pinned.

mod mcp;

use std::{env, process::ExitCode, time::Duration};

use dbm_shared::{
    client::{Api, Result, server_url},
    e2ee,
};
use serde_json::{Value, json};

const USAGE: &str = "usage: dbm <command> [--json]

  backups                          list backup entries
  run <backup> [--wait]            run a backup now (name or id)
  snapshots                        list the newest snapshots
  restore <snapshot-id> --server <name> --database <name>
          [--until <RFC 3339>] [--wait]
  jobs                             list the newest jobs
  job <id> [--wait]                show one job
  mcp                              serve an AI assistant over stdin and stdout (MCP)

environment:
  DBM_SERVER_URL          https://your-server
  DBM_API_TOKEN           created in the web app under Profile
  DBM_SERVER_FINGERPRINT  shown next to the token; needed when the server encrypts payloads";

struct Server {
    api: Api,
    key: Option<Vec<u8>>,
    token: String,
}

impl Server {
    async fn connect() -> Result<Self> {
        let var = |name: &str| env::var(name).ok().filter(|v| !v.is_empty());
        let url = var("DBM_SERVER_URL").ok_or("DBM_SERVER_URL is required")?;
        // Not an argument: other users of this machine could read it from the process list.
        let token = var("DBM_API_TOKEN").ok_or("DBM_API_TOKEN is required")?;
        let insecure = var("DBM_ALLOW_INSECURE").is_some_and(|v| v == "true" || v == "1");
        let api = Api::new(server_url(&url, insecure)?)?;
        let info = api.e2ee_info().await?;
        // The key is never taken on trust: the token would be sealed to whoever answered.
        let key = match var("DBM_SERVER_FINGERPRINT") {
            Some(expected) => {
                let key = e2ee::decode(&info.public_key)?;
                if e2ee::fingerprint(&key) != expected {
                    return Err("server key does not match DBM_SERVER_FINGERPRINT".into());
                }
                Some(key)
            }
            None if info.required => {
                return Err("this server encrypts payloads: set DBM_SERVER_FINGERPRINT".into());
            }
            None => None,
        };
        Ok(Self { api, key, token })
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
        let (key, token) = (self.key.as_deref(), Some(self.token.as_str()));
        let reply = match method {
            "GET" => self.api.get(path, key, token).await?,
            "PUT" => {
                let body = body.unwrap_or_else(|| json!({}));
                self.api.put(path, key, token, &body).await?
            }
            _ => {
                let body = body.unwrap_or_else(|| json!({}));
                self.api.post(path, key, token, &body).await?
            }
        };
        if reply.status >= 300 {
            let code = reply.error_code().unwrap_or_default();
            return Err(format!("server refused: HTTP {} {code}", reply.status).into());
        }
        Ok(serde_json::from_slice(&reply.body).unwrap_or(Value::Null))
    }
}

/// A list comes either bare or as `{"items": [...]}`.
fn items(value: &Value) -> &[Value] {
    value
        .get("items")
        .unwrap_or(value)
        .as_array()
        .map_or(&[], Vec::as_slice)
}

/// The id of the one entry called `wanted`, by id or name.
fn pick(list: &Value, wanted: &str, what: &str) -> Result<String> {
    let found: Vec<&str> = items(list)
        .iter()
        .filter(|item| item["id"] == wanted || item["name"] == wanted)
        .filter_map(|item| item["id"].as_str())
        .collect();
    match found.as_slice() {
        [id] => Ok((*id).to_owned()),
        [] => Err(format!("no {what} called {wanted}").into()),
        _ => Err(format!("several {what}s are called {wanted}: use the id").into()),
    }
}

/// Ids are UUIDs; anything else must not reach the URL path.
fn id(text: &str) -> Result<&str> {
    if text.len() == 36 && text.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        Ok(text)
    } else {
        Err(format!("not an id: {text}").into())
    }
}

fn table(rows: &[Value], columns: &[&str]) {
    for row in rows {
        let cells: Vec<String> = columns
            .iter()
            .map(|c| match &row[*c] {
                Value::String(text) => text.clone(),
                Value::Null => "-".into(),
                other => other.to_string(),
            })
            .collect();
        println!("{}", cells.join("\t"));
    }
}

#[derive(Default)]
struct Args {
    words: Vec<String>,
    json: bool,
    wait: bool,
    server: Option<String>,
    database: Option<String>,
    until: Option<String>,
}

fn parse(mut raw: impl Iterator<Item = String>) -> Result<Args> {
    let mut args = Args::default();
    while let Some(arg) = raw.next() {
        let mut value = || raw.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--json" => args.json = true,
            "--wait" => args.wait = true,
            "--server" => args.server = Some(value()?),
            "--database" => args.database = Some(value()?),
            "--until" => args.until = Some(value()?),
            other if other.starts_with('-') => return Err(format!("unknown option {other}").into()),
            _ => args.words.push(arg),
        }
    }
    Ok(args)
}

/// Follows a job to its end. `false` when it did not complete.
async fn finish(server: &Server, job: &str, args: &Args) -> Result<bool> {
    let path = format!("/api/jobs/{}", id(job)?);
    loop {
        let found = server.call("GET", &path, None).await?;
        let status = found["status"].as_str().unwrap_or_default().to_owned();
        if !args.wait || !matches!(status.as_str(), "pending" | "running") {
            if args.json {
                println!("{found}");
            } else {
                let error = found["error"].as_str().unwrap_or_default();
                println!("{job}\t{status}\t{error}");
            }
            return Ok(!matches!(status.as_str(), "failed" | "cancelled"));
        }
        // Well under the limit of requests a token has per minute.
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

/// Prints the queued job, or follows it with `--wait`.
async fn queued(server: &Server, reply: Value, args: &Args) -> Result<bool> {
    let job = reply["job_id"]
        .as_str()
        .ok_or("the server queued nothing")?;
    if args.wait {
        return finish(server, job, args).await;
    }
    if args.json {
        println!("{reply}");
    } else {
        println!("{job}");
    }
    Ok(true)
}

async fn run(args: Args) -> Result<bool> {
    let words: Vec<&str> = args.words.iter().map(String::as_str).collect();
    let server = Server::connect().await?;
    let list = |path: &'static str, columns: &'static [&'static str]| {
        let server = &server;
        let json = args.json;
        async move {
            let found = server.call("GET", path, None).await?;
            if json {
                println!("{found}");
            } else {
                table(items(&found), columns);
            }
            Ok::<_, Box<dyn std::error::Error>>(true)
        }
    };
    match words.as_slice() {
        ["mcp"] => {
            mcp::serve(server).await?;
            Ok(true)
        }
        ["backups"] => {
            list(
                "/api/backups",
                &["id", "name", "server", "database_name", "next_run_at"],
            )
            .await
        }
        ["snapshots"] => {
            list(
                "/api/snapshots",
                &["id", "created_at", "server_name", "database_name", "size"],
            )
            .await
        }
        ["jobs"] => {
            list(
                "/api/jobs",
                &["id", "created_at", "kind", "target", "status"],
            )
            .await
        }
        ["job", job] => finish(&server, job, &args).await,
        ["run", backup] => {
            let entries = server.call("GET", "/api/backups", None).await?;
            let path = format!(
                "/api/backups/{}/run",
                id(&pick(&entries, backup, "backup")?)?
            );
            let reply = server.call("POST", &path, None).await?;
            queued(&server, reply, &args).await
        }
        ["restore", snapshot] => {
            let (Some(name), Some(database)) = (&args.server, &args.database) else {
                return Err("restore needs --server and --database".into());
            };
            let servers = server.call("GET", "/api/database-servers", None).await?;
            let mut body = json!({
                "server_id": pick(&servers, name, "database server")?,
                "database_name": database,
            });
            if let Some(until) = &args.until {
                body["until"] = json!(until);
            }
            let path = format!("/api/snapshots/{}/restore", id(snapshot)?);
            let reply = server.call("POST", &path, Some(body)).await?;
            queued(&server, reply, &args).await
        }
        _ => Err(USAGE.into()),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let result = match parse(env::args().skip(1)) {
        Ok(args) if args.words.is_empty() => Err(USAGE.into()),
        Ok(args) => run(args).await,
        Err(error) => Err(error),
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Result<Args> {
        parse(words.iter().map(|w| (*w).to_owned()))
    }

    #[test]
    fn options_and_names_are_read_strictly() {
        let parsed = args(&[
            "restore",
            "x",
            "--server",
            "pg",
            "--database",
            "shop",
            "--wait",
        ])
        .unwrap();
        assert_eq!(parsed.words, ["restore", "x"]);
        assert!(parsed.wait && !parsed.json);
        assert_eq!(parsed.server.as_deref(), Some("pg"));
        assert!(args(&["run", "--token", "secret"]).is_err());
        assert!(args(&["restore", "--until"]).is_err());

        let list = json!([{ "id": "1", "name": "a" }, { "id": "2", "name": "a" }, { "id": "3", "name": "b" }]);
        assert_eq!(pick(&list, "b", "backup").unwrap(), "3");
        assert_eq!(pick(&list, "2", "backup").unwrap(), "2");
        assert!(pick(&list, "a", "backup").is_err());
        assert!(pick(&list, "c", "backup").is_err());
        assert!(id("../auth/logout").is_err());
        assert!(id("01a26931-c044-7ee6-a361-e060dfefbb43").is_ok());
    }
}
