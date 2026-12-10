use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tempfile::TempDir;
use tokio::runtime::Handle;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::client::SftpClient;
use crate::entries::normalize_remote_path;
use crate::error::SftpError;

/// Status events emitted by [`RemoteEditManager`] when remote files are opened or auto-saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteEditEvent {
    Opened {
        session_id: String,
        remote_path: String,
        local_path: PathBuf,
    },
    Uploading {
        session_id: String,
        remote_path: String,
    },
    Saved {
        session_id: String,
        remote_path: String,
        bytes: usize,
    },
    Error {
        session_id: String,
        remote_path: String,
        message: String,
    },
}

struct TrackedEdit {
    session_id: String,
    remote_path: String,
    client: SftpClient,
    last_synced_bytes: Vec<u8>,
    last_dispatched_bytes: Vec<u8>,
}

type EventCallback = Arc<dyn Fn(RemoteEditEvent) + Send + Sync>;

/// Downloads remote files into an isolated temporary directory, optionally opens them in the
/// system's default editor, watches for local saves via `notify::RecommendedWatcher`, and
/// automatically re-uploads modified bytes back over SFTP.
pub struct RemoteEditManager {
    _temp_dir: TempDir,
    temp_root: PathBuf,
    _watcher: RecommendedWatcher,
    entries: Arc<Mutex<HashMap<PathBuf, TrackedEdit>>>,
    runtime_handle: Arc<Mutex<Option<Handle>>>,
    on_event: EventCallback,
    launch_editor: bool,
}

impl std::fmt::Debug for RemoteEditManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.entries.lock().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("RemoteEditManager")
            .field("temp_root", &self.temp_root)
            .field("launch_editor", &self.launch_editor)
            .field("tracked_files", &count)
            .finish()
    }
}

impl RemoteEditManager {
    /// Creates a new `RemoteEditManager`.
    ///
    /// Set `launch_editor` to `true` in GUI applications to open downloaded files with
    /// `open::that_detached`, or `false` in headless environments and tests.
    pub fn new<F>(launch_editor: bool, on_event: F) -> Result<Self, SftpError>
    where
        F: Fn(RemoteEditEvent) + Send + Sync + 'static,
    {
        Self::build(launch_editor, Handle::try_current().ok(), Arc::new(on_event))
    }

    /// Creates a new `RemoteEditManager` explicitly bound to a Tokio runtime `Handle`.
    pub fn with_handle<F>(
        launch_editor: bool,
        handle: Handle,
        on_event: F,
    ) -> Result<Self, SftpError>
    where
        F: Fn(RemoteEditEvent) + Send + Sync + 'static,
    {
        Self::build(launch_editor, Some(handle), Arc::new(on_event))
    }

