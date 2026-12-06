//! dump → compress → encrypt → upload, and back. Only the restore uses a temporary
//! file, so the whole backup is verified before anything touches a database.

use std::{
    io::{self, BufReader, Read, Write},
    process::{Child, Command},
    str::FromStr,
    thread::JoinHandle,
};

use age::x25519;
use tokio::runtime::Handle;

use crate::{
    Result, engines,
    progress::Progress,
    storage::{Sink, Upload},
};

/// Kills the child if the pipeline stops early, and collects what it says on stderr.
struct Running {
    child: Child,
    stderr: Option<JoinHandle<String>>,
    name: &'static str,
}

impl Running {
    fn start(command: &mut Command, name: &'static str) -> Result<Self> {
        let mut child = command
            .spawn()
            .map_err(|e| format!("cannot run {name}: {e}"))?;
        // Drained on its own thread: a full pipe would otherwise stall the tool.
        let stderr = child.stderr.take().map(|mut pipe| {
            std::thread::spawn(move || {
                let mut tail = Vec::new();
                let mut chunk = [0; 4096];
                while let Ok(n @ 1..) = pipe.read(&mut chunk) {
                    tail.extend_from_slice(&chunk[..n]);
                    if tail.len() > 8192 {
                        tail.drain(..tail.len() - 4096);
                    }
                }
                String::from_utf8_lossy(&tail).trim().to_owned()
            })
        });
        Ok(Self {
            child,
            stderr,
            name,
        })
    }

    fn wait(&mut self, progress: &Progress) -> Result<()> {
        let status = self.child.wait()?;
        let said = self
            .stderr
            .take()
            .and_then(|t| t.join().ok())
            .unwrap_or_default();
        let said = without_data(&said);
        // These report their progress on stderr; for the other tools it means trouble.
        let usual = if matches!(
            self.name,
            "redis dump"
                | "redis restore"
                | "index dump"
                | "index restore"
                | "log dump"
                | "log replay"
                | "mongodump"
                | "mongorestore"
                | "base backup"
        ) {
            "info"
        } else {
            "warn"
        };
        // sqlite3 writes an error into a dump, says it here and still exits with 0.
        let failed = !status.success() || (self.name == "sqlite3" && !said.trim().is_empty());
        for line in said
            .lines()
            .rev()
            .take(20)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            progress.log(if failed { "error" } else { usual }, line);
        }
        if failed {
            let last = reason(&said);
            let why = if killed(status) { KILLED } else { hint(&said) };
            return Err(format!("{} failed ({status}): {last}{why}", self.name).into());
        }
        Ok(())
    }
}

/// The kernel ends a tool that outgrows the agent's memory limit with SIGKILL and no
/// message of its own, so the tool's last line is only its progress.
const KILLED: &str =
    " (the tool was killed, most likely for running out of memory: give the agent more memory)";

fn killed(status: std::process::ExitStatus) -> bool {
    std::os::unix::process::ExitStatusExt::signal(&status) == Some(9)
}

/// The last line that starts a message: libpq indents the lines that continue one.
fn reason(said: &str) -> &str {
    said.lines()
        .rev()
        .find(|l| !l.starts_with(char::is_whitespace))
        .or_else(|| said.lines().last())
        .map_or("no message", str::trim)
}

