use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh_sftp::client::SftpSession;
use russh_sftp::client::error::Error as SftpProtocolError;
use russh_sftp::protocol::{FileAttributes, OpenFlags, StatusCode};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::entries::{
    FileEntryInfo, duplicate_name_indexed, format_permissions, join_remote_path,
    normalize_remote_path, parent_remote_path, sort_entries,
};
use crate::error::SftpError;

/// Chunk size used for streaming uploads and downloads (64 KiB).
pub const TRANSFER_CHUNK_SIZE: usize = 64 * 1024;

const PAUSE_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Destination {
    Vacant,
    File,
    Folder,
}

pub(crate) struct TransferOptions<'a> {
    pub cancel: &'a AtomicBool,
    pub pause: &'a AtomicBool,
    pub replace: bool,
}

/// High-level async SFTP client wrapping a `russh_sftp::client::SftpSession`.
///
/// Tracks `last_remote_dir` so that reconnecting a dropped SSH session can
/// restore the exact directory the user was browsing.
#[derive(Clone)]
pub struct SftpClient {
    session: Arc<SftpSession>,
    last_remote_dir: Arc<Mutex<String>>,
}

impl std::fmt::Debug for SftpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SftpClient")
            .field("last_remote_dir", &self.last_remote_dir())
            .finish()
    }
}

