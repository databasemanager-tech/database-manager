//! Where backup files are kept: S3 and FTP through OpenDAL, SFTP through OpenSSH, and
//! SMB through `smbclient`; FTPS uploads have their own module. Nothing is visible under
//! its final name before it is whole, except on S3 multipart (invisible until completed)
//! and plain FTP (removed when it fails).

use std::{
    io::{self, Write},
    process::Stdio,
    sync::Arc,
    time::SystemTime,
};

use dbm_shared::jobs::{SshSecret, StorageSecret};
use futures_util::TryStreamExt;
use opendal::{Operator, services::Ftp, services::S3};
use russh_sftp::client::SftpSession;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin, Command},
    runtime::Handle,
};

use crate::{Result, ftp, progress::Progress, ssh};

/// Multipart size. S3 allows 10,000 parts, so files up to about 160 GB fit.
const PART: usize = 16 * 1024 * 1024;
const STALLED: &str = "download stopped: the storage sent nothing for 60 seconds";
/// A `.part` file this long unchanged is an upload whose connection dropped before it
/// could be removed; live uploads touch theirs every second.
const STALE: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
const UPLOAD_STALLED: &str = "SMB upload stopped: the server took no data for 60 seconds";
/// smbclient keeps 16 MiB of requests in flight and fails any not answered within `-t`
/// seconds, so its default of 20 breaks on links below ~7 Mbit/s. `Moving` ends a dead
/// transfer instead; this only bounds one where it cannot look.
const LONG: &str = "--timeout=3600";

pub enum Store {
    /// S3.
    Object(Operator),
    Ftp {
        operator: Operator,
        login: Arc<ftp::Login>,
        folder: String,
    },
    Sftp {
        session: Arc<SftpSession>,
        folder: String,
        _child: Child,
        _key: Option<NamedTempFile>,
    },
    Smb(Arc<Smb>),
}

/// Object keys come from the server: they must stay plain relative paths, because they
/// end up in `smbclient` commands and file paths.
fn safe(key: &str) -> Result<&str> {
    let ok = !key.is_empty()
        && !key.starts_with(['/', '-'])
        && key
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b));
    if ok {
        Ok(key)
    } else {
        Err("unsafe file name".into())
    }
}

/// The configured folder, without a trailing slash.
fn folder(secret: &StorageSecret) -> Result<String> {
    let folder = secret.prefix.trim().trim_end_matches('/');
    if folder.split('/').any(|part| part == "..")
        || folder.contains(['"', ';', '\\', '\n', '\r'])
        || folder.starts_with('-')
    {
        return Err("the folder name is not allowed".into());
    }
    Ok(folder.to_owned())
}

fn joined(folder: &str, key: &str) -> String {
    if folder.is_empty() {
        key.to_owned()
    } else {
        format!("{folder}/{key}")
    }
}

/// `a/b/c` for `a/b/c/file`: the folders to create, outermost first.
fn parents(path: &str) -> Vec<String> {
    let mut made = Vec::new();
    let mut at = 0;
    while let Some(next) = path[at..].find('/') {
        at += next + 1;
        if at > 1 {
            made.push(path[..at - 1].to_owned());
        }
    }
    made
}

fn s3(secret: &StorageSecret, endpoint: &str) -> Result<Operator> {
    let mut builder = S3::default()
        .bucket(&secret.bucket)
        .root(&secret.prefix)
        .region(if secret.region.is_empty() {
            "us-east-1"
        } else {
            &secret.region
        })
        .access_key_id(&secret.access_key)
        .secret_access_key(&secret.secret_key)
        // Only the credentials given here, never ones lying around on the host.
        .disable_config_load()
        .disable_ec2_metadata();
    if !endpoint.is_empty() {
        builder = builder.endpoint(endpoint);
    }
    if secret.virtual_host {
        builder = builder.enable_virtual_host_style();
    }
    Ok(Operator::new(builder)?)
}

