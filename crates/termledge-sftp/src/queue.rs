use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use russh_sftp::client::SftpSession;
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle;
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::client::{Destination, SftpClient, TransferOptions};
use crate::entries::duplicate_name_indexed;
use crate::error::SftpError;

/// Direction of a background file transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferDirection {
    Upload,
    Download,
}

pub struct TransferRequest {
    pub client: SftpClient,
    pub direction: TransferDirection,
    pub local_path: PathBuf,
    pub remote_path: String,
}

impl TransferRequest {
    async fn destination(&self) -> Result<Destination, SftpError> {
        match self.direction {
            TransferDirection::Upload => self.client.remote_destination(&self.remote_path).await,
            TransferDirection::Download => match tokio::fs::symlink_metadata(&self.local_path).await {
                Ok(meta) if meta.is_dir() => Ok(Destination::Folder),
                Ok(meta) if meta.is_symlink() => match tokio::fs::metadata(&self.local_path).await {
                    Ok(target) if target.is_dir() => Ok(Destination::Folder),
                    Ok(_) => Ok(Destination::File),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Destination::File),
                    Err(e) => Err(e.into()),
                },
                Ok(_) => Ok(Destination::File),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Destination::Vacant),
                Err(e) => Err(e.into()),
            },
        }
    }

    pub fn destination_name(&self) -> String {
        match self.direction {
            TransferDirection::Upload => filename_from_remote(&self.remote_path),
            TransferDirection::Download => filename_from_local(&self.local_path),
        }
    }

    /// Check the actual destination, not a potentially stale directory listing.
    pub async fn prepare(
        &mut self,
        queue: &TransferQueue,
        keep_both: bool,
    ) -> Result<Destination, SftpError> {
        if !keep_both {
            return self.destination().await;
        }
        let name = self.destination_name();
        let mut index = 1;
        loop {
            let candidate = duplicate_name_indexed(&name, index);
            match self.direction {
                TransferDirection::Upload => {
                    let start = self.remote_path.rfind('/').map_or(0, |i| i + 1);
                    self.remote_path.replace_range(start.., &candidate);
                }
                TransferDirection::Download => self.local_path.set_file_name(candidate),
            }
            // Staged files don't occupy their final names until the transfer completes.
            if !queue.is_pending(self) && self.destination().await? == Destination::Vacant {
                return Ok(Destination::Vacant);
            }
            index += 1;
        }
    }
}

/// Lifecycle state of a queued transfer task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferStatus {
    Queued,
    Active,
    Paused,
    Done,
    Error,
}

/// Immutable snapshot of a transfer task for UI rendering and inspection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TransferTaskSnapshot {
    pub id: String,
    pub filename: String,
    pub local_path: String,
    pub remote_path: String,
    pub direction: TransferDirection,
    pub transferred: u64,
    pub total: u64,
    pub bytes_per_sec: f64,
    pub status: TransferStatus,
    pub error: Option<String>,
}

struct TransferEntry {
    snapshot: TransferTaskSnapshot,
    session: Weak<SftpSession>,
    cancel_flag: Arc<AtomicBool>,
    pause_flag: Arc<AtomicBool>,
    started: bool,
    last_sample_at: Option<Instant>,
    last_sample_bytes: u64,
}

type ChangeCallback = Arc<dyn Fn() + Send + Sync>;

struct TransferQueueInner {
    max_concurrent: usize,
    semaphore: Arc<Semaphore>,
    tasks: Mutex<Vec<TransferEntry>>,
    on_change: Mutex<Option<ChangeCallback>>,
    runtime_handle: Mutex<Option<Handle>>,
}

impl TransferQueueInner {
    fn notify_change(&self) {
        let cb = self.on_change.lock().ok().and_then(|g| g.clone());
        if let Some(cb) = cb {
            cb();
        }
    }

    fn resolve_handle(&self) -> Handle {
        if let Ok(guard) = self.runtime_handle.lock()
            && let Some(ref handle) = *guard
        {
            return handle.clone();
        }
        Handle::current()
    }
}

/// Thread-safe background transfer manager with configurable concurrency.
#[derive(Clone)]
pub struct TransferQueue {
    inner: Arc<TransferQueueInner>,
}

