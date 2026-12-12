use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use termledge::app::{
    AppController, PaneConnState, RuntimeMessage, TabKind, normalize_identity_path,
};
use termledge_core::model::{
    EnvTag, Host, Protocol, ProxyConfig, Snippet, TunnelConfig, TunnelKind, WindowTint,
    WorkspaceProfile,
};
use termledge_core::store::Store;
use termledge_core::theme::builtin_themes;
use termledge_core::transport::{SessionTransport, TransportError};
use termledge_ssh::client::SshConnectConfig;
use termledge_sync::{SyncKeyMaterial, SyncTargetConfig, sync_workspace};
use termledge_vault::Vault;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn spawn_mock_webdav_server() -> (
    String,
    Arc<Mutex<Option<Vec<u8>>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock webdav server");
    let addr = listener.local_addr().expect("local addr");
    let stored: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
    let stored_srv = stored.clone();

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let stored_conn = stored_srv.clone();
            tokio::spawn(async move {
                let mut buf = Vec::with_capacity(4096);
                let mut tmp = [0u8; 2048];
                let header_end;
                loop {
                    let n = match stream.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }

                let header_text = String::from_utf8_lossy(&buf[..header_end]).to_string();
                let first_line = header_text.lines().next().unwrap_or("");
                let method = first_line.split_whitespace().next().unwrap_or("");
                let content_length: usize = header_text
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            v.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);

                let mut body = buf[header_end..].to_vec();
                while body.len() < content_length {
                    let n = match stream.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    body.extend_from_slice(&tmp[..n]);
                }
                body.truncate(content_length);

                match method {
                    "GET" => {
                        let payload = stored_conn.lock().unwrap().clone();
                        if let Some(bytes) = payload {
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                bytes.len()
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                            let _ = stream.write_all(&bytes).await;
                        } else {
                            let resp =
                                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(resp.as_bytes()).await;
                        }
                    }
                    "PUT" => {
                        *stored_conn.lock().unwrap() = Some(body);
                        let resp =
                            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                    _ => {
                        let resp = "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                }
                let _ = stream.shutdown().await;
            });
        }
    });

    (
        format!("http://127.0.0.1:{}/dav/termledge-work.enc.json", addr.port()),
        stored,
        handle,
    )
}

fn make_ssh_host(id: &str, workspace_id: &str, name: &str, hostname: &str, ts: i64) -> Host {
    Host {
        id: id.into(),
        workspace_id: workspace_id.into(),
        folder: Some("Production".into()),
        name: name.into(),
        protocol: Protocol::Ssh,
        hostname: hostname.into(),
        port: 22,
        username: "deploy".into(),
        identity_file: Some("~/.ssh/id_ed25519".into()),
        password: None,
        proxy: ProxyConfig::None,
        keepalive_secs: 30,
        serial: None,
        env_tag: EnvTag::Prod,
        os_id: Some("ubuntu".into()),
        os_pretty_name: Some("Ubuntu 24.04".into()),
        icon_override: None,
        last_remote_dir: None,
        last_local_dir: None,
        created_at: ts,
        updated_at: ts,
    }
}

