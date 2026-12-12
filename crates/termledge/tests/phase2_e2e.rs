use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use termledge::app::AppController;
use termledge_core::model::{
    AppSettings, EnvTag, Host, Protocol, ProxyConfig, TunnelConfig, TunnelKind, WindowTint,
    WorkspaceProfile,
};
use termledge_core::store::Store;
use termledge_core::transport::SessionEvent;
use termledge_sftp::entries::{
    join_remote_path, list_local_dir, local_delete, local_mkdir, local_rename,
};
use termledge_sftp::{
    RemoteEditEvent, RemoteEditManager, SftpClient, TransferQueue, TransferStatus,
};
use termledge_ssh::client::{SshConnectConfig, SshSession, open_sftp_stream};
use termledge_ssh::dialer::parse_user_host_port;
use termledge_ssh::known_hosts::PendingHostKeyPrompt;
use tokio::sync::mpsc;

fn make_ssh_host(workspace_id: &str, name: &str, hostname: &str, username: &str) -> Host {
    Host {
        id: uuid::Uuid::new_v4().to_string(),
        workspace_id: workspace_id.to_string(),
        folder: None,
        name: name.to_string(),
        protocol: Protocol::Ssh,
        hostname: hostname.to_string(),
        port: 22,
        username: username.to_string(),
        identity_file: None,
        password: None,
        proxy: ProxyConfig::None,
        keepalive_secs: 30,
        serial: None,
        env_tag: EnvTag::None,
        os_id: None,
        os_pretty_name: None,
        icon_override: None,
        last_remote_dir: None,
        last_local_dir: None,
        created_at: 1,
        updated_at: 1,
    }
}

/// E2E 1: Per-host port forwarding tunnel CRUD, workspace scoping, toggle persistence,
/// and cascade deletion when the parent host is deleted.
#[test]
fn e2e_tunnel_crud_and_workspace_scoping() {
    let store = Arc::new(Mutex::new(Store::open_in_memory().expect("open store")));
    let workspaces = store.lock().unwrap().list_workspaces().unwrap();
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0].id, "ws-personal");
    let ws_personal = workspaces[0].id.clone();

    let ws_work = "ws-work".to_string();
    store
        .lock()
        .unwrap()
        .upsert_workspace(&WorkspaceProfile {
            id: ws_work.clone(),
            name: "Work".into(),
            badge_color: "#D4845A".into(),
            window_tint: WindowTint::Midnight,
            theme_override: None,
            bg_image_override: None,
            sync_target: None,
            sort_order: 1,
        })
        .unwrap();

    let host_primary = make_ssh_host(&ws_personal, "prod-app", "10.0.1.10", "deploy");
    let host_secondary = make_ssh_host(&ws_work, "homelab", "192.168.10.250", "nexia");

    let t_local = TunnelConfig {
        updated_at_us: 0,
        id: "tun-local-1".into(),
        host_id: host_primary.id.clone(),
        kind: TunnelKind::Local,
        bind_addr: "127.0.0.1".into(),
        bind_port: 15432,
        target_host: "127.0.0.1".into(),
        target_port: 5432,
        enabled: false,
    };
    let t_remote = TunnelConfig {
        updated_at_us: 0,
        id: "tun-remote-1".into(),
        host_id: host_primary.id.clone(),
        kind: TunnelKind::Remote,
        bind_addr: "127.0.0.1".into(),
        bind_port: 9000,
        target_host: "127.0.0.1".into(),
        target_port: 3000,
        enabled: true,
    };
    let t_dynamic = TunnelConfig {
        updated_at_us: 0,
        id: "tun-dyn-1".into(),
        host_id: host_secondary.id.clone(),
        kind: TunnelKind::Dynamic,
        bind_addr: "127.0.0.1".into(),
        bind_port: 1080,
        target_host: String::new(),
        target_port: 0,
        enabled: false,
    };

    {
        let s = store.lock().unwrap();
        s.upsert_host(&host_primary).unwrap();
        s.upsert_host(&host_secondary).unwrap();
        s.upsert_tunnel(&t_local).unwrap();
        s.upsert_tunnel(&t_remote).unwrap();
        s.upsert_tunnel(&t_dynamic).unwrap();

        let primary_tunnels = s.list_tunnels_for_workspace(&ws_personal).unwrap();
        assert_eq!(primary_tunnels.len(), 2);
        assert!(primary_tunnels.iter().all(|t| t.host_id == host_primary.id));

        let secondary_tunnels = s.list_tunnels_for_workspace(&ws_work).unwrap();
        assert_eq!(secondary_tunnels.len(), 1);
        assert_eq!(secondary_tunnels[0].id, "tun-dyn-1");
        assert_eq!(secondary_tunnels[0].kind, TunnelKind::Dynamic);
    }

    // Verify AppController loads active workspace (Personal) tunnels and switches cleanly.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut ctrl = AppController::new(store.clone(), runtime);
    assert_eq!(ctrl.tunnels.len(), 2);

    // Toggle a tunnel without a connected SSH pane: persists enabled=true and records a clear error.
    ctrl.toggle_tunnel("tun-local-1", true);
    assert!(
        ctrl.tunnels
            .iter()
            .find(|t| t.id == "tun-local-1")
            .unwrap()
            .enabled
    );
    assert!(
        ctrl.tunnel_errors
            .get("tun-local-1")
            .map(|m| m.contains("Connect to prod-app first"))
            .unwrap_or(false),
        "expected helpful error when toggling tunnel without active SSH session"
    );

    // Toggle back off clears error and persists enabled=false.
    ctrl.toggle_tunnel("tun-local-1", false);
    assert!(
        !ctrl
            .tunnels
            .iter()
            .find(|t| t.id == "tun-local-1")
            .unwrap()
            .enabled
    );
    assert!(!ctrl.tunnel_errors.contains_key("tun-local-1"));

    // Delete single tunnel.
    ctrl.delete_tunnel("tun-local-1");
    assert_eq!(ctrl.tunnels.len(), 1);
    assert_eq!(
        store
            .lock()
            .unwrap()
            .list_tunnels_for_workspace(&ws_personal)
            .unwrap()
            .len(),
        1
    );

    // Switching workspace loads secondary workspace tunnels.
    ctrl.select_workspace(&ws_work);
    assert_eq!(ctrl.tunnels.len(), 1);
    assert_eq!(ctrl.tunnels[0].id, "tun-dyn-1");

    // Cascade delete: deleting host_primary removes remaining tunnel `tun-remote-1`.
    {
        let s = store.lock().unwrap();
        s.delete_host(&host_primary.id).unwrap();
        assert!(s.list_tunnels_for_workspace(&ws_personal).unwrap().is_empty());
        assert_eq!(s.list_tunnels_for_workspace(&ws_work).unwrap().len(), 1);
    }
}

