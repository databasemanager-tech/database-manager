//! Carries out one job.

use std::{path::PathBuf, time::Duration};

use dbm_shared::{
    e2ee::{self, SecretContext},
    jobs::{DatabaseSecret, Job, Sealed, SshSecret, StorageSecret, Task, WHOLE, is_backup_key},
};
use serde::de::DeserializeOwned;
use tokio::{io::AsyncReadExt, runtime::Handle, task};

use crate::{
    Result, basebackup,
    binlog::{self, Position},
    engines, lock, manifest,
    oplog::{self, Timestamp},
    pipeline,
    progress::Progress,
    ssh::Tunnel,
    state::State,
    storage, wal,
};

/// Opens a secret sealed to this agent. A server cannot read it, and cannot move it
/// to another record without the check failing.
fn open(state: &State, sealed: &Sealed, kind: &str) -> Result<Vec<u8>> {
    let context = SecretContext {
        agent_id: &state.agent_id,
        secret_id: &sealed.id,
        kind,
        version: sealed.version,
    };
    let private = e2ee::decode(&state.private_key)?;
    e2ee::open_secret(&private, &context, &e2ee::decode(&sealed.data)?)
        .map_err(|_| format!("cannot open the {kind} secret: enter it again for this agent").into())
}

fn open_json<T: DeserializeOwned>(state: &State, sealed: &Sealed, kind: &str) -> Result<T> {
    Ok(serde_json::from_slice(&open(state, sealed, kind)?)?)
}

/// The database to talk to, going through its SSH tunnel when it has one. The tunnel
/// stays open as long as it is held.
async fn database(
    state: &State,
    sealed: &Sealed,
    ssh: Option<&Sealed>,
    progress: &Progress,
) -> Result<(DatabaseSecret, Option<Tunnel>)> {
    let mut secret: DatabaseSecret = open_json(state, sealed, "database")?;
    let login: Option<(&Sealed, SshSecret)> = match ssh {
        Some(sealed) => Some((sealed, open_json(state, sealed, "ssh")?)),
        None => None,
    };
    check_binding(&secret, login.as_ref().map(|(s, l)| (s.id.as_str(), l)))?;
    let Some((sealed, login)) = login else {
        return Ok((secret, None));
    };
    if secret.engine == "sqlite" {
        return Err("SQLite files cannot be reached through SSH".into());
    }
    let named = names_host(&secret.engine);
    if !named && checks_name(&secret) {
        return Err(format!(
            "through an SSH tunnel the {} tools cannot check the host name in the \
             certificate: choose the SSL mode require",
            secret.engine
        )
        .into());
    }
    let tunnel = Tunnel::open(&sealed.id, &login, &secret.host, secret.port).await?;
    progress.log("info", format!("SSH tunnel through {} is open", login.host));
    // Tools talk to the near end; the far end resolves the database host.
    if named {
        secret.address = Some("127.0.0.1".into());
    } else {
        secret.host = "127.0.0.1".into();
    }
    secret.port = tunnel.port;
    Ok((secret, Some(tunnel)))
}

/// Engines whose tools can connect to one address and check the certificate against
/// another name, so a tunnel keeps the database's own name for the check.
fn names_host(engine: &str) -> bool {
    matches!(engine, "postgresql" | "elasticsearch" | "opensearch")
}

/// Whether the SSL mode checks the certificate's host name. MySQL's verify-ca does not;
/// the tools of the engines without `names_host` check it in verify-ca too.
fn checks_name(secret: &DatabaseSecret) -> bool {
    match secret.ssl_mode.as_str() {
        "verify-full" => true,
        "verify-ca" => secret.engine != "mysql",
        _ => false,
    }
}

/// The tunnel the server hands over must be the one saved with the database's password.
fn check_binding(secret: &DatabaseSecret, given: Option<(&str, &SshSecret)>) -> Result<()> {
    let matches = match (&secret.tunnel, given) {
        (None, None) => true,
        (Some(bound), Some((id, login))) => {
            bound.id == id
                && bound.host == login.host
                && bound.port == login.port
                && bound.username == login.username
        }
        _ => false,
    };
    if matches {
        Ok(())
    } else {
        Err(
            "the SSH tunnel is not the one saved with this database: enter its connection again"
                .into(),
        )
    }
}

