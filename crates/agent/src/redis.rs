//! Redis: `redis-cli --rdb` takes the snapshot, trimmed to a standard RDB file. Restoring loads it into a throwaway
//! `redis-server` and copies the keys to the target, which needs no access to its disk.

use std::{
    io::{Read, Write},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use ::redis::{
    Client, Connection, ConnectionAddr, ConnectionInfo, IntoConnectionInfo, RedisConnectionInfo,
};
use dbm_shared::jobs::DatabaseSecret;

use crate::Result;

/// Keys copied per round trip.
const BATCH: usize = 100;

/// `(use TLS, check the certificate)`.
fn tls(secret: &DatabaseSecret) -> Result<(bool, bool)> {
    match secret.ssl_mode.as_str() {
        "disable" | "allow" | "prefer" => Ok((false, false)),
        "require" => Ok((true, false)),
        "verify-ca" | "verify-full" => Ok((true, true)),
        _ => Err("unknown ssl mode".into()),
    }
}

/// An EOF opcode and a checksum come before the marker a diskless transfer ends with.
const END: usize = 1 + 8;
const MARKER: usize = 40;

/// A server that sends its snapshot without writing it to disk ends it with a random
/// 40-character marker. `redis-cli` can cut that off a file but not off a pipe, and Redis
/// rejects a file that keeps it.
fn without_marker(mut input: impl Read, mut output: impl Write) -> Result<()> {
    let mut held = Vec::new();
    let mut chunk = vec![0; 128 * 1024];
    loop {
        let n = match input.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        held.extend_from_slice(&chunk[..n]);
        if let Some(ready) = held.len().checked_sub(END + MARKER) {
            output.write_all(&held[..ready])?;
            held.drain(..ready);
        }
    }
    if held.len() == END + MARKER
        && held[0] == 0xff
        && held[END..].iter().all(u8::is_ascii_hexdigit)
    {
        held.truncate(END);
    }
    output.write_all(&held)?;
    output.flush()?;
    Ok(())
}

/// Writes the whole instance, every numbered database, to standard output.
pub fn dump(secret: &DatabaseSecret, output: impl Write) -> Result<()> {
    let mut child = Server(
        snapshot(secret)?
            .spawn()
            .map_err(|e| format!("cannot run redis-cli: {e}"))?,
    );
    let stdout = child.0.stdout.take().ok_or("redis-cli has no output")?;
    without_marker(stdout, output)?;
    let status = child.0.wait()?;
    if !status.success() {
        return Err(format!("redis-cli failed ({status})").into());
    }
    Ok(())
}

fn snapshot(secret: &DatabaseSecret) -> Result<Command> {
    // A value starting with '-' would be read as an option.
    if secret.host.starts_with('-') || secret.username.starts_with('-') {
        return Err("invalid host or user name".into());
    }
    let (encrypted, verified) = tls(secret)?;
    let mut command = Command::new("redis-cli");
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        // Its messages go straight to the job log.
        .stderr(Stdio::inherit())
        .args(["-h", &secret.host, "-p", &secret.port.to_string()]);
    if !secret.password.is_empty() {
        command.env("REDISCLI_AUTH", &secret.password);
    }
    if !secret.username.is_empty() {
        command.args(["--user", &secret.username]);
    }
    if encrypted {
        command.arg("--tls");
        if !verified {
            command.arg("--insecure");
        }
    }
    command.args(["--rdb", "-"]);
    Ok(command)
}

fn connect(secret: &DatabaseSecret) -> Result<Connection> {
    let (encrypted, verified) = tls(secret)?;
    let address = if encrypted {
        ConnectionAddr::TcpTls {
            host: secret.host.clone(),
            port: secret.port,
            insecure: !verified,
            tls_params: None,
        }
    } else {
        ConnectionAddr::Tcp(secret.host.clone(), secret.port)
    };
    let mut login = RedisConnectionInfo::default();
    if !secret.username.is_empty() {
        login = login.set_username(&secret.username);
    }
    if !secret.password.is_empty() {
        login = login.set_password(&secret.password);
    }
    let info: ConnectionInfo = address.into_connection_info()?.set_redis_settings(login);
    Ok(Client::open(info)?.get_connection_with_timeout(Duration::from_secs(10))?)
}

fn info_value(connection: &mut Connection, section: &str, key: &str) -> Result<String> {
    let text: String = ::redis::cmd("INFO").arg(section).query(connection)?;
    text.lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))
        .map(|v| v.trim().to_owned())
        .ok_or_else(|| format!("the server did not report {key}").into())
}