/// The tool's messages with the documents they quote left out: MongoDB puts a duplicate
/// key's value, or a whole command with its data, into an error.
fn without_documents(said: &str) -> String {
    let mut out = String::with_capacity(said.len());
    let mut rest = said;
    while let Some(at) = rest
        .match_indices('{')
        .map(|(at, _)| at)
        .find(|&at| matches!(rest.as_bytes().get(at + 1), Some(b' ' | b'"')))
    {
        out.push_str(&rest[..at]);
        out.push_str("{…}");
        rest = &rest[at..];
        let (mut depth, mut quoted, mut escaped) = (0, false, false);
        // A document cut off by the end of the line is left out to its end.
        let mut end = rest.find('\n').unwrap_or(rest.len());
        for (i, c) in rest.char_indices() {
            match c {
                '\n' => break,
                _ if escaped => escaped = false,
                '\\' if quoted => escaped = true,
                '"' => quoted = !quoted,
                '{' if !quoted => depth += 1,
                '}' if !quoted => {
                    depth -= 1;
                    if depth == 0 {
                        end = i + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// The tool's messages without the data they quote, so none of it reaches the job log.
fn without_data(said: &str) -> String {
    without_documents(said)
        .lines()
        .map(without_values)
        .collect::<Vec<_>>()
        .join("\n")
}

/// A line without the row values a server quotes: a duplicate or missing key, a failing
/// row, input that does not fit a column.
fn without_values(line: &str) -> String {
    // PostgreSQL: `Key (name)=(teh) already exists`, `Failing row contains (1, teh)`.
    let mut out = mask(line, ")=(", closing);
    out = mask(&out, "Failing row contains (", closing);
    // PostgreSQL: `for type integer: "abc"`, `COPY items, line 2: "2\tteh"`.
    out = mask(&out, ": \"", |rest| rest.rfind('"'));
    // MySQL and MariaDB: `Duplicate entry 'teh' for key`, `Incorrect integer value: 'abc'`.
    for marker in ["Duplicate entry '", " value: '"] {
        out = mask(&out, marker, |rest| {
            rest.find("' for ").or_else(|| rest.rfind('\''))
        });
    }
    out
}

/// Replaces what follows each `marker`, up to where `end` says it stops, with `…`.
fn mask(line: &str, marker: &str, end: impl Fn(&str) -> Option<usize>) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find(marker) {
        let start = at + marker.len();
        out.push_str(&rest[..start]);
        out.push('…');
        let tail = &rest[start..];
        rest = &tail[end(tail).unwrap_or(tail.len())..];
    }
    out.push_str(rest);
    out
}

/// Where the parenthesis opened just before `rest` closes.
fn closing(rest: &str) -> Option<usize> {
    let mut depth = 1;
    for (at, c) in rest.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => {}
        }
    }
    None
}

/// What to do about failures whose fix is on the database server.
pub fn hint(said: &str) -> &'static str {
    // A replayed transaction is sent as one statement, so it can outgrow the limit the
    // original writes stayed under. MariaDB just drops the connection.
    if said.contains("max_allowed_packet") {
        " (raise max_allowed_packet on the target server, up to 1G, then restore again)"
    } else if said.contains("Server has gone away") {
        " (if a big transaction was being restored, raise max_allowed_packet on the target \
         server, up to 1G, then restore again)"
    } else if said.contains("not authorized") && said.contains("applyOps") {
        // A replay writes to collections such as system.views, which even root may not.
        " (replaying changes needs a MongoDB user whose role allows anyAction on anyResource)"
    } else if said.contains("not authorized on admin") && said.contains("system.users") {
        // A whole instance takes the accounts too, which roles such as readAnyDatabase
        // may not read.
        " (a backup of the whole instance needs a MongoDB user with the backup role)"
    } else if said.contains("requires secure connection") {
        // MySQL 8 only lets a password through in clear while it has it cached: a
        // restart of the server clears that, so "disable" fails some time later.
        " (MySQL 8 needs SSL for this account: set the SSL mode to prefer or require)"
    } else if said.contains("pg_hba.conf entry for replication connection") {
        // `all` in pg_hba.conf does not cover replication, so a login that works for
        // dumps and the connection test is still refused here.
        " (physical backups need a replication line in pg_hba.conf, such as \
         'hostssl replication <user> <agent address>/32 scram-sha-256', then a reload)"
    } else if said.contains("no permissions to run the '") {
        // Redis and Valkey name the one command refused, not the rest that are needed.
        " (a Redis user needs +sync and +info to back up; to restore +restore, +select and \
         +info, and +@write when the target is older than the backup's tools)"
    } else if said.contains("attempt to write a readonly database") {
        " (the agent must be able to write the SQLite file and its -wal and -shm files, or \
         restore under a new name)"
    } else if said.contains("database is locked") {
        " (another program kept the SQLite file locked for over a minute: try again when it \
         is not writing)"
    } else {
        ""
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn copy(from: &mut impl Read, to: &mut impl Write, progress: &Progress) -> Result<()> {
    let mut buffer = vec![0; 128 * 1024];
    loop {
        progress.check()?;
        match from.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(n) => to.write_all(&buffer[..n])?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
}

fn compress<W: Write>(
    kind: &str,
    level: i32,
    from: &mut impl Read,
    to: W,
    progress: &Progress,
) -> Result<W> {
    let level_u32 = level.clamp(1, 9) as u32;
    Ok(match kind {
        "zstd" => {
            let mut encoder = zstd::Encoder::new(to, level)?;
            copy(from, &mut encoder, progress)?;
            encoder.finish()?
        }
        "gzip" => {
            let mut encoder =
                flate2::write::GzEncoder::new(to, flate2::Compression::new(level_u32));
            copy(from, &mut encoder, progress)?;
            encoder.finish()?
        }
        "lz4" => {
            let mut encoder = lz4_flex::frame::FrameEncoder::new(to);
            copy(from, &mut encoder, progress)?;
            encoder.finish()?
        }
        "xz" => {
            let mut encoder = liblzma::write::XzEncoder::new(to, level_u32);
            copy(from, &mut encoder, progress)?;
            encoder.finish()?
        }
        "bzip2" => {
            let mut encoder = bzip2::write::BzEncoder::new(to, bzip2::Compression::new(level_u32));
            copy(from, &mut encoder, progress)?;
            encoder.finish()?
        }
        "none" => {
            let mut to = to;
            copy(from, &mut to, progress)?;
            to
        }
        other => return Err(format!("unknown compression {other}").into()),
    })
}

fn decompress<'a>(kind: &str, from: impl Read + 'a) -> Result<Box<dyn Read + 'a>> {
    Ok(match kind {
        "zstd" => Box::new(zstd::Decoder::new(from)?),
        "gzip" => Box::new(flate2::read::GzDecoder::new(from)),
        "lz4" => Box::new(lz4_flex::frame::FrameDecoder::new(from)),
        "xz" => Box::new(liblzma::read::XzDecoder::new(from)),
        "bzip2" => Box::new(bzip2::read::BzDecoder::new(from)),
        "none" => Box::new(from),
        other => return Err(format!("unknown compression {other}").into()),
    })
}

/// Keeps the first bytes that pass through: a dump says at its top where it was taken.
struct Head<R> {
    inner: R,
    kept: Vec<u8>,
}

const HEAD: usize = 64 * 1024;

impl<R: Read> Read for Head<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buffer)?;
        let more = n.min(HEAD - self.kept.len());
        self.kept.extend_from_slice(&buffer[..more]);
        Ok(n)
    }
}