/// Refuses a name the agent would not have given a backup.
fn backup_key(key: &str) -> Result<()> {
    if is_backup_key(key) {
        Ok(())
    } else {
        Err("that is not the name of a backup file".into())
    }
}

async fn store(state: &State, sealed: &Sealed) -> Result<(storage::Store, StorageSecret)> {
    let secret: StorageSecret = open_json(state, sealed, "destination")?;
    Ok((storage::open(&secret, &sealed.id).await?, secret))
}

/// Blocking work off the async thread, so reports keep flowing.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> std::result::Result<T, String> + Send + 'static,
) -> Result<T> {
    Ok(task::spawn_blocking(work).await??)
}

fn text(error: Box<dyn std::error::Error>) -> String {
    error.to_string()
}

/// An error carried across threads without losing that the chain is broken.
enum Kept {
    Broken(binlog::ChainBroken),
    Other(String),
}

impl From<Box<dyn std::error::Error>> for Kept {
    fn from(error: Box<dyn std::error::Error>) -> Self {
        match error.downcast::<binlog::ChainBroken>() {
            Ok(broken) => Kept::Broken(*broken),
            Err(other) => Kept::Other(other.to_string()),
        }
    }
}

impl Kept {
    fn into_error(self) -> Box<dyn std::error::Error> {
        match self {
            Kept::Broken(broken) => broken.into(),
            Kept::Other(other) => other.into(),
        }
    }
}

/// Unpacks a cluster's chain beside the target, so the result moves into place at once.
fn restore_cluster(
    secret: &DatabaseSecret,
    name: &str,
    parts: Vec<(String, String, tempfile::NamedTempFile)>,
    log: bool,
    until: Option<String>,
    progress: &Progress,
) -> Result<()> {
    let root = basebackup::root()?;
    let target = basebackup::target(&root, name)?;
    let work = tempfile::Builder::new()
        .prefix(".dbm-restore-")
        .tempdir_in(&root)
        .map_err(|e| format!("cannot write in DBM_PGDATA_ROOT: {e}"))?;
    let mut folders: Vec<PathBuf> = Vec::with_capacity(parts.len());
    for (at, (compression, identity, file)) in parts.into_iter().enumerate() {
        progress.log("info", format!("unpacking backup {} of the chain", at + 1));
        let tool = match folders.first() {
            Some(full) if log => engines::collect_wal(secret, full)?,
            _ => {
                let folder = work.path().join(format!("part{at}"));
                let tool = basebackup::unpack(&folder)?;
                folders.push(folder);
                tool
            }
        };
        pipeline::restore(tool, &compression, &identity, file.reopen()?, progress)?;
    }
    if log {
        wal::recover(&folders[0], until.as_deref())?;
        progress.log(
            "info",
            "PostgreSQL replays the log when this folder is first started",
        );
    }
    progress.log("info", "building the data directory");
    basebackup::combine(&folders, work.path(), &target)?;
    progress.log("ok", format!("data directory ready in {name}"));
    Ok(())
}

/// What a successful job hands back to the server.
#[derive(Default)]
pub struct Output {
    pub sha256: Option<String>,
    pub manifest: Option<String>,
    pub result: Option<String>,
    pub position_from: Option<String>,
    pub position_to: Option<String>,
    pub locked_until: Option<String>,
    pub covered_until: Option<String>,
}

/// What an incremental backup takes instead of a dump.
enum Take {
    /// MySQL and MariaDB binary log files.
    Logs(Vec<String>),
    /// MongoDB oplog entries between two positions.
    Oplog { since: String, to: String },
    /// PostgreSQL blocks changed since the backup with this manifest.
    Blocks(PathBuf),
    /// PostgreSQL write-ahead log up to this position.
    Wal { slot: String, endpos: String },
}