/// E2E 2: Local dual-panel File Transfer operations (listing, mkdir, rename, delete, `..` traversal).
#[test]
fn e2e_file_transfer_local_operations() {
    let tmp = TempDir::new().expect("tempdir");
    let root = std::fs::canonicalize(tmp.path()).unwrap();

    // Direct entries helpers
    local_mkdir(&root.join("alpha")).unwrap();
    local_mkdir(&root.join("beta")).unwrap();
    std::fs::write(root.join("note.txt"), b"hello local").unwrap();

    let listed = list_local_dir(&root).unwrap();
    let names: Vec<&str> = listed.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "beta", "note.txt"]);

    local_rename(&root.join("note.txt"), &root.join("renamed.txt")).unwrap();
    assert!(root.join("renamed.txt").exists());
    local_delete(&root.join("beta")).unwrap();
    assert!(!root.join("beta").exists());

    // Controller-driven local panel navigation, create_dir, rename_entry, delete_entry, and `..`
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut ctrl = AppController::new(store, runtime);

    ctrl.ft_navigate_local(&root.to_string_lossy());
    assert_eq!(ctrl.ft_local_dir, root);
    assert_eq!(ctrl.ft_local_entries.len(), 2); // alpha, renamed.txt

    ctrl.ft_create_dir(false, "sub_folder");
    assert!(root.join("sub_folder").is_dir());
    assert!(ctrl.ft_local_entries.iter().any(|e| e.name == "sub_folder"));

    // Navigate into sub_folder and back up via ".."
    let sub_path = root.join("sub_folder");
    ctrl.ft_navigate_local(&sub_path.to_string_lossy());
    assert_eq!(ctrl.ft_local_dir, sub_path);
    assert!(ctrl.ft_local_entries.is_empty());

    ctrl.ft_navigate_local("..");
    assert_eq!(ctrl.ft_local_dir, root);

    // Rename & delete through controller
    let old_file = root.join("renamed.txt");
    ctrl.ft_rename_entry(false, &old_file.to_string_lossy(), "final.txt");
    assert!(root.join("final.txt").exists());
    assert!(!old_file.exists());

    ctrl.ft_delete_entry(false, &root.join("final.txt").to_string_lossy());
    assert!(!root.join("final.txt").exists());
    assert!(ctrl.ft_error.is_none());
}