/// `id` names the record, to pin an SFTP host key.
pub async fn open(secret: &StorageSecret, id: &str) -> Result<Store> {
    Ok(match secret.kind.as_str() {
        "" | "s3" => Store::Object(s3(secret, &secret.endpoint)?),
        "ftp" => {
            let scheme = if secret.tls { "ftps" } else { "ftp" };
            let builder = Ftp::default()
                .endpoint(&format!("{scheme}://{}:{}", secret.host, secret.port))
                .root(&format!("/{}", folder(secret)?.trim_start_matches('/')))
                .user(&secret.username)
                .password(&secret.password);
            // Uploads go through our own client: OpenDAL's leaves its temporary file
            // behind when a job is cancelled, and cuts off large files over TLS.
            Store::Ftp {
                operator: Operator::new(builder)?,
                login: Arc::new(ftp::Login {
                    tls: secret.tls,
                    host: secret.host.clone(),
                    port: secret.port,
                    username: secret.username.clone(),
                    password: secret.password.clone(),
                }),
                folder: folder(secret)?.trim_start_matches('/').to_owned(),
            }
        }
        "sftp" => {
            let login = SshSecret {
                host: secret.host.clone(),
                port: secret.port,
                username: secret.username.clone(),
                password: secret.password.clone(),
                private_key: secret.private_key.clone(),
                passphrase: secret.passphrase.clone(),
                fingerprint: secret.fingerprint.clone(),
            };
            let folder = folder(secret)?;
            let (session, child, key) = ssh::sftp(id, &login).await?;
            Store::Sftp {
                session: Arc::new(session),
                folder,
                _child: child,
                _key: key,
            }
        }
        "smb" => Store::Smb(Arc::new(Smb::new(secret)?)),
        _ => return Err("unknown storage kind".into()),
    })
}