/// E2E 1: Two-device per-workspace E2EE sync through SQLite Store + real local HTTP WebDAV server,
/// verifying ciphertext opacity on server, two-way merge of hosts/tunnels/snippets, and tombstone deletion sync.
#[test]
fn e2e_two_device_workspace_e2ee_sync_via_store_and_http() {
    let srv_rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("server runtime");
    let (dav_url, stored_bytes, srv_handle) = srv_rt.block_on(spawn_mock_webdav_server());

    let sync_cfg = SyncTargetConfig::WebDav {
        url: dav_url,
        username: "syncuser".into(),
        password: "syncpass".into(),
    };

    // Device A: in-memory SQLite Store + unlocked Vault (raw 32-byte key used for E2EE).
    let store_a = Arc::new(Mutex::new(Store::open_in_memory().expect("store A")));
    let mut vault_a = Vault::open_in_memory().expect("vault A");
    vault_a
        .create("shared-vault-master-key")
        .expect("create vault A");
    let raw_key = vault_a.export_raw_key().expect("raw key from vault A");
    let rt_a = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt A");
    let mut dev_a = AppController::new_with_vault(store_a.clone(), vault_a, rt_a);
    let ws_id = dev_a.settings.active_workspace_id.clone();

    // Device B: completely separate in-memory Store + Vault (shares the same E2EE key).
    let store_b = Arc::new(Mutex::new(Store::open_in_memory().expect("store B")));
    let mut vault_b = Vault::open_in_memory().expect("vault B");
    vault_b
        .create("device-b-local-pass")
        .expect("create vault B");
    let rt_b = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt B");
    let mut dev_b = AppController::new_with_vault(store_b.clone(), vault_b, rt_b);

    let key = SyncKeyMaterial::RawKey(raw_key);
    let now = chrono::Utc::now().timestamp();

    // 1. Device A adds host `prod-eu-1`, a tunnel, and a snippet, then syncs to mock WebDAV server.
    let host_a = make_ssh_host("host-prod-eu-1", &ws_id, "prod-eu-1", "10.10.0.1", now);
    let tunnel_a = TunnelConfig {
        updated_at_us: 0,
        id: "tun-prod-pg".into(),
        host_id: host_a.id.clone(),
        kind: TunnelKind::Local,
        bind_addr: "127.0.0.1".into(),
        bind_port: 5432,
        target_host: "127.0.0.1".into(),
        target_port: 5432,
        enabled: true,
    };
    let snippet_a = Snippet {
        updated_at_us: 0,
        id: "snip-eu-logs".into(),
        workspace_id: Some(ws_id.clone()),
        name: "Tail EU Logs".into(),
        body: "journalctl -u api -f".into(),
    };
    {
        let s = store_a.lock().unwrap();
        s.upsert_host(&host_a).unwrap();
        s.upsert_tunnel(&tunnel_a).unwrap();
        s.upsert_snippet(&snippet_a).unwrap();
    }
    dev_a.hosts.push(host_a.clone());
    dev_a.tunnels.push(tunnel_a.clone());
    dev_a.snippets.push(snippet_a.clone());

    let bundle_a1 = dev_a.build_workspace_sync_bundle(&ws_id).unwrap();
    let out_a1 = srv_rt
        .block_on(sync_workspace(&bundle_a1, &sync_cfg, &key))
        .expect("device A initial sync");
    assert!(!out_a1.had_remote);
    dev_a.apply_sync_outcome(&ws_id, out_a1);

    // Verify server ciphertext opacity: NO plaintext host/tunnel/snippet strings leak to the server!
    let raw_server_payload = stored_bytes
        .lock()
        .unwrap()
        .clone()
        .expect("server must have stored encrypted envelope");
    let raw_server_text = String::from_utf8_lossy(&raw_server_payload);
    assert!(
        !raw_server_text.contains("prod-eu-1"),
        "server ciphertext must NEVER contain host name in plaintext"
    );
    assert!(
        !raw_server_text.contains("10.10.0.1"),
        "server ciphertext must NEVER contain hostname in plaintext"
    );
    assert!(
        !raw_server_text.contains("journalctl"),
        "server ciphertext must NEVER contain snippet body in plaintext"
    );
    assert!(
        raw_server_text.contains("ciphertext_b64"),
        "server payload must be an EncryptedEnvelope JSON"
    );

    // 2. Device B adds a different host `staging-ap-1`, syncs with the SAME key, and applies outcome.
    let host_b = make_ssh_host(
        "host-staging-ap-1",
        &ws_id,
        "staging-ap-1",
        "10.20.0.2",
        now,
    );
    {
        let s = store_b.lock().unwrap();
        s.upsert_host(&host_b).unwrap();
    }
    dev_b.hosts.push(host_b.clone());

    let bundle_b1 = dev_b.build_workspace_sync_bundle(&ws_id).unwrap();
    let out_b1 = srv_rt
        .block_on(sync_workspace(&bundle_b1, &sync_cfg, &key))
        .expect("device B merge sync");
    assert!(out_b1.had_remote);
    dev_b.apply_sync_outcome(&ws_id, out_b1);

    // Assert Device B's SQLite Store has BOTH `prod-eu-1` (plus tunnel & snippet) AND `staging-ap-1`.
    {
        let sb = store_b.lock().unwrap();
        let b_hosts = sb.list_hosts(&ws_id).unwrap();
        let b_tunnels = sb.list_tunnels_for_workspace(&ws_id).unwrap();
        let b_snippets = sb.list_snippets(&ws_id).unwrap();
        assert!(b_hosts.iter().any(|h| h.id == "host-prod-eu-1" && h.name == "prod-eu-1"));
        assert!(b_hosts.iter().any(|h| h.id == "host-staging-ap-1" && h.name == "staging-ap-1"));
        assert!(b_tunnels.iter().any(|t| t.id == "tun-prod-pg" && t.bind_port == 5432));
        assert!(b_snippets.iter().any(|s| s.id == "snip-eu-logs"));
    }
    assert!(dev_b.hosts.iter().any(|h| h.id == "host-prod-eu-1"));
    assert!(dev_b.hosts.iter().any(|h| h.id == "host-staging-ap-1"));

    // 3. Device A syncs again and now ALSO has `staging-ap-1`.
    let bundle_a2 = dev_a.build_workspace_sync_bundle(&ws_id).unwrap();
    let out_a2 = srv_rt
        .block_on(sync_workspace(&bundle_a2, &sync_cfg, &key))
        .expect("device A second sync");
    assert!(out_a2.had_remote);
    dev_a.apply_sync_outcome(&ws_id, out_a2);

    assert!(
        store_a
            .lock()
            .unwrap()
            .list_hosts(&ws_id)
            .unwrap()
            .iter()
            .any(|h| h.id == "host-staging-ap-1"),
        "Device A SQLite Store must receive staging-ap-1"
    );
    assert!(dev_a.hosts.iter().any(|h| h.id == "host-staging-ap-1"));

    // 4. Device A deletes `staging-ap-1` (records tombstone), syncs; then Device B syncs and sees deletion!
    dev_a.delete_host("host-staging-ap-1").unwrap();
    assert!(!dev_a.hosts.iter().any(|h| h.id == "host-staging-ap-1"));
    assert!(
        dev_a
            .build_workspace_sync_bundle(&ws_id)
            .unwrap()
            .deleted_host_ids
            .contains_key("host-staging-ap-1"),
        "delete_host must record a sync tombstone"
    );

    let bundle_a3 = dev_a.build_workspace_sync_bundle(&ws_id).unwrap();
    let out_a3 = srv_rt
        .block_on(sync_workspace(&bundle_a3, &sync_cfg, &key))
        .expect("device A tombstone sync");
    dev_a.apply_sync_outcome(&ws_id, out_a3);

    let bundle_b2 = dev_b.build_workspace_sync_bundle(&ws_id).unwrap();
    let out_b2 = srv_rt
        .block_on(sync_workspace(&bundle_b2, &sync_cfg, &key))
        .expect("device B tombstone sync");
    dev_b.apply_sync_outcome(&ws_id, out_b2);

    assert!(
        !store_b
            .lock()
            .unwrap()
            .list_hosts(&ws_id)
            .unwrap()
            .iter()
            .any(|h| h.id == "host-staging-ap-1"),
        "staging-ap-1 tombstone must delete host from Device B SQLite Store"
    );
    assert!(
        !dev_b.hosts.iter().any(|h| h.id == "host-staging-ap-1"),
        "staging-ap-1 must be removed from Device B active host list"
    );
    assert!(
        dev_b.hosts.iter().any(|h| h.id == "host-prod-eu-1"),
        "unrelated host prod-eu-1 must remain intact on Device B"
    );

    // B syncs later with stale data. Opening or syncing a record must not count as editing it.
    let mut changed_snippet = snippet_a.clone();
    changed_snippet.body = "journalctl -u api -n 200".into();
    let mut changed_tunnel = tunnel_a.clone();
    changed_tunnel.bind_port = 15432;
    {
        let db = store_a.lock().unwrap();
        db.upsert_snippet(&changed_snippet).unwrap();
        db.upsert_tunnel(&changed_tunnel).unwrap();
    }
    let edited = dev_a.build_workspace_sync_bundle(&ws_id).unwrap();
    let out = srv_rt
        .block_on(sync_workspace(&edited, &sync_cfg, &key))
        .unwrap();
    dev_a.apply_sync_outcome(&ws_id, out);
    let mut stale = dev_b.build_workspace_sync_bundle(&ws_id).unwrap();
    stale.updated_at = edited.updated_at + 60;
    let out = srv_rt
        .block_on(sync_workspace(&stale, &sync_cfg, &key))
        .unwrap();
    dev_b.apply_sync_outcome(&ws_id, out);
    let refreshed = dev_b.build_workspace_sync_bundle(&ws_id).unwrap();
    assert_eq!(refreshed.snippets[0].body, changed_snippet.body);
    assert_eq!(
        refreshed.snippets[0].updated_at_us,
        edited.snippets[0].updated_at_us
    );
    assert_eq!(refreshed.tunnels[0].bind_port, 15432);
    assert_eq!(
        refreshed.tunnels[0].updated_at_us,
        edited.tunnels[0].updated_at_us
    );

    srv_handle.abort();
}