/// Where a backup sits in the database's log.
#[derive(Default)]
struct Chain {
    /// Set for an incremental backup; a full one dumps the database.
    take: Option<Take>,
    from: Option<String>,
    to: Option<String>,
    /// The server a full MySQL backup is dumped from; its position is read from the dump.
    server: Option<String>,
    /// For a write-ahead log increment: restorable up to this moment.
    covered: Option<String>,
}

/// Looked up before the dump starts.
fn chain(
    secret: &DatabaseSecret,
    name: &str,
    object_key: &str,
    track: bool,
    since: Option<&str>,
    wal: Option<&str>,
) -> Result<Chain> {
    if !track && since.is_none() {
        return Ok(Chain::default());
    }
    if !dbm_shared::jobs::can_follow(&secret.engine, name) {
        return Err("this backup cannot be followed by incremental ones".into());
    }
    // A PostgreSQL position is the object whose manifest the next increment needs.
    if secret.engine == "postgresql" {
        if let Some(slot) = wal {
            let Some(since) = since else {
                return Ok(Chain {
                    to: Some(wal::start(secret, slot)?),
                    ..Chain::default()
                });
            };
            let span = wal::span(secret, slot, since)?;
            return Ok(Chain {
                take: Some(Take::Wal {
                    slot: slot.into(),
                    endpos: span.endpos,
                }),
                from: Some(since.into()),
                to: Some(span.to),
                covered: Some(span.covered),
                server: None,
            });
        }
        let take = match since {
            Some(parent) => {
                let manifest = basebackup::manifest_path(parent)?;
                if !manifest.is_file() {
                    return Err(binlog::ChainBroken(
                        "this agent no longer has the manifest of the last backup".into(),
                    )
                    .into());
                }
                Some(Take::Blocks(manifest))
            }
            None => None,
        };
        return Ok(Chain {
            take,
            from: since.map(Into::into),
            to: Some(object_key.into()),
            server: None,
            covered: None,
        });
    }
    let mongo = secret.engine == "mongodb";
    if let Some(since) = since {
        let (take, to) = if mongo {
            let to = oplog::span(secret, Timestamp::parse(since)?)?.to_string();
            let take = Take::Oplog {
                since: since.into(),
                to: to.clone(),
            };
            (take, to)
        } else {
            let span = binlog::span(secret, &Position::parse(since)?)?;
            (Take::Logs(span.files), span.to.to_string())
        };
        return Ok(Chain {
            take: Some(take),
            from: Some(since.into()),
            to: Some(to),
            server: None,
            covered: None,
        });
    }
    if mongo {
        // Replaying an entry twice changes nothing, so starting before the dump is safe.
        return Ok(Chain {
            to: Some(oplog::current(secret)?.to_string()),
            ..Chain::default()
        });
    }
    binlog::check(secret)?;
    Ok(Chain {
        server: Some(binlog::server(secret)?),
        ..Chain::default()
    })
}

/// Checks the signature before anything is downloaded or touched.
fn trusted(
    state: &State,
    progress: &Progress,
    object_key: &str,
    sha256: &str,
    compression: &str,
    positions: manifest::Positions<'_>,
    manifest: Option<&str>,
) -> Result<()> {
    match manifest {
        Some(tag) => {
            manifest::verify(state, object_key, sha256, compression, positions, tag)?;
            progress.log("ok", "backup signature verified");
        }
        None if unsigned_allowed() && positions.is_none() => {
            progress.log("warn", "restoring a backup without a signature");
        }
        None => {
            return Err("this backup has no signature: set DBM_ALLOW_UNSIGNED_RESTORE=true on the agent to restore it".into());
        }
    }
    Ok(())
}