/// E2E 3: Phase 2 settings (`default_local_dir`, `transfer_concurrency`, `default_bind_addr`)
/// persist through SQLite `Store` and reload cleanly into `AppController`.
#[test]
fn e2e_phase2_settings_persistence() {
    let tmp = TempDir::new().expect("tempdir");
    let custom_dir = std::fs::canonicalize(tmp.path()).unwrap();
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));

    {
        let s = store.lock().unwrap();
        let settings = AppSettings {
            default_local_dir: custom_dir.to_string_lossy().into_owned(),
            transfer_concurrency: 5,
            default_bind_addr: "0.0.0.0".to_string(),
            ..Default::default()
        };
        s.save_settings(&settings).unwrap();
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let ctrl = AppController::new(store.clone(), runtime);

    assert_eq!(
        ctrl.settings.default_local_dir,
        custom_dir.to_string_lossy()
    );
    assert_eq!(ctrl.settings.transfer_concurrency, 5);
    assert_eq!(ctrl.settings.default_bind_addr, "0.0.0.0");
    assert_eq!(ctrl.ft_local_dir, custom_dir);
    assert_eq!(ctrl.transfer_queue.max_concurrent(), 5);
}

/// E2E 4 (Live SSH/SFTP): Connects to `TERMLEDGE_TEST_SSH=user@host[:port]`, opens a multiplexed
/// SFTP subsystem on the live `SshSession` handle, tests mkdir, TransferQueue upload, list_dir,
/// TransferQueue download (exact byte equality), rename, RemoteEditManager auto-reupload on save,
/// and cleans up the remote temp directory.
#[tokio::test]
#[ignore = "requires live SSH target via TERMLEDGE_TEST_SSH=user@host:port"]
async fn e2e_sftp_live_dual_panel_and_transfer_queue() {
    let target = std::env::var("TERMLEDGE_TEST_SSH")
        .expect("set TERMLEDGE_TEST_SSH=user@host[:port] to run live SFTP E2E test");
    let default_user = std::env::var("USER").unwrap_or_else(|_| "root".into());
    let (username, hostname, port) = parse_user_host_port(&target, &default_user);

    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let (prompt_tx, mut prompt_rx) = mpsc::unbounded_channel::<PendingHostKeyPrompt>();
    let (event_tx, _event_rx) = mpsc::unbounded_channel::<SessionEvent>();

    // Auto-approve TOFU host key prompt during E2E test.
    tokio::spawn(async move {
        while let Some(prompt) = prompt_rx.recv().await {
            let _ = prompt.responder.send(true);
        }
    });

    let cfg = SshConnectConfig {
        host_label: hostname.clone(),
        hostname,
        port,
        username,
        password: std::env::var("TERMLEDGE_TEST_SSH_PASS").ok(),
        identity_file: std::env::var("TERMLEDGE_TEST_SSH_KEY").ok(),
        key_passphrase: None,
        proxy: ProxyConfig::None,
        keepalive_secs: 15,
        cols: 80,
        rows: 24,
    };

    let session = SshSession::connect(cfg, store, prompt_tx, event_tx)
        .await
        .expect("connect live SSH session");

    let sftp_stream = open_sftp_stream(&session.handle())
        .await
        .expect("open multiplexed SFTP channel");
    let client = SftpClient::from_stream(sftp_stream)
        .await
        .expect("initialize SftpClient");

    let local_tmp = TempDir::new().expect("local temp dir");
    let remote_dir = format!("/tmp/termledge-sftp-e2e-{}", uuid::Uuid::new_v4());
    client.mkdir(&remote_dir).await.expect("create remote test dir");

    // 1. Upload via TransferQueue
    let payload: Vec<u8> = (0..131_072u32)
        .map(|i| ((i * 31 + 7) & 0xFF) as u8)
        .collect();
    let local_src = local_tmp.path().join("upload_sample.bin");
    std::fs::write(&local_src, &payload).expect("write local sample");
    let remote_file = join_remote_path(&remote_dir, "upload_sample.bin");

    let queue = TransferQueue::with_handle(2, tokio::runtime::Handle::current());
    let up_id = queue.enqueue_upload(client.clone(), &local_src, &remote_file);

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let snap = queue.snapshot(&up_id).expect("upload snapshot");
        match snap.status {
            TransferStatus::Done => break,
            TransferStatus::Error => panic!("upload failed: {:?}", snap.error),
            _ => {}
        }
        assert!(Instant::now() < deadline, "upload timed out");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 2. Verify list_dir sees uploaded file with exact size
    let (canon_dir, entries) = client.list_dir(&remote_dir).await.expect("list remote dir");
    assert_eq!(canon_dir, remote_dir);
    let found = entries
        .iter()
        .find(|e| e.name == "upload_sample.bin")
        .expect("uploaded file listed on remote");
    assert_eq!(found.size, payload.len() as u64);

    // 3. Download via TransferQueue and verify exact byte equality
    let local_dst = local_tmp.path().join("downloaded_sample.bin");
    let dl_id = queue.enqueue_download(client.clone(), &remote_file, &local_dst);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let snap = queue.snapshot(&dl_id).expect("download snapshot");
        match snap.status {
            TransferStatus::Done => break,
            TransferStatus::Error => panic!("download failed: {:?}", snap.error),
            _ => {}
        }
        assert!(Instant::now() < deadline, "download timed out");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let downloaded_bytes = std::fs::read(&local_dst).expect("read downloaded file");
    assert_eq!(downloaded_bytes, payload, "downloaded bytes must match uploaded bytes");

    // 4. Rename remote file
    let remote_renamed = join_remote_path(&remote_dir, "renamed_note.txt");
    client
        .rename(&remote_file, &remote_renamed)
        .await
        .expect("rename remote file");
    let (_, entries_after_rename) = client.list_dir(&remote_dir).await.expect("list after rename");
    assert!(entries_after_rename.iter().any(|e| e.name == "renamed_note.txt"));
    assert!(!entries_after_rename.iter().any(|e| e.name == "upload_sample.bin"));

    // 5. RemoteEditManager: download to watched temp file, write modified bytes, verify auto-reupload
    let (edit_tx, mut edit_rx) = mpsc::unbounded_channel::<RemoteEditEvent>();
    let edit_mgr = RemoteEditManager::with_handle(
        false,
        tokio::runtime::Handle::current(),
        move |ev| {
            let _ = edit_tx.send(ev);
        },
    )
    .expect("create RemoteEditManager");

    let watched_local: PathBuf = edit_mgr
        .open_remote_file("e2e-session", client.clone(), &remote_renamed)
        .await
        .expect("open remote file for editing");
    assert!(
        edit_mgr
            .editing_remote_paths("e2e-session")
            .contains(&remote_renamed)
    );

    let updated_content = b"TermLedge Phase 2 remote-edit auto-reupload verified!\n";
    tokio::fs::write(&watched_local, updated_content)
        .await
        .expect("write modified content to watched file");

    let mut saved_ok = false;
    let edit_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < edit_deadline {
        match tokio::time::timeout(Duration::from_millis(500), edit_rx.recv()).await {
            Ok(Some(RemoteEditEvent::Saved {
                remote_path, bytes, ..
            })) if remote_path == remote_renamed => {
                assert_eq!(bytes, updated_content.len());
                saved_ok = true;
                break;
            }
            Ok(Some(RemoteEditEvent::Error { message, .. })) => {
                panic!("remote edit auto-reupload error: {message}");
            }
            _ => {}
        }
    }
    assert!(saved_ok, "expected RemoteEditEvent::Saved after local save");

    let remote_after_edit = client
        .read_all(&remote_renamed)
        .await
        .expect("read remote file after edit");
    assert_eq!(
        remote_after_edit, updated_content,
        "remote file content must reflect auto-reuploaded edits"
    );

    edit_mgr.close_session("e2e-session");

    // 6. Clean up remote test directory recursively
    client
        .delete(&remote_dir, true)
        .await
        .expect("cleanup remote test dir");
    assert!(
        client.metadata(&remote_dir).await.is_err(),
        "remote test dir should be deleted"
    );
}