impl std::fmt::Debug for TransferQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferQueue")
            .field("max_concurrent", &self.inner.max_concurrent)
            .field("task_count", &self.snapshots().len())
            .finish()
    }
}

impl TransferQueue {
    /// Creates a new `TransferQueue` allowing up to `max_concurrent` active transfers
    /// (minimum 1).
    pub fn new(max_concurrent: usize) -> Self {
        let max_concurrent = max_concurrent.max(1);
        Self {
            inner: Arc::new(TransferQueueInner {
                max_concurrent,
                semaphore: Arc::new(Semaphore::new(max_concurrent)),
                tasks: Mutex::new(Vec::new()),
                on_change: Mutex::new(None),
                runtime_handle: Mutex::new(Handle::try_current().ok()),
            }),
        }
    }

    /// Creates a new `TransferQueue` pinned to a specific Tokio runtime `Handle`
    /// (useful when enqueuing from non-Tokio UI threads).
    pub fn with_handle(max_concurrent: usize, handle: Handle) -> Self {
        let queue = Self::new(max_concurrent);
        if let Ok(mut guard) = queue.inner.runtime_handle.lock() {
            *guard = Some(handle);
        }
        queue
    }

    /// Sets or replaces the callback invoked whenever any transfer's state changes.
    pub fn set_on_change<F>(&self, callback: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        if let Ok(mut guard) = self.inner.on_change.lock() {
            *guard = Some(Arc::new(callback));
        }
    }

    /// Returns the configured maximum number of concurrent transfers.
    pub fn max_concurrent(&self) -> usize {
        self.inner.max_concurrent
    }

    fn is_pending(&self, request: &TransferRequest) -> bool {
        let tasks = self.inner.tasks.lock().expect("transfer queue lock");
        tasks.iter().any(|entry| {
            let task = &entry.snapshot;
            task.direction == request.direction
                && matches!(task.status, TransferStatus::Queued | TransferStatus::Active | TransferStatus::Paused)
                && match request.direction {
                    TransferDirection::Upload => {
                        entry.session.as_ptr() == Arc::as_ptr(request.client.raw_session())
                            && task.remote_path == request.remote_path
                    }
                    TransferDirection::Download => Path::new(&task.local_path) == request.local_path,
                }
        })
    }

    /// Enqueues an upload from `local_path` to `remote_path` and returns the task ID.
    pub fn enqueue_upload(
        &self,
        client: SftpClient,
        local_path: impl Into<PathBuf>,
        remote_path: impl Into<String>,
    ) -> String {
        self.enqueue(
            TransferRequest {
                client,
                direction: TransferDirection::Upload,
                local_path: local_path.into(),
                remote_path: remote_path.into(),
            },
            true,
        )
    }

    /// Enqueues a download from `remote_path` to `local_path` and returns the task ID.
    pub fn enqueue_download(
        &self,
        client: SftpClient,
        remote_path: impl Into<String>,
        local_path: impl Into<PathBuf>,
    ) -> String {
        self.enqueue(
            TransferRequest {
                client,
                direction: TransferDirection::Download,
                local_path: local_path.into(),
                remote_path: remote_path.into(),
            },
            true,
        )
    }

    pub fn enqueue(&self, request: TransferRequest, replace: bool) -> String {
        let id = Uuid::new_v4().to_string();
        let direction = request.direction;
        let filename = if replace {
            match direction {
                TransferDirection::Upload => filename_from_local(&request.local_path),
                TransferDirection::Download => filename_from_remote(&request.remote_path),
            }
        } else {
            request.destination_name()
        };
        let total = if direction == TransferDirection::Upload {
            std::fs::metadata(&request.local_path).map(|m| m.len()).unwrap_or(0)
        } else {
            0
        };

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let pause_flag = Arc::new(AtomicBool::new(false));

        let entry = TransferEntry {
            session: Arc::downgrade(request.client.raw_session()),
            snapshot: TransferTaskSnapshot {
                id: id.clone(),
                filename,
                local_path: request.local_path.to_string_lossy().into_owned(),
                remote_path: request.remote_path.clone(),
                direction,
                transferred: 0,
                total,
                bytes_per_sec: 0.0,
                status: TransferStatus::Queued,
                error: None,
            },
            cancel_flag: Arc::clone(&cancel_flag),
            pause_flag: Arc::clone(&pause_flag),
            started: false,
            last_sample_at: None,
            last_sample_bytes: 0,
        };

        if let Ok(mut guard) = self.inner.tasks.lock() {
            guard.push(entry);
        }
        self.inner.notify_change();

        let inner = Arc::clone(&self.inner);
        let task_id = id.clone();
        let handle = inner.resolve_handle();

        handle.spawn(async move {
            run_transfer_task(inner, task_id, request, replace, cancel_flag, pause_flag).await;
        });

        id
    }

