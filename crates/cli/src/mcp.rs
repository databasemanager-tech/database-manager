//! `dbm mcp`: a Model Context Protocol server on stdin and stdout, so an AI assistant can set
//! up and run backups. It has only what the API token allows: no secret passes through it and
//! there is no tool that deletes.

use std::io::{self, BufRead, Write};

use dbm_shared::client::Result;
use serde_json::{Map, Value, json};

use crate::{Server, id, items, pick};

/// Protocol revisions with the `initialize` handshake; the first is offered to unknown ones.
const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "KeepProven database backups. Look things up before changing them: \
list_database_servers and list_destinations give the names create_backup needs, and both must \
belong to the same agent. Databases, storage destinations and their passwords are added by a \
person in the web app, never here. Confirm with the person before restore_snapshot: it writes \
into a database.";

/// Fields of the lists an assistant gets; user names, endpoints and the like stay behind.
const SERVER_FIELDS: &[&str] = &["id", "name", "engine", "agent", "host", "port"];
const DESTINATION_FIELDS: &[&str] = &["id", "name", "kind", "agent", "bucket", "prefix"];

/// What `create_backup` and `update_backup` copy into the request as they are.
const PLAIN: &[&str] = &[
    "name",
    "compression",
    "level",
    "schedule",
    "timezone",
    "retention_unit",
    "retention_value",
    "keep_daily",
    "keep_weekly",
    "keep_monthly",
    "restore_test",
];

fn tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": { "type": "object", "properties": properties, "required": required,
            "additionalProperties": false },
        "annotations": {
            "readOnlyHint": name.starts_with("list_") || name == "get_job",
            "destructiveHint": matches!(name, "restore_snapshot" | "update_backup" | "cancel_job"),
        },
    })
}

fn entry_properties() -> Value {
    let text = |about: &str| json!({ "type": "string", "description": about });
    let whole = |about: &str| json!({ "type": "integer", "minimum": 1, "description": about });
    json!({
        "name": text("Name of the backup entry"),
        "server": text("Database server, by name or id"),
        "database": text("Database name on that server"),
        "destination": text("Storage destination, by name or id"),
        "schedule": text("Five-field cron, such as '0 2 * * *'. Empty text: manual runs only"),
        "timezone": text("IANA time zone of the schedule, such as Asia/Jakarta"),
        "retention_unit": { "type": "string", "enum": ["days", "months", "gfs", "all"],
            "description": "How long backups are kept; 'all' keeps every one" },
        "retention_value": whole("Number of days or months"),
        "keep_daily": whole("gfs: daily backups kept"),
        "keep_weekly": whole("gfs: weekly backups kept"),
        "keep_monthly": whole("gfs: monthly backups kept"),
        "compression": { "type": "string", "enum": ["zstd", "gzip", "lz4", "xz", "bzip2", "none"] },
        "level": whole("Compression level"),
        "restore_test": { "type": "boolean", "description": "Weekly restore test (PostgreSQL, MySQL, MariaDB)" },
    })
}

fn tools() -> Vec<Value> {
    let none = || json!({});
    let text = |about: &str| json!({ "type": "string", "description": about });
    let mut update = entry_properties();
    update["backup"] = text("The entry to change, by name or id");
    vec![
        tool(
            "list_backups",
            "Backup entries with their schedule and retention",
            none(),
            &[],
        ),
        tool(
            "list_database_servers",
            "Database servers a backup can read",
            none(),
            &[],
        ),
        tool(
            "list_destinations",
            "Storage destinations a backup can write to",
            none(),
            &[],
        ),
        tool(
            "list_snapshots",
            "The newest backups that can be restored",
            none(),
            &[],
        ),
        tool(
            "list_jobs",
            "The newest backup and restore jobs",
            none(),
            &[],
        ),
        tool(
            "get_job",
            "One job: status and error",
            json!({ "id": text("Job id") }),
            &["id"],
        ),
        tool(
            "run_backup",
            "Run a backup entry now; returns the job id",
            json!({ "backup": text("Name or id of the backup entry") }),
            &["backup"],
        ),
        tool(
            "restore_snapshot",
            "Restore a snapshot into a database. Ask the person first",
            json!({
                "snapshot_id": text("From list_snapshots"),
                "server": text("Database server to restore into"),
                "database": text("Database to restore into"),
                "until": text("RFC 3339 moment, for point-in-time recovery"),
            }),
            &["snapshot_id", "server", "database"],
        ),
        tool(
            "cancel_job",
            "Stop a waiting or running job",
            json!({ "id": text("Job id") }),
            &["id"],
        ),
        tool(
            "create_backup",
            "Make a new backup entry",
            entry_properties(),
            &["name", "server", "database", "destination"],
        ),
        tool(
            "update_backup",
            "Change a backup entry; what is left out stays as it is",
            update,
            &["backup"],
        ),
    ]
}