#[test]
fn sync_maps_device_specific_ids_to_the_local_workspace() {
    let db = Store::open_in_memory().unwrap();
    let mut workspace = db.list_workspaces().unwrap().remove(0);
    workspace.id = "local-id".into();
    db.upsert_workspace(&workspace).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut ctrl = AppController::new(Arc::new(Mutex::new(db)), rt);
    let mut remote = ctrl.build_workspace_sync_bundle("remote-id").unwrap();
    remote
        .hosts
        .push(make_ssh_host("host", "remote-id", "test", "test", 100));
    remote
        .hosts
        .push(make_ssh_host("legacy", "", "old", "old", 100));
    for (id, scope) in [("private", Some("remote-id")), ("shared", None)] {
        remote.snippets.push(Snippet {
            id: id.into(),
            workspace_id: scope.map(String::from),
            name: id.into(),
            body: "date".into(),
            updated_at_us: 0,
        });
    }
    ctrl.apply_sync_outcome(
        "local-id",
        termledge_sync::SyncOutcome {
            merged: remote,
            had_remote: true,
            synced_at: 200,
            updated_config: SyncTargetConfig::Off,
        },
    );
    assert!(ctrl.sync_error.is_none(), "{:?}", ctrl.sync_error);
    let local = ctrl.build_workspace_sync_bundle("local-id").unwrap();
    assert_eq!(local.hosts.len(), 2);
    assert_eq!(local.snippets.len(), 2);
    assert!(
        local
            .snippets
            .iter()
            .any(|s| s.workspace_id.as_deref() == Some("local-id"))
    );
    let other = ctrl.build_workspace_sync_bundle("ws-personal").unwrap();
    assert!(other.hosts.is_empty());
    assert_eq!(other.snippets.len(), 1);
    assert_eq!(other.snippets[0].id, "shared");
}

#[test]
fn sync_deletions_survive_restart_and_an_inflight_sync() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test.db");
    let open = || {
        let db = Store::open(&path).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        AppController::new(Arc::new(Mutex::new(db)), rt)
    };
    let mut ctrl = open();
    let ws = "ws-personal";
    let host = make_ssh_host("host", ws, "test", "test", 100);
    ctrl.persist_host(host).unwrap();
    {
        let db = ctrl.store.lock().unwrap();
        db.upsert_snippet(&Snippet {
            updated_at_us: 0,
            id: "snippet".into(),
            workspace_id: Some(ws.into()),
            name: "test".into(),
            body: "date".into(),
        })
        .unwrap();
        db.upsert_tunnel(&TunnelConfig {
            updated_at_us: 0,
            id: "tunnel".into(),
            host_id: "host".into(),
            kind: TunnelKind::Local,
            bind_addr: "127.0.0.1".into(),
            bind_port: 1234,
            target_host: "localhost".into(),
            target_port: 1234,
            enabled: false,
        })
        .unwrap();
    }
    let old = ctrl.build_workspace_sync_bundle(ws).unwrap();
    ctrl.delete_snippet("snippet");
    ctrl.delete_host("host").unwrap();
    drop(ctrl);
    let mut ctrl = open();
    let snapshot = ctrl.build_workspace_sync_bundle(ws).unwrap();
    assert!(snapshot.deleted_host_ids.contains_key("host"));
    assert!(snapshot.deleted_tunnel_ids.contains_key("tunnel"));
    assert!(snapshot.deleted_snippet_ids.contains_key("snippet"));
    let merged = termledge_sync::merge_bundles(&snapshot, &old);
    assert!(merged.hosts.is_empty() && merged.tunnels.is_empty() && merged.snippets.is_empty());
    ctrl.apply_sync_outcome(
        ws,
        termledge_sync::SyncOutcome {
            merged: old,
            had_remote: true,
            synced_at: 200,
            updated_config: SyncTargetConfig::Off,
        },
    );
    assert!(ctrl.sync_error.is_none());
    let after = ctrl.build_workspace_sync_bundle(ws).unwrap();
    assert!(after.hosts.is_empty() && after.tunnels.is_empty() && after.snippets.is_empty());
}

