//! Point-in-time recovery of a whole PostgreSQL cluster: the write-ahead log fetched after
//! a full backup, as that backup's increments. A position is `system|lsn`; a replication
//! slot keeps the source server from dropping what has not been fetched yet.
//!
//! An increment holds raw log files in the same stream as the MySQL ones. A restore puts
//! them inside the data directory and tells PostgreSQL to replay them when it starts.

use std::{
    io::{BufRead, Write},
    path::Path,
    process::Stdio,
};

use dbm_shared::jobs::DatabaseSecret;

use crate::{
    Result,
    binlog::{self, ChainBroken},
    engines,
};

/// Where the fetched log sits inside a restored data directory.
const FOLDER: &str = "pg_wal_restore";

/// Slot names and positions come from the server and end up inside SQL.
fn slot_name(slot: &str) -> Result<&str> {
    let id = slot.strip_prefix("dbm_").unwrap_or_default();
    if id.len() != 32 || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err("invalid slot name".into());
    }
    Ok(slot)
}

fn lsn(text: &str) -> Result<&str> {
    let part = |p: &str| (1..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_hexdigit());
    match text.split_once('/') {
        Some((high, low)) if part(high) && part(low) => Ok(text),
        _ => Err("unreadable log position".into()),
    }
}

fn system(secret: &DatabaseSecret) -> Result<String> {
    engines::psql(secret, "SELECT system_identifier FROM pg_control_system()")
}

fn current(secret: &DatabaseSecret) -> Result<String> {
    engines::psql(secret, "SELECT pg_current_wal_flush_lsn()")
}

/// Before a full backup: makes sure the slot keeps the log from here on. Returns where the
/// increments continue from.
pub fn start(secret: &DatabaseSecret, slot: &str) -> Result<String> {
    let slot = slot_name(slot)?;
    // Without a limit, an agent that stops coming would fill the database server's disk.
    if engines::psql(secret, "SHOW max_slot_wal_keep_size")? == "-1" {
        return Err(
            "point-in-time recovery needs max_slot_wal_keep_size set on the database server".into(),
        );
    }
    let found = engines::psql(
        secret,
        &format!(
            "SELECT coalesce(wal_status, 'lost') FROM pg_replication_slots WHERE slot_name = '{slot}'"
        ),
    )?;
    if found == "lost" {
        drop_slot(secret, slot)?;
    }
    if found.is_empty() || found == "lost" {
        engines::psql(
            secret,
            &format!("SELECT pg_create_physical_replication_slot('{slot}', true)"),
        )?;
    }
    Ok(format!("{}|{}", system(secret)?, current(secret)?))
}

/// What the next increment fetches.
pub struct Span {
    pub endpos: String,
    pub to: String,
    /// Every moment up to here can be restored (RFC 3339, the database server's clock).
    pub covered: String,
}

pub fn span(secret: &DatabaseSecret, slot: &str, since: &str) -> Result<Span> {
    let slot = slot_name(slot)?;
    let Some((came_from, from)) = since.split_once('|') else {
        return Err(
            ChainBroken("the last backup was taken without point-in-time recovery".into()).into(),
        );
    };
    let from = lsn(from)?;
    let system = system(secret)?;
    if system != came_from {
        return Err(ChainBroken("this is not the server the full backup came from".into()).into());
    }
    // Fetching starts at the beginning of the slot's log file, which must not be past ours.
    let kept = engines::psql(
        secret,
        &format!(
            "SELECT count(*) FROM pg_replication_slots,
                 pg_size_bytes(current_setting('wal_segment_size')) AS size
             WHERE slot_name = '{slot}' AND wal_status <> 'lost'
               AND div(restart_lsn - '0/0'::pg_lsn, size) <= div('{from}'::pg_lsn - '0/0'::pg_lsn, size)"
        ),
    )?;
    if kept != "1" {
        return Err(ChainBroken("the log since the last backup is gone".into()).into());
    }
    // Read before the commit below, so recovery always finds one after any moment up to it.
    let covered = engines::psql(
        secret,
        r#"SELECT to_char(clock_timestamp() AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"')"#,
    )?;
    engines::psql(secret, "SELECT pg_logical_emit_message(true, 'dbm', '')")?;
    let endpos = current(secret)?;
    Ok(Span {
        to: format!("{system}|{endpos}"),
        endpos,
        covered,
    })
}

pub fn drop_slot(secret: &DatabaseSecret, slot: &str) -> Result<()> {
    let slot = slot_name(slot)?;
    engines::psql(
        secret,
        &format!(
            "SELECT pg_drop_replication_slot(slot_name) FROM pg_replication_slots WHERE slot_name = '{slot}'"
        ),
    )?;
    Ok(())
}