/// Locks a file just stored, when its destination asks for that.
async fn protect(
    store: &storage::Store,
    secret: &StorageSecret,
    object_key: &str,
    lock: Option<&lock::Lock>,
    progress: &Progress,
) -> Result<Option<String>> {
    let Some(lock) = lock else { return Ok(None) };
    match lock::protect(secret, object_key, lock).await {
        Ok(until) => {
            progress.log("ok", format!("locked until {until}"));
            Ok(Some(until))
        }
        Err(error) => {
            // Unlocked, it would pass for protected: take it back.
            let _ = store.delete(object_key).await;
            Err(error)
        }
    }
}

/// Uploads a file from disk in pieces, so it is never held in memory.
async fn send(sink: &mut storage::Sink, path: &std::path::Path, progress: &Progress) -> Result<()> {
    let mut file = tokio::fs::File::open(path).await?;
    loop {
        progress.check()?;
        let mut part = vec![0; 1 << 20];
        let read = file.read(&mut part).await?;
        if read == 0 {
            return Ok(());
        }
        part.truncate(read);
        sink.write(part).await?;
    }
}

/// Downloads a stored file whole and checks it, so a database never sees part of a bad one.
async fn fetch(
    store: &storage::Store,
    object_key: &str,
    sha256: &str,
    progress: &Progress,
) -> Result<tempfile::NamedTempFile> {
    progress.log("info", format!("downloading {object_key}"));
    let temporary = tempfile::NamedTempFile::new()?;
    let mut file = tokio::fs::File::from_std(temporary.reopen()?);
    let got = store
        .download(object_key, &mut file, progress)
        .await
        .map_err(no_room)?;
    if got != sha256 {
        return Err("checksum mismatch: the stored file is not the one that was backed up".into());
    }
    progress.log("ok", "checksum verified");
    Ok(temporary)
}

/// A full disk says where the file goes and what to do about it.
fn no_room(error: Box<dyn std::error::Error>) -> Box<dyn std::error::Error> {
    match error.downcast_ref::<std::io::Error>() {
        Some(e) if e.kind() == std::io::ErrorKind::StorageFull => format!(
            "the backup file does not fit in {}: a restore keeps the whole file there first; \
             free space or set TMPDIR to a larger disk",
            std::env::temp_dir().display()
        )
        .into(),
        _ => error,
    }
}

/// Old snapshots carry no signature; restoring one has to be allowed on the agent itself.
fn unsigned_allowed() -> bool {
    std::env::var("DBM_ALLOW_UNSIGNED_RESTORE").is_ok_and(|v| v == "true" || v == "1")
}

fn routines_hidden(engine: &str) -> &'static str {
    if engine == "mariadb" {
        "the user may not see stored procedures and functions, so the dump would leave them \
         out: grant SHOW CREATE ROUTINE on the database (MariaDB 11.3+) or SELECT on mysql.proc"
    } else {
        "the user may not see stored procedures and functions, so the dump would leave them \
         out: grant SHOW_ROUTINE (or a global SELECT)"
    }
}