impl Store {
    /// Starts a new file. Dropping the sink without `commit` leaves nothing behind
    /// except a `.part` file, which `abort` removes.
    pub async fn sink(&self, key: &str) -> Result<Sink> {
        let key = safe(key)?;
        self.sweep(key).await;
        Ok(match self {
            Store::Object(operator) => Sink::Object {
                writer: operator.writer_with(key).chunk(PART).await?,
                operator: operator.clone(),
                key: key.to_owned(),
            },
            Store::Ftp { login, folder, .. } => {
                let path = format!("/{}", joined(folder, key));
                let upload = ftp::Upload::start(login.clone(), &parents(&path), path).await?;
                Sink::Ftp(Box::new(upload))
            }
            Store::Sftp {
                session, folder, ..
            } => {
                let path = joined(folder, key);
                for dir in parents(&path) {
                    // Fails when it exists; a real problem shows when the file is created.
                    let _ = session.create_dir(dir).await;
                }
                let part = format!("{path}.part");
                let file = session
                    .create(part.clone())
                    .await
                    .map_err(|e| format!("SFTP cannot create the file: {e}"))?;
                Sink::Sftp {
                    session: session.clone(),
                    file: Box::new(file),
                    part,
                    path,
                }
            }
            Store::Smb(smb) => {
                let path = smb.path(key);
                for dir in parents(&path) {
                    let _ = smb.run(&format!("mkdir \"{dir}\"")).await;
                }
                let mut child = smb
                    .command(&format!("put - \"{path}.part\""))
                    .arg(LONG)
                    .stdin(Stdio::piped())
                    // It says why an upload failed here, briefly, at the end.
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|e| format!("cannot run smbclient: {e}"))?;
                let input = child.stdin.take();
                Sink::Smb {
                    smb: smb.clone(),
                    moving: Moving::new(&child),
                    child,
                    input,
                    path,
                }
            }
        })
    }

    /// Removes stale `.part` files in the folder of `key`, left by uploads whose link
    /// dropped before `abort` could reach the server. Best effort: errors are ignored.
    /// S3 keeps such data as incomplete multipart uploads, which a lifecycle rule ends.
    async fn sweep(&self, key: &str) {
        let Some((dir, _)) = key.rsplit_once('/') else {
            return;
        };
        let stale = |time: SystemTime| time.elapsed().is_ok_and(|age| age > STALE);
        match self {
            Store::Object(_) => {}
            Store::Ftp { operator, .. } => {
                let Ok(entries) = operator.list(&format!("{dir}/")).await else {
                    return;
                };
                for entry in entries {
                    let old = entry.metadata().last_modified().map(SystemTime::from);
                    if entry.name().ends_with(".part") && old.is_some_and(stale) {
                        let _ = operator.delete(entry.path()).await;
                    }
                }
            }
            Store::Sftp {
                session, folder, ..
            } => {
                let dir = joined(folder, dir);
                let Ok(entries) = session.read_dir(dir.clone()).await else {
                    return;
                };
                for entry in entries {
                    let name = entry.file_name();
                    if name.ends_with(".part") && entry.metadata().modified().is_ok_and(stale) {
                        let _ = session.remove_file(format!("{dir}/{name}")).await;
                    }
                }
            }
            Store::Smb(smb) => {
                let dir = smb.path(dir);
                let Ok(output) = smb
                    .command(&format!("ls \"{dir}/*.part\""))
                    .stdin(Stdio::null())
                    .output()
                    .await
                else {
                    return;
                };
                for (name, time) in smb_listing(&String::from_utf8_lossy(&output.stdout)) {
                    if name.ends_with(".part") && stale(time) {
                        let _ = smb.run(&format!("del \"{dir}/{name}\"")).await;
                    }
                }
            }
        }
    }

    /// Downloads to `file` and returns the SHA-256 of what arrived.
    pub async fn download(
        &self,
        key: &str,
        file: &mut tokio::fs::File,
        progress: &Progress,
    ) -> Result<String> {
        let key = safe(key)?;
        let mut hasher = Sha256::new();
        let mut child = None;
        let mut source: Box<dyn tokio::io::AsyncRead + Unpin + Send> = match self {
            Store::Object(operator) | Store::Ftp { operator, .. } => {
                let mut reader = operator.reader_with(key);
                // Each FTP read pins a 1 MiB buffer; gathering 16 MiB of them took ~250 MiB.
                if matches!(self, Store::Object(_)) {
                    reader = reader.chunk(PART);
                }
                let mut stream = reader.await?.into_bytes_stream(..).await?;
                // FTP waits ~15 min for the kernel on a dead link; S3 gives up by itself,
                // and one of its 16 MiB parts may take longer than this on a slow link.
                let stall = match self {
                    Store::Ftp { .. } => ftp::STALL,
                    _ => std::time::Duration::MAX,
                };
                while let Some(part) = tokio::time::timeout(stall, stream.try_next())
                    .await
                    .map_err(|_| STALLED)??
                {
                    progress.check()?;
                    hasher.update(&part);
                    file.write_all(&part).await?;
                    progress.add(part.len() as u64);
                }
                Box::new(tokio::io::empty())
            }
            Store::Sftp {
                session, folder, ..
            } => Box::new(
                session
                    .open(joined(folder, key))
                    .await
                    .map_err(|e| format!("SFTP cannot open the file: {e}"))?,
            ),
            Store::Smb(smb) => {
                let mut running = smb
                    .command(&format!("get \"{}\" -", smb.path(key)))
                    .arg(LONG)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    // A line or two, read once the file is done: it says why a read failed.
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|e| format!("cannot run smbclient: {e}"))?;
                let output = running.stdout.take().ok_or("smbclient has no output")?;
                child = Some(running);
                Box::new(output)
            }
        };
        let mut moving = child.as_ref().map(Moving::new);
        let mut buffer = vec![0; 128 * 1024];
        loop {
            progress.check()?;
            let read = source.read(&mut buffer);
            let n = match &mut moving {
                Some(moving) => tokio::select! {
                    n = read => n,
                    () = moving.stalled() => return Err(STALLED.into()),
                },
                None => tokio::time::timeout(ftp::STALL, read)
                    .await
                    .map_err(|_| STALLED)?,
            }
            .map_err(|e| format!("download stopped: {e}"))?;
            if n == 0 {
                break;
            }
            hasher.update(&buffer[..n]);
            file.write_all(&buffer[..n]).await?;
            progress.add(n as u64);
        }
        if let Some(running) = child {
            let output = running.wait_with_output().await?;
            if !output.status.success() {
                return Err(smb_failure(&output, "the file could not be read").into());
            }
        }
        file.flush().await?;
        Ok(hex(hasher))
    }

    pub async fn delete(&self, key: &str) -> Result<()> {
        let key = safe(key)?;
        match self {
            Store::Object(operator) | Store::Ftp { operator, .. } => operator.delete(key).await?,
            Store::Sftp {
                session, folder, ..
            } => {
                let path = joined(folder, key);
                // Already gone counts as deleted.
                if let Err(error) = session.remove_file(path.clone()).await
                    && session.try_exists(path).await.unwrap_or(true)
                {
                    return Err(format!("SFTP cannot delete the file: {error}").into());
                }
            }
            Store::Smb(smb) => {
                let path = smb.path(key);
                if let Err(error) = smb.run(&format!("del \"{path}\"")).await
                    && !error.to_string().contains("NO_SUCH_FILE")
                    && !error.to_string().contains("NOT_FOUND")
                {
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// Write, read back and delete a small file.
    pub async fn test(&self) -> Result<()> {
        let key = format!("dbm-test-{}", uuid::Uuid::new_v4().simple());
        let mut sink = self.sink(&key).await?;
        sink.write(b"ok".to_vec()).await?;
        sink.commit().await?;
        let temporary = NamedTempFile::new()?;
        let mut file = tokio::fs::File::from_std(temporary.reopen()?);
        let read = self.download(&key, &mut file, &Progress::default()).await;
        self.delete(&key).await?;
        if read? != hex(Sha256::new_with_prefix(b"ok")) {
            return Err("the file read back differs from what was written".into());
        }
        Ok(())
    }
}

fn hex(hasher: Sha256) -> String {
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A link a browser can use for five minutes (S3 only). The file stays age-encrypted.
pub async fn link(secret: &StorageSecret, key: &str) -> Result<String> {
    if !matches!(secret.kind.as_str(), "" | "s3") {
        return Err("only S3 destinations can make a download link".into());
    }
    // The signature covers the host, so it must be made for the address the browser uses.
    let endpoint = if secret.public_endpoint.is_empty() {
        &secret.endpoint
    } else {
        &secret.public_endpoint
    };
    let request = s3(secret, endpoint)?
        .presign_read(safe(key)?, std::time::Duration::from_secs(300))
        .await?;
    Ok(request.uri().to_string())
}

pub struct Smb {
    share: String,
    port: u16,
    username: String,
    password: String,
    domain: String,
    folder: String,
}

impl Smb {
    fn new(secret: &StorageSecret) -> Result<Self> {
        let plain = |v: &str| {
            !v.is_empty() && !v.starts_with('-') && !v.contains(['/', '\\', '%', ' ', '\n'])
        };
        if !plain(&secret.host) || !plain(&secret.bucket) || secret.username.contains('%') {
            return Err("the SMB host, share and user are required".into());
        }
        Ok(Self {
            share: format!("//{}/{}", secret.host, secret.bucket),
            port: secret.port,
            username: secret.username.clone(),
            password: secret.password.clone(),
            domain: secret.domain.clone(),
            folder: folder(secret)?.trim_start_matches('/').to_owned(),
        })
    }

    fn path(&self, key: &str) -> String {
        joined(&self.folder, key)
    }

    fn command(&self, action: &str) -> Command {
        let mut command = Command::new("smbclient");
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("USER", &self.username)
            .env("PASSWD", &self.password)
            .arg(&self.share)
            .args(["-s", "/dev/null", "-p", &self.port.to_string()])
            .args(["--option=client min protocol=SMB2"])
            .arg(format!("--user={}", self.username))
            .kill_on_drop(true);
        if !self.domain.is_empty() {
            command.arg(format!("--workgroup={}", self.domain));
        }
        command.args(["-c", action]);
        command
    }

    async fn run(&self, action: &str) -> Result<()> {
        let output = self
            .command(action)
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|e| format!("cannot run smbclient: {e}"))?;
        if !output.status.success() {
            return Err(smb_failure(&output, "smbclient failed").into());
        }
        Ok(())
    }
}

/// Names and times from `smbclient ls`, whose lines read
/// `  name  A  1234  Sat Dec  5 09:11:01 2026`. Our file names have no spaces.
fn smb_listing(text: &str) -> Vec<(String, SystemTime)> {
    text.lines()
        .filter_map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            let date = words.get(words.len().checked_sub(5)?..)?.join(" ");
            // smbclient prints the agent's local time; a few hours do not matter here.
            let time = jiff::civil::DateTime::strptime("%a %b %e %H:%M:%S %Y", &date)
                .ok()?
                .to_zoned(jiff::tz::TimeZone::UTC)
                .ok()?
                .timestamp();
            Some((words.first()?.to_string(), SystemTime::from(time)))
        })
        .collect()
}

/// The last line smbclient printed, which names the reason.
fn smb_failure(output: &std::process::Output, otherwise: &str) -> String {
    let mut said = String::from_utf8_lossy(&output.stdout).into_owned();
    said.push_str(&String::from_utf8_lossy(&output.stderr));
    format!("SMB: {}", said.trim().lines().last().unwrap_or(otherwise))
}

/// A file being written. It owns what it needs, so the pipeline can move it to a
/// blocking thread; the store must stay open until it is committed or aborted.
pub enum Sink {
    Object {
        writer: opendal::Writer,
        operator: Operator,
        key: String,
    },
    Ftp(Box<ftp::Upload>),
    Sftp {
        session: Arc<SftpSession>,
        file: Box<russh_sftp::client::fs::File>,
        part: String,
        path: String,
    },
    Smb {
        smb: Arc<Smb>,
        moving: Moving,
        child: Child,
        input: Option<ChildStdin>,
        path: String,
    },
}

impl Sink {
    pub async fn write(&mut self, data: Vec<u8>) -> Result<()> {
        match self {
            Sink::Object { writer, .. } => writer.write(data).await?,
            Sink::Ftp(upload) => upload.write(&data).await?,
            Sink::Sftp { file, .. } => file
                .write_all(&data)
                .await
                .map_err(|e| format!("SFTP upload stopped: {e}"))?,
            Sink::Smb {
                child,
                input,
                moving,
                ..
            } => {
                let pipe = input.as_mut().ok_or("the upload is closed")?;
                let wrote = tokio::select! {
                    wrote = pipe.write_all(&data) => wrote,
                    () = moving.stalled() => return Err(UPLOAD_STALLED.into()),
                };
                if let Err(e) = wrote {
                    // smbclient quit early (wrong share, no space, ...); its last line says why.
                    input.take();
                    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
                    if let Some(mut out) = child.stdout.take() {
                        out.read_to_end(&mut stdout).await?;
                    }
                    if let Some(mut err) = child.stderr.take() {
                        err.read_to_end(&mut stderr).await?;
                    }
                    let output = std::process::Output {
                        status: child.wait().await?,
                        stdout,
                        stderr,
                    };
                    return Err(smb_failure(&output, &format!("upload stopped: {e}")).into());
                }
            }
        }
        Ok(())
    }

    /// Makes the file visible under its name.
    pub async fn commit(self) -> Result<()> {
        match self {
            Sink::Object { mut writer, .. } => {
                writer.close().await?;
            }
            Sink::Ftp(upload) => upload.commit().await?,
            Sink::Sftp {
                session,
                mut file,
                part,
                path,
            } => {
                file.shutdown().await?;
                session
                    .rename(part, path)
                    .await
                    .map_err(|e| format!("SFTP cannot rename the file: {e}"))?;
            }
            Sink::Smb {
                smb,
                mut moving,
                child,
                input,
                path,
            } => {
                drop(input);
                // Dropping the wait kills smbclient (kill_on_drop).
                let output = tokio::select! {
                    output = child.wait_with_output() => output?,
                    () = moving.stalled() => return Err(UPLOAD_STALLED.into()),
                };
                if !output.status.success() {
                    return Err(smb_failure(&output, "the upload failed").into());
                }
                smb.run(&format!("rename \"{path}.part\" \"{path}\""))
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn abort(self) -> Result<()> {
        match self {
            Sink::Object {
                mut writer,
                operator,
                key,
            } => {
                // S3 forgets the parts; if it cannot, the partial file is removed.
                if writer.abort().await.is_err() {
                    operator.delete(&key).await?;
                }
            }
            Sink::Ftp(upload) => upload.abort().await?,
            Sink::Sftp {
                session,
                mut file,
                part,
                ..
            } => {
                let _ = file.shutdown().await;
                let _ = session.remove_file(part).await;
            }
            Sink::Smb {
                smb,
                mut child,
                input,
                path,
                ..
            } => {
                drop(input);
                let _ = child.kill().await;
                let _ = smb.run(&format!("del \"{path}.part\"")).await;
            }
        }
        Ok(())
    }
}

/// The sink of the backup pipeline: hashes and counts what is really stored.
pub struct Upload<'a> {
    sink: &'a mut Sink,
    handle: Handle,
    buffer: Vec<u8>,
    hasher: Sha256,
    progress: Progress,
}

impl<'a> Upload<'a> {
    pub fn new(sink: &'a mut Sink, handle: Handle, progress: Progress) -> Self {
        Self {
            sink,
            handle,
            buffer: Vec::with_capacity(PART),
            hasher: Sha256::new(),
            progress,
        }
    }

    fn send(&mut self) -> io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let part = std::mem::replace(&mut self.buffer, Vec::with_capacity(PART));
        self.hasher.update(&part);
        let length = part.len() as u64;
        self.handle
            .block_on(self.sink.write(part))
            .map_err(|e| io::Error::other(e.to_string()))?;
        self.progress.add(length);
        Ok(())
    }

    /// Sends the rest and returns the SHA-256; the caller commits the sink.
    pub fn finish(mut self) -> Result<String> {
        self.send()?;
        Ok(hex(self.hasher))
    }
}

impl Write for Upload<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let room = PART - self.buffer.len();
        let take = room.min(data.len());
        self.buffer.extend_from_slice(&data[..take]);
        if self.buffer.len() == PART {
            self.send()?;
        }
        Ok(take)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(()) // parts are sent when full, the rest on finish
    }
}