/// E2E 2: Per-workspace sync target isolation (`Work` -> S3, `Personal` -> WebDAV / Off)
/// persisted cleanly through SQLite `Store`.
#[test]
fn e2e_per_workspace_sync_target_isolation() {
    let store = Arc::new(Mutex::new(Store::open_in_memory().expect("open store")));
    let s3_cfg = SyncTargetConfig::S3 {
        endpoint: "https://r2.example.com".into(),
        bucket: "work-termledge".into(),
        region: "auto".into(),
        access_key: "AKIAWORK".into(),
        secret_key: "SECRETWORK".into(),
        object_key: "termledge-ws-work.enc.json".into(),
    };
    let webdav_cfg = SyncTargetConfig::WebDav {
        url: "https://dav.home.lan/termledge.enc.json".into(),
        username: "home".into(),
        password: "homelab-pass".into(),
    };

    {
        let s = store.lock().unwrap();
        let mut workspaces = s.list_workspaces().unwrap();
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].id, "ws-personal");

        let work_ws = WorkspaceProfile {
            id: "ws-work".into(),
            name: "Work".into(),
            badge_color: "#D4845A".into(),
            window_tint: WindowTint::Midnight,
            theme_override: None,
            bg_image_override: None,
            sync_target: s3_cfg.to_json_opt(),
            sort_order: 1,
        };
        s.upsert_workspace(&work_ws).unwrap();

        let personal = workspaces
            .iter_mut()
            .find(|w| w.id == "ws-personal")
            .expect("ws-personal exists");
        personal.sync_target = webdav_cfg.to_json_opt();
        let personal_clone = personal.clone();
        s.upsert_workspace(&personal_clone).unwrap();
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut ctrl = AppController::new(store.clone(), rt);

    // Active workspace is Personal -> sees WebDAV config.
    let loaded_personal = SyncTargetConfig::from_json_opt(
        ctrl.active_workspace()
            .and_then(|w| w.sync_target.as_deref()),
    );
    assert_eq!(loaded_personal, webdav_cfg);

    // Switch to Work -> sees S3 config (completely isolated from Personal).
    ctrl.select_workspace("ws-work");
    let loaded_work = SyncTargetConfig::from_json_opt(
        ctrl.active_workspace()
            .and_then(|w| w.sync_target.as_deref()),
    );
    assert_eq!(loaded_work, s3_cfg);

    // Disable sync on Personal (`Off` -> NULL in SQLite) and verify Work remains S3!
    {
        let ws = ctrl
            .workspaces
            .iter_mut()
            .find(|w| w.id == "ws-personal")
            .unwrap();
        ws.sync_target = SyncTargetConfig::Off.to_json_opt();
        assert_eq!(ws.sync_target, None);
        store.lock().unwrap().upsert_workspace(ws).unwrap();
    }

    let reloaded = store.lock().unwrap().list_workspaces().unwrap();
    let reloaded_work = reloaded.iter().find(|w| w.id == "ws-work").unwrap();
    let reloaded_personal = reloaded.iter().find(|w| w.id == "ws-personal").unwrap();
    assert_eq!(
        SyncTargetConfig::from_json_opt(reloaded_work.sync_target.as_deref()),
        s3_cfg
    );
    assert_eq!(
        SyncTargetConfig::from_json_opt(reloaded_personal.sync_target.as_deref()),
        SyncTargetConfig::Off
    );
}

/// E2E 3: Full 4-phase Slint callback coverage, zero placeholder audit, and accessibility audit
/// across ALL `.slint` files in `crates/termledge-ui/ui/`.
#[test]
fn e2e_all_four_phases_slint_callback_and_a11y_audit() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let ui_dir = manifest_dir.join("../termledge-ui/ui");
    let main_rs_path = manifest_dir.join("src/main.rs");
    let main_src = std::fs::read_to_string(&main_rs_path).expect("read main.rs");

    let allowed_unwired: BTreeSet<&str> = [
        "Shell.toggle_sidebar",
        "Shell.close_overlay",
    ]
    .into_iter()
    .collect();

    let expected_a11y_files: BTreeSet<&str> = [
        "chrome.slint",
        "controls.slint",
        "file_transfer.slint",
        "hosts_home.slint",
        "overlays.slint",
        "settings.slint",
        "sidebar.slint",
        "snippets.slint",
        "sync.slint",
        "terminal_pane.slint",
        "tunnels.slint",
        "vault.slint",
    ]
    .into_iter()
    .collect();

    let mut discovered_callbacks = Vec::new();
    let mut files_with_a11y = BTreeSet::new();
    let mut placeholder_hits = Vec::new();

    for entry in std::fs::read_dir(&ui_dir).expect("read ui dir") {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("slint") {
            continue;
        }
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let text = std::fs::read_to_string(&path).expect("read slint file");

        // 1. Zero placeholder strings across all UI files.
        if text.contains("No settings here yet.") {
            placeholder_hits.push(file_name.clone());
        }

        // 2. Accessibility coverage check.
        if text.contains("accessible-role:") || text.contains("accessible-label:") {
            files_with_a11y.insert(file_name.clone());
        }

        // 3. Discover every `export global` callback.
        let mut current_global: Option<String> = None;
        let mut brace_depth: i32 = 0;

        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            if current_global.is_none()
                && let Some(rest) = trimmed.strip_prefix("export global ")
            {
                let name = rest
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
                    .next()
                    .unwrap_or("")
                    .to_string();
                if !name.is_empty() {
                    current_global = Some(name);
                    brace_depth = 0;
                }
            }
            if let Some(ref gname) = current_global {
                if brace_depth == 1
                    && let Some(rest) = trimmed.strip_prefix("callback ")
                {
                    let cb_kebab = rest
                        .split(|c: char| c == '(' || c == ';' || c.is_whitespace())
                        .next()
                        .unwrap_or("");
                    if !cb_kebab.is_empty() {
                        let cb_snake = cb_kebab.replace('-', "_");
                        discovered_callbacks.push((gname.clone(), cb_snake));
                    }
                }
                for ch in trimmed.chars() {
                    if ch == '{' {
                        brace_depth += 1;
                    } else if ch == '}' {
                        brace_depth -= 1;
                    }
                }
                if brace_depth <= 0 && trimmed.contains('}') {
                    current_global = None;
                }
            }
        }
    }

    assert!(
        placeholder_hits.is_empty(),
        "Found leftover 'No settings here yet.' placeholder(s) in: {placeholder_hits:?}"
    );

    // Ensure Phase 4 callbacks were discovered in the Slint definitions.
    let discovered_set: BTreeSet<String> = discovered_callbacks
        .iter()
        .map(|(g, cb)| format!("{g}.{cb}"))
        .collect();
    for required in [
        "SyncState.save_config",
        "SyncState.sync_now",
        "SyncState.google_sign_in",
        "SyncState.google_sign_out",
        "Shell.start_window_drag",
        "Overlays.ws_set_theme",
        "Settings.set_sftp_open_in_tab",
        "Settings.set_explorer_follow_cwd",
        "Settings.set_show_terminal_progress",
        "Settings.set_terminal_alert_question",
        "Settings.set_terminal_alert_error",
        "Settings.set_terminal_alert_speed",
        "Settings.set_terminal_alert_question_secs",
        "Settings.set_terminal_alert_error_secs",
        "FileTransfer.toggle_display_mode",
        "HostsHome.filter_changed",
        "HostsHome.connect_host",
        "HostsHome.edit_host",
        "HostsHome.add_server",
        "HostsHome.open_local_terminal",
        "HostsHome.set_grid_view",
        "FileExplorer.navigate",
        "FileExplorer.filter_changed",
        "FileExplorer.refresh",
        "FileExplorer.open_file",
        "FileExplorer.go_to_dir",
        "FileExplorer.download_file",
        "FileExplorer.upload_here",
        "FileExplorer.copy_path",
        "FileExplorer.duplicate_entry",
        "FileExplorer.create_dir",
        "FileExplorer.rename_entry",
        "FileExplorer.delete_entry",
    ] {
        assert!(
            discovered_set.contains(required),
            "Expected Phase 4 Slint callback '{required}' to be exported"
        );
    }

    let mut missing = Vec::new();
    for (global, cb_snake) in &discovered_callbacks {
        let key = format!("{global}.{cb_snake}");
        if allowed_unwired.contains(key.as_str()) {
            continue;
        }
        let needle = format!(".on_{cb_snake}(");
        if !main_src.contains(&needle) {
            missing.push(key);
        }
    }
    assert!(
        missing.is_empty(),
        "Slint callbacks missing handlers in crates/termledge/src/main.rs: {missing:?}"
    );

    // Verify all interactive UI files carry accessibility metadata.
    let missing_a11y: Vec<&str> = expected_a11y_files
        .iter()
        .copied()
        .filter(|f| !files_with_a11y.contains(*f))
        .collect();
    assert!(
        missing_a11y.is_empty(),
        "Interactive UI .slint files missing accessible-role/accessible-label: {missing_a11y:?}"
    );
}