pub async fn run(state: &State, job: Job, progress: Progress) -> Result<Output> {
    match job.task {
        Task::TestSsh { ssh } => {
            let login: SshSecret = open_json(state, &ssh, "ssh")?;
            // Forwarding to the SSH port itself proves the login and that forwarding is allowed.
            let _tunnel = Tunnel::open(&ssh.id, &login, "127.0.0.1", login.port).await?;
            progress.log(
                "ok",
                format!("signed in to {} and opened a tunnel", login.host),
            );
            Ok(Output::default())
        }
        Task::TestDatabase {
            database: sealed,
            ssh,
        } => {
            let (secret, _tunnel) = database(state, &sealed, ssh.as_ref(), &progress).await?;
            let version = blocking(move || engines::test(&secret).map_err(text)).await?;
            progress.log("ok", format!("connected: {version}"));
            Ok(Output::default())
        }
        Task::TestDestination { destination } => {
            let (opened, secret) = store(state, &destination).await?;
            opened.test().await?;
            // The test file is not locked (it could not be removed); the bucket is checked instead.
            if lock::wanted(&secret)?.is_some() {
                lock::bucket_ready(&secret).await?;
            }
            progress.log("ok", "wrote, read and deleted a test file");
            Ok(Output::default())
        }
        Task::Backup {
            database: sealed,
            destination,
            name,
            compression,
            level,
            recipients,
            object_key,
            ssh,
            track,
            since,
            wal,
        } => {
            backup_key(&object_key)?;
            let (database, _tunnel) = database(state, &sealed, ssh.as_ref(), &progress).await?;
            let (store, storage_secret) = store(state, &destination).await?;
            // A destination that asks for Object Lock never receives an unlocked backup.
            let lock = lock::wanted(&storage_secret)?;
            if lock.is_some() {
                lock::bucket_ready(&storage_secret).await?;
            }
            let database = std::sync::Arc::new(database);
            let looked = database.clone();
            let (named, key) = (name.clone(), object_key.clone());
            let mut chain = task::spawn_blocking(move || {
                let (since, wal) = (since.as_deref(), wal.as_deref());
                chain(&looked, &named, &key, track, since, wal).map_err(Kept::from)
            })
            .await?
            .map_err(Kept::into_error)?;
            match &chain.take {
                Some(_) => progress.log(
                    "info",
                    format!(
                        "taking what changed in {name} since the last backup, compression {compression}"
                    ),
                ),
                None => progress.log("info", format!("dumping {name}, compression {compression}")),
            }
            if chain.take.is_none() && matches!(database.engine.as_str(), "mysql" | "mariadb") {
                let (looked, named) = (database.clone(), name.clone());
                let seen =
                    task::spawn_blocking(move || engines::sees_routines(&looked, &named).ok());
                // An unknown answer stays quiet: the check only warns.
                if let Ok(Some(false)) = seen.await {
                    progress.log("warn", routines_hidden(&database.engine));
                }
            }
            let method = compression.clone();
            let take = chain.take.take();
            // A whole PostgreSQL cluster: its manifest is kept only once the upload is.
            let cluster = database.engine == "postgresql" && name == WHOLE;
            let incremental = matches!(take, Some(Take::Blocks(_)));
            let manifest = (cluster && !matches!(take, Some(Take::Wal { .. })))
                .then(|| basebackup::manifest_path(&object_key))
                .transpose()?;
            let unfinished = manifest.as_ref().map(|path| path.with_extension("part"));
            let writes = unfinished.clone();

            let mut sink = store.sink(&object_key).await?;
            let handle = Handle::current();
            let shared = progress.clone();
            // The pipeline blocks, so it gets its own thread and the reports keep flowing.
            let (sink, result) = task::spawn_blocking(move || {
                let tool = match &take {
                    Some(Take::Logs(files)) => engines::dump_increment(&database, files),
                    Some(Take::Oplog { since, to }) => engines::dump_oplog(&database, since, to),
                    Some(Take::Blocks(parent)) => match &writes {
                        Some(keep) => engines::dump_cluster(&database, keep, Some(parent)),
                        None => Err("increments continue a whole cluster only".into()),
                    },
                    Some(Take::Wal { slot, endpos }) => engines::dump_wal(&database, slot, endpos),
                    None => match &writes {
                        Some(keep) => engines::dump_cluster(&database, keep, None),
                        None => engines::dump(&database, &name, track),
                    },
                };
                let result = tool
                    .and_then(|dump| {
                        pipeline::backup(
                            dump,
                            &compression,
                            level,
                            &recipients,
                            &mut sink,
                            handle,
                            &shared,
                        )
                    })
                    .map_err(text);
                (sink, result)
            })
            .await?;
            let finished = result.and_then(|(sha256, head)| {
                // The dump itself says where in the log it was taken.
                if let Some(server) = chain.server.take() {
                    let (file, offset) = binlog::dump_position(&head)
                        .ok_or("the dump does not say where in the log it was taken")?;
                    chain.to = Some(
                        Position {
                            server,
                            file,
                            offset,
                        }
                        .to_string(),
                    );
                }
                Ok(sha256)
            });
            match finished {
                Ok(sha256) => {
                    sink.commit().await?;
                    let locked_until = protect(
                        &store,
                        &storage_secret,
                        &object_key,
                        lock.as_ref(),
                        &progress,
                    )
                    .await?;
                    if let (Some(from), Some(to)) = (&unfinished, &manifest) {
                        std::fs::rename(from, to)?;
                    }
                    progress.log("ok", format!("stored {object_key}"));
                    let positions = chain
                        .to
                        .as_deref()
                        .map(|to| (chain.from.as_deref().unwrap_or_default(), to));
                    Ok(Output {
                        manifest: Some(manifest::sign(
                            state,
                            &object_key,
                            &sha256,
                            &method,
                            positions,
                        )?),
                        sha256: Some(sha256),
                        result: None,
                        position_from: chain.from,
                        position_to: chain.to,
                        locked_until,
                        covered_until: chain.covered,
                    })
                }
                Err(error) => {
                    if !matches!(
                        tokio::time::timeout(Duration::from_secs(30), sink.abort()).await,
                        Ok(Ok(()))
                    ) {
                        progress.log("warn", "could not remove the unfinished upload");
                    }
                    if let Some(part) = &unfinished {
                        let _ = std::fs::remove_file(part);
                    }
                    // The server can no longer build on the parent: say so, to start over.
                    if incremental && basebackup::cannot_continue(&error) {
                        return Err(binlog::ChainBroken(error).into());
                    }
                    Err(error.into())
                }
            }
        }
        Task::Restore {
            database: sealed,
            destination,
            identity,
            object_key,
            sha256,
            manifest,
            compression,
            name,
            source,
            ssh,
            position,
            increments,
            until,
            scratch,
        } => {
            backup_key(&object_key)?;
            for link in &increments {
                backup_key(&link.object_key)?;
            }
            // Every signature first, and that each increment continues the one before.
            trusted(
                state,
                &progress,
                &object_key,
                &sha256,
                &compression,
                position.as_deref().map(|to| ("", to)),
                manifest.as_deref(),
            )?;
            let mut reached = position;
            for link in &increments {
                trusted(
                    state,
                    &progress,
                    &link.object_key,
                    &link.sha256,
                    &link.compression,
                    Some((&link.from, &link.to)),
                    link.manifest.as_deref(),
                )?;
                if reached.as_deref() != Some(link.from.as_str()) {
                    return Err("the chain has a gap: not restoring".into());
                }
                reached = Some(link.to.clone());
            }
            let identity = String::from_utf8(open(state, &identity, "backup-key")?)?;
            let secret: DatabaseSecret = open_json(state, &sealed, "database")?;
            // Refuse before downloading the chain, not after.
            let whole = secret.engine == "postgresql" && source == WHOLE;
            let mut connected = None;
            if whole {
                basebackup::target(&basebackup::root()?, &name)?;
            } else {
                let (database, tunnel) = database(state, &sealed, ssh.as_ref(), &progress).await?;
                // MongoDB replaces what the backup holds; replaying SQL needs a clean start.
                let database = if !increments.is_empty() && database.engine != "mongodb" {
                    let name = name.clone();
                    blocking(move || {
                        // A database that does not exist yet is as empty as it gets.
                        engines::require_empty(&database, &name).map_err(text)?;
                        Ok(database)
                    })
                    .await?
                } else {
                    database
                };
                connected = Some((database, tunnel));
            }
            let (store, _) = store(state, &destination).await?;

            let temporary = fetch(&store, &object_key, &sha256, &progress).await?;
            let mut replays = Vec::with_capacity(increments.len());
            for link in increments {
                let key = String::from_utf8(open(state, &link.identity, "backup-key")?)?;
                let file = fetch(&store, &link.object_key, &link.sha256, &progress).await?;
                replays.push((link, key, file));
            }

            // A whole cluster is written to a folder; no database is connected to.
            if whole {
                let shared = progress.clone();
                // Changed blocks are combined; write-ahead log is replayed by PostgreSQL.
                let log = replays.iter().any(|(link, ..)| link.to.contains('|'));
                blocking(move || {
                    let mut parts = vec![(compression, identity, temporary)];
                    parts.extend(
                        replays
                            .into_iter()
                            .map(|(link, key, file)| (link.compression, key, file)),
                    );
                    restore_cluster(&secret, &name, parts, log, until, &shared).map_err(text)
                })
                .await?;
                progress.log("ok", "restore completed");
                return Ok(Output::default());
            }

            let (database, _tunnel) = connected.ok_or("not connected")?;
            let file = temporary.reopen()?;
            let shared = progress.clone();
            blocking(move || {
                let (tool, created) = engines::restore(&database, &name, &source).map_err(text)?;
                if created {
                    shared.log("info", format!("created {name}"));
                }
                let until = until.unwrap_or_default();
                let count = replays.len();
                let replayed = (|| {
                    shared.log("info", format!("restoring into {name}"));
                    pipeline::restore(tool, &compression, &identity, file, &shared)
                        .map_err(text)?;
                    for (at, (link, key, file)) in replays.into_iter().enumerate() {
                        shared.log("info", format!("replaying increment {} of {count}", at + 1));
                        let tool = engines::restore_increment(
                            &database, &name, &source, &link.from, &link.to, &until,
                        )
                        .map_err(text)?;
                        pipeline::restore(
                            tool,
                            &link.compression,
                            &key,
                            file.reopen().map_err(|e| e.to_string())?,
                            &shared,
                        )
                        .map_err(text)?;
                    }
                    Ok::<_, String>(())
                })();
                if let Err(e) = replayed {
                    // Only a database this job made: one that was there is left as it is.
                    if created {
                        match engines::drop_database(&database, &name) {
                            Ok(true) => {
                                shared.log("info", format!("removed the unfinished {name}"))
                            }
                            Ok(false) => {}
                            Err(d) => shared.log(
                                "warn",
                                format!("could not remove the unfinished {name}: {d}"),
                            ),
                        }
                    }
                    return Err(e);
                }
                if !until.is_empty() && count > 0 {
                    shared.log("info", format!("replayed up to {until} UTC"));
                }
                // A test has proved what it was for; only a database this job made is dropped.
                if scratch && created {
                    engines::drop_database(&database, &name)
                        .map_err(|d| format!("restored, but could not remove {name}: {d}"))?;
                    shared.log("info", format!("removed the test database {name}"));
                }
                Ok(())
            })
            .await?;
            progress.log("ok", "restore completed");
            Ok(Output::default())
        }
        Task::DropSlot {
            database: sealed,
            ssh,
            slot,
        } => {
            let (secret, _tunnel) = database(state, &sealed, ssh.as_ref(), &progress).await?;
            blocking(move || wal::drop_slot(&secret, &slot).map_err(text)).await?;
            progress.log("ok", "replication slot removed");
            Ok(Output::default())
        }
        Task::CopySnapshot {
            source,
            destination,
            object_key,
            sha256,
        } => {
            backup_key(&object_key)?;
            let (from, _) = store(state, &source).await?;
            let (to, secret) = store(state, &destination).await?;
            // The copy is locked as its own destination asks.
            let lock = lock::wanted(&secret)?;
            if lock.is_some() {
                lock::bucket_ready(&secret).await?;
            }
            // Checked against the record before it is stored again.
            let file = fetch(&from, &object_key, &sha256, &progress).await?;
            progress.log("info", format!("copying {object_key}"));
            let mut sink = to.sink(&object_key).await?;
            if let Err(error) = send(&mut sink, file.path(), &progress).await {
                let _ = tokio::time::timeout(Duration::from_secs(30), sink.abort()).await;
                return Err(error);
            }
            sink.commit().await?;
            let locked_until = protect(&to, &secret, &object_key, lock.as_ref(), &progress).await?;
            progress.log("ok", format!("stored a copy of {object_key}"));
            Ok(Output {
                locked_until,
                ..Output::default()
            })
        }
        Task::DeleteSnapshot {
            destination,
            object_key,
        } => {
            backup_key(&object_key)?;
            // Nothing can continue from a backup that is gone.
            let _ = basebackup::manifest_path(&object_key).map(std::fs::remove_file);
            store(state, &destination)
                .await?
                .0
                .delete(&object_key)
                .await?;
            progress.log("ok", format!("deleted {object_key}"));
            Ok(Output::default())
        }
        Task::VerifySnapshot {
            destination,
            object_key,
            sha256,
            manifest,
            compression,
            from,
            to,
        } => {
            backup_key(&object_key)?;
            let positions = to.as_deref().map(|to| (from.as_deref().unwrap_or(""), to));
            trusted(
                state,
                &progress,
                &object_key,
                &sha256,
                &compression,
                positions,
                manifest.as_deref(),
            )?;
            // Only the hash is wanted, so the bytes go nowhere and no disk is used.
            // shortcut: /dev/null, unix agents only; a Windows agent would need a sink writer.
            let mut sink = tokio::fs::File::create("/dev/null").await?;
            progress.log("info", format!("reading {object_key}"));
            let got = store(state, &destination)
                .await?
                .0
                .download(&object_key, &mut sink, &progress)
                .await
                .map_err(no_room)?;
            if got != sha256 {
                return Err(
                    "checksum mismatch: the stored file is not the one that was backed up".into(),
                );
            }
            progress.log("ok", "backup is intact");
            Ok(Output::default())
        }
        Task::PresignSnapshot {
            destination,
            object_key,
        } => {
            backup_key(&object_key)?;
            let secret: StorageSecret = open_json(state, &destination, "destination")?;
            let link = storage::link(&secret, &object_key).await?;
            progress.log("ok", "download link created, valid for 5 minutes");
            Ok(Output {
                result: Some(link),
                ..Output::default()
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbm_shared::jobs::TunnelBinding;

    #[test]
    fn a_full_disk_names_the_folder() {
        let full = no_room(std::io::Error::from(std::io::ErrorKind::StorageFull).into());
        assert!(full.to_string().contains("TMPDIR"));
        let other = no_room("checksum mismatch".into());
        assert_eq!(other.to_string(), "checksum mismatch");
    }

    #[test]
    fn a_tunnel_keeps_the_name_only_where_the_tools_can_check_it() {
        let secret = |engine: &str, mode: &str| -> DatabaseSecret {
            serde_json::from_str(&format!(
                r#"{{"engine":"{engine}","host":"db","port":1,"username":"u","password":"p","ssl_mode":"{mode}"}}"#
            ))
            .unwrap()
        };
        assert!(names_host("postgresql") && names_host("opensearch"));
        assert!(!names_host("mongodb") && !names_host("redis"));
        assert!(checks_name(&secret("mongodb", "verify-ca")));
        assert!(checks_name(&secret("mariadb", "verify-full")));
        assert!(!checks_name(&secret("mysql", "verify-ca")));
        assert!(!checks_name(&secret("redis", "require")));
        assert!(secret("postgresql", "verify-full").address.is_none());
    }

    #[test]
    fn the_server_cannot_choose_another_tunnel() {
        let mut secret: DatabaseSecret = serde_json::from_str(
            r#"{"host":"db","port":1,"username":"u","password":"p","ssl_mode":"disable"}"#,
        )
        .unwrap();
        let login = |host: &str| SshSecret {
            host: host.into(),
            port: 22,
            username: "s".into(),
            ..SshSecret::default()
        };
        assert!(check_binding(&secret, None).is_ok());
        assert!(check_binding(&secret, Some(("t1", &login("evil")))).is_err());
        secret.tunnel = Some(TunnelBinding {
            id: "t1".into(),
            host: "bastion".into(),
            port: 22,
            username: "s".into(),
        });
        assert!(check_binding(&secret, Some(("t1", &login("bastion")))).is_ok());
        assert!(check_binding(&secret, None).is_err());
        assert!(check_binding(&secret, Some(("t1", &login("evil")))).is_err());
        assert!(check_binding(&secret, Some(("t2", &login("bastion")))).is_err());
    }
}
