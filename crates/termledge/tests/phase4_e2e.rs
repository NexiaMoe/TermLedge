use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use termledge::app::{AppController, PaneConnState, RuntimeMessage, normalize_identity_path};
use termledge_core::model::{
    EnvTag, Host, Protocol, ProxyConfig, Snippet, TunnelConfig, TunnelKind, WindowTint,
    WorkspaceProfile,
};
use termledge_core::store::Store;
use termledge_core::theme::builtin_themes;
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

    let bundle_a1 = dev_a.build_workspace_sync_bundle(&ws_id);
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

    let bundle_b1 = dev_b.build_workspace_sync_bundle(&ws_id);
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
    let bundle_a2 = dev_a.build_workspace_sync_bundle(&ws_id);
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
    dev_a.delete_host("host-staging-ap-1");
    assert!(!dev_a.hosts.iter().any(|h| h.id == "host-staging-ap-1"));
    assert!(
        dev_a
            .deleted_host_ids
            .get(&ws_id)
            .is_some_and(|m| m.contains_key("host-staging-ap-1")),
        "delete_host must record a sync tombstone"
    );

    let bundle_a3 = dev_a.build_workspace_sync_bundle(&ws_id);
    let out_a3 = srv_rt
        .block_on(sync_workspace(&bundle_a3, &sync_cfg, &key))
        .expect("device A tombstone sync");
    dev_a.apply_sync_outcome(&ws_id, out_a3);

    let bundle_b2 = dev_b.build_workspace_sync_bundle(&ws_id);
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

    srv_handle.abort();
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
        "FileTransfer.toggle_display_mode",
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