/// Regression 1: Workspace `theme_override` takes precedence in `active_terminal_theme()`,
/// falls back cleanly when cleared, and all 12 built-in themes provide full UI palette colors.
#[test]
fn regression_workspace_theme_override_and_full_ui_palettes() {
    let themes = builtin_themes();
    assert_eq!(themes.len(), 12, "expected 12 built-in themes");
    for t in &themes {
        assert_ne!(t.bg, t.fg, "theme '{}' bg and fg must differ", t.id);
        assert_ne!(
            t.accent, t.accent_text,
            "theme '{}' accent and accent_text must differ",
            t.id
        );
        assert_ne!(
            t.chrome, t.fg,
            "theme '{}' chrome and text must differ",
            t.id
        );
        assert_ne!(
            t.raised, t.text_3,
            "theme '{}' raised and text_3 must differ",
            t.id
        );
        assert_ne!(
            t.backdrop, t.text_2,
            "theme '{}' backdrop and text_2 must differ",
            t.id
        );
    }

    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut ctrl = AppController::new(store, rt);

    // Default active workspace is Personal with no override -> follows settings.dark_theme_id.
    assert_eq!(ctrl.settings.active_workspace_id, "ws-personal");
    assert_eq!(ctrl.active_terminal_theme().id, ctrl.settings.dark_theme_id);

    // Setting workspace theme_override switches active_terminal_theme() immediately.
    ctrl.workspaces[0].theme_override = Some("nord".into());
    assert_eq!(ctrl.active_terminal_theme().id, "nord");

    // Clearing workspace theme_override falls back to global theme.
    ctrl.workspaces[0].theme_override = None;
    assert_eq!(ctrl.active_terminal_theme().id, ctrl.settings.dark_theme_id);
}

/// Regression 2: `normalize_identity_path` strips `.pub` when matching private key exists on disk.
#[test]
fn regression_normalize_identity_path_strips_pub_when_private_key_exists() {
    let tmp = TempDir::new().expect("tempdir");
    let priv_key = tmp.path().join("id_ed25519");
    let pub_key = tmp.path().join("id_ed25519.pub");
    std::fs::write(&priv_key, b"PRIVATE KEY").unwrap();
    std::fs::write(&pub_key, b"ssh-ed25519 AAAA...").unwrap();

    assert_eq!(
        normalize_identity_path(&format!("  {}  ", pub_key.display())),
        priv_key.to_string_lossy()
    );
    assert_eq!(
        normalize_identity_path(&priv_key.to_string_lossy()),
        priv_key.to_string_lossy()
    );

    // When no corresponding private key exists on disk, keep the trimmed path as-is.
    let orphan_pub = tmp.path().join("orphan_key.pub");
    std::fs::write(&orphan_pub, b"ssh-ed25519 BBBB...").unwrap();
    assert_eq!(
        normalize_identity_path(&orphan_pub.to_string_lossy()),
        orphan_pub.to_string_lossy()
    );
}

