//! Uploads over FTP and FTPS. OpenDAL closes the data connection without reading what the
//! server sent on it (TLS 1.3 session tickets), so large files are cut off, and a cancelled
//! upload leaves its temporary file behind. Everything else about FTP goes through OpenDAL.

use std::{sync::Arc, time::Duration};

use suppaftp::{
    tokio::{AsyncDataStream, AsyncRustlsConnector, AsyncRustlsFtpStream, AsyncRustlsStream},
    tokio_rustls::{
        TlsConnector,
        rustls::{ClientConfig, RootCertStore},
    },
    types::FileType,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::Result;

/// How long a transfer may make no progress before it counts as broken.
pub const STALL: Duration = Duration::from_secs(60);

pub struct Login {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
}

impl Login {
    async fn connect(&self) -> Result<AsyncRustlsFtpStream> {
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        let config = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = AsyncRustlsConnector::from(TlsConnector::from(Arc::new(config)));
        let mut ftp = AsyncRustlsFtpStream::connect(format!("{}:{}", self.host, self.port))
            .await
            .map_err(failed)?;
        if self.tls {
            ftp = ftp
                .into_secure(connector, &self.host)
                .await
                .map_err(failed)?;
        }
        ftp.login(&self.username, &self.password)
            .await
            .map_err(failed)?;
        ftp.transfer_type(FileType::Binary).await.map_err(failed)?;
        Ok(ftp)
    }
}

fn failed(error: suppaftp::FtpError) -> String {
    format!("FTP: {error}")
}

pub struct Upload {
    login: Arc<Login>,
    ftp: AsyncRustlsFtpStream,
    data: AsyncDataStream<AsyncRustlsStream>,
    part: String,
    path: String,
}

impl Upload {
    /// Writes to `<path>.part`; `folders` are made first, outermost first.
    pub async fn start(login: Arc<Login>, folders: &[String], path: String) -> Result<Self> {
        let part = format!("{path}.part");
        // Over TLS the data connection is secured before the server's answer is read, so
        // a refused file would wait for a handshake that never comes.
        let opened = tokio::time::timeout(Duration::from_secs(60), async {
            let mut ftp = login.connect().await?;
            for folder in folders {
                // Fails when it exists; a real problem shows when the file is created.
                let _ = ftp.mkdir(folder).await;
            }
            let data = ftp.put_with_stream(&part).await.map_err(failed)?;
            Ok::<_, Box<dyn std::error::Error>>((ftp, data))
        })
        .await
        .map_err(|_| {
            format!("FTP: the server did not open {part} for writing: check that the folder exists and the user may write in it")
        })?;
        let (ftp, data) = opened?;
        Ok(Self {
            login,
            ftp,
            data,
            part,
            path,
        })
    }

    pub async fn write(&mut self, bytes: &[u8]) -> Result<()> {
        // A silently dropped link would otherwise wait for the kernel, about 15 minutes.
        // Small pieces, so a slow link that still moves is not taken for a dead one.
        for piece in bytes.chunks(64 * 1024) {
            tokio::time::timeout(STALL, self.data.write_all(piece))
                .await
                .map_err(|_| "FTP upload stopped: the server took no data for 60 seconds")?
                .map_err(|e| format!("FTP upload stopped: {e}"))?;
        }
        Ok(())
    }

    pub async fn commit(mut self) -> Result<()> {
        self.data.shutdown().await?;
        // Read until the server closes: closing with unread data would reset the connection.
        let mut rest = [0; 1024];
        let _ = tokio::time::timeout(Duration::from_secs(60), async {
            while matches!(self.data.read(&mut rest).await, Ok(n) if n > 0) {}
        })
        .await;
        drop(self.data);
        // The stream is closed already; this reads the server's verdict on the transfer.
        tokio::time::timeout(STALL, self.ftp.finalize_put_stream(tokio::io::sink()))
            .await
            .map_err(|_| "FTP: the server did not confirm the upload within 60 seconds")?
            .map_err(failed)?;
        self.ftp
            .rename(&self.part, &self.path)
            .await
            .map_err(failed)?;
        let _ = self.ftp.quit().await;
        Ok(())
    }

    /// On a new connection: this one still waits for the end of the transfer.
    pub async fn abort(self) -> Result<()> {
        drop(self.data);
        drop(self.ftp);
        let mut ftp = self.login.connect().await?;
        ftp.rm(&self.part).await.map_err(failed)?;
        let _ = ftp.quit().await;
        Ok(())
    }
}