fn text<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{key} is required").into())
}

fn only(list: &Value, fields: &[&str]) -> Value {
    items(list)
        .iter()
        .map(|item| {
            fields
                .iter()
                .map(|f| ((*f).to_owned(), item[*f].clone()))
                .collect::<Map<_, _>>()
        })
        .map(Value::Object)
        .collect()
}

/// The request for a new entry, or for an existing one (`current`) with `args` laid over it.
fn entry(current: Option<&Value>, args: &Map<String, Value>) -> Value {
    let mut body = match current {
        Some(current) => current.clone(),
        None => json!({ "compression": "zstd", "level": 3, "timezone": "UTC" }),
    };
    for key in PLAIN {
        if let Some(value) = args.get(*key) {
            body[*key] = value.clone();
        }
    }
    if body["schedule"] == "" {
        body["schedule"] = Value::Null;
    }
    if body["retention_unit"] == "all" {
        body["retention_unit"] = Value::Null;
    }
    body
}

async fn call(server: &Server, name: &str, args: &Map<String, Value>) -> Result<Value> {
    let get = |path: &'static str| server.call("GET", path, None);
    Ok(match name {
        "list_backups" => get("/api/backups").await?,
        "list_database_servers" => only(&get("/api/database-servers").await?, SERVER_FIELDS),
        "list_destinations" => only(&get("/api/destinations").await?, DESTINATION_FIELDS),
        "list_snapshots" => get("/api/snapshots").await?,
        "list_jobs" => get("/api/jobs").await?,
        "get_job" => {
            let path = format!("/api/jobs/{}", id(text(args, "id")?)?);
            server.call("GET", &path, None).await?
        }
        "cancel_job" => {
            let path = format!("/api/jobs/{}/cancel", id(text(args, "id")?)?);
            server.call("POST", &path, None).await?
        }
        "run_backup" => {
            let entries = get("/api/backups").await?;
            let found = pick(&entries, text(args, "backup")?, "backup")?;
            let path = format!("/api/backups/{}/run", id(&found)?);
            server.call("POST", &path, None).await?
        }
        "restore_snapshot" => {
            let servers = get("/api/database-servers").await?;
            let mut body = json!({
                "server_id": pick(&servers, text(args, "server")?, "database server")?,
                "database_name": text(args, "database")?,
            });
            if let Some(until) = args.get("until") {
                body["until"] = until.clone();
            }
            let path = format!("/api/snapshots/{}/restore", id(text(args, "snapshot_id")?)?);
            server.call("POST", &path, Some(body)).await?
        }
        "create_backup" => {
            let servers = get("/api/database-servers").await?;
            let destinations = get("/api/destinations").await?;
            let mut body = entry(None, args);
            body["server_id"] = json!(pick(&servers, text(args, "server")?, "database server")?);
            body["database_name"] = json!(text(args, "database")?);
            body["destination_id"] = json!(pick(
                &destinations,
                text(args, "destination")?,
                "destination"
            )?);
            server.call("POST", "/api/backups", Some(body)).await?;
            json!({ "created": body_name(args) })
        }
        "update_backup" => {
            let entries = get("/api/backups").await?;
            let found = pick(&entries, text(args, "backup")?, "backup")?;
            let current = items(&entries)
                .iter()
                .find(|item| item["id"] == found.as_str());
            let mut body = entry(current, args);
            if let Some(name) = args.get("server").and_then(Value::as_str) {
                let servers = get("/api/database-servers").await?;
                body["server_id"] = json!(pick(&servers, name, "database server")?);
            }
            if let Some(database) = args.get("database") {
                body["database_name"] = database.clone();
            }
            if let Some(name) = args.get("destination").and_then(Value::as_str) {
                let destinations = get("/api/destinations").await?;
                body["destination_id"] = json!(pick(&destinations, name, "destination")?);
            }
            // An incremental entry is read by the server as one by its `base_id` alone, so a
            // full entry must not carry the key at all.
            if body["base_id"].is_null()
                && let Some(map) = body.as_object_mut()
            {
                map.remove("base_id");
            }
            let path = format!("/api/backups/{}", id(&found)?);
            server.call("PUT", &path, Some(body)).await?;
            json!({ "updated": found })
        }
        _ => return Err(format!("unknown tool {name}").into()),
    })
}