/// Regression 3: Closing a reconnecting SSH tab removes it cleanly without panics or dangling state,
/// and late async errors for the closed pane are safely discarded.
#[test]
fn regression_close_reconnecting_ssh_tab_cleans_up_state() {
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut ctrl = AppController::new(store, rt);

    let cfg = SshConnectConfig {
        host_label: "unreachable-host".into(),
        hostname: "127.0.0.1".into(),
        port: 1,
        username: "test".into(),
        password: None,
        identity_file: None,
        key_passphrase: None,
        proxy: ProxyConfig::None,
        keepalive_secs: 30,
        cols: 80,
        rows: 24,
    };
    let pane_id = ctrl.open_ssh_pane(None, cfg, "server".into(), EnvTag::None, None);
    let tab_id = ctrl.active_tab_id().expect("ssh tab created");

    // Simulate pane entering Reconnecting state after an SSH error.
    {
        let pane = ctrl.panes.get_mut(&pane_id).expect("pane exists");
        pane.conn_state = PaneConnState::Reconnecting;
        pane.reconnect_attempt = 1;
        pane.reconnect_at = Some(Instant::now() + Duration::from_secs(10));
        pane.last_error = Some("connection refused".into());
    }

    // Close the reconnecting tab immediately.
    ctrl.close_tab(tab_id);
    assert!(ctrl.tabs.is_empty(), "tab must be removed");
    assert!(!ctrl.panes.contains_key(&pane_id), "pane must be removed");
    assert!(ctrl.active_tab_id().is_none(), "active tab must be cleared");

    // Simulate late SshConnectFailed arriving after close — must be cleanly ignored.
    let _ = ctrl.msg_tx.send(RuntimeMessage::SshConnectFailed {
        pane_id,
        error: "late failure".into(),
    });
    ctrl.drain_runtime_messages();
    assert!(ctrl.tabs.is_empty());
    assert!(ctrl.panes.is_empty());
}

/// Regression 4: Renaming or editing a saved host immediately syncs open panes referencing it
/// (title, subtitle, env tag, icon, and ssh_config.host_label) and marks UI dirty.
#[test]
fn regression_rename_host_syncs_open_pane_title_and_env() {
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut ctrl = AppController::new(store, rt);
    let ws_id = ctrl.settings.active_workspace_id.clone();

    let mut host = make_ssh_host("host-sync-1", &ws_id, "old-server", "127.0.0.1", 10);
    host.port = 1;
    host.username = "ops".into();
    host.env_tag = EnvTag::Dev;
    host.os_id = None;
    host.icon_override = None;
    ctrl.persist_host(host.clone()).unwrap();

    ctrl.open_host(&host.id, None);
    let pid = ctrl.active_focused_pane_id().expect("ssh pane opened");
    {
        let pane = ctrl.panes.get(&pid).expect("pane exists");
        assert_eq!(pane.title, "old-server");
        assert_eq!(pane.subtitle, "ops@127.0.0.1");
        assert_eq!(pane.env_tag, EnvTag::Dev);
        assert_eq!(pane.ssh_config.as_ref().unwrap().host_label, "old-server");
    }

    ctrl.ui_dirty = false;
    let mut renamed = host;
    renamed.name = "prod-primary".into();
    renamed.hostname = "10.0.4.99".into();
    renamed.username = "deploy".into();
    renamed.env_tag = EnvTag::Prod;
    renamed.icon_override = Some("ubuntu".into());
    ctrl.persist_host(renamed).unwrap();

    assert!(ctrl.ui_dirty, "persist_host must mark ui_dirty");
    let pane = ctrl.panes.get(&pid).expect("pane still exists");
    assert_eq!(pane.title, "prod-primary");
    assert_eq!(pane.subtitle, "deploy@10.0.4.99");
    assert_eq!(pane.env_tag, EnvTag::Prod);
    assert_eq!(pane.icon_id, "ubuntu");
    assert_eq!(
        pane.ssh_config.as_ref().unwrap().host_label,
        "prod-primary"
    );

    ctrl.close_pane(pid);
}

/// Regression 5: Opening a new tab opens the Hosts Launcher (`TabKind::Hosts`), connecting from it
/// replaces the tab in-place with `TabKind::Terminal`, and splitting while on `Hosts` opens a new tab cleanly.
#[test]
fn regression_new_tab_opens_hosts_launcher_and_connect_replaces_it() {
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    store
        .lock()
        .unwrap()
        .upsert_workspace(&WorkspaceProfile {
            id: "ws-second".into(),
            name: "Second".into(),
            badge_color: "#3FB9A8".into(),
            window_tint: WindowTint::Forest,
            theme_override: None,
            bg_image_override: None,
            sync_target: None,
            sort_order: 1,
        })
        .unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut ctrl = AppController::new(store, rt);

    // 1. Open Hosts launcher tab.
    let hosts_tid = ctrl.open_hosts_tab();
    assert_eq!(ctrl.tabs.len(), 1);
    assert_eq!(ctrl.tabs[0].id, hosts_tid);
    assert_eq!(ctrl.tabs[0].kind, TabKind::Hosts);
    assert_eq!(ctrl.active_tab_id(), Some(hosts_tid));
    assert!(ctrl.active_focused_pane_id().is_none());

    // 2. Connecting (split_vertical = None) replaces the Hosts tab in-place!
    let pid1 = ctrl.open_local_tab(Some("/bin/sh"), None);
    assert_eq!(ctrl.tabs.len(), 1, "connecting from Hosts tab must replace it in-place");
    assert_eq!(ctrl.tabs[0].id, hosts_tid);
    assert_eq!(ctrl.tabs[0].kind, TabKind::Terminal);
    assert_eq!(ctrl.tabs[0].focused_pane, pid1);
    assert_eq!(ctrl.active_focused_pane_id(), Some(pid1));

    // 3. Opening a split while on a Hosts tab falls back cleanly to a new Terminal tab.
    let hosts_tid2 = ctrl.open_hosts_tab();
    assert_eq!(ctrl.tabs.len(), 2);
    assert_eq!(ctrl.active_tab_id(), Some(hosts_tid2));
    let pid2 = ctrl.open_local_tab(Some("/bin/sh"), Some(true));
    assert_eq!(ctrl.tabs.len(), 3);
    assert_eq!(
        ctrl.tabs.iter().find(|t| t.id == hosts_tid2).unwrap().kind,
        TabKind::Hosts
    );
    assert_eq!(ctrl.active_focused_pane_id(), Some(pid2));

    // 4. Switching to an empty workspace opens a Hosts launcher tab automatically.
    ctrl.select_workspace("ws-second");
    let ws2_tid = ctrl.active_tab_id().expect("new workspace gets a tab");
    assert_eq!(
        ctrl.tabs.iter().find(|t| t.id == ws2_tid).unwrap().kind,
        TabKind::Hosts
    );

    ctrl.close_pane(pid2);
    ctrl.close_pane(pid1);
}