/// Runs inside the helper: fetches the log up to `endpos` and writes it as one stream.
pub fn dump(secret: &DatabaseSecret, slot: &str, endpos: &str, mut out: impl Write) -> Result<()> {
    let folder = tempfile::tempdir()?;
    let mut command = engines::postgres("pg_receivewal", secret, "postgres")?;
    let status = command
        .arg("--directory")
        .arg(folder.path())
        .arg(format!("--slot={}", slot_name(slot)?))
        .arg(format!("--endpos={}", lsn(endpos)?))
        .arg("--no-loop")
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| format!("cannot run pg_receivewal: {e}"))?;
    if !status.success() {
        return Err(format!("pg_receivewal failed ({status})").into());
    }
    let mut names = Vec::new();
    for entry in std::fs::read_dir(folder.path())? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            names.push(
                entry
                    .file_name()
                    .into_string()
                    .map_err(|_| "unreadable log file name")?,
            );
        }
    }
    if names.is_empty() {
        return Err("no write-ahead log was received".into());
    }
    names.sort();
    binlog::pack(folder.path(), &names, &mut out)
}

/// Runs inside the helper: adds one increment to the log of the data directory. A later
/// increment replaces what an earlier one held of the same file.
pub fn collect(data: &Path, mut input: impl BufRead) -> Result<()> {
    let target = data.join(FOLDER);
    std::fs::create_dir_all(&target)?;
    let part = tempfile::tempdir_in(&target)?;
    for path in binlog::unpack(part.path(), &mut input)? {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("bad name")?;
        std::fs::rename(&path, target.join(name.trim_end_matches(".partial")))?;
    }
    Ok(())
}

/// Tells PostgreSQL to replay the collected log at its first start, up to `until`
/// (`YYYY-MM-DD HH:MM:SS`, UTC) or to its end.
pub fn recover(data: &Path, until: Option<&str>) -> Result<()> {
    let mut settings = format!(
        "\n# Written by the restore: replay the fetched write-ahead log once.\n\
         restore_command = 'cp {FOLDER}/%f \"%p\"'\n\
         recovery_target_timeline = 'latest'\n\
         recovery_target_action = 'promote'\n\
         # A restored copy must not archive over the original's log.\n\
         archive_mode = off\n"
    );
    if let Some(until) = until {
        // It becomes part of a configuration file.
        if !until
            .bytes()
            .all(|b| b.is_ascii_digit() || b" -:.".contains(&b))
        {
            return Err("invalid time".into());
        }
        settings.push_str(&format!("recovery_target_time = '{until}+00'\n"));
    }
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(data.join("postgresql.auto.conf"))?
        .write_all(settings.as_bytes())?;
    std::fs::File::create(data.join("recovery.signal"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn increment(files: &[(&str, &str)]) -> Vec<u8> {
        files
            .iter()
            .flat_map(|(name, data)| format!("{name} {}\n{data}", data.len()).into_bytes())
            .collect()
    }

    #[test]
    fn later_log_files_replace_earlier_ones_and_recovery_is_written() {
        let data = tempfile::tempdir().unwrap();
        collect(data.path(), increment(&[("01.partial", "ab")]).as_slice()).unwrap();
        collect(
            data.path(),
            increment(&[("01", "abcd"), ("02.partial", "e")]).as_slice(),
        )
        .unwrap();
        let read = |name: &str| std::fs::read_to_string(data.path().join(FOLDER).join(name));
        assert_eq!(read("01").unwrap(), "abcd");
        assert_eq!(read("02").unwrap(), "e");
        assert!(collect(data.path(), increment(&[("../x", "y")]).as_slice()).is_err());

        recover(data.path(), Some("2026-12-12 10:00:00")).unwrap();
        let conf = std::fs::read_to_string(data.path().join("postgresql.auto.conf")).unwrap();
        assert!(conf.contains("recovery_target_time = '2026-12-12 10:00:00+00'"));
        assert!(data.path().join("recovery.signal").exists());
        assert!(recover(data.path(), Some("now'\nrestore_command='x")).is_err());
    }

    #[test]
    fn only_our_slot_names_and_log_positions_reach_sql() {
        assert!(slot_name("dbm_0123456789abcdef0123456789abcdef").is_ok());
        assert!(slot_name("dbm_x' OR '1").is_err());
        assert!(slot_name("other").is_err());
        assert!(lsn("0/1A2B3C4D").is_ok());
        for bad in ["0/", "0/1'", "1", "0/123456789"] {
            assert!(lsn(bad).is_err(), "{bad}");
        }
    }
}
