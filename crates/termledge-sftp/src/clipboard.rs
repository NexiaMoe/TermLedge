//! Image staging needs SSH_FXP_MKDIR with permissions in the original request.
//! The high-level SFTP client only exposes mkdir with server defaults.
use crate::SftpError;
use russh_sftp::client::RawSftpSession;
use russh_sftp::client::error::Error;
use russh_sftp::protocol::{FileAttributes, OpenFlags, SftpHandle, StatusCode};
use std::collections::VecDeque;
use tokio::io::{AsyncRead, AsyncWrite};

pub struct ImageSession(RawSftpSession);

pub struct RemoteImage {
    dir: String,
    path: String,
    handle: SftpHandle,
}

fn permissions(mode: u32) -> FileAttributes {
    FileAttributes {
        permissions: Some(mode),
        ..FileAttributes::empty()
    }
}

impl ImageSession {
    pub async fn connect(
        stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    ) -> Result<Self, SftpError> {
        let session = RawSftpSession::new(stream);
        session.init().await?;
        Ok(Self(session))
    }

    pub async fn is_alive(&self) -> bool {
        self.0.lstat("/tmp").await.is_ok()
    }

    pub async fn create(&self) -> Result<RemoteImage, SftpError> {
        let dir = format!("/tmp/termledge-{}", uuid::Uuid::new_v4().simple());
        self.0.mkdir(dir.as_str(), permissions(0o700)).await?;
        let path = format!("{dir}/clipboard.png");
        // Only a successful exclusive open gives us ownership of the file.
        // Wait for the reply before allowing cancellation of the upload.
        let opened = async {
            let attrs = self.0.lstat(dir.as_str()).await?.attrs;
            if !attrs.is_dir() || attrs.permissions.map(|m| m & 0o777) != Some(0o700) {
                return Err(SftpError::Other(
                    "The temporary folder is not private.".into(),
                ));
            }
            let opened = self
                .0
                .open(
                    path.as_str(),
                    OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
                    permissions(0o600),
                )
                .await;
            // On timeout the server may have created an empty file before
            // the reply was lost. Never unlink on an explicit refusal.
            if matches!(opened, Err(Error::Timeout))
                && let Err(err) = self.0.remove(path.as_str()).await
                && !matches!(&err, Error::Status(s) if s.status_code == StatusCode::NoSuchFile)
            {
                tracing::warn!(%err, "Could not remove timed-out image file");
            }
            Ok(opened?.handle)
        }
        .await;
        match opened {
            Ok(handle) => Ok(RemoteImage { dir, path, handle }),
            Err(err) => {
                if let Err(cleanup) = self.0.rmdir(dir.as_str()).await {
                    tracing::warn!(%cleanup, "Could not remove unused image directory");
                }
                Err(err)
            }
        }
    }

    pub async fn upload(&self, file: &RemoteImage, png: &[u8]) -> Result<(), SftpError> {
        let attrs = self.0.fstat(&file.handle).await?.attrs;
        if !attrs.is_regular() || attrs.permissions.map(|m| m & 0o777) != Some(0o600) {
            return Err(SftpError::Other(
                "The temporary file is not private.".into(),
            ));
        }
        // Pipeline a bounded number of requests on high-latency connections.
        const CHUNK: usize = 32 * 1024;
        let mut pending = VecDeque::new();
        for (i, data) in png.chunks(CHUNK).enumerate() {
            pending.push_back(
                self.0
                    .write_nowait(&file.handle, (i * CHUNK) as u64, data)?,
            );
            if pending.len() == 16 {
                pending.pop_front().unwrap().await?;
            }
        }
        for ack in pending {
            ack.await?;
        }
        Ok(())
    }

    pub async fn close(&self, file: &RemoteImage) -> Result<String, SftpError> {
        self.0.close(&file.handle).await?;
        Ok(file.path.clone())
    }

    pub async fn remove(&self, file: &RemoteImage) -> Result<(), SftpError> {
        // Never recursively remove unexpected contents. A retry may find
        // the file already gone if the channel closed before the reply.
        for result in [
            self.0.remove(file.path.as_str()).await,
            self.0.rmdir(file.dir.as_str()).await,
        ] {
            match result {
                Ok(_) => (),
                Err(Error::Status(s)) if s.status_code == StatusCode::NoSuchFile => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
}