struct RecordingTransport {
    written: Arc<Mutex<Vec<u8>>>,
}

impl SessionTransport for RecordingTransport {
    fn write(&self, data: &[u8]) -> Result<(), TransportError> {
        self.written.lock().unwrap().extend_from_slice(data);
        Ok(())
    }

    fn resize(&self, _cols: u16, _rows: u16) -> Result<(), TransportError> {
        Ok(())
    }

    fn close(&self) {}
}

/// Regression 6: File Explorer "Go to this directory" sends a safely POSIX-quoted `cd '<dir>'\r`
/// command to the active pane transport for both directories and files (resolving parent dir).
#[test]
fn regression_explorer_go_to_dir_sends_quoted_cd() {
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut ctrl = AppController::new(store, rt);

    // Local pane case
    let local_pid = ctrl.open_local_tab(Some("/bin/sh"), None);
    let local_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    {
        let pane = ctrl.panes.get_mut(&local_pid).expect("local pane exists");
        if let Some(old) = pane.transport.take() {
            old.close();
        }
        pane.transport = Some(Arc::new(RecordingTransport {
            written: local_buf.clone(),
        }));
        pane.conn_state = PaneConnState::Connected;
    }

    ctrl.explorer_go_to_dir("/tmp/my dir/it's here", true);
    assert_eq!(
        String::from_utf8(local_buf.lock().unwrap().clone()).unwrap(),
        "cd '/tmp/my dir/it'\\''s here'\r"
    );

    local_buf.lock().unwrap().clear();
    ctrl.explorer_go_to_dir("/tmp/my dir/notes.txt", false);
    assert_eq!(
        String::from_utf8(local_buf.lock().unwrap().clone()).unwrap(),
        "cd '/tmp/my dir'\r"
    );

    // Remote SSH pane case
    let cfg = SshConnectConfig {
        host_label: "mock-ssh".into(),
        hostname: "127.0.0.1".into(),
        port: 1,
        username: "ops".into(),
        password: None,
        identity_file: None,
        key_passphrase: None,
        proxy: ProxyConfig::None,
        keepalive_secs: 30,
        cols: 80,
        rows: 24,
    };
    let remote_pid = ctrl.open_ssh_pane(None, cfg, "server".into(), EnvTag::None, None);
    let remote_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    {
        let pane = ctrl.panes.get_mut(&remote_pid).expect("remote pane exists");
        pane.transport = Some(Arc::new(RecordingTransport {
            written: remote_buf.clone(),
        }));
        pane.conn_state = PaneConnState::Connected;
    }

    ctrl.explorer_go_to_dir("/var/log/app's dir/server.log", false);
    assert_eq!(
        String::from_utf8(remote_buf.lock().unwrap().clone()).unwrap(),
        "cd '/var/log/app'\\''s dir'\r"
    );

    ctrl.close_pane(remote_pid);
    ctrl.close_pane(local_pid);
}