fn body_name(args: &Map<String, Value>) -> Value {
    args.get("name").cloned().unwrap_or_default()
}

/// The answer to one message; `None` for a notification, which gets none.
async fn answer(server: &Server, message: &str) -> Option<Value> {
    let reply = |id: Value, key: &str, value: Value| {
        let mut out = json!({ "jsonrpc": "2.0", "id": id });
        out[key] = value;
        Some(out)
    };
    let Ok(request) = serde_json::from_str::<Value>(message) else {
        let error = json!({ "code": -32700, "message": "parse error" });
        return reply(Value::Null, "error", error);
    };
    let request_id = request.get("id")?.clone();
    let params = &request["params"];
    let result = match request["method"].as_str().unwrap_or_default() {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = VERSIONS
                .iter()
                .find(|v| **v == asked)
                .unwrap_or(&VERSIONS[0]);
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "keepproven", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS,
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default();
            let args = params["arguments"].as_object().cloned().unwrap_or_default();
            // A refusal is a result the assistant can read and act on, not a protocol error.
            let (text, failed) = match call(server, name, &args).await {
                Ok(value) => (value.to_string(), false),
                Err(error) => (error.to_string(), true),
            };
            json!({ "content": [{ "type": "text", "text": text }], "isError": failed })
        }
        _ => {
            let error = json!({ "code": -32601, "message": "method not found" });
            return reply(request_id, "error", error);
        }
    };
    reply(request_id, "result", result)
}

/// One message per line until the assistant closes its side. Nothing else goes to stdout.
pub async fn serve(server: Server) -> Result<()> {
    let mut out = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(reply) = answer(&server, &line).await {
            writeln!(out, "{reply}")?;
            out.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_update_keeps_what_it_does_not_name() {
        let current = json!({ "name": "a", "schedule": "0 2 * * *", "retention_unit": "days",
            "retention_value": 7, "restore_test": true, "level": 3 });
        let args = json!({ "retention_value": 30, "schedule": "" });
        let body = entry(Some(&current), args.as_object().unwrap());
        assert_eq!(body["retention_value"], 30);
        assert_eq!(body["schedule"], Value::Null);
        assert_eq!(body["restore_test"], true);
        assert_eq!(body["name"], "a");
        let fresh = entry(
            None,
            json!({ "retention_unit": "all" }).as_object().unwrap(),
        );
        assert_eq!(fresh["compression"], "zstd");
        assert_eq!(fresh["retention_unit"], Value::Null);
    }

    #[test]
    fn no_tool_deletes_and_lists_drop_user_names() {
        assert!(
            tools()
                .iter()
                .all(|t| !t["name"].as_str().unwrap().contains("delete"))
        );
        let list = json!([{ "id": "1", "name": "pg", "username": "admin" }]);
        assert_eq!(only(&list, SERVER_FIELDS)[0].get("username"), None);
    }
}