    fn build(
        launch_editor: bool,
        initial_handle: Option<Handle>,
        on_event: EventCallback,
    ) -> Result<Self, SftpError> {
        let temp_dir = tempfile::Builder::new()
            .prefix("termledge-edit-")
            .tempdir()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                temp_dir.path(),
                std::fs::Permissions::from_mode(0o700),
            );
        }
        let temp_root = std::fs::canonicalize(temp_dir.path())
            .unwrap_or_else(|_| temp_dir.path().to_path_buf());

        let entries: Arc<Mutex<HashMap<PathBuf, TrackedEdit>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let runtime_handle = Arc::new(Mutex::new(initial_handle));

        let entries_cb = Arc::clone(&entries);
        let handle_cb = Arc::clone(&runtime_handle);
        let event_cb = Arc::clone(&on_event);

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            match res {
                Ok(event) => handle_fs_event(event, &entries_cb, &handle_cb, &event_cb),
                Err(err) => warn!("remote edit watcher error: {err}"),
            }
        })?;

        watcher.watch(&temp_root, RecursiveMode::Recursive)?;

        Ok(Self {
            _temp_dir: temp_dir,
            temp_root,
            _watcher: watcher,
            entries,
            runtime_handle,
            on_event,
            launch_editor,
        })
    }

    /// Returns the canonical root path of the temporary editing directory.
    pub fn temp_dir_path(&self) -> &Path {
        &self.temp_root
    }

    /// Downloads `remote_path` into the watched temp directory, starts tracking local saves
    /// for `(session_id, remote_path)`, and optionally launches the external editor.
    pub async fn open_remote_file(
        &self,
        session_id: impl Into<String>,
        client: SftpClient,
        remote_path: impl Into<String>,
    ) -> Result<PathBuf, SftpError> {
        // Ensure the watcher has a valid Tokio handle for async re-uploads.
        if let Ok(mut guard) = self.runtime_handle.lock()
            && guard.is_none()
        {
            *guard = Some(Handle::current());
        }

        let session_id = session_id.into();
        let remote_path = normalize_remote_path(&remote_path.into());

        // If already tracked for this session & path, refresh its client and reuse the local path.
        if let Some(existing_path) = self.find_existing_local_path(&session_id, &remote_path, &client)
        {
            if self.launch_editor {
                open::that_detached(&existing_path)
                    .map_err(|e| SftpError::Open(e.to_string()))?;
            }
            return Ok(existing_path);
        }

        let initial_bytes = client.read_all(&remote_path).await?;
        let filename = sanitize_filename(&remote_path);
        let slot_dir = self.temp_root.join(Uuid::new_v4().simple().to_string());
        tokio::fs::create_dir_all(&slot_dir).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&slot_dir, std::fs::Permissions::from_mode(0o700));
        }
        let local_path = slot_dir.join(filename);
        tokio::fs::write(&local_path, &initial_bytes).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&local_path, std::fs::Permissions::from_mode(0o600));
        }

        let canonical_local = std::fs::canonicalize(&local_path).unwrap_or(local_path);

        {
            if let Ok(mut guard) = self.entries.lock() {
                guard.insert(
                    canonical_local.clone(),
                    TrackedEdit {
                        session_id: session_id.clone(),
                        remote_path: remote_path.clone(),
                        client,
                        last_synced_bytes: initial_bytes.clone(),
                        last_dispatched_bytes: initial_bytes,
                    },
                );
            }
        }

        if self.launch_editor {
            open::that_detached(&canonical_local).map_err(|e| SftpError::Open(e.to_string()))?;
        }

        (self.on_event)(RemoteEditEvent::Opened {
            session_id,
            remote_path,
            local_path: canonical_local.clone(),
        });

        Ok(canonical_local)
    }

    fn find_existing_local_path(
        &self,
        session_id: &str,
        remote_path: &str,
        client: &SftpClient,
    ) -> Option<PathBuf> {
        let mut guard = self.entries.lock().ok()?;
        for (local_path, entry) in guard.iter_mut() {
            if entry.session_id == session_id && entry.remote_path == remote_path {
                entry.client = client.clone();
                return Some(local_path.clone());
            }
        }
        None
    }

    /// Replaces the `SftpClient` for all tracked remote-edit files belonging to `session_id`
    /// (for example after an SSH auto-reconnect).
    pub fn update_session_client(&self, session_id: &str, client: SftpClient) {
        if let Ok(mut guard) = self.entries.lock() {
            for entry in guard.values_mut() {
                if entry.session_id == session_id {
                    entry.client = client.clone();
                }
            }
        }
    }

    /// Returns the set of remote paths currently being edited for `session_id`
    /// so the UI can display an `Editing` badge on matching remote rows.
    pub fn editing_remote_paths(&self, session_id: &str) -> HashSet<String> {
        self.entries
            .lock()
            .map(|guard| {
                guard
                    .values()
                    .filter(|entry| entry.session_id == session_id)
                    .map(|entry| entry.remote_path.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Stops tracking a specific `(session_id, remote_path)` pair and removes its temp copy.
    pub fn stop_editing(&self, session_id: &str, remote_path: &str) -> bool {
        let target = normalize_remote_path(remote_path);
        let removed_path = {
            let Ok(mut guard) = self.entries.lock() else {
                return false;
            };
            let found = guard
                .iter()
                .find(|(_, entry)| entry.session_id == session_id && entry.remote_path == target)
                .map(|(path, _)| path.clone());
            if let Some(path) = found {
                guard.remove(&path);
                Some(path)
            } else {
                None
            }
        };

        if let Some(path) = removed_path {
            let _ = std::fs::remove_file(&path);
            if let Some(parent) = path.parent()
                && parent != self.temp_root
            {
                let _ = std::fs::remove_dir(parent);
            }
            true
        } else {
            false
        }
    }

    /// Stops tracking all remote-edited files associated with `session_id`.
    pub fn close_session(&self, session_id: &str) {
        let removed_paths: Vec<PathBuf> = {
            let Ok(mut guard) = self.entries.lock() else {
                return;
            };
            let keys: Vec<PathBuf> = guard
                .iter()
                .filter(|(_, entry)| entry.session_id == session_id)
                .map(|(path, _)| path.clone())
                .collect();
            for k in &keys {
                guard.remove(k);
            }
            keys
        };

        for path in removed_paths {
            let _ = std::fs::remove_file(&path);
            if let Some(parent) = path.parent()
                && parent != self.temp_root
            {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }
}

fn handle_fs_event(
    event: Event,
    entries: &Arc<Mutex<HashMap<PathBuf, TrackedEdit>>>,
    runtime_handle: &Arc<Mutex<Option<Handle>>>,
    on_event: &EventCallback,
) {
    if !matches!(
        event.kind,
        EventKind::Modify(_) | EventKind::Create(_) | EventKind::Any
    ) {
        return;
    }

    for raw_path in event.paths {
        let canon = std::fs::canonicalize(&raw_path).unwrap_or(raw_path);
        let bytes = match std::fs::read(&canon) {
            Ok(b) => b,
            Err(_) => continue,
        };

        let dispatch = {
            let Ok(mut guard) = entries.lock() else {
                continue;
            };
            let Some(entry) = guard.get_mut(&canon) else {
                continue;
            };

            if bytes == entry.last_dispatched_bytes {
                continue;
            }
            entry.last_dispatched_bytes = bytes.clone();
            Some((
                entry.session_id.clone(),
                entry.remote_path.clone(),
                entry.client.clone(),
            ))
        };

        let Some((session_id, remote_path, client)) = dispatch else {
            continue;
        };

        let handle = runtime_handle.lock().ok().and_then(|g| g.clone());
        let Some(handle) = handle else {
            warn!("remote edit modified {} but no tokio runtime handle is available", remote_path);
            continue;
        };

        let entries_upload = Arc::clone(entries);
        let on_event_upload = Arc::clone(on_event);
        let key_path = canon;

        handle.spawn(async move {
            debug!(%session_id, %remote_path, len = bytes.len(), "auto-uploading modified remote file");
            (on_event_upload)(RemoteEditEvent::Uploading {
                session_id: session_id.clone(),
                remote_path: remote_path.clone(),
            });

            match client.write_all(&remote_path, &bytes).await {
                Ok(()) => {
                    let byte_len = bytes.len();
                    if let Ok(mut guard) = entries_upload.lock()
                        && let Some(entry) = guard.get_mut(&key_path)
                    {
                        entry.last_synced_bytes = bytes;
                    }
                    (on_event_upload)(RemoteEditEvent::Saved {
                        session_id,
                        remote_path,
                        bytes: byte_len,
                    });
                }
                Err(err) => {
                    if let Ok(mut guard) = entries_upload.lock()
                        && let Some(entry) = guard.get_mut(&key_path)
                        && entry.last_dispatched_bytes == bytes
                    {
                        entry.last_dispatched_bytes = entry.last_synced_bytes.clone();
                    }
                    (on_event_upload)(RemoteEditEvent::Error {
                        session_id,
                        remote_path,
                        message: err.to_string(),
                    });
                }
            }
        });
    }
}

fn sanitize_filename(remote_path: &str) -> String {
    let base = remote_path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .unwrap_or("remote_file");
    let cleaned: String = base
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            other => other,
        })
        .collect();
    let trimmed = cleaned.trim_end_matches([' ', '.']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return "remote_file".to_string();
    }
    let stem = trimmed.split('.').next().unwrap_or("");
    let is_windows_reserved = matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if is_windows_reserved {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    use crate::client::test_support::spawn_test_client;

    #[tokio::test]
    async fn test_remote_edit_watcher_auto_uploads_on_save() {
        let remote_root = TempDir::new().unwrap();
        let initial_content = b"server_port = 8080\n";
        std::fs::write(remote_root.path().join("app.conf"), initial_content).unwrap();

        let client = spawn_test_client(remote_root.path(), Duration::ZERO).await;

        let events: Arc<Mutex<Vec<RemoteEditEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);

        let manager = RemoteEditManager::new(false, move |ev| {
            events_cb.lock().unwrap().push(ev);
        })
        .unwrap();

        let local_path = manager
            .open_remote_file("sess-1", client, "/app.conf")
            .await
            .unwrap();

        assert_eq!(std::fs::read(&local_path).unwrap(), initial_content);
        let editing = manager.editing_remote_paths("sess-1");
        assert!(editing.contains("/app.conf"));
        assert!(manager.editing_remote_paths("sess-2").is_empty());

        // Give the OS watcher a brief moment to settle after initial write.
        tokio::time::sleep(Duration::from_millis(120)).await;

        let updated_content = b"server_port = 9090\n";
        std::fs::write(&local_path, updated_content).unwrap();

        // Wait for notify to detect the save and re-upload over SFTP.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_saved = false;
        while Instant::now() < deadline {
            if events.lock().unwrap().iter().any(|ev| {
                matches!(
                    ev,
                    RemoteEditEvent::Saved {
                        session_id,
                        remote_path,
                        bytes
                    } if session_id == "sess-1"
                        && remote_path == "/app.conf"
                        && *bytes == updated_content.len()
                )
            }) {
                saw_saved = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }

        assert!(
            saw_saved,
            "expected RemoteEditEvent::Saved, saw events: {:?}",
            events.lock().unwrap()
        );
        assert_eq!(
            std::fs::read(remote_root.path().join("app.conf")).unwrap(),
            updated_content
        );

        assert!(manager.stop_editing("sess-1", "/app.conf"));
        assert!(manager.editing_remote_paths("sess-1").is_empty());
    }
}