/// Blocking. Returns the stored file's SHA-256 and the first bytes of the dump; on any
/// failure nothing is committed and the caller aborts the upload.
pub fn backup(
    mut dump: engines::Tool,
    compression: &str,
    level: i32,
    recipients: &[String],
    sink: &mut Sink,
    handle: Handle,
    progress: &Progress,
) -> Result<(String, Vec<u8>)> {
    let recipients = recipients
        .iter()
        .map(|r| x25519::Recipient::from_str(r))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let encryptor =
        age::Encryptor::with_recipients(recipients.iter().map(|r| r as &dyn age::Recipient))?;
    let upload = Upload::new(sink, handle, progress.clone());

    let mut tool = Running::start(&mut dump.command, dump.name)?;
    let mut stdout = Head {
        inner: tool
            .child
            .stdout
            .take()
            .ok_or("the dump tool has no output")?,
        kept: Vec::new(),
    };
    let encrypted = encryptor.wrap_output(upload)?;
    let encrypted = compress(compression, level, &mut stdout, encrypted, progress)?;
    // End of output is not success: a dump that died halfway must not be committed.
    tool.wait(progress)?;
    Ok((encrypted.finish()?.finish()?, stdout.kept))
}

/// Blocking. `file` has already been checked against the recorded SHA-256.
pub fn restore(
    mut restore: engines::Tool,
    compression: &str,
    identity: &str,
    file: std::fs::File,
    progress: &Progress,
) -> Result<()> {
    let identity = x25519::Identity::from_str(identity.trim())?;
    let decrypted = age::Decryptor::new_buffered(BufReader::new(file))?
        .decrypt(std::iter::once(&identity as &dyn age::Identity))?;
    let mut input = decompress(compression, decrypted)?;

    let mut tool = Running::start(&mut restore.command, restore.name)?;
    let mut stdin = tool
        .child
        .stdin
        .take()
        .ok_or("the restore tool has no input")?;
    let fed = copy(&mut input, &mut stdin, progress);
    drop(stdin);
    // The tool's own message explains a broken pipe better than the pipe does.
    if progress.check().is_ok() {
        tool.wait(progress)?;
    }
    fed?;
    engines::Tool::commit(restore.take_replace())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_killed_by_the_kernel_is_named() {
        use std::os::unix::process::ExitStatusExt;
        assert!(killed(std::process::ExitStatus::from_raw(9)));
        assert!(!killed(std::process::ExitStatus::from_raw(15)));
        assert!(!killed(std::process::ExitStatus::from_raw(1 << 8)));
    }

    #[test]
    fn row_values_in_messages_are_left_out() {
        let said = "pg_restore: error: COPY failed for table \"items\": ERROR:  duplicate key value \
                    violates unique constraint \"items_name_key\"\n\
                    DETAIL:  Key (name, id)=(rah(a)sia-1, 1) already exists.\n\
                    DETAIL:  Key (a)=(x1) conflicts with existing key (a)=(y2).\n\
                    DETAIL:  Failing row contains (3, z, BAD-SECRET).\n\
                    psql:/s/bad.sql:4: ERROR:  invalid input syntax for type integer: \"SEC\"RET\"\n\
                    CONTEXT:  COPY nums, line 1: \"12\t99 SECRETROW\"\n\
                    ERROR 1062 (23000) at line 1: Duplicate entry 'rah'sia-1' for key 't.name'\n\
                    ERROR 1366 (22007) at line 1: Incorrect integer value: 'SECRETNUM' for column `n`\n\
                    Truncated incorrect DOUBLE value: 'SECRETDBL'\n\
                    ERROR 3819 (HY000) at line 1: Check constraint 't_chk_1' is violated.";
        let left = without_data(said);
        for secret in [
            "rah",
            "sia",
            "x1",
            "y2",
            "BAD",
            "SEC",
            "RET",
            "SECRETROW",
            "SECRETNUM",
            "SECRETDBL",
        ] {
            assert!(!left.contains(secret), "{secret} in {left}");
        }
        assert_eq!(
            left,
            "pg_restore: error: COPY failed for table \"items\": ERROR:  duplicate key value \
             violates unique constraint \"items_name_key\"\n\
             DETAIL:  Key (name, id)=(…) already exists.\n\
             DETAIL:  Key (a)=(…) conflicts with existing key (a)=(…).\n\
             DETAIL:  Failing row contains (…).\n\
             psql:/s/bad.sql:4: ERROR:  invalid input syntax for type integer: \"…\"\n\
             CONTEXT:  COPY nums, line 1: \"…\"\n\
             ERROR 1062 (23000) at line 1: Duplicate entry '…' for key 't.name'\n\
             ERROR 1366 (22007) at line 1: Incorrect integer value: '…' for column `n`\n\
             Truncated incorrect DOUBLE value: '…'\n\
             ERROR 3819 (HY000) at line 1: Check constraint 't_chk_1' is violated."
        );
    }

    #[test]
    fn documents_in_messages_are_left_out() {
        let said = "Failed: t2.items: bulk write exception: write errors: [E11000 duplicate key \
                    error collection: t2.items index: name_1 dup key: { name: \"rah{\\\"}asia\" }]\n\
                    (Unauthorized) not authorized on admin to execute command { applyOps: [ { o: \
                    { card: \"4111\" } } ], $db: \"admin\" }\n\
                    index: bson.M{\"name\":\"exp_1\"}, keep{this}\n\
                    cut off { card: \"5500";
        let left = without_documents(said);
        for secret in ["rah", "asia", "4111", "5500", "applyOps", "exp_1"] {
            assert!(!left.contains(secret), "{secret} in {left}");
        }
        assert_eq!(
            left,
            "Failed: t2.items: bulk write exception: write errors: [E11000 duplicate key \
             error collection: t2.items index: name_1 dup key: {…}]\n\
             (Unauthorized) not authorized on admin to execute command {…}\n\
             index: bson.M{…}, keep{this}\n\
             cut off {…}"
        );
        let replay = without_documents(
            "Failed: restore error: error applying oplog: applyOps (note that --oplogReplay is \
             not supported with sharded clusters): (Unauthorized) not authorized on admin to \
             execute command { applyOps: [ { o: { card: \"4111\" } } ] }",
        );
        assert!(!replay.contains("4111"));
        assert!(hint(&replay).contains("anyAction"));
        // What mongodump says for a readAnyDatabase user.
        let accounts = "Failed: error creating intents to dump: error creating intents for \
                        database `admin`: error counting admin.system.users: (Unauthorized) not \
                        authorized on admin to execute command { count: \"system.users\" }";
        assert!(hint(accounts).contains("backup role"));
        assert_eq!(
            hint("not authorized on shop to execute command { find: \"t\" }"),
            ""
        );
    }

    #[test]
    fn a_packet_limit_failure_says_what_to_change() {
        let said =
            "ERROR 1153 (08S01) at line 9: Got a packet bigger than 'max_allowed_packet' bytes";
        assert!(hint(said).contains("raise max_allowed_packet"));
        let maria = "ERROR 2006 (HY000) at line 40046: Server has gone away";
        assert!(hint(maria).contains("raise max_allowed_packet"));
        assert_eq!(hint("ERROR 1045 (28000): Access denied"), "");
        let redis = "NoPerm: User rs has no permissions to run the 'del' command";
        assert!(hint(redis).contains("+@write"));
        let sync =
            "SYNC with master failed: -NOPERM User bk has no permissions to run the 'sync' command";
        assert!(hint(sync).contains("+sync"));
    }

    #[test]
    fn a_sqlite_error_fails_even_when_it_exits_with_0() {
        let said = "sql error: database is locked (5)";
        let run = |name, script: &str| {
            let mut command = engines::quiet("sh");
            command.args(["-c", script]);
            Running::start(&mut command, name)?.wait(&Progress::default())
        };
        let failed = run("sqlite3", &format!("echo '{said}' >&2")).unwrap_err();
        assert!(
            failed
                .to_string()
                .contains("try again when it is not writing")
        );
        assert!(run("sqlite3", "true").is_ok());
        assert!(run("mongodump", &format!("echo '{said}' >&2")).is_ok());
    }

    #[test]
    fn a_login_that_needs_tls_says_which_ssl_mode_to_use() {
        let said = "ERROR 2061 (HY000): Authentication plugin 'caching_sha2_password' \
                    reported error: Authentication requires secure connection.";
        assert!(hint(said).contains("prefer or require"));
    }

    #[test]
    fn a_missing_replication_line_says_what_to_add() {
        let said = "pg_basebackup: error: connection to server at \"db\" (10.0.0.3), port 5432 failed: \
                    FATAL:  no pg_hba.conf entry for replication connection from host \"10.0.0.9\", \
                    user \"bk\", SSL encryption";
        assert!(hint(said).contains("hostssl replication"));
        assert_eq!(
            hint("FATAL:  no pg_hba.conf entry for host \"10.0.0.9\""),
            ""
        );
    }

    #[test]
    fn a_continued_message_is_reported_by_its_first_line() {
        let said = "pg_restore: error: error returned by PQputCopyData: server closed the connection unexpectedly\n\tThis probably means the server terminated abnormally\n\tbefore or while processing the request.";
        assert!(reason(said).ends_with("server closed the connection unexpectedly"));
        assert_eq!(
            reason("ERROR 1045: Access denied"),
            "ERROR 1045: Access denied"
        );
        assert_eq!(reason(""), "no message");
    }

    #[test]
    fn every_compression_round_trips() {
        let original: Vec<u8> = (0..200_000u32)
            .flat_map(|n| (n % 251).to_le_bytes())
            .collect();
        for kind in dbm_shared::jobs::COMPRESSIONS {
            let packed = compress(
                kind,
                3,
                &mut original.as_slice(),
                Vec::new(),
                &Progress::default(),
            )
            .unwrap();
            let mut back = Vec::new();
            decompress(kind, packed.as_slice())
                .unwrap()
                .read_to_end(&mut back)
                .unwrap();
            assert_eq!(back, original, "{kind}");
        }
    }

    #[test]
    fn cancelling_stops_the_copy() {
        let progress = Progress::default();
        progress.cancel();
        assert!(copy(&mut &b"data"[..], &mut Vec::new(), &progress).is_err());
    }
}