pub fn test(secret: &DatabaseSecret) -> Result<String> {
    let version = info_value(&mut connect(secret)?, "server", "redis_version")?;
    Ok(format!("Redis {version}"))
}

/// A child process, stopped with whatever happens.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts `redis-server` on the file in `folder`, reachable only through a socket there.
fn load(folder: &std::path::Path) -> Result<(Server, Connection)> {
    let socket = folder.join("redis.sock");
    let log = folder.join("redis.log");
    let child = Command::new("redis-server")
        // Nothing of the helper's environment, which holds the target's password.
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .args(["--port", "0", "--save", "", "--appendonly", "no"])
        .args(["--dbfilename", "dump.rdb", "--databases", "1024"])
        .arg("--dir")
        .arg(folder)
        .arg("--unixsocket")
        .arg(&socket)
        .arg("--logfile")
        .arg(&log)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run redis-server: {e}"))?;
    let mut server = Server(child);
    let client = Client::open(format!("redis+unix://{}", socket.display()))?;
    let started = Instant::now();
    loop {
        if let Ok(mut connection) = client.get_connection() {
            // Answers with an error while it is still reading the file.
            if ::redis::cmd("PING")
                .query::<String>(&mut connection)
                .is_ok()
                && info_value(&mut connection, "persistence", "loading")? == "0"
            {
                return Ok((server, connection));
            }
        }
        if let Some(status) = server.0.try_wait()? {
            let said = std::fs::read_to_string(&log).unwrap_or_default();
            let last: Vec<_> = said.lines().rev().take(3).collect();
            return Err(
                format!("redis-server could not load the backup ({status}): {last:?}").into(),
            );
        }
        if started.elapsed() > Duration::from_secs(3600) {
            return Err("redis-server took too long to load the backup".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Numbers of the databases that hold keys.
fn databases(connection: &mut Connection) -> Result<Vec<u32>> {
    let text: String = ::redis::cmd("INFO").arg("keyspace").query(connection)?;
    Ok(text
        .lines()
        .filter_map(|line| line.strip_prefix("db")?.split(':').next()?.parse().ok())
        .collect())
}

/// Copies every key with its expiry time. Keys of the same name are replaced; other keys
/// on the target stay.
fn copy(from: &mut Connection, to: &mut Connection) -> Result<u64> {
    let mut copied = 0;
    // `DUMP` writes the format of the redis-server here, which an older target refuses.
    let mut by_type = false;
    for database in databases(from)? {
        ::redis::cmd("SELECT").arg(database).exec(from)?;
        ::redis::cmd("SELECT").arg(database).exec(to)?;
        let mut cursor = 0u64;
        loop {
            let (next, keys): (u64, Vec<Vec<u8>>) = ::redis::cmd("SCAN")
                .arg(cursor)
                .arg("COUNT")
                .arg(BATCH)
                .query(from)?;
            if !by_type && !keys.is_empty() {
                match restore_all(from, to, &keys) {
                    Ok(done) => copied += done,
                    Err(e) if e.to_string().contains("DUMP payload version") => {
                        eprintln!(
                            "the target is older than the backup's tools: copying key by key"
                        );
                        by_type = true;
                    }
                    Err(e) => {
                        return Err(format!("the target refused a key: {e}").into());
                    }
                }
            }
            if by_type {
                for key in &keys {
                    if write_key(from, to, key)? {
                        copied += 1;
                    }
                }
            }
            cursor = next;
            if cursor == 0 {
                break;
            }
        }
    }
    Ok(copied)
}

/// Copies keys as `DUMP` payloads: every type, exactly, in one round trip each way.
fn restore_all(from: &mut Connection, to: &mut Connection, keys: &[Vec<u8>]) -> Result<u64> {
    let mut read = ::redis::pipe();
    for key in keys {
        read.cmd("DUMP").arg(key).cmd("PEXPIRETIME").arg(key);
    }
    let values: Vec<::redis::Value> = read.query(from)?;
    let mut write = ::redis::pipe();
    let mut copied = 0;
    for (key, pair) in keys.iter().zip(values.chunks(2)) {
        // Gone between SCAN and DUMP: it expired.
        let Some(payload) = ::redis::from_redis_value::<Option<Vec<u8>>>(pair[0].clone())? else {
            continue;
        };
        let expires: i64 = ::redis::from_redis_value(pair[1].clone())?;
        write
            .cmd("RESTORE")
            .arg(key)
            .arg(expires.max(0))
            .arg(payload)
            .arg("REPLACE")
            .arg("ABSTTL")
            .ignore();
        copied += 1;
    }
    write.exec(to)?;
    Ok(copied)
}

/// The name a key is built under before it replaces the one on the target.
fn building(key: &[u8]) -> Vec<u8> {
    [b"dbm:restoring:".as_slice(), key].concat()
}

/// Writes one key with the commands of its type, which every server since 5.0 knows.
/// It is built under another name and renamed over the target's key, so a refused
/// write leaves that key as it was. Returns false when it expired before it was read.
fn write_key(from: &mut Connection, to: &mut Connection, key: &[u8]) -> Result<bool> {
    let kind: String = ::redis::cmd("TYPE").arg(key).query(from)?;
    let expires: i64 = ::redis::cmd("PEXPIRETIME").arg(key).query(from)?;
    if kind == "none" {
        return Ok(false);
    }
    let done = building(key);
    // Left over from a restore that stopped half way.
    ::redis::cmd("DEL").arg(&done).exec(to)?;
    fill(from, to, key, &kind, &done)?;
    if expires > 0 {
        ::redis::cmd("PEXPIREAT").arg(&done).arg(expires).exec(to)?;
    }
    ::redis::cmd("RENAME").arg(&done).arg(key).exec(to)?;
    Ok(true)
}

/// Copies the value of `key` on `from` to `into` on `to`.
fn fill(
    from: &mut Connection,
    to: &mut Connection,
    key: &[u8],
    kind: &str,
    into: &[u8],
) -> Result<()> {
    match kind {
        "string" => {
            let value: Vec<u8> = ::redis::cmd("GET").arg(key).query(from)?;
            ::redis::cmd("SET").arg(into).arg(value).exec(to)?;
        }
        "list" => {
            let mut start = 0;
            loop {
                let items: Vec<Vec<u8>> = ::redis::cmd("LRANGE")
                    .arg(key)
                    .arg(start)
                    .arg(start + BATCH - 1)
                    .query(from)?;
                if items.is_empty() {
                    break;
                }
                start += items.len();
                ::redis::cmd("RPUSH").arg(into).arg(items).exec(to)?;
            }
        }
        "hash" => scan_into(from, to, key, into, "HSCAN", "HSET", false)?,
        "set" => scan_into(from, to, key, into, "SSCAN", "SADD", false)?,
        "zset" => scan_into(from, to, key, into, "ZSCAN", "ZADD", true)?,
        "stream" => copy_stream(from, to, key, into)?,
        other => {
            return Err(format!(
                "a key of type {other} cannot be copied to a server older than the backup's tools"
            )
            .into());
        }
    }
    Ok(())
}

/// Copies a hash, set or sorted set a part at a time. `ZSCAN` answers member then score,
/// `ZADD` wants them the other way round.
fn scan_into(
    from: &mut Connection,
    to: &mut Connection,
    key: &[u8],
    into: &[u8],
    scan: &str,
    add: &str,
    swap: bool,
) -> Result<()> {
    let mut cursor = 0u64;
    loop {
        let (next, items): (u64, Vec<Vec<u8>>) = ::redis::cmd(scan)
            .arg(key)
            .arg(cursor)
            .arg("COUNT")
            .arg(BATCH)
            .query(from)?;
        if !items.is_empty() {
            let mut write = ::redis::cmd(add);
            write.arg(into);
            for pair in items.chunks(2) {
                if swap {
                    write.arg(&pair[1]).arg(&pair[0]);
                } else {
                    write.arg(pair);
                }
            }
            write.exec(to)?;
        }
        cursor = next;
        if cursor == 0 {
            return Ok(());
        }
    }
}

/// Copies a stream's entries, its last ID and its consumer groups. Messages a consumer
/// read but has not acknowledged are not carried over.
fn copy_stream(from: &mut Connection, to: &mut Connection, key: &[u8], into: &[u8]) -> Result<()> {
    let mut start = "-".to_owned();
    loop {
        let entries: Vec<(String, Vec<Vec<u8>>)> = ::redis::cmd("XRANGE")
            .arg(key)
            .arg(&start)
            .arg("+")
            .arg("COUNT")
            .arg(BATCH)
            .query(from)?;
        let Some((last, _)) = entries.last() else {
            break;
        };
        start = format!("({last}");
        let mut write = ::redis::pipe();
        for (id, fields) in &entries {
            write.cmd("XADD").arg(into).arg(id).arg(fields).ignore();
        }
        write.exec(to)?;
    }
    let info: std::collections::HashMap<String, ::redis::Value> =
        ::redis::cmd("XINFO").arg("STREAM").arg(key).query(from)?;
    let last: String = ::redis::from_redis_value(
        info.get("last-generated-id")
            .ok_or("no last stream id")?
            .clone(),
    )?;
    if start == "-" {
        // No entries left: one is added and trimmed away again, which leaves the stream.
        ::redis::cmd("XADD")
            .arg(into)
            .arg("MAXLEN")
            .arg(0)
            .arg(&last)
            .arg("dbm")
            .arg("")
            .exec(to)?;
    } else {
        ::redis::cmd("XSETID").arg(into).arg(&last).exec(to)?;
    }
    let groups: Vec<std::collections::HashMap<String, ::redis::Value>> =
        ::redis::cmd("XINFO").arg("GROUPS").arg(key).query(from)?;
    for group in groups {
        let text = |name: &str| -> Result<String> {
            Ok(::redis::from_redis_value(
                group.get(name).ok_or("no stream group detail")?.clone(),
            )?)
        };
        ::redis::cmd("XGROUP")
            .arg("CREATE")
            .arg(into)
            .arg(text("name")?)
            .arg(text("last-delivered-id")?)
            .exec(to)?;
    }
    Ok(())
}

/// Reads an RDB file and writes its keys to the target.
pub fn restore(secret: &DatabaseSecret, mut input: impl Read) -> Result<()> {
    // Before the long part: a wrong password should fail at once.
    let mut target = connect(secret)?;
    let folder = tempfile::tempdir()?;
    let mut file = std::fs::File::create(folder.path().join("dump.rdb"))?;
    std::io::copy(&mut input, &mut file)?;
    drop(file);
    let (_server, mut source) = load(folder.path())?;
    let copied = copy(&mut source, &mut target)?;
    eprintln!("{copied} keys restored");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trimmed(input: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        without_marker(input, &mut out).unwrap();
        out
    }

    #[test]
    fn only_a_transfer_marker_is_cut_off() {
        let mut file = b"REDIS0012".to_vec();
        file.extend(vec![7; 300_000]);
        file.extend([0xff, 1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(trimmed(&file), file);
        let marked = [
            file.as_slice(),
            &b"0123456789abcdef0123456789abcdef01234567"[..],
        ]
        .concat();
        assert_eq!(trimmed(&marked), file);
        assert_eq!(trimmed(b"short"), b"short");
    }
}