/// Whether smbclient still moves data (Linux). Its byte counters do not see socket reads,
/// but it wakes up for every packet that arrives and every write the server accepts.
pub struct Moving {
    pid: Option<u32>,
    seen: u64,
    since: tokio::time::Instant,
}

impl Moving {
    fn new(child: &Child) -> Self {
        Self {
            pid: child.id(),
            seen: 0,
            since: tokio::time::Instant::now(),
        }
    }

    /// Resolves once the process has not woken up for `ftp::STALL`; never where that
    /// cannot be read.
    async fn stalled(&mut self) {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            let counted = match self.pid {
                Some(pid) => tokio::fs::read_to_string(format!("/proc/{pid}/status"))
                    .await
                    .ok()
                    .and_then(|text| wakeups(&text)),
                None => None,
            };
            let Some(now) = counted else {
                return std::future::pending().await;
            };
            if now != self.seen {
                (self.seen, self.since) = (now, tokio::time::Instant::now());
            } else if self.since.elapsed() >= ftp::STALL {
                return;
            }
        }
    }
}

/// `voluntary_ctxt_switches` from `/proc/<pid>/status`.
fn wakeups(text: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        line.strip_prefix("voluntary_ctxt_switches:")?
            .trim()
            .parse()
            .ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wakeups_come_from_the_process_status() {
        let text =
            "Name:\tsmbclient\nvoluntary_ctxt_switches:\t1819\nnonvoluntary_ctxt_switches:\t4\n";
        assert_eq!(wakeups(text), Some(1819));
        assert_eq!(wakeups("Name:\tsmbclient\n"), None);
    }

    #[test]
    fn smb_listings_give_names_and_times() {
        let text = "  20261205-091101-455d8fb1.dump.zst.age.part      A 872415232  Sat Dec  5 09:11:01 2026\n\
                    \n\t\t62883840 blocks of size 1024. 1234 blocks available\n";
        let found = smb_listing(text);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, "20261205-091101-455d8fb1.dump.zst.age.part");
        let expected = "2026-12-05T09:11:01Z".parse::<jiff::Timestamp>().unwrap();
        assert_eq!(found[0].1, SystemTime::from(expected));
    }

    #[test]
    fn keys_stay_plain_relative_paths() {
        assert!(safe("prod/shop/2026-x.dump.zst.age").is_ok());
        for bad in [
            "",
            "/etc/passwd",
            "a/../b",
            "a//b",
            "a\"; del x",
            "a b",
            "-x",
        ] {
            assert!(safe(bad).is_err(), "{bad}");
        }
        assert_eq!(parents("a/b/c"), ["a", "a/b"]);
        assert_eq!(parents("/srv/x/file"), ["/srv", "/srv/x"]);
        assert!(parents("file").is_empty());
    }

    /// Building the client is not enough: a request must find an HTTP transport.
    #[tokio::test]
    async fn s3_requests_have_a_transport() {
        opendal::install_default();
        let secret = StorageSecret {
            endpoint: "http://127.0.0.1:1".into(),
            bucket: "b".into(),
            access_key: "a".into(),
            secret_key: "s".into(),
            ..Default::default()
        };
        let Store::Object(operator) = open(&secret, "x").await.unwrap() else {
            panic!("an S3 secret opens an object store");
        };
        let error = operator.stat("x").await.unwrap_err();
        assert!(
            !error.to_string().contains("transport is not installed"),
            "{error}"
        );
    }
}
