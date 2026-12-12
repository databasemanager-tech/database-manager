//! The client tools of each database engine. Passwords travel in the environment or a
//! private file: never on the command line, and tools never see the agent's variables.

use std::{
    io::{BufRead, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use dbm_shared::jobs::{DatabaseSecret, SEARCH_ALL, WHOLE, valid_target};
use tempfile::{NamedTempFile, TempPath};

use crate::{
    Result, helper,
    oplog::{self, Timestamp},
    pipeline, redis, search,
};

/// A command ready to run, and what has to live or happen around it.
pub struct Tool {
    pub command: Command,
    pub name: &'static str,
    /// Removed when the tool is done with it.
    _secret_file: Option<NamedTempFile>,
    /// SQLite restores into a new file that replaces the target only on success.
    replace: Option<(TempPath, PathBuf)>,
}

impl Tool {
    /// A command whose login is in a file that must outlive it.
    pub fn holding(command: Command, name: &'static str, file: Option<NamedTempFile>) -> Self {
        Self {
            _secret_file: file,
            ..Self::new(command, name)
        }
    }

    fn new(command: Command, name: &'static str) -> Self {
        Self {
            command,
            name,
            _secret_file: None,
            replace: None,
        }
    }

    /// Puts a restored SQLite file in place. Nothing to do for servers.
    pub fn commit(replace: Option<(TempPath, PathBuf)>) -> Result<()> {
        let Some((new, target)) = replace else {
            return Ok(());
        };
        if header(&target).is_some() {
            // SQLite copies into the old file under its locks: programs that have it
            // open go on with the restored data, and its owner and mode stay.
            if write_ahead(&target) {
                let mut command = sqlite(&new);
                command.arg("PRAGMA journal_mode=WAL");
                if output(command, "sqlite3")? != "wal" {
                    return Err("the restored file cannot use write-ahead logging".into());
                }
            }
            let folder = new.parent().ok_or("no folder")?;
            let name = new.file_name().ok_or("no file name")?.to_string_lossy();
            let mut command = quiet("sqlite3");
            // Not -safe, which refuses .restore; the temporary name is letters and
            // digits only, so it needs no quoting.
            command
                .current_dir(folder)
                .args(["-batch", "-bail", "-cmd", ".timeout 60000"])
                .arg(&target)
                .arg(format!(".restore {name}"));
            output(command, "sqlite3")?;
            return Ok(());
        }
        // Not a SQLite file: the new one takes its place, keeping who may read it.
        if let Ok(old) = std::fs::metadata(&target) {
            std::fs::set_permissions(&new, old.permissions())?;
        }
        // Journals of the old file would be applied to the new one.
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut stale = target.clone().into_os_string();
            stale.push(suffix);
            let _ = std::fs::remove_file(stale);
        }
        new.persist(target).map_err(|e| e.error)?;
        Ok(())
    }

    pub fn take_replace(&mut self) -> Option<(TempPath, PathBuf)> {
        self.replace.take()
    }
}

/// The start of a SQLite file's header, if the file is one.
fn header(path: &Path) -> Option<[u8; 20]> {
    let mut header = [0; 20];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .ok()
        .filter(|_| header.starts_with(b"SQLite format 3\0"))
        .map(|_| header)
}

/// Whether a SQLite file uses write-ahead logging: bytes 18 and 19 of its header are 2.
fn write_ahead(path: &Path) -> bool {
    header(path).is_some_and(|header| header[18] == 2 && header[19] == 2)
}

/// A SQLite file's page size: bytes 16 and 17 of its header, where 1 means 65536.
fn page_size(path: &Path) -> Option<u32> {
    header(path).map(
        |header| match u16::from_be_bytes([header[16], header[17]]) {
            1 => 65536,
            size => u32::from(size),
        },
    )
}

pub fn quiet(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Runs a short command and returns what it printed.
fn output(mut command: Command, name: &str) -> Result<String> {
    let output = command
        .output()
        .map_err(|e| format!("cannot run {name}: {e}"))?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        return Err(format!("{}{}", said.trim(), pipeline::hint(&said)).into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn checked<'a>(secret: &DatabaseSecret, name: &'a str) -> Result<&'a str> {
    if valid_target(&secret.engine, name) {
        Ok(name)
    } else {
        Err("invalid database name".into())
    }
}

// ---------------------------------------------------------------- PostgreSQL

const SSL_MODES: [&str; 6] = [
    "disable",
    "allow",
    "prefer",
    "require",
    "verify-ca",
    "verify-full",
];

pub fn postgres(program: &str, secret: &DatabaseSecret, database: &str) -> Result<Command> {
    if !SSL_MODES.contains(&secret.ssl_mode.as_str()) {
        return Err("unknown ssl mode".into());
    }
    let mut command = quiet(program);
    command
        .env("PGHOST", &secret.host)
        .env("PGPORT", secret.port.to_string())
        .env("PGUSER", &secret.username)
        .env("PGPASSWORD", &secret.password)
        .env("PGSSLMODE", &secret.ssl_mode)
        .env("PGDATABASE", database)
        .env("PGCONNECT_TIMEOUT", "10")
        .arg("--no-password");
    if let Some(address) = &secret.address {
        command.env("PGHOSTADDR", address);
    }
    // Without it libpq only looks for ~/.postgresql/root.crt.
    if secret.ssl_mode == "verify-full" {
        command.env("PGSSLROOTCERT", "system");
    }
    Ok(command)
}

const PG_RESTORE_ARGS: [&str; 4] = ["--clean", "--if-exists", "--no-owner", "--no-privileges"];

/// Restores a dump into a server older than PostgreSQL 17: pg_restore writes the script,
/// psql runs it without the one setting the server does not know.
pub fn restore_to_old(secret: &DatabaseSecret, name: &str, input: impl Read) -> Result<()> {
    let name = checked(secret, name)?;
    let mut script = postgres("pg_restore", secret, name)?;
    script
        .args(PG_RESTORE_ARGS)
        .arg("--file=-")
        .stdin(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut script = script
        .spawn()
        .map_err(|e| format!("cannot run pg_restore: {e}"))?;
    let mut apply = postgres("psql", secret, name)?;
    apply
        .args(["--no-psqlrc", "--quiet", "--set=ON_ERROR_STOP=1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let mut apply = apply.spawn().map_err(|e| format!("cannot run psql: {e}"))?;
    let mut feed = script.stdin.take().ok_or("no input")?;
    let lines = std::io::BufReader::new(script.stdout.take().ok_or("no output")?);
    let mut sink = apply.stdin.take().ok_or("no input")?;
    let filter = std::thread::spawn(move || skip_transaction_timeout(lines, &mut sink));
    // A tool that stopped early closes its pipe; its own message says why.
    let fed = std::io::copy(&mut { input }, &mut feed);
    drop(feed);
    let applied = filter.join().map_err(|_| "the filter stopped")?;
    let scripted = script.wait()?;
    let ran = apply.wait()?;
    if !ran.success() {
        return Err(format!("psql failed ({ran})").into());
    }
    if !scripted.success() {
        return Err(format!("pg_restore failed ({scripted})").into());
    }
    applied?;
    fed?;
    Ok(())
}

/// Copies a restore script, leaving out `SET transaction_timeout` from its opening
/// settings. The data that follows passes untouched.
fn skip_transaction_timeout(mut from: impl BufRead, to: &mut impl Write) -> std::io::Result<()> {
    let mut line = Vec::new();
    loop {
        line.clear();
        if from.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        if line.starts_with(b"SET transaction_timeout ") {
            continue;
        }
        let opening = line.iter().all(u8::is_ascii_whitespace)
            || [&b"--"[..], b"SET ", b"SELECT pg_catalog.set_config(", b"\\"]
                .iter()
                .any(|p| line.starts_with(p));
        to.write_all(&line)?;
        if !opening {
            break;
        }
    }
    std::io::copy(&mut from, to)?;
    Ok(())
}

pub fn psql(secret: &DatabaseSecret, sql: &str) -> Result<String> {
    let mut command = postgres("psql", secret, "postgres")?;
    command.args([
        "--no-psqlrc",
        "--tuples-only",
        "--no-align",
        "--command",
        sql,
    ]);
    output(command, "psql")
}

// ---------------------------------------------------------------- MySQL and MariaDB

/// The system's trusted roots, where the agent image keeps them. MySQL's tools verify
/// nothing unless told where to look.
pub const CA_FILE: &str = "/etc/ssl/certs/ca-certificates.crt";

/// The client's largest packet, so only the server's own limit can stop a big row or a
/// big replayed transaction.
const MAX_PACKET: &str = "--max-allowed-packet=1G";

/// Oracle's tools for MySQL, MariaDB's for MariaDB: their options and dumps differ.
pub fn mysql(program: &str, secret: &DatabaseSecret) -> Result<Command> {
    let maria = secret.engine == "mariadb";
    let ssl: &[&str] = match (secret.ssl_mode.as_str(), maria) {
        ("disable", false) => &["--ssl-mode=DISABLED"],
        ("allow" | "prefer", false) => &["--ssl-mode=PREFERRED"],
        ("require", false) => &["--ssl-mode=REQUIRED"],
        ("verify-ca", false) => &["--ssl-mode=VERIFY_CA"],
        ("verify-full", false) => &["--ssl-mode=VERIFY_IDENTITY"],
        ("disable", true) => &["--skip-ssl"],
        ("allow" | "prefer", true) => &["--skip-ssl-verify-server-cert"],
        ("require", true) => &["--ssl", "--skip-ssl-verify-server-cert"],
        ("verify-ca" | "verify-full", true) => &["--ssl", "--ssl-verify-server-cert"],
        _ => return Err("unknown ssl mode".into()),
    };
    // A value starting with '-' would be read as an option.
    if secret.host.starts_with('-') || secret.username.starts_with('-') {
        return Err("invalid host or user name".into());
    }
    let mut command = quiet(program);
    command
        .env("MYSQL_PWD", &secret.password)
        // Must come first: no option file of the host is read.
        .arg("--no-defaults")
        .arg(format!("--host={}", secret.host))
        .arg(format!("--port={}", secret.port))
        .arg(format!("--user={}", secret.username))
        .arg("--protocol=TCP")
        .args(ssl);
    if !maria && secret.ssl_mode.starts_with("verify-") {
        command.arg(format!("--ssl-ca={CA_FILE}"));
    }
    // A hostile server must not be able to ask a client for the agent's files.
    if matches!(program, "mysql" | "mariadb") {
        command.arg("--local-infile=0");
    }
    Ok(command)
}

fn mysql_programs(secret: &DatabaseSecret) -> (&'static str, &'static str) {
    if secret.engine == "mariadb" {
        ("mariadb", "mariadb-dump")
    } else {
        ("mysql", "mysqldump")
    }
}

/// The client that writes a dump or a replayed log into `name`.
pub fn feeder(secret: &DatabaseSecret, name: &str) -> Result<Command> {
    let (client, _) = mysql_programs(secret);
    let mut command = mysql(client, secret)?;
    // Binary mode: the client runs no commands of its own that appear in the data.
    command.args(["--binary-mode", MAX_PACKET, &format!("--database={name}")]);
    if client == "mariadb" {
        // It would print the failed statement, copying the data into the job log.
        command.arg("--skip-print-query-on-error");
    }
    Ok(command)
}

pub fn mysql_query(secret: &DatabaseSecret, sql: &str) -> Result<String> {
    let (client, _) = mysql_programs(secret);
    let mut command = mysql(client, secret)?;
    command.args([
        "--connect-timeout=10",
        "--batch",
        "--skip-column-names",
        "-e",
        sql,
    ]);
    output(command, client)
}

/// Whether the dump tool can read the stored routines of `name`. Without the right it
/// leaves them out without a word: the user cannot even see that they exist.
pub fn sees_routines(secret: &DatabaseSecret, name: &str) -> Result<bool> {
    let grants = mysql_query(secret, "SHOW GRANTS")?;
    Ok(routines_granted(&grants, secret.engine == "mariadb", name))
}

fn routines_granted(grants: &str, maria: bool, name: &str) -> bool {
    let database = format!("`{}`.*", name.replace('`', "``"));
    grants.lines().any(|line| {
        let Some((privileges, rest)) = line
            .strip_prefix("GRANT ")
            .and_then(|l| l.split_once(" ON "))
        else {
            return false;
        };
        let target = rest.split(" TO ").next().unwrap_or_default();
        let has = |wanted: &[&str]| {
            privileges
                .split(',')
                .map(str::trim)
                .any(|p| wanted.contains(&p))
        };
        match target {
            "*.*" => has(&[
                "ALL PRIVILEGES",
                "SELECT",
                "SHOW_ROUTINE",
                "SHOW CREATE ROUTINE",
            ]),
            "`mysql`.*" | "`mysql`.`proc`" => maria && has(&["ALL PRIVILEGES", "SELECT"]),
            t if t == database => maria && has(&["ALL PRIVILEGES", "SHOW CREATE ROUTINE"]),
            _ => false,
        }
    })
}

// ---------------------------------------------------------------- MongoDB

/// The password goes into a file only the agent can read, never onto the command line.
pub fn mongo(program: &str, secret: &DatabaseSecret) -> Result<(Command, Option<NamedTempFile>)> {
    let tls: &[&str] = match secret.ssl_mode.as_str() {
        "disable" | "allow" | "prefer" => &[],
        "require" => &["--ssl", "--tlsInsecure"],
        "verify-ca" | "verify-full" => &["--ssl"],
        _ => return Err("unknown ssl mode".into()),
    };
    let mut command = quiet(program);
    command
        .arg(format!("--host={}", secret.host))
        .arg(format!("--port={}", secret.port))
        .args(tls);
    if secret.username.is_empty() {
        return Ok((command, None));
    }
    let mut file = NamedTempFile::new()?;
    // A JSON string is a valid YAML string.
    writeln!(
        file,
        "password: {}",
        serde_json::to_string(&secret.password)?
    )?;
    command
        .arg(format!("--config={}", file.path().display()))
        .arg(format!("--username={}", secret.username))
        .arg("--authenticationDatabase=admin");
    Ok((command, Some(file)))
}

// ---------------------------------------------------------------- SQLite

/// The folder SQLite files are read from and written to. Without it SQLite is off, so a
/// server cannot ask for any file the agent can read.
fn sqlite_root() -> Result<PathBuf> {
    let root = std::env::var("DBM_SQLITE_ROOT")
        .ok()
        .filter(|v| !v.is_empty())
        .ok_or("SQLite is off on this agent: set DBM_SQLITE_ROOT")?;
    let root = std::fs::canonicalize(root)?;
    let state = std::env::var("DBM_STATE_FILE").unwrap_or_else(|_| "agent-state".into());
    if std::fs::canonicalize(state).is_ok_and(|state| state.starts_with(&root)) {
        return Err("DBM_SQLITE_ROOT must not contain the agent's state file".into());
    }
    Ok(root)
}

/// `<root>/<folder>/<name>`, refused if links or `..` lead outside the root.
fn sqlite_path(root: &Path, folder: &str, name: &str) -> Result<PathBuf> {
    let outside = "that folder or file is outside DBM_SQLITE_ROOT";
    let folder = std::fs::canonicalize(root.join(folder.trim_start_matches('/')))
        .map_err(|e| format!("cannot open the folder: {e}"))?;
    if !folder.starts_with(root) {
        return Err(outside.into());
    }
    let path = folder.join(name);
    match std::fs::canonicalize(&path) {
        Ok(real) if real.starts_with(root) => Ok(real),
        Ok(_) => Err(outside.into()),
        Err(_) if path.symlink_metadata().is_err() => Ok(path),
        Err(_) => Err(outside.into()),
    }
}

fn sqlite(path: &Path) -> Command {
    let mut command = quiet("sqlite3");
    // -safe: nothing in the input can run programs or touch other files. The timeout
    // waits for a program that is writing instead of failing on its lock at once.
    command
        .args(["-batch", "-bail", "-safe", "-cmd", ".timeout 60000"])
        .arg(path);
    command
}

// ---------------------------------------------------------------- Redis, Elasticsearch, OpenSearch

/// Redis has no dump tool that restores over the network, and the search engines have none
/// at all, so the agent runs itself for those. The login travels in the environment.
fn helper(
    task: &'static str,
    secret: &DatabaseSecret,
    name: &str,
    source: &str,
) -> Result<Command> {
    let mut command = quiet(
        std::env::current_exe()?
            .to_str()
            .ok_or("unreadable program path")?,
    );
    command
        .env(helper::TASK, task)
        .env(helper::SECRET, serde_json::to_string(secret)?)
        .env(helper::NAME, name)
        .env(helper::SOURCE, source);
    if let Some(address) = &secret.address {
        command.env(helper::ADDRESS, address);
    }
    // The temporary Redis server and its files go where the agent's own temporaries go.
    if let Some(folder) = std::env::var_os("TMPDIR") {
        command.env("TMPDIR", folder);
    }
    Ok(command)
}

// ---------------------------------------------------------------- what jobs ask for

/// Connects and says what answered.
pub fn test(secret: &DatabaseSecret) -> Result<String> {
    match secret.engine.as_str() {
        "postgresql" => Ok(format!(
            "PostgreSQL {}",
            psql(secret, "SHOW server_version")?
        )),
        "mysql" | "mariadb" => {
            let version = mysql_query(secret, "SELECT VERSION()")?;
            Ok(format!("{} {version}", secret.engine))
        }
        "mongodb" => {
            // Dumping a database that does not exist needs a connection and a login, nothing else.
            let (mut command, _file) = mongo("mongodump", secret)?;
            // Not --quiet here or in a backup: it would also hide why it failed.
            command.args(["--db=dbm_connection_test", "--archive=/dev/null"]);
            output(command, "mongodump")?;
            Ok("MongoDB".into())
        }
        "sqlite" => {
            let root = sqlite_root()?;
            let folder = sqlite_path(&root, &secret.host, ".")?;
            if !folder.is_dir() {
                return Err("that folder does not exist".into());
            }
            Ok(format!("SQLite folder {}", folder.display()))
        }
        "redis" => redis::test(secret),
        "elasticsearch" | "opensearch" => search::test(secret),
        _ => Err("unknown engine".into()),
    }
}

/// An incremental backup: the log files since the parent, fetched by the agent itself.
pub fn dump_increment(secret: &DatabaseSecret, files: &[String]) -> Result<Tool> {
    let mut command = helper(helper::BINLOG_DUMP, secret, "", "")?;
    command.env(helper::ARGS, serde_json::to_string(files)?);
    Ok(Tool::new(command, "log dump"))
}

/// A physical backup of a whole PostgreSQL cluster. Its manifest is left in `keep`;
/// `since` is the parent's manifest for an incremental one.
pub fn dump_wal(secret: &DatabaseSecret, slot: &str, endpos: &str) -> Result<Tool> {
    let mut command = helper(helper::WAL_DUMP, secret, "", "")?;
    command.env(helper::ARGS, serde_json::to_string(&(slot, endpos))?);
    Ok(Tool::new(command, "write-ahead log fetch"))
}

pub fn collect_wal(secret: &DatabaseSecret, data: &Path) -> Result<Tool> {
    let mut command = helper(helper::WAL_COLLECT, secret, "", "")?;
    command
        .env(helper::ARGS, serde_json::to_string(data)?)
        .stdin(Stdio::piped())
        .stdout(Stdio::null());
    Ok(Tool::new(command, "write-ahead log unpack"))
}

pub fn dump_cluster(secret: &DatabaseSecret, keep: &Path, since: Option<&Path>) -> Result<Tool> {
    let mut command = helper(helper::BASE_DUMP, secret, "", "")?;
    command.env(helper::ARGS, serde_json::to_string(&(keep, since))?);
    Ok(Tool::new(command, "base backup"))
}

/// MongoDB's incremental backup: the oplog between two positions.
pub fn dump_oplog(secret: &DatabaseSecret, since: &str, to: &str) -> Result<Tool> {
    oplog::dump(secret, Timestamp::parse(since)?, Timestamp::parse(to)?)
}

/// Replays one incremental backup; it reads the file from standard input.
pub fn restore_increment(
    secret: &DatabaseSecret,
    name: &str,
    source: &str,
    from: &str,
    to: &str,
    until: &str,
) -> Result<Tool> {
    let name = checked(secret, name)?;
    let task = if secret.engine == "mongodb" {
        helper::OPLOG_APPLY
    } else {
        helper::BINLOG_APPLY
    };
    let mut command = helper(task, secret, name, source)?;
    command.env(helper::ARGS, serde_json::to_string(&[from, to, until])?);
    command.stdin(Stdio::piped()).stdout(Stdio::null());
    Ok(Tool::new(command, "log replay"))
}

/// Removes a database a failed restore created, so the same name can be used again.
/// False when the engine never leaves one behind.
pub fn drop_database(secret: &DatabaseSecret, name: &str) -> Result<bool> {
    let name = checked(secret, name)?;
    // The name is restricted to [A-Za-z0-9_-], so quoting it cannot be escaped.
    match secret.engine.as_str() {
        "postgresql" => psql(
            secret,
            &format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"),
        )?,
        "mysql" | "mariadb" => mysql_query(secret, &format!("DROP DATABASE IF EXISTS `{name}`"))?,
        _ => return Ok(false),
    };
    Ok(true)
}

/// A chain is replayed onto what its full backup creates, so nothing else may be there.
pub fn require_empty(secret: &DatabaseSecret, name: &str) -> Result<()> {
    let name = checked(secret, name)?;
    // The name is restricted to [A-Za-z0-9_-], so quoting it cannot be escaped.
    let tables = mysql_query(
        secret,
        &format!("SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = '{name}'"),
    )?;
    if tables != "0" {
        return Err(
            "the target database is not empty: a chain restores into a new or empty one".into(),
        );
    }
    Ok(())
}

/// A command that writes the dump of `name` to standard output. `track` records the log
/// position in it, for increments to start from.
pub fn dump(secret: &DatabaseSecret, name: &str, track: bool) -> Result<Tool> {
    let name = checked(secret, name)?;
    Ok(match secret.engine.as_str() {
        "postgresql" => {
            let mut command = postgres("pg_dump", secret, name)?;
            // Uncompressed: compression is done by the agent's own stage.
            command.args(["--format=custom", "--compress=0"]);
            Tool::new(command, "pg_dump")
        }
        "mysql" | "mariadb" => {
            let (_, program) = mysql_programs(secret);
            let mut command = mysql(program, secret)?;
            command.args([
                "--single-transaction",
                "--routines",
                "--triggers",
                "--events",
                "--hex-blob",
                "--no-tablespaces",
            ]);
            if secret.engine == "mysql" {
                command.arg("--set-gtid-purged=OFF");
            }
            if track {
                // Written as a comment: restoring the dump does not act on it.
                command.arg(if secret.engine == "mysql" {
                    "--source-data=2"
                } else {
                    "--master-data=2"
                });
            }
            // Without --databases the dump can be restored under another name.
            command.arg(name);
            Tool::new(command, program)
        }
        "mongodb" => {
            let (mut command, file) = mongo("mongodump", secret)?;
            command.arg("--archive");
            if name != WHOLE {
                command.arg(format!("--db={name}"));
            }
            Tool::holding(command, "mongodump", file)
        }
        "sqlite" => {
            let path = sqlite_path(&sqlite_root()?, &secret.host, name)?;
            // sqlite3 would create an empty database for a name that is not there.
            if !path.is_file() {
                return Err(format!("{name} does not exist").into());
            }
            let mut command = sqlite(&path);
            command.arg(".dump");
            Tool::new(command, "sqlite3")
        }
        "redis" => Tool::new(
            helper(helper::REDIS_DUMP, secret, name, name)?,
            "redis dump",
        ),
        "elasticsearch" | "opensearch" => Tool::new(
            helper(helper::SEARCH_DUMP, secret, name, name)?,
            "index dump",
        ),
        _ => return Err("unknown engine".into()),
    })
}

/// Creates the target if needed and returns the command that reads the dump from
/// standard input. `source` is the name the backup was taken from. The flag says
/// whether a database was created.
pub fn restore(secret: &DatabaseSecret, name: &str, source: &str) -> Result<(Tool, bool)> {
    let name = checked(secret, name)?;
    let (mut tool, created) = match secret.engine.as_str() {
        "postgresql" => {
            // The name is restricted to [A-Za-z0-9_-], so quoting it cannot be escaped.
            let found = psql(
                secret,
                &format!("SELECT 1 FROM pg_database WHERE datname = '{name}'"),
            )?;
            if found != "1" {
                psql(secret, &format!("CREATE DATABASE \"{name}\""))?;
            }
            let version: u32 = psql(secret, "SHOW server_version_num")?
                .parse()
                .map_err(|_| "unexpected server version")?;
            let command = if version < 170_000 {
                // pg_restore 17+ sets transaction_timeout, which an older server rejects.
                helper(helper::PG_RESTORE_OLD, secret, name, source)?
            } else {
                let mut command = postgres("pg_restore", secret, name)?;
                command
                    .args(PG_RESTORE_ARGS)
                    .args(["--exit-on-error", &format!("--dbname={name}")]);
                command
            };
            (Tool::new(command, "pg_restore"), found != "1")
        }
        "mysql" | "mariadb" => {
            let found = mysql_query(
                secret,
                &format!("SELECT 1 FROM information_schema.schemata WHERE schema_name = '{name}'"),
            )?;
            if found != "1" {
                mysql_query(secret, &format!("CREATE DATABASE `{name}`"))?;
            }
            let (client, _) = mysql_programs(secret);
            (Tool::new(feeder(secret, name)?, client), found != "1")
        }
        "mongodb" => {
            if !valid_target("mongodb", source) {
                return Err("the source database name is missing".into());
            }
            if (source == WHOLE) != (name == WHOLE) {
                return Err(
                    format!("a backup of the whole instance is restored to {WHOLE}").into(),
                );
            }
            let (mut command, file) = mongo("mongorestore", secret)?;
            // Not --quiet: it would also hide why a restore failed.
            command.args(["--archive", "--drop", "--stopOnError"]);
            // Its memory grows with the batch: 1000 documents of 16 KiB took 330 MiB, 100
            // took 140 MiB and restored just as fast.
            command.arg("--batchSize=100");
            if source == WHOLE {
                // Accounts and the server's own records are the target's: replacing them
                // would end the session that is restoring.
                command
                    .arg("--nsExclude=admin.*")
                    .arg("--nsExclude=config.*");
            } else {
                command
                    .arg(format!("--nsInclude={source}.*"))
                    .arg(format!("--nsFrom={source}.*"))
                    .arg(format!("--nsTo={name}.*"));
            }
            (Tool::holding(command, "mongorestore", file), false)
        }
        "sqlite" => {
            let target = sqlite_path(&sqlite_root()?, &secret.host, name)?;
            let folder = target.parent().ok_or("no folder")?;
            let created = !target.exists();
            let mut builder = tempfile::Builder::new();
            builder.prefix(".dbm-restore-");
            if created {
                // As sqlite3 makes a new file; the umask still applies.
                use std::os::unix::fs::PermissionsExt;
                builder.permissions(std::fs::Permissions::from_mode(0o644));
            }
            let new = builder
                .tempfile_in(folder)
                .map_err(|e| format!("cannot write in the folder: {e}"))?
                .into_temp_path();
            let mut command = sqlite(&new);
            // Copying into a file that uses write-ahead logging needs the same page size.
            if let Some(size) = page_size(&target) {
                command.args(["-cmd", &format!("PRAGMA page_size={size}")]);
            }
            let tool = Tool {
                replace: Some((new, target)),
                ..Tool::new(command, "sqlite3")
            };
            (tool, created)
        }
        "redis" => {
            let command = helper(helper::REDIS_RESTORE, secret, name, source)?;
            (Tool::new(command, "redis restore"), false)
        }
        "elasticsearch" | "opensearch" => {
            if !valid_target(&secret.engine, source) {
                return Err("the source index name is missing".into());
            }
            // One index may be restored under another name; a set of them keeps its names.
            if (name == SEARCH_ALL) != (source == SEARCH_ALL) {
                return Err(format!(
                    "restore a backup of all indices to {SEARCH_ALL}, one index to an index name"
                )
                .into());
            }
            let command = helper(helper::SEARCH_RESTORE, secret, name, source)?;
            (Tool::new(command, "index restore"), false)
        }
        _ => return Err("unknown engine".into()),
    };
    tool.command.stdin(Stdio::piped()).stdout(Stdio::null());
    Ok((tool, created))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret(engine: &str) -> DatabaseSecret {
        DatabaseSecret {
            engine: engine.into(),
            host: "db".into(),
            port: 1,
            username: "u".into(),
            password: "hunter2-secret".into(),
            ssl_mode: "disable".into(),
            tunnel: None,
            address: None,
        }
    }

    #[test]
    fn hidden_routines_are_told_apart_from_readable_ones() {
        // Real `SHOW GRANTS` output of a minimal backup user.
        let minimal = "GRANT REPLICATION SLAVE, REPLICATION CLIENT ON *.* TO `bk`@`%`\n\
                       GRANT FLUSH_TABLES ON *.* TO `bk`@`%`\n\
                       GRANT SELECT, LOCK TABLES, SHOW VIEW, EVENT, TRIGGER ON `shop`.* TO `bk`@`%`";
        assert!(!routines_granted(minimal, false, "shop"));
        assert!(!routines_granted(minimal, true, "shop"));
        let mysql = format!("{minimal}\nGRANT FLUSH_TABLES,SHOW_ROUTINE ON *.* TO `bk`@`%`");
        assert!(routines_granted(&mysql, false, "shop"));
        assert!(routines_granted(
            "GRANT SELECT, REPLICATION SLAVE ON *.* TO `bk`@`%`",
            false,
            "shop"
        ));
        let proc = format!("{minimal}\nGRANT SELECT ON `mysql`.`proc` TO `bk`@`%`");
        assert!(routines_granted(&proc, true, "shop"));
        let show = format!("{minimal}\nGRANT SHOW CREATE ROUTINE ON `shop`.* TO `bk`@`%`");
        assert!(routines_granted(&show, true, "shop"));
        assert!(!routines_granted(&show, true, "other"));
        // A role's own rights are not listed: the warning may then be wrong, never missing.
        assert!(!routines_granted(
            "GRANT `backup`@`%` TO `bk`@`%`",
            false,
            "shop"
        ));
    }

    #[test]
    fn an_older_server_is_spared_only_the_opening_timeout() {
        let script = "\\restrict abc\n--\n-- PostgreSQL database dump\n--\n\nSET statement_timeout = 0;\nSET transaction_timeout = 0;\nSELECT pg_catalog.set_config('search_path', '', false);\n\nCREATE TABLE public.t (v text);\nCOPY public.t (v) FROM stdin;\nSET transaction_timeout = 0;\n\\.\n";
        let mut out = Vec::new();
        skip_transaction_timeout(script.as_bytes(), &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out.matches("SET transaction_timeout").count(), 1);
        assert!(out.contains("FROM stdin;\nSET transaction_timeout = 0;\n\\."));
        assert_eq!(
            out.len(),
            script.len() - "SET transaction_timeout = 0;\n".len()
        );
    }

    #[test]
    fn only_sql_servers_have_a_database_to_remove() {
        assert!(!drop_database(&secret("mongodb"), "shop").unwrap());
        assert!(drop_database(&secret("mysql"), "shop`; DROP DATABASE x").is_err());
    }

    #[test]
    fn a_failed_statement_is_not_echoed_into_the_log() {
        let args = |engine: &str| -> Vec<String> {
            let command = feeder(&secret(engine), "shop").unwrap();
            command
                .get_args()
                .map(|a| a.to_string_lossy().into())
                .collect()
        };
        let maria = args("mariadb");
        assert!(maria.contains(&"--skip-print-query-on-error".to_owned()));
        assert!(maria.contains(&MAX_PACKET.to_owned()));
        // Oracle's client has no such option and does not echo.
        assert!(!args("mysql").contains(&"--skip-print-query-on-error".to_owned()));
    }

    #[test]
    fn verify_full_is_told_where_the_trusted_roots_are() {
        let mut pg = secret("postgresql");
        pg.ssl_mode = "verify-full".into();
        let command = postgres("psql", &pg, "shop").unwrap();
        assert!(
            command
                .get_envs()
                .any(|(k, v)| k == "PGSSLROOTCERT" && v.is_some_and(|v| v == "system"))
        );
        for (engine, wanted) in [("mysql", true), ("mariadb", false)] {
            let mut server = secret(engine);
            server.ssl_mode = "verify-full".into();
            let command = mysql("mysqldump", &server).unwrap();
            let told = command
                .get_args()
                .any(|a| a.to_string_lossy().starts_with("--ssl-ca="));
            assert_eq!(told, wanted, "{engine}");
        }
    }

    #[test]
    fn passwords_never_reach_the_command_line() {
        for (engine, name) in [
            ("postgresql", "shop"),
            ("mysql", "shop"),
            ("mariadb", "shop"),
            ("mongodb", "shop"),
            ("redis", "all"),
            ("elasticsearch", "shop"),
            ("opensearch", "_all"),
        ] {
            let tool = dump(&secret(engine), name, false).unwrap();
            let args: Vec<_> = tool.command.get_args().collect();
            assert!(
                !args.iter().any(|a| a.to_string_lossy().contains("hunter2")),
                "{engine}: {args:?}"
            );
        }
        let mut sneaky = secret("mysql");
        sneaky.host = "--plugin-dir=/tmp".into();
        assert!(dump(&sneaky, "shop", false).is_err());
    }

    #[test]
    fn sqlite_stays_inside_its_folder() {
        let top = tempfile::tempdir().unwrap();
        let root = top.path().join("root");
        std::fs::create_dir_all(root.join("app")).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        std::fs::write(top.path().join("key"), "secret").unwrap();
        std::os::unix::fs::symlink(top.path().join("key"), root.join("app/link")).unwrap();
        std::os::unix::fs::symlink(top.path().join("gone"), root.join("app/dangling")).unwrap();

        assert!(sqlite_path(&root, "app", "new.db").is_ok());
        assert!(sqlite_path(&root, "/app", "new.db").is_ok());
        for (folder, name) in [
            ("..", "key"),
            ("app/../..", "key"),
            ("app", "link"),
            ("app", "dangling"),
        ] {
            assert!(sqlite_path(&root, folder, name).is_err(), "{folder}/{name}");
        }
    }

    #[test]
    fn a_sqlite_restore_writes_into_the_old_file() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let folder = tempfile::tempdir().unwrap();
        let target = folder.path().join("app.db");
        let run = |path: &Path, sql: &str| {
            let mut command = sqlite(path);
            command.arg(sql);
            output(command, "sqlite3")
        };
        run(&target, "PRAGMA page_size=8192; CREATE TABLE t(n)").unwrap();
        run(&target, "PRAGMA journal_mode=WAL").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        let inode = std::fs::metadata(&target).unwrap().ino();
        assert_eq!(page_size(&target), Some(8192));

        let new = tempfile::Builder::new()
            .tempfile_in(folder.path())
            .unwrap()
            .into_temp_path();
        let mut command = sqlite(&new);
        command.args([
            "-cmd",
            "PRAGMA page_size=8192",
            "CREATE TABLE t(n); INSERT INTO t VALUES (7)",
        ]);
        output(command, "sqlite3").unwrap();
        let temporary = new.to_path_buf();

        Tool::commit(Some((new, target.clone()))).unwrap();
        let after = std::fs::metadata(&target).unwrap();
        assert_eq!(after.ino(), inode, "the same file, so its owner stays");
        assert_eq!(after.permissions().mode() & 0o777, 0o640);
        assert!(write_ahead(&target));
        assert_eq!(run(&target, "SELECT n FROM t").unwrap(), "7");
        assert!(!temporary.exists());
    }

    #[test]
    fn a_file_that_is_not_sqlite_is_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let folder = tempfile::tempdir().unwrap();
        let target = folder.path().join("app.db");
        std::fs::write(&target, b"not a database").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(page_size(&target), None);
        let new = tempfile::Builder::new()
            .tempfile_in(folder.path())
            .unwrap()
            .into_temp_path();
        let mut command = sqlite(&new);
        command.arg("CREATE TABLE t(n); INSERT INTO t VALUES (7)");
        output(command, "sqlite3").unwrap();

        Tool::commit(Some((new, target.clone()))).unwrap();
        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        let mut command = sqlite(&target);
        command.arg("SELECT n FROM t");
        assert_eq!(output(command, "sqlite3").unwrap(), "7");
    }
}