impl SftpClient {
    /// Initializes an `SftpClient` from any async bidirectional byte stream
    /// (for example, a `russh::ChannelStream` opened with the `"sftp"` subsystem).
    pub async fn from_stream<S>(stream: S) -> Result<Self, SftpError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let session = SftpSession::new(stream).await?;
        let initial_dir = session
            .canonicalize(".")
            .await
            .unwrap_or_else(|_| "/".to_string());
        Ok(Self {
            session: Arc::new(session),
            last_remote_dir: Arc::new(Mutex::new(initial_dir)),
        })
    }

    /// Returns the last successfully visited remote directory path.
    pub fn last_remote_dir(&self) -> String {
        self.last_remote_dir
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "/".to_string())
    }

    /// Updates the remembered remote directory path (e.g., before reconnect restore).
    pub fn set_last_remote_dir(&self, path: impl Into<String>) {
        if let Ok(mut guard) = self.last_remote_dir.lock() {
            *guard = path.into();
        }
    }

    /// Returns the preferred initial remote directory for a saved [`termledge_core::model::Host`],
    /// falling back to `"."` when none has been saved yet.
    pub fn initial_dir_for_host(host: &termledge_core::model::Host) -> &str {
        host.last_remote_dir
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(".")
    }

    /// Persists the client's `last_remote_dir` into `host.last_remote_dir`.
    pub fn save_last_dir_to_host(&self, host: &mut termledge_core::model::Host) {
        host.last_remote_dir = Some(self.last_remote_dir());
    }

    /// Returns a reference to the underlying `russh_sftp::client::SftpSession`.
    pub fn raw_session(&self) -> &Arc<SftpSession> {
        &self.session
    }

    /// Closes the underlying SFTP session cleanly.
    pub async fn close(&self) -> Result<(), SftpError> {
        self.session.close().await?;
        Ok(())
    }

    /// Resolves a remote path to its canonical absolute path on the server.
    pub async fn canonicalize(&self, path: &str) -> Result<String, SftpError> {
        let resolved = self.session.canonicalize(path).await?;
        Ok(resolved)
    }

    /// Queries metadata for a single remote path.
    pub async fn metadata(&self, path: &str) -> Result<FileEntryInfo, SftpError> {
        let attrs = self.session.metadata(path).await?;
        let normalized = normalize_remote_path(path);
        let name = normalized
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("/")
            .to_string();
        let is_dir = attrs.is_dir();
        let size = if is_dir { 0 } else { attrs.size.unwrap_or(0) };
        let modified_ts = attrs.mtime.map(i64::from).unwrap_or(0);
        let permissions = attrs
            .permissions
            .map(format_permissions)
            .unwrap_or_else(|| "-".to_string());

        Ok(FileEntryInfo {
            name,
            path: normalized,
            is_dir,
            size,
            modified_ts,
            permissions,
        })
    }

    /// Lists entries in `path`, updating `last_remote_dir` and sorting dirs-first then by name.
    ///
    /// Returns `(canonical_path, entries)`.
    pub async fn list_dir(&self, path: &str) -> Result<(String, Vec<FileEntryInfo>), SftpError> {
        let resolved = match self.session.canonicalize(path).await {
            Ok(canon) => canon,
            Err(_) => normalize_remote_path(path),
        };

        let read_dir = self.session.read_dir(&resolved).await?;
        let mut entries = Vec::new();

        for entry in read_dir {
            let name = entry.file_name();
            if name == "." || name == ".." {
                continue;
            }
            let attrs = entry.metadata();
            let is_dir = attrs.is_dir();
            let size = if is_dir { 0 } else { attrs.size.unwrap_or(0) };
            let modified_ts = attrs.mtime.map(i64::from).unwrap_or(0);
            let permissions = attrs
                .permissions
                .map(format_permissions)
                .unwrap_or_else(|| "-".to_string());

            entries.push(FileEntryInfo {
                path: join_remote_path(&resolved, &name),
                name,
                is_dir,
                size,
                modified_ts,
                permissions,
            });
        }

        sort_entries(&mut entries);
        self.set_last_remote_dir(&resolved);
        Ok((resolved, entries))
    }

    /// Creates a new directory at `path`.
    pub async fn mkdir(&self, path: &str) -> Result<(), SftpError> {
        self.session.create_dir(path).await?;
        Ok(())
    }

    /// Renames or moves a remote file or directory from `old_path` to `new_path`.
    pub async fn rename(&self, old_path: &str, new_path: &str) -> Result<(), SftpError> {
        self.session.rename(old_path, new_path).await?;
        Ok(())
    }

    /// Deletes a remote file or directory (recursively when `is_dir` is `true` and non-empty).
    pub async fn delete(&self, path: &str, is_dir: bool) -> Result<(), SftpError> {
        if !is_dir {
            self.session.remove_file(path).await?;
            return Ok(());
        }

        // Fast path for empty directories.
        if self.session.remove_dir(path).await.is_ok() {
            return Ok(());
        }

        // Recursive bottom-up removal for non-empty directories.
        let mut dirs_to_remove = vec![path.to_string()];
        let mut idx = 0;
        while idx < dirs_to_remove.len() {
            let current = dirs_to_remove[idx].clone();
            idx += 1;
            let entries = self.session.read_dir(&current).await?;
            for entry in entries {
                let name = entry.file_name();
                if name == "." || name == ".." {
                    continue;
                }
                let child_path = join_remote_path(&current, &name);
                if entry.metadata().is_dir() {
                    dirs_to_remove.push(child_path);
                } else {
                    self.session.remove_file(&child_path).await?;
                }
            }
        }

        for dir in dirs_to_remove.into_iter().rev() {
            self.session.remove_dir(&dir).await?;
        }
        Ok(())
    }

    /// Reads the full contents of a remote file into memory.
    pub async fn read_all(&self, remote_path: &str) -> Result<Vec<u8>, SftpError> {
        let data = self.session.read(remote_path).await?;
        Ok(data)
    }

    /// Writes `data` to `remote_path`, creating or truncating the remote file.
    pub async fn write_all(&self, remote_path: &str, data: &[u8]) -> Result<(), SftpError> {
        let idle = AtomicBool::new(false);
        self.upload_stream(
            data,
            data.len() as u64,
            remote_path,
            TransferOptions { cancel: &idle, pause: &idle, replace: true },
            |_, _| {},
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn remote_destination(&self, path: &str) -> Result<Destination, SftpError> {
        match self.session.symlink_metadata(path).await {
            Ok(meta) if meta.is_dir() => Ok(Destination::Folder),
            Ok(meta) if meta.is_symlink() => match self.session.metadata(path).await {
                Ok(target) if target.is_dir() => Ok(Destination::Folder),
                Ok(_) => Ok(Destination::File),
                Err(SftpProtocolError::Status(s)) if s.status_code == StatusCode::NoSuchFile => {
                    Ok(Destination::File)
                }
                Err(err) => Err(err.into()),
            },
            Ok(_) => Ok(Destination::File),
            Err(SftpProtocolError::Status(s)) if s.status_code == StatusCode::NoSuchFile => {
                Ok(Destination::Vacant)
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Duplicates a remote file (or recursively duplicates a directory) into a unique
    /// non-colliding sibling (`foo copy.ext`, `foo copy 2.ext`, ...), returning the new path.
    pub async fn duplicate(&self, path: &str, is_dir: bool) -> Result<String, SftpError> {
        let norm = normalize_remote_path(path);
        if norm == "/" || norm == "." {
            return Err(SftpError::InvalidPath(path.to_string()));
        }
        let parent =
            parent_remote_path(&norm).ok_or_else(|| SftpError::InvalidPath(path.to_string()))?;
        let name = norm
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| SftpError::InvalidPath(path.to_string()))?;

        let mut index = 1usize;
        let dest = loop {
            let candidate_name = duplicate_name_indexed(name, index);
            let candidate = join_remote_path(&parent, &candidate_name);
            match self.session.metadata(&candidate).await {
                Ok(_) => index += 1,
                Err(SftpProtocolError::Status(status))
                    if status.status_code == StatusCode::NoSuchFile =>
                {
                    break candidate;
                }
                Err(err) => return Err(SftpError::Protocol(err)),
            }
        };

        if !is_dir {
            self.copy_remote_file(&norm, &dest).await?;
            return Ok(dest);
        }

        self.session.create_dir(&dest).await?;
        let mut queue = VecDeque::new();
        queue.push_back((norm, dest.clone()));

        while let Some((src_dir, dst_dir)) = queue.pop_front() {
            let entries = self.session.read_dir(&src_dir).await?;
            for entry in entries {
                let child_name = entry.file_name();
                if child_name == "." || child_name == ".." {
                    continue;
                }
                let src_child = join_remote_path(&src_dir, &child_name);
                let dst_child = join_remote_path(&dst_dir, &child_name);
                if entry.metadata().is_dir() {
                    self.session.create_dir(&dst_child).await?;
                    queue.push_back((src_child, dst_child));
                } else {
                    self.copy_remote_file(&src_child, &dst_child).await?;
                }
            }
        }

        Ok(dest)
    }

    async fn copy_remote_file(&self, src: &str, dst: &str) -> Result<(), SftpError> {
        let mut src_file = self.session.open(src).await?;
        let mut dst_file = self.session.create(dst).await?;
        let mut buf = vec![0u8; TRANSFER_CHUNK_SIZE];
        loop {
            let n = src_file.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            dst_file.write_all(&buf[..n]).await?;
        }
        dst_file.close().await?;
        src_file.close().await?;
        Ok(())
    }

    /// Streams a local file to `remote_path` in 64 KiB chunks, honoring `cancel` and `pause`
    /// flags and reporting `(transferred, total)` bytes via `on_progress`.
    pub async fn upload_file<F>(
        &self,
        local_path: &Path,
        remote_path: &str,
        cancel: Arc<AtomicBool>,
        pause: Arc<AtomicBool>,
        on_progress: F,
    ) -> Result<u64, SftpError>
    where
        F: FnMut(u64, u64) + Send,
    {
        self.upload_with_options(
            local_path,
            remote_path,
            TransferOptions { cancel: &cancel, pause: &pause, replace: true },
            on_progress,
        )
        .await
    }

    pub(crate) async fn upload_with_options(
        &self,
        local_path: &Path,
        remote_path: &str,
        options: TransferOptions<'_>,
        on_progress: impl FnMut(u64, u64) + Send,
    ) -> Result<u64, SftpError> {
        check_cancel_and_pause(options.cancel, options.pause).await?;
        let local = tokio::fs::File::open(local_path).await?;
        let total = if is_virtual_path(local_path) {
            0
        } else {
            local.metadata().await?.len()
        };
        self.upload_stream(local, total, remote_path, options, on_progress)
            .await
    }

    async fn upload_stream(
        &self,
        mut source: impl AsyncRead + Unpin,
        total: u64,
        destination: &str,
        options: TransferOptions<'_>,
        on_progress: impl FnMut(u64, u64),
    ) -> Result<u64, SftpError> {
        let TransferOptions { cancel, pause, replace } = options;
        // Stage beside the destination so a failed rename never requires removing the original.
        let mut attrs = FileAttributes::empty();
        let resolved;
        let destination = if replace {
            match self.session.metadata(destination).await {
                Ok(existing) => {
                    attrs.permissions = existing.permissions.map(|mode| mode & 0o777);
                    // Resolve an existing link before replacing the file it points to.
                    resolved = self.session.canonicalize(destination).await?;
                    resolved.as_str()
                }
                Err(SftpProtocolError::Status(s)) if s.status_code == StatusCode::NoSuchFile => {
                    destination
                }
                Err(err) => return Err(err.into()),
            }
        } else {
            destination
        };
        let parent = destination.rfind('/').map_or("", |i| &destination[..=i]);
        let temp = format!("{parent}.termledge-{}.part", uuid::Uuid::new_v4());
        let mut file = self
            .session
            .open_with_flags_and_attributes(
                &temp,
                OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
                attrs,
            )
            .await?;
        let result = async {
            let copied = copy_stream(
                &mut source,
                &mut file,
                Some(total),
                cancel,
                pause,
                on_progress,
            )
            .await;
            let closed = file.close().await;
            let count = copied?;
            closed?;
            // SFTP v3 RENAME refuses an existing target, unlike the POSIX extension.
            if !replace && self.remote_destination(destination).await? != Destination::Vacant {
                return Err(SftpError::Other("Destination already exists".into()));
            }
            check_cancel_and_pause(cancel, pause).await?;
            if !replace || !self.session.posix_rename(&temp, destination).await? {
                self.session.rename(&temp, destination).await?;
            }
            Ok(count)
        }
        .await;
        if result.is_err()
            && let Err(err) = self.session.remove_file(&temp).await
        {
            tracing::warn!(%err, "Could not remove incomplete SFTP upload");
        }
        result
    }

    /// Streams a remote file to `local_path` in 64 KiB chunks, honoring `cancel` and `pause`
    /// flags and reporting `(transferred, total)` bytes via `on_progress`.
    pub async fn download_file<F>(
        &self,
        remote_path: &str,
        local_path: &Path,
        cancel: Arc<AtomicBool>,
        pause: Arc<AtomicBool>,
        on_progress: F,
    ) -> Result<u64, SftpError>
    where
        F: FnMut(u64, u64) + Send,
    {
        self.download_with_options(
            remote_path,
            local_path,
            TransferOptions { cancel: &cancel, pause: &pause, replace: true },
            on_progress,
        )
        .await
    }

    pub(crate) async fn download_with_options(
        &self,
        remote_path: &str,
        local_path: &Path,
        options: TransferOptions<'_>,
        on_progress: impl FnMut(u64, u64) + Send,
    ) -> Result<u64, SftpError> {
        let TransferOptions { cancel, pause, replace } = options;
        check_cancel_and_pause(cancel, pause).await?;

        let mut remote_file = self.session.open(remote_path).await?;
        let total = if is_virtual_path(Path::new(remote_path)) {
            None
        } else {
            match remote_file.metadata().await {
                Ok(meta) => meta.size,
                Err(_) => self
                    .session
                    .metadata(remote_path)
                    .await
                    .ok()
                    .and_then(|m| m.size),
            }
        };
        let resolved;
        let local_path = match tokio::fs::symlink_metadata(local_path).await {
            Ok(_) if !replace => return Err(SftpError::Other("Destination already exists".into())),
            Ok(meta) if meta.is_symlink() => {
                resolved = tokio::fs::canonicalize(local_path).await?;
                resolved.as_path()
            }
            Ok(_) => local_path,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => local_path,
            Err(err) => return Err(err.into()),
        };
        let parent = local_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        tokio::fs::create_dir_all(parent).await?;
        let permissions = match tokio::fs::metadata(local_path).await {
            Ok(meta) => Some(meta.permissions()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };
        let mut builder = tempfile::Builder::new();
        builder.prefix(".termledge-");
        #[cfg(unix)]
        if permissions.is_none() {
            use std::os::unix::fs::PermissionsExt;
            // Use the same creation mode and umask as File::create for new downloads.
            builder.permissions(std::fs::Permissions::from_mode(0o666));
        }
        let (file, temp) = builder.tempfile_in(parent)?.into_parts();
        let mut local = tokio::fs::File::from_std(file);
        let copied = copy_stream(
            &mut remote_file,
            &mut local,
            total,
            cancel,
            pause,
            on_progress,
        )
        .await;
        // Drain outstanding writes before TempPath can remove a cancelled download.
        let flushed = local.flush().await;
        drop(local);
        let closed = remote_file.close().await;
        let transferred = copied?;
        flushed?;
        closed?;
        if let Some(mode) = permissions {
            tokio::fs::set_permissions(&temp, mode).await?;
        }
        check_cancel_and_pause(cancel, pause).await?;
        if replace {
            temp.persist(local_path)
        } else {
            temp.persist_noclobber(local_path)
        }
        .map_err(|err| err.error)?;
        Ok(transferred)
    }
}

// Linux virtual files can report zero or a page size unrelated to their contents.
fn is_virtual_path(path: &Path) -> bool {
    path.starts_with("/proc") || path.starts_with("/sys")
}

async fn copy_stream(
    source: &mut (impl AsyncRead + Unpin),
    destination: &mut (impl AsyncWrite + Unpin),
    total: Option<u64>,
    cancel: &AtomicBool,
    pause: &AtomicBool,
    mut on_progress: impl FnMut(u64, u64),
) -> Result<u64, SftpError> {
    let mut buf = vec![0u8; TRANSFER_CHUNK_SIZE];
    let mut transferred = 0;
    on_progress(0, total.unwrap_or(0));
    loop {
        check_cancel_and_pause(cancel, pause).await?;
        let n = source.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        destination.write_all(&buf[..n]).await?;
        transferred += n as u64;
        on_progress(transferred, total.unwrap_or(0).max(transferred));
    }
    if total.is_some_and(|expected| transferred < expected) {
        return Err(SftpError::Other(
            "Source ended before its advertised size".into(),
        ));
    }
    Ok(transferred)
}

async fn check_cancel_and_pause(cancel: &AtomicBool, pause: &AtomicBool) -> Result<(), SftpError> {
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(SftpError::Cancelled);
        }
        if !pause.load(Ordering::Relaxed) {
            return Ok(());
        }
        tokio::time::sleep(PAUSE_POLL_INTERVAL).await;
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::HashMap;
    use std::fs::OpenOptions;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use russh_sftp::protocol::{
        Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, SftpHandle, SftpString, Status,
        StatusCode, Version,
    };

    use super::SftpClient;

    struct OpenDirState {
        entries: Vec<File>,
        sent: bool,
    }

    /// Minimal local-directory-backed SFTP v3 server for unit tests.
    pub(crate) struct LocalTestSftpServer {
        root: PathBuf,
        next_handle: u64,
        open_files: HashMap<String, std::fs::File>,
        open_dirs: HashMap<String, OpenDirState>,
        chunk_delay: Duration,
    }

    impl LocalTestSftpServer {
        pub(crate) fn new(root: PathBuf, chunk_delay: Duration) -> Self {
            Self {
                root,
                next_handle: 1,
                open_files: HashMap::new(),
                open_dirs: HashMap::new(),
                chunk_delay,
            }
        }

        fn alloc_handle(&mut self) -> String {
            let id = self.next_handle;
            self.next_handle += 1;
            format!("h{id}")
        }

        fn resolve_fs_path(&self, remote_path: &str) -> PathBuf {
            let trimmed = remote_path.trim_start_matches('/');
            if trimmed.is_empty() || trimmed == "." {
                self.root.clone()
            } else {
                self.root.join(trimmed)
            }
        }

        fn ok_status(id: u32) -> Status {
            Status {
                id,
                status_code: StatusCode::Ok,
                error_message: "Ok".to_string(),
                language_tag: "en-US".to_string(),
            }
        }

        fn map_io_err(err: std::io::Error) -> StatusCode {
            match err.kind() {
                std::io::ErrorKind::NotFound => StatusCode::NoSuchFile,
                std::io::ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
                _ => StatusCode::Failure,
            }
        }
    }

    impl russh_sftp::server::Handler for LocalTestSftpServer {
        type Error = StatusCode;

        fn unimplemented(&self) -> Self::Error {
            StatusCode::OpUnsupported
        }

        async fn init(
            &mut self,
            _version: u32,
            _extensions: HashMap<String, String>,
        ) -> Result<Version, Self::Error> {
            Ok(Version::new())
        }

        async fn realpath(&mut self, id: u32, path: SftpString) -> Result<Name, Self::Error> {
            let normalized = if path.is_empty() || path == "." {
                "/".to_string()
            } else {
                crate::entries::normalize_remote_path(&path)
            };
            Ok(Name {
                id,
                files: vec![File::dummy(normalized)],
            })
        }

        async fn opendir(&mut self, id: u32, path: SftpString) -> Result<Handle, Self::Error> {
            let fs_path = self.resolve_fs_path(&path);
            let rd = std::fs::read_dir(&fs_path).map_err(Self::map_io_err)?;
            let mut entries = Vec::new();
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let meta = entry.metadata().map_err(Self::map_io_err)?;
                let attrs = FileAttributes::from(&meta);
                entries.push(File::new(name, attrs));
            }
            let handle = self.alloc_handle();
            self.open_dirs.insert(
                handle.clone(),
                OpenDirState {
                    entries,
                    sent: false,
                },
            );
            Ok(Handle {
                id,
                handle: handle.into(),
            })
        }

        async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, Self::Error> {
            let key = String::from_utf8_lossy(handle.as_bytes()).into_owned();
            let state = self.open_dirs.get_mut(&key).ok_or(StatusCode::Failure)?;
            if state.sent {
                return Err(StatusCode::Eof);
            }
            state.sent = true;
            Ok(Name {
                id,
                files: std::mem::take(&mut state.entries),
            })
        }

        async fn open(
            &mut self,
            id: u32,
            filename: SftpString,
            pflags: OpenFlags,
            _attrs: FileAttributes,
        ) -> Result<Handle, Self::Error> {
            let fs_path = self.resolve_fs_path(&filename);
            if pflags.contains(OpenFlags::CREATE)
                && let Some(parent) = fs_path.parent()
            {
                let _ = std::fs::create_dir_all(parent);
            }
            let file = OpenOptions::new()
                .read(pflags.contains(OpenFlags::READ))
                .write(pflags.contains(OpenFlags::WRITE))
                .create(pflags.contains(OpenFlags::CREATE))
                .create_new(pflags.contains(OpenFlags::EXCLUDE))
                .truncate(pflags.contains(OpenFlags::TRUNCATE))
                .open(&fs_path)
                .map_err(Self::map_io_err)?;
            let handle = self.alloc_handle();
            self.open_files.insert(handle.clone(), file);
            Ok(Handle {
                id,
                handle: handle.into(),
            })
        }

        async fn read(
            &mut self,
            id: u32,
            handle: SftpHandle,
            offset: u64,
            len: u32,
        ) -> Result<Data, Self::Error> {
            if !self.chunk_delay.is_zero() {
                tokio::time::sleep(self.chunk_delay).await;
            }
            let key = String::from_utf8_lossy(handle.as_bytes()).into_owned();
            let file = self.open_files.get_mut(&key).ok_or(StatusCode::Failure)?;
            file.seek(SeekFrom::Start(offset))
                .map_err(Self::map_io_err)?;
            let mut buf = vec![0u8; len as usize];
            let n = file.read(&mut buf).map_err(Self::map_io_err)?;
            if n == 0 {
                return Err(StatusCode::Eof);
            }
            buf.truncate(n);
            Ok(Data { id, data: buf })
        }

        async fn write(
            &mut self,
            id: u32,
            handle: SftpHandle,
            offset: u64,
            data: Vec<u8>,
        ) -> Result<Status, Self::Error> {
            if !self.chunk_delay.is_zero() {
                tokio::time::sleep(self.chunk_delay).await;
            }
            let key = String::from_utf8_lossy(handle.as_bytes()).into_owned();
            let file = self.open_files.get_mut(&key).ok_or(StatusCode::Failure)?;
            file.seek(SeekFrom::Start(offset))
                .map_err(Self::map_io_err)?;
            file.write_all(&data).map_err(Self::map_io_err)?;
            file.flush().map_err(Self::map_io_err)?;
            Ok(Self::ok_status(id))
        }

        async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
            let key = String::from_utf8_lossy(handle.as_bytes()).into_owned();
            self.open_files.remove(&key);
            self.open_dirs.remove(&key);
            Ok(Self::ok_status(id))
        }

        async fn stat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
            let fs_path = self.resolve_fs_path(&path);
            let meta = std::fs::metadata(&fs_path).map_err(Self::map_io_err)?;
            Ok(Attrs {
                id,
                attrs: FileAttributes::from(&meta),
            })
        }

        async fn lstat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
            let meta = std::fs::symlink_metadata(self.resolve_fs_path(&path))
                .map_err(Self::map_io_err)?;
            Ok(Attrs { id, attrs: FileAttributes::from(&meta) })
        }

        async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Result<Attrs, Self::Error> {
            let key = String::from_utf8_lossy(handle.as_bytes()).into_owned();
            let file = self.open_files.get(&key).ok_or(StatusCode::Failure)?;
            let meta = file.metadata().map_err(Self::map_io_err)?;
            Ok(Attrs {
                id,
                attrs: FileAttributes::from(&meta),
            })
        }

        async fn mkdir(
            &mut self,
            id: u32,
            path: SftpString,
            _attrs: FileAttributes,
        ) -> Result<Status, Self::Error> {
            let fs_path = self.resolve_fs_path(&path);
            std::fs::create_dir(&fs_path).map_err(Self::map_io_err)?;
            Ok(Self::ok_status(id))
        }

        async fn rmdir(&mut self, id: u32, path: SftpString) -> Result<Status, Self::Error> {
            let fs_path = self.resolve_fs_path(&path);
            std::fs::remove_dir(&fs_path).map_err(Self::map_io_err)?;
            Ok(Self::ok_status(id))
        }

        async fn remove(&mut self, id: u32, filename: SftpString) -> Result<Status, Self::Error> {
            let fs_path = self.resolve_fs_path(&filename);
            std::fs::remove_file(&fs_path).map_err(Self::map_io_err)?;
            Ok(Self::ok_status(id))
        }

        async fn rename(
            &mut self,
            id: u32,
            oldpath: SftpString,
            newpath: SftpString,
        ) -> Result<Status, Self::Error> {
            let from = self.resolve_fs_path(&oldpath);
            let to = self.resolve_fs_path(&newpath);
            std::fs::rename(&from, &to).map_err(Self::map_io_err)?;
            Ok(Self::ok_status(id))
        }
    }

    pub(crate) async fn spawn_test_client(root: &Path, chunk_delay: Duration) -> SftpClient {
        let (client_stream, server_stream) = tokio::io::duplex(512 * 1024);
        let server = LocalTestSftpServer::new(root.to_path_buf(), chunk_delay);
        russh_sftp::server::run(server_stream, server).await;
        SftpClient::from_stream(client_stream)
            .await
            .expect("create SftpClient over duplex")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use tempfile::TempDir;

    #[tokio::test]
    async fn test_sftp_client_crud_and_last_dir() {
        let remote_root = TempDir::new().unwrap();
        let client = test_support::spawn_test_client(remote_root.path(), Duration::ZERO).await;

        assert_eq!(client.last_remote_dir(), "/");

        client.mkdir("/docs").await.unwrap();
        client.write_all("/docs/hello.txt", b"hello sftp").await.unwrap();
        assert_eq!(client.read_all("/docs/hello.txt").await.unwrap(), b"hello sftp");

        let (resolved, entries) = client.list_dir("/docs").await.unwrap();
        assert_eq!(resolved, "/docs");
        assert_eq!(client.last_remote_dir(), "/docs");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "hello.txt");
        assert_eq!(entries[0].size, 10);

        client
            .rename("/docs/hello.txt", "/docs/renamed.txt")
            .await
            .unwrap();
        assert_eq!(
            client.read_all("/docs/renamed.txt").await.unwrap(),
            b"hello sftp"
        );

        // Delete non-empty directory recursively
        client.delete("/docs", true).await.unwrap();
        assert!(!remote_root.path().join("docs").exists());
    }

    #[tokio::test]
    async fn cancellation_preserves_both_destinations_and_cleans_up_staging_files() {
        let remote = TempDir::new().unwrap();
        let local = TempDir::new().unwrap();
        let client = test_support::spawn_test_client(remote.path(), Duration::ZERO).await;
        let src = vec![7; TRANSFER_CHUNK_SIZE * 3];
        let local_path = local.path().join("data");
        let remote_path = remote.path().join("data");
        let cancel = Arc::new(AtomicBool::new(false));
        let pause = Arc::new(AtomicBool::new(false));
        for upload in [false, true] {
            let (from, to) = if upload {
                (&local_path, &remote_path)
            } else {
                (&remote_path, &local_path)
            };
            std::fs::write(from, &src).unwrap();
            std::fs::write(to, b"original").unwrap();
            cancel.store(false, Ordering::Relaxed);
            let stop = |n, _| cancel.store(n > 0, Ordering::Relaxed);
            let result = if upload {
                client
                    .upload_file(from, "/data", cancel.clone(), pause.clone(), stop)
                    .await
            } else {
                client
                    .download_file("/data", to, cancel.clone(), pause.clone(), stop)
                    .await
            };
            assert!(matches!(result, Err(SftpError::Cancelled)));
            assert_eq!(std::fs::read(to).unwrap(), b"original");
            assert_eq!(std::fs::read_dir(to.parent().unwrap()).unwrap().count(), 1);
        }
        client.write_all("/data", b"replacement").await.unwrap();
        assert_eq!(std::fs::read(remote_path).unwrap(), b"replacement");
    }

    #[tokio::test]
    async fn new_transfers_preserve_files_created_while_streaming() {
        let remote = TempDir::new().unwrap();
        let local = TempDir::new().unwrap();
        let client = test_support::spawn_test_client(remote.path(), Duration::ZERO).await;
        let idle = AtomicBool::new(false);
        for upload in [false, true] {
            let (src, dst) = if upload {
                (local.path().join("src"), remote.path().join("dst"))
            } else {
                (remote.path().join("src"), local.path().join("dst"))
            };
            std::fs::write(&src, b"incoming").unwrap();
            let options = TransferOptions { cancel: &idle, pause: &idle, replace: false };
            let create_target = |done: u64, _: u64| {
                if done == 0 {
                    std::fs::write(&dst, b"created during transfer").unwrap();
                }
            };
            let result = if upload {
                client.upload_with_options(&src, "/dst", options, create_target).await
            } else {
                client.download_with_options("/src", &dst, options, create_target).await
            };
            assert!(result.is_err());
            assert_eq!(std::fs::read(dst).unwrap(), b"created during transfer");
        }
    }

    #[tokio::test]
    async fn growing_sources_can_exceed_the_initial_size() {
        let idle = AtomicBool::new(false);
        for size in [0, 3] {
            let mut output = Vec::new();
            let copied = copy_stream(
                &mut &b"appended"[..],
                &mut output,
                Some(size),
                &idle,
                &idle,
                |done, total| assert!(done <= total),
            )
            .await
            .unwrap();
            assert_eq!(copied, 8);
            assert_eq!(output, b"appended");
        }
    }

    #[tokio::test]
    async fn virtual_files_have_no_fixed_download_length() {
        let remote = TempDir::new().unwrap();
        let local = TempDir::new().unwrap();
        let client = test_support::spawn_test_client(remote.path(), Duration::ZERO).await;
        let idle = Arc::new(AtomicBool::new(false));
        for path in ["/proc/status", "/sys/state"] {
            client.write_all(path, b"active").await.unwrap();
            let target = local.path().join("data");
            let mut progress = Vec::new();
            client
                .download_file(path, &target, idle.clone(), idle.clone(), |done, total| {
                    progress.push((done, total))
                })
                .await
                .unwrap();
            assert_eq!(progress.first(), Some(&(0, 0)));
            assert_eq!(std::fs::read(target).unwrap(), b"active");
        }
        assert!(!is_virtual_path(Path::new("/system/logs")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn downloads_use_the_umask_for_new_files_and_preserve_existing_modes() {
        use std::os::unix::fs::PermissionsExt;
        let remote = TempDir::new().unwrap();
        let local = TempDir::new().unwrap();
        let client = test_support::spawn_test_client(remote.path(), Duration::ZERO).await;
        std::fs::write(remote.path().join("file"), b"new data").unwrap();
        let normal = local.path().join("normal");
        let target = local.path().join("download");
        std::fs::write(&normal, b"").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let idle = Arc::new(AtomicBool::new(false));
        for expected in [mode(&normal), 0o640] {
            client
                .download_file("/file", &target, idle.clone(), idle.clone(), |_, _| {})
                .await
                .unwrap();
            assert_eq!(mode(&target), expected);
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
    }

    #[tokio::test]
    async fn incomplete_upload_does_not_replace_existing_content() {
        let remote = TempDir::new().unwrap();
        let client = test_support::spawn_test_client(remote.path(), Duration::ZERO).await;
        let path = remote.path().join("data");
        std::fs::write(&path, b"original").unwrap();
        let idle = AtomicBool::new(false);
        let result = client
            .upload_stream(
                &b"short"[..],
                30,
                "/data",
                TransferOptions { cancel: &idle, pause: &idle, replace: true },
                |_, _| {},
            )
            .await;
        assert!(result.is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"original");
        assert_eq!(std::fs::read_dir(remote.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn download_replaces_the_target_without_destroying_a_symlink() {
        let remote = TempDir::new().unwrap();
        let local = TempDir::new().unwrap();
        let client = test_support::spawn_test_client(remote.path(), Duration::ZERO).await;
        let path = local.path().join("target");
        let link = local.path().join("link");
        std::fs::write(remote.path().join("file"), b"new").unwrap();
        std::fs::write(&path, b"old").unwrap();
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let idle = Arc::new(AtomicBool::new(false));
        client
            .download_file("/file", &link, idle.clone(), idle, |_, _| {})
            .await
            .unwrap();
        assert!(link.is_symlink());
        assert_eq!(std::fs::read(path).unwrap(), b"new");
    }

    #[tokio::test]
    async fn test_sftp_streaming_upload_and_download() {
        let remote_root = TempDir::new().unwrap();
        let local_root = TempDir::new().unwrap();
        let client = test_support::spawn_test_client(remote_root.path(), Duration::ZERO).await;

        // 200 KiB payload (> 3 chunks of 64 KiB)
        let payload: Vec<u8> = (0..200_000).map(|i| (i % 251) as u8).collect();
        let src_file = local_root.path().join("upload.bin");
        std::fs::write(&src_file, &payload).unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let pause = Arc::new(AtomicBool::new(false));
        let last_seen = Arc::new(AtomicU64::new(0));
        let last_seen_cb = Arc::clone(&last_seen);

        let uploaded = client
            .upload_file(
                &src_file,
                "/upload.bin",
                Arc::clone(&cancel),
                Arc::clone(&pause),
                move |done, total| {
                    assert!(done <= total);
                    last_seen_cb.store(done, Ordering::Relaxed);
                },
            )
            .await
            .unwrap();

        assert_eq!(uploaded, payload.len() as u64);
        assert_eq!(last_seen.load(Ordering::Relaxed), payload.len() as u64);

        let dst_file = local_root.path().join("download.bin");
        let downloaded = client
            .download_file(
                "/upload.bin",
                &dst_file,
                cancel,
                pause,
                |_done, _total| {},
            )
            .await
            .unwrap();

        assert_eq!(downloaded, payload.len() as u64);
        assert_eq!(std::fs::read(&dst_file).unwrap(), payload);
    }

    #[tokio::test]
    async fn test_sftp_duplicate_file_dir_and_collisions() {
        let remote_root = TempDir::new().unwrap();
        let client = test_support::spawn_test_client(remote_root.path(), Duration::ZERO).await;

        client.mkdir("/etc").await.unwrap();
        client
            .write_all("/etc/nginx.conf", b"worker_processes auto;")
            .await
            .unwrap();

        let dup1 = client.duplicate("/etc/nginx.conf", false).await.unwrap();
        assert_eq!(dup1, "/etc/nginx copy.conf");
        assert_eq!(
            client.read_all(&dup1).await.unwrap(),
            b"worker_processes auto;"
        );

        let dup2 = client.duplicate("/etc/nginx.conf", false).await.unwrap();
        assert_eq!(dup2, "/etc/nginx copy 2.conf");
        assert_eq!(
            client.read_all(&dup2).await.unwrap(),
            b"worker_processes auto;"
        );

        // Recursive directory duplicate + collision increment
        client.mkdir("/etc/sites").await.unwrap();
        client.mkdir("/etc/sites/enabled").await.unwrap();
        client
            .write_all("/etc/sites/default.conf", b"default")
            .await
            .unwrap();
        client
            .write_all("/etc/sites/enabled/app.conf", b"app")
            .await
            .unwrap();

        let dir_dup1 = client.duplicate("/etc/sites", true).await.unwrap();
        assert_eq!(dir_dup1, "/etc/sites copy");
        assert_eq!(
            client
                .read_all("/etc/sites copy/default.conf")
                .await
                .unwrap(),
            b"default"
        );
        assert_eq!(
            client
                .read_all("/etc/sites copy/enabled/app.conf")
                .await
                .unwrap(),
            b"app"
        );

        let dir_dup2 = client.duplicate("/etc/sites", true).await.unwrap();
        assert_eq!(dir_dup2, "/etc/sites copy 2");
        assert_eq!(
            client
                .read_all("/etc/sites copy 2/enabled/app.conf")
                .await
                .unwrap(),
            b"app"
        );
    }
}