    /// Pauses a `Queued` or `Active` transfer. Returns `true` if the task state changed.
    pub fn pause(&self, id: &str) -> bool {
        let changed = {
            let Ok(mut guard) = self.inner.tasks.lock() else {
                return false;
            };
            if let Some(entry) = guard.iter_mut().find(|e| e.snapshot.id == id) {
                match entry.snapshot.status {
                    TransferStatus::Queued | TransferStatus::Active => {
                        entry.pause_flag.store(true, Ordering::Relaxed);
                        entry.snapshot.status = TransferStatus::Paused;
                        entry.snapshot.bytes_per_sec = 0.0;
                        true
                    }
                    _ => false,
                }
            } else {
                false
            }
        };
        if changed {
            self.inner.notify_change();
        }
        changed
    }

    /// Resumes a `Paused` transfer. Returns `true` if the task state changed.
    pub fn resume(&self, id: &str) -> bool {
        let changed = {
            let Ok(mut guard) = self.inner.tasks.lock() else {
                return false;
            };
            if let Some(entry) = guard.iter_mut().find(|e| e.snapshot.id == id) {
                if entry.snapshot.status == TransferStatus::Paused {
                    entry.pause_flag.store(false, Ordering::Relaxed);
                    entry.snapshot.status = if entry.started {
                        TransferStatus::Active
                    } else {
                        TransferStatus::Queued
                    };
                    entry.last_sample_at = Some(Instant::now());
                    entry.last_sample_bytes = entry.snapshot.transferred;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if changed {
            self.inner.notify_change();
        }
        changed
    }

    /// Cancels a `Queued`, `Active`, or `Paused` transfer. Returns `true` if the task was cancelled.
    pub fn cancel(&self, id: &str) -> bool {
        let changed = {
            let Ok(mut guard) = self.inner.tasks.lock() else {
                return false;
            };
            if let Some(entry) = guard.iter_mut().find(|e| e.snapshot.id == id) {
                match entry.snapshot.status {
                    TransferStatus::Queued | TransferStatus::Active | TransferStatus::Paused => {
                        entry.cancel_flag.store(true, Ordering::Relaxed);
                        entry.pause_flag.store(false, Ordering::Relaxed);
                        entry.snapshot.status = TransferStatus::Error;
                        entry.snapshot.error = Some("Cancelled".to_string());
                        entry.snapshot.bytes_per_sec = 0.0;
                        true
                    }
                    _ => false,
                }
            } else {
                false
            }
        };
        if changed {
            self.inner.notify_change();
        }
        changed
    }

    /// Removes all finished (`Done` or `Error`) transfers from the queue and returns how many
    /// entries were removed.
    pub fn clear_completed(&self) -> usize {
        let removed = {
            let Ok(mut guard) = self.inner.tasks.lock() else {
                return 0;
            };
            let before = guard.len();
            guard.retain(|entry| {
                !matches!(
                    entry.snapshot.status,
                    TransferStatus::Done | TransferStatus::Error
                )
            });
            before.saturating_sub(guard.len())
        };
        if removed > 0 {
            self.inner.notify_change();
        }
        removed
    }

    /// Returns snapshots of all tracked transfers in insertion order.
    pub fn snapshots(&self) -> Vec<TransferTaskSnapshot> {
        self.inner
            .tasks
            .lock()
            .map(|guard| guard.iter().map(|e| e.snapshot.clone()).collect())
            .unwrap_or_default()
    }

    /// Returns a snapshot for a single transfer task ID, if present.
    pub fn snapshot(&self, id: &str) -> Option<TransferTaskSnapshot> {
        self.inner.tasks.lock().ok().and_then(|guard| {
            guard
                .iter()
                .find(|e| e.snapshot.id == id)
                .map(|e| e.snapshot.clone())
        })
    }

    /// Returns the number of currently active transfers.
    pub fn active_count(&self) -> usize {
        self.inner
            .tasks
            .lock()
            .map(|guard| {
                guard
                    .iter()
                    .filter(|e| e.snapshot.status == TransferStatus::Active)
                    .count()
            })
            .unwrap_or(0)
    }
}

async fn run_transfer_task(
    inner: Arc<TransferQueueInner>,
    task_id: String,
    request: TransferRequest,
    replace: bool,
    cancel_flag: Arc<AtomicBool>,
    pause_flag: Arc<AtomicBool>,
) {
    let Ok(_permit) = inner.semaphore.clone().acquire_owned().await else {
        return;
    };

    if cancel_flag.load(Ordering::Relaxed) {
        return;
    }

    // Mark task started and active (unless paused before acquiring permit).
    {
        if let Ok(mut guard) = inner.tasks.lock()
            && let Some(entry) = guard.iter_mut().find(|e| e.snapshot.id == task_id)
        {
            entry.started = true;
            entry.last_sample_at = Some(Instant::now());
            entry.last_sample_bytes = 0;
            if !pause_flag.load(Ordering::Relaxed) && !cancel_flag.load(Ordering::Relaxed) {
                entry.snapshot.status = TransferStatus::Active;
            }
        }
    }
    inner.notify_change();

    let inner_progress = Arc::clone(&inner);
    let id_progress = task_id.clone();
    let pause_progress = Arc::clone(&pause_flag);
    let cancel_progress = Arc::clone(&cancel_flag);

    let on_progress = move |transferred: u64, total: u64| {
        let now = Instant::now();
        let mut updated = false;
        if let Ok(mut guard) = inner_progress.tasks.lock()
            && let Some(entry) = guard.iter_mut().find(|e| e.snapshot.id == id_progress)
        {
            entry.snapshot.transferred = transferred;
            entry.snapshot.total = total;

            if !pause_progress.load(Ordering::Relaxed) && !cancel_progress.load(Ordering::Relaxed) {
                entry.snapshot.status = TransferStatus::Active;
                if let Some(prev_at) = entry.last_sample_at {
                    let dt = now.duration_since(prev_at).as_secs_f64();
                    if dt >= 0.05 {
                        let delta_bytes = transferred.saturating_sub(entry.last_sample_bytes);
                        let inst_speed = delta_bytes as f64 / dt;
                        entry.snapshot.bytes_per_sec = if entry.snapshot.bytes_per_sec > 0.0 {
                            entry.snapshot.bytes_per_sec * 0.4 + inst_speed * 0.6
                        } else {
                            inst_speed
                        };
                        entry.last_sample_at = Some(now);
                        entry.last_sample_bytes = transferred;
                    }
                } else {
                    entry.last_sample_at = Some(now);
                    entry.last_sample_bytes = transferred;
                }
            }
            updated = true;
        }
        if updated {
            inner_progress.notify_change();
        }
    };

    let TransferRequest { client, direction, local_path, remote_path } = request;
    let options = TransferOptions { cancel: &cancel_flag, pause: &pause_flag, replace };
    let result = match direction {
        TransferDirection::Upload => {
            client.upload_with_options(&local_path, &remote_path, options, on_progress).await
        }
        TransferDirection::Download => {
            client.download_with_options(&remote_path, &local_path, options, on_progress).await
        }
    };

    {
        if let Ok(mut guard) = inner.tasks.lock()
            && let Some(entry) = guard.iter_mut().find(|e| e.snapshot.id == task_id)
        {
            entry.snapshot.bytes_per_sec = 0.0;
            match result {
                Ok(bytes) => {
                    entry.snapshot.transferred = bytes;
                    if entry.snapshot.total < bytes {
                        entry.snapshot.total = bytes;
                    }
                    entry.snapshot.status = TransferStatus::Done;
                    entry.snapshot.error = None;
                }
                Err(SftpError::Cancelled) => {
                    entry.snapshot.status = TransferStatus::Error;
                    entry.snapshot.error = Some("Cancelled".to_string());
                }
                Err(err) => {
                    entry.snapshot.status = TransferStatus::Error;
                    entry.snapshot.error = Some(err.to_string());
                }
            }
        }
    }
    inner.notify_change();
}

fn filename_from_local(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn filename_from_remote(path: &str) -> String {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(path)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;
    use tempfile::TempDir;

    use crate::client::test_support::spawn_test_client;

    async fn wait_until<F>(timeout: Duration, mut cond: F) -> bool
    where
        F: FnMut() -> bool,
    {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if cond() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        cond()
    }

    #[tokio::test]
    async fn keep_both_skips_files_and_folders_in_each_destination() {
        let remote = TempDir::new().unwrap();
        let local = TempDir::new().unwrap();
        let client = spawn_test_client(remote.path(), Duration::ZERO).await;
        let queue = TransferQueue::new(1);
        for direction in [TransferDirection::Upload, TransferDirection::Download] {
            let (from, to, name, copy, expected) = match direction {
                TransferDirection::Upload => (local.path(), remote.path(), ".env", ".env copy", ".env copy 2"),
                TransferDirection::Download => (remote.path(), local.path(), "a.txt", "a copy.txt", "a copy 2.txt"),
            };
            std::fs::write(from.join(name), b"new").unwrap();
            std::fs::write(to.join(name), b"original").unwrap();
            std::fs::create_dir(to.join(copy)).unwrap();
            let mut request = TransferRequest {
                client: client.clone(),
                direction,
                local_path: local.path().join(name),
                remote_path: format!("/{name}"),
            };
            assert_eq!(request.prepare(&queue, false).await.unwrap(), Destination::File);
            assert_eq!(request.prepare(&queue, true).await.unwrap(), Destination::Vacant);
            assert_eq!(request.destination_name(), expected);
            let id = queue.enqueue(request, false);
            assert!(wait_until(Duration::from_secs(2), || {
                queue.snapshot(&id).is_some_and(|s| s.status == TransferStatus::Done)
            }).await);
            assert_eq!(std::fs::read(to.join(name)).unwrap(), b"original");
            assert_eq!(std::fs::read(to.join(expected)).unwrap(), b"new");
        }
    }

    #[tokio::test]
    async fn keep_both_skips_pending_destinations() {
        let remote = TempDir::new().unwrap();
        let local = TempDir::new().unwrap();
        let client = spawn_test_client(remote.path(), Duration::ZERO).await;
        let queue = TransferQueue::new(1);
        let _permit = queue.inner.semaphore.acquire().await.unwrap();
        for direction in [TransferDirection::Upload, TransferDirection::Download] {
            let request = || TransferRequest {
                client: client.clone(),
                direction,
                local_path: local.path().join("report.txt"),
                remote_path: "/report.txt".into(),
            };
            let mut first = request();
            first.prepare(&queue, true).await.unwrap();
            let id = queue.enqueue(first, false);
            assert!(queue.pause(&id));
            let mut next = request();
            next.prepare(&queue, true).await.unwrap();
            assert_eq!(next.destination_name(), "report copy 2.txt");
            assert!(queue.cancel(&id));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn links_to_directories_never_offer_file_replacement() {
        let remote = TempDir::new().unwrap();
        let local = TempDir::new().unwrap();
        let client = spawn_test_client(remote.path(), Duration::ZERO).await;
        for dir in [local.path(), remote.path()] {
            std::fs::create_dir(dir.join("folder")).unwrap();
            std::os::unix::fs::symlink("folder", dir.join("link")).unwrap();
        }
        for direction in [TransferDirection::Upload, TransferDirection::Download] {
            let request = TransferRequest {
                client: client.clone(),
                direction,
                local_path: local.path().join("link"),
                remote_path: "/link".into(),
            };
            assert_eq!(request.destination().await.unwrap(), Destination::Folder);
        }
    }

    #[tokio::test]
    async fn test_transfer_queue_pause_resume_cancel_and_clear() {
        let remote_root = TempDir::new().unwrap();
        let local_root = TempDir::new().unwrap();
        // 25 ms delay per chunk so we can reliably observe Active/Paused transitions.
        let client =
            spawn_test_client(remote_root.path(), Duration::from_millis(25)).await;

        let queue = TransferQueue::new(2);
        let change_count = Arc::new(AtomicUsize::new(0));
        let change_count_cb = Arc::clone(&change_count);
        queue.set_on_change(move || {
            change_count_cb.fetch_add(1, Ordering::Relaxed);
        });

        // 256 KiB -> 4 chunks (~100ms+ per transfer)
        let payload = vec![0xABu8; 256 * 1024];
        let src_a = local_root.path().join("a.bin");
        let src_b = local_root.path().join("b.bin");
        std::fs::write(&src_a, &payload).unwrap();
        std::fs::write(&src_b, &payload).unwrap();

        let id_a = queue.enqueue_upload(client.clone(), src_a, "/a.bin");
        let id_b = queue.enqueue_upload(client.clone(), src_b, "/b.bin");

        // Wait until task A starts transferring
        assert!(
            wait_until(Duration::from_secs(3), || {
                queue
                    .snapshot(&id_a)
                    .is_some_and(|s| s.status == TransferStatus::Active)
            })
            .await
        );

        // Pause task A and cancel task B
        assert!(queue.pause(&id_a));
        assert_eq!(queue.snapshot(&id_a).unwrap().status, TransferStatus::Paused);
        assert!(queue.cancel(&id_b));
        assert_eq!(queue.snapshot(&id_b).unwrap().status, TransferStatus::Error);
        assert_eq!(
            queue.snapshot(&id_b).unwrap().error.as_deref(),
            Some("Cancelled")
        );

        // Ensure A stays paused while sleeping briefly
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(queue.snapshot(&id_a).unwrap().status, TransferStatus::Paused);

        // Resume A and wait for completion
        assert!(queue.resume(&id_a));
        assert!(
            wait_until(Duration::from_secs(5), || {
                queue
                    .snapshot(&id_a)
                    .is_some_and(|s| s.status == TransferStatus::Done)
            })
            .await
        );

        assert_eq!(std::fs::read(remote_root.path().join("a.bin")).unwrap(), payload);
        assert!(change_count.load(Ordering::Relaxed) > 0);

        // Clear completed removes both Done and Error (Cancelled) tasks
        let cleared = queue.clear_completed();
        assert_eq!(cleared, 2);
        assert!(queue.snapshots().is_empty());
    }

    #[tokio::test]
    async fn test_transfer_queue_concurrency_limit() {
        let remote_root = TempDir::new().unwrap();
        let local_root = TempDir::new().unwrap();
        let client =
            spawn_test_client(remote_root.path(), Duration::from_millis(20)).await;

        let queue = TransferQueue::new(2);
        assert_eq!(queue.max_concurrent(), 2);

        let max_observed_active = Arc::new(AtomicUsize::new(0));
        let queue_for_cb = queue.clone();
        let max_observed_cb = Arc::clone(&max_observed_active);
        queue.set_on_change(move || {
            let active = queue_for_cb.active_count();
            max_observed_cb.fetch_max(active, Ordering::Relaxed);
        });

        let payload = vec![0x55u8; 192 * 1024];
        let mut ids = Vec::new();
        for i in 0..4 {
            let p = local_root.path().join(format!("file_{i}.bin"));
            std::fs::write(&p, &payload).unwrap();
            ids.push(queue.enqueue_upload(client.clone(), p, format!("/file_{i}.bin")));
        }

        // Wait for all 4 transfers to finish
        assert!(
            wait_until(Duration::from_secs(10), || {
                ids.iter().all(|id| {
                    queue
                        .snapshot(id)
                        .is_some_and(|s| s.status == TransferStatus::Done)
                })
            })
            .await
        );

        let observed = max_observed_active.load(Ordering::Relaxed);
        assert!(
            (1..=2).contains(&observed),
            "expected max observed active transfers <= 2, got {observed}"
        );

        // Test download as well
        let dl_path = local_root.path().join("downloaded.bin");
        let dl_id = queue.enqueue_download(client.clone(), "/file_0.bin", dl_path.clone());
        assert!(
            wait_until(Duration::from_secs(5), || {
                queue
                    .snapshot(&dl_id)
                    .is_some_and(|s| s.status == TransferStatus::Done)
            })
            .await
        );
        assert_eq!(std::fs::read(&dl_path).unwrap(), payload);
    }
}