/// Regression 7: Explorer auto-sync follows OSC 7 and standalone `cd` commands while rejecting
/// compound commands (`cd /tmp && make`), and respects `explorer_follow_cwd`. Also verifies
/// terminal progress sync (OSC 9;4, OSC 133;C busy, and `show_terminal_progress` toggle).
#[test]
fn regression_explorer_cwd_sync_smart_filter_and_terminal_progress() {
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut ctrl = AppController::new(store, rt);

    let root = std::env::temp_dir().join(format!("termledge-cwd-sync-{}", uuid::Uuid::new_v4()));
    let dir_a = root.join("alpha");
    let dir_b = root.join("beta");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    let canon_a = std::fs::canonicalize(&dir_a).unwrap();
    let canon_b = std::fs::canonicalize(&dir_b).unwrap();

    let pid = ctrl.open_local_tab(Some("/bin/sh"), None);
    {
        let pane = ctrl.panes.get_mut(&pid).expect("pane exists");
        if let Some(old) = pane.transport.take() {
            old.close();
        }
        pane.transport = Some(Arc::new(RecordingTransport {
            written: Arc::new(Mutex::new(Vec::new())),
        }));
        pane.conn_state = PaneConnState::Connected;
    }

    // 1. Standalone `cd` syncs local explorer directory via smart filter
    ctrl.explorer_local_dirs.insert(pid, canon_a.clone());
    let target = termledge_core::terminal::parse_smart_cd_command("cd ../beta")
        .expect("standalone cd accepted");
    ctrl.apply_smart_cd_target(pid, &target);
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_b));

    // 2. `cd -` jumps back to previous directory
    let back = termledge_core::terminal::parse_smart_cd_command("cd -").expect("cd - accepted");
    ctrl.apply_smart_cd_target(pid, &back);
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_a));

    // 3. Compound command with `cd` inside is rejected by smart filter
    assert!(termledge_core::terminal::parse_smart_cd_command("cd ../beta && make build").is_none());

    // 4. Disabling `explorer_follow_cwd` suppresses OSC 7 & cd sync
    ctrl.settings.explorer_follow_cwd = false;
    ctrl.apply_terminal_cwd_sync(pid, &canon_b.to_string_lossy());
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_a));

    // Re-enabling allows OSC 7 sync through
    ctrl.settings.explorer_follow_cwd = true;
    ctrl.apply_terminal_cwd_sync(pid, &canon_b.to_string_lossy());
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_b));

    // 5. OSC 9;4 determinate, error, paused, and indeterminate progress sync
    let now = std::time::Instant::now();
    ctrl.panes
        .get(&pid)
        .unwrap()
        .engine
        .advance(b"\x1b]9;4;1;60\x07");
    let (st, val) = ctrl.effective_pane_progress(pid, now);
    assert_eq!(st, 1);
    assert!((val - 0.60).abs() < 0.001);

    ctrl.panes
        .get(&pid)
        .unwrap()
        .engine
        .advance(b"\x1b]9;4;2;80\x07");
    let (st, val) = ctrl.effective_pane_progress(pid, now);
    assert_eq!(st, 2);
    assert!((val - 0.80).abs() < 0.001);

    // 6. Disabling `show_terminal_progress` hides progress immediately
    ctrl.settings.show_terminal_progress = false;
    assert_eq!(ctrl.effective_pane_progress(pid, now), (0, 0.0));
    ctrl.settings.show_terminal_progress = true;

    // 7. Clearing OSC 9;4 and emitting OSC 133;C shows indeterminate after 450ms threshold
    ctrl.panes
        .get(&pid)
        .unwrap()
        .engine
        .advance(b"\x1b]9;4;0\x07\x1b]133;C\x07");
    let later = std::time::Instant::now() + std::time::Duration::from_millis(600);
    assert_eq!(ctrl.effective_pane_progress(pid, later), (3, 0.0));

    // OSC 133;D clears busy state
    ctrl.panes
        .get(&pid)
        .unwrap()
        .engine
        .advance(b"\x1b]133;D;0\x07");
    assert_eq!(ctrl.effective_pane_progress(pid, later), (0, 0.0));

    // 8. Inline scraped progress from `apt install` drives determinate 0-100% bar without OSC 9;4
    ctrl.panes
        .get(&pid)
        .unwrap()
        .engine
        .advance(b"\x1b7\x1b[24;0f\x1b[42mProgress: [ 73%]\x1b[49m\x1b8");
    let (st, val) = ctrl.effective_pane_progress(pid, std::time::Instant::now());
    assert_eq!(st, 1);
    assert!((val - 0.73).abs() < 0.001);

    // 9. Returning to OSC 7 / prompt clears scraped progress
    ctrl.panes
        .get(&pid)
        .unwrap()
        .engine
        .advance(b"\x1b]133;A\x07");
    assert_eq!(
        ctrl.effective_pane_progress(pid, std::time::Instant::now()),
        (0, 0.0)
    );

    // 10. Question (yellow flash, state 5) and Error (red slow wave, state 6) respect settings & expiry
    let t0 = std::time::Instant::now();
    ctrl.panes.get_mut(&pid).unwrap().attention =
        Some((termledge_core::terminal::TerminalAttention::Question, t0));
    ctrl.settings.terminal_alert_question_secs = 5;
    assert_eq!(ctrl.effective_pane_progress(pid, t0), (5, 0.0));
    assert_eq!(
        ctrl.effective_pane_progress(pid, t0 + std::time::Duration::from_secs(6)),
        (0, 0.0)
    );
    // Disabling Question alert hides it immediately
    ctrl.settings.terminal_alert_question = false;
    assert_eq!(ctrl.effective_pane_progress(pid, t0), (0, 0.0));
    ctrl.settings.terminal_alert_question = true;

    // Error wave (state 6) with `0` = until input stays visible indefinitely until cleared
    ctrl.panes.get_mut(&pid).unwrap().attention =
        Some((termledge_core::terminal::TerminalAttention::Error, t0));
    ctrl.settings.terminal_alert_error_secs = 0;
    assert_eq!(
        ctrl.effective_pane_progress(pid, t0 + std::time::Duration::from_secs(999)),
        (6, 0.0)
    );
    ctrl.settings.terminal_alert_error = false;
    assert_eq!(ctrl.effective_pane_progress(pid, t0), (0, 0.0));

    ctrl.close_pane(pid);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn local_shell_exit_auto_closes_pane_and_falls_back_to_hosts() {
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut ctrl = AppController::new(store, rt);

    #[cfg(windows)]
    let (shell, exit_cmd) = (Some("cmd.exe"), b"exit\r\n".as_slice());
    #[cfg(not(windows))]
    let (shell, exit_cmd) = (Some("/bin/sh"), b"exit\n".as_slice());

    let pid = ctrl.open_local_tab(shell, None);
    assert!(ctrl.panes.contains_key(&pid));

    // Send `exit` directly to the PTY transport.
    ctrl.panes
        .get(&pid)
        .and_then(|p| p.transport.as_ref())
        .expect("local transport")
        .write(exit_cmd)
        .expect("write exit");

    // Drain runtime messages until the exited local pane closes automatically.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && ctrl.panes.contains_key(&pid) {
        ctrl.drain_runtime_messages();
        std::thread::sleep(std::time::Duration::from_millis(15));
    }

    assert!(
        !ctrl.panes.contains_key(&pid),
        "local shell pane should auto-close after clean `exit`"
    );
    let active = ctrl
        .active_tab_id()
        .and_then(|tid| ctrl.tabs.iter().find(|t| t.id == tid));
    assert!(
        active.is_some_and(|t| t.kind == termledge::app::TabKind::Hosts),
        "closing the last local tab on `exit` should open the Hosts launcher"
    );
}

#[test]
fn saved_host_password_persists_and_wires_into_open_host() {
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut ctrl = AppController::new(store.clone(), rt);

    let mut host = make_ssh_host("h-pw-1", "ws-personal", "pw-server", "127.0.0.1", 10);
    host.port = 1; // unreachable localhost port so test stays offline
    host.identity_file = None;
    host.password = Some("#Dxxxx".to_string());
    ctrl.persist_host(host.clone()).unwrap();

    // Reload from SQLite and confirm password round-tripped cleanly.
    let reloaded = store.lock().unwrap().list_hosts("ws-personal").unwrap();
    let saved = reloaded.iter().find(|h| h.id == "h-pw-1").expect("saved host");
    assert_eq!(saved.password.as_deref(), Some("#Dxxxx"));
    assert_eq!(saved.identity_file, None);

    // Opening the saved host passes the stored password into SshConnectConfig.
    ctrl.open_host("h-pw-1", None);
    let pane = ctrl
        .panes
        .values()
        .find(|p| p.host_id.as_deref() == Some("h-pw-1"))
        .expect("ssh pane opened");
    let cfg = pane.ssh_config.as_ref().expect("ssh_config present");
    assert_eq!(cfg.password.as_deref(), Some("#Dxxxx"));
    assert_eq!(cfg.identity_file, None);

    let pid = pane.id;
    ctrl.close_pane(pid);
}
