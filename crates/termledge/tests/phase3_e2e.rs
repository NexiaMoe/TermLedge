use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use termledge::app::AppController;
use termledge::renderer::{PaneSurface, TerminalRasterizer};
use termledge_core::model::{AppSettings, CursorStyle, EnvTag, Snippet, WindowTint, WorkspaceProfile};
use termledge_core::snippets::{SnippetVariable, extract_variables, render_snippet};
use termledge_core::store::Store;
use termledge_core::terminal::{CellPoint, TerminalEngine, TextSelection};
use termledge_core::theme::theme_by_id;
use termledge_vault::{KeypairAlgo, Vault, VaultError, VaultSecretKind, generate_ssh_keypair};

/// E2E 1: Encrypted Vault lifecycle (create, wrong-password rejection, unlock, secret CRUD,
/// auto-lock timeout) + real Ed25519 SSH keypair generation with OpenSSH format & 0600 permissions.
#[test]
fn e2e_vault_lifecycle_encryption_and_keygen() {
    let tmp = TempDir::new().expect("tempdir");
    let vault_path = tmp.path().join("vault.db");

    // 1. Create vault, reject wrong password, unlock with master password.
    let mut vault = Vault::open(&vault_path).expect("open vault");
    assert!(!vault.is_initialized().unwrap());
    assert!(!vault.is_unlocked());

    vault.create("master-pass-phase3").expect("create vault");
    assert!(vault.is_initialized().unwrap());
    assert!(vault.is_unlocked());

    vault.lock();
    assert!(!vault.is_unlocked());
    assert!(matches!(
        vault.unlock("wrong-password"),
        Err(VaultError::InvalidPassword)
    ));
    assert!(!vault.is_unlocked());

    vault.unlock("master-pass-phase3").expect("unlock vault");
    assert!(vault.is_unlocked());

    // 2. Put, list, decrypt, and delete secrets.
    let pw_meta = vault
        .put_secret(
            None,
            "prod-bastion-pw",
            VaultSecretKind::Password,
            b"s3cr3t-p@ssword",
        )
        .expect("put password secret");
    let phrase_meta = vault
        .put_secret(
            None,
            "deploy-key-passphrase",
            VaultSecretKind::Passphrase,
            b"correct-horse-battery",
        )
        .expect("put passphrase secret");

    let listed = vault.list_secrets().expect("list secrets");
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().any(|m| m.id == pw_meta.id && m.label == "prod-bastion-pw"));
    assert_eq!(
        vault.get_secret(&pw_meta.id).unwrap().as_slice(),
        b"s3cr3t-p@ssword"
    );

    vault.delete_secret(&phrase_meta.id).expect("delete secret");
    assert_eq!(vault.list_secrets().unwrap().len(), 1);
    assert!(matches!(
        vault.get_secret(&phrase_meta.id),
        Err(VaultError::SecretNotFound(_))
    ));

    // 3. Auto-lock timer enforces locking after inactivity.
    vault.set_auto_lock_secs(1);
    assert!(!vault.check_auto_lock());
    std::thread::sleep(Duration::from_millis(1050));
    assert!(vault.check_auto_lock(), "vault should auto-lock after timeout");
    assert!(!vault.is_unlocked());
    assert!(matches!(
        vault.get_secret(&pw_meta.id),
        Err(VaultError::Locked)
    ));

    // Reopen persistent vault from disk and unlock cleanly.
    drop(vault);
    let mut reopened = Vault::open(&vault_path).expect("reopen vault");
    assert!(reopened.is_initialized().unwrap());
    assert!(!reopened.is_unlocked());
    reopened.unlock("master-pass-phase3").expect("unlock reopened vault");
    assert_eq!(
        reopened.get_secret(&pw_meta.id).unwrap().as_slice(),
        b"s3cr3t-p@ssword"
    );

    // 4. Generate real Ed25519 SSH keypair in temp dir and store PEM in vault.
    let ssh_dir = tmp.path().join("ssh");
    let kp = generate_ssh_keypair(
        KeypairAlgo::Ed25519,
        "id_termledge_e2e",
        "ops@termledge.test",
        None,
        &ssh_dir,
    )
    .expect("generate ed25519 keypair");

    assert!(kp.private_key_path.exists());
    assert!(kp.public_key_path.exists());
    assert!(kp.fingerprint.starts_with("SHA256:"));
    assert!(kp.public_key_openssh.starts_with("ssh-ed25519 "));
    assert!(kp.public_key_openssh.ends_with("ops@termledge.test"));

    let disk_priv = std::fs::read_to_string(&kp.private_key_path).expect("read private key");
    assert!(disk_priv.contains("BEGIN OPENSSH PRIVATE KEY"));
    assert!(disk_priv.contains("END OPENSSH PRIVATE KEY"));

    let disk_pub = std::fs::read_to_string(&kp.public_key_path).expect("read public key");
    assert_eq!(disk_pub.trim(), kp.public_key_openssh);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&kp.private_key_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "private key must have 0600 permissions");
    }

    let stored_key = reopened
        .put_secret(
            None,
            "id_termledge_e2e",
            VaultSecretKind::SshKey,
            kp.private_key_pem.as_bytes(),
        )
        .expect("store generated key in vault");
    assert_eq!(
        reopened.get_secret(&stored_key.id).unwrap().as_slice(),
        kp.private_key_pem.as_bytes()
    );

    // Verify Vault settings round-trip into AppController::new_with_vault.
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    {
        let s = store.lock().unwrap();
        let settings = AppSettings {
            vault_auto_lock_mins: 20,
            vault_use_keychain: true,
            ..Default::default()
        };
        s.save_settings(&settings).unwrap();
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let ctrl = AppController::new_with_vault(store, reopened, runtime);
    assert_eq!(ctrl.vault.auto_lock_secs(), 20 * 60);
    assert!(ctrl.settings.vault_use_keychain);
    assert!(ctrl.vault.is_unlocked());
}

/// E2E 2: Snippets CRUD, shared vs workspace-scoped reload across workspaces,
/// variable extraction (`{{service:nginx}}`, `{{env}}`), and rendering with overrides & defaults.
#[test]
fn e2e_snippets_crud_and_variable_substitution() {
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

    let shared_snip = Snippet {
        updated_at_us: 0,
        id: "snip-shared".into(),
        workspace_id: None,
        name: "Restart Service".into(),
        body: "systemctl restart {{service:nginx}} --env={{env}} --timeout={{timeout:30}}".into(),
    };
    let work_snip = Snippet {
        updated_at_us: 0,
        id: "snip-work".into(),
        workspace_id: Some(ws_work.clone()),
        name: "Work Deploy".into(),
        body: "deploy-ctl rollout {{service:api}}".into(),
    };
    let personal_snip = Snippet {
        updated_at_us: 0,
        id: "snip-personal".into(),
        workspace_id: Some(ws_personal.clone()),
        name: "Homelab Status".into(),
        body: "pvecm status".into(),
    };

    {
        let s = store.lock().unwrap();
        s.upsert_snippet(&shared_snip).unwrap();
        s.upsert_snippet(&work_snip).unwrap();
        s.upsert_snippet(&personal_snip).unwrap();
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut ctrl = AppController::new(store.clone(), runtime);

    // Active workspace is Personal -> sees shared + personal, NOT work.
    assert!(ctrl.snippets.iter().any(|s| s.id == "snip-shared"));
    assert!(ctrl.snippets.iter().any(|s| s.id == "snip-personal"));
    assert!(!ctrl.snippets.iter().any(|s| s.id == "snip-work"));

    // Switch to Work -> sees shared + work, NOT personal.
    ctrl.select_workspace(&ws_work);
    assert!(ctrl.snippets.iter().any(|s| s.id == "snip-shared"));
    assert!(ctrl.snippets.iter().any(|s| s.id == "snip-work"));
    assert!(!ctrl.snippets.iter().any(|s| s.id == "snip-personal"));

    // Delete work snippet and verify persistence.
    ctrl.delete_snippet("snip-work");
    assert!(!ctrl.snippets.iter().any(|s| s.id == "snip-work"));
    assert_eq!(store.lock().unwrap().list_snippets(&ws_work).unwrap().len(), 1);

    // Variable extraction & rendering with overrides + defaults.
    let vars = extract_variables(&shared_snip.body);
    assert_eq!(
        vars,
        vec![
            SnippetVariable {
                name: "service".into(),
                default_value: Some("nginx".into()),
            },
            SnippetVariable {
                name: "env".into(),
                default_value: None,
            },
            SnippetVariable {
                name: "timeout".into(),
                default_value: Some("30".into()),
            },
        ]
    );

    let mut values = HashMap::new();
    values.insert("service".into(), "caddy".into());
    values.insert("env".into(), "staging".into());
    // Omit `timeout` to exercise default fallback.
    let rendered = render_snippet(&shared_snip.body, &values);
    assert_eq!(
        rendered,
        "systemctl restart caddy --env=staging --timeout=30"
    );

    // Empty override also falls back to default.
    values.insert("service".into(), String::new());
    let rendered_default = render_snippet(&shared_snip.body, &values);
    assert_eq!(
        rendered_default,
        "systemctl restart nginx --env=staging --timeout=30"
    );
}

/// E2E 3: Broadcast input across split panes in the active tab with `prod` confirmation guardrail.
#[test]
fn e2e_broadcast_input_and_prod_guardrail() {
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut ctrl = AppController::new(store, runtime);

    // Open two real local PTY panes in the same tab.
    let p_dev = ctrl.open_local_tab(Some("/bin/sh"), None);
    let p_prod = ctrl.open_local_tab(Some("/bin/sh"), Some(true));

    {
        let pane_dev = ctrl.panes.get_mut(&p_dev).unwrap();
        pane_dev.title = "dev-app-1".into();
        pane_dev.env_tag = EnvTag::Dev;
    }
    {
        let pane_prod = ctrl.panes.get_mut(&p_prod).unwrap();
        pane_prod.title = "prod-db-1".into();
        pane_prod.env_tag = EnvTag::Prod;
    }

    // 1. Prod guardrail triggers confirmation modal warning and does NOT enable immediately.
    assert!(ctrl.has_prod_pane_in_active_tab());
    let warning = ctrl
        .request_toggle_broadcast_state()
        .expect("expected prod confirmation warning");
    assert!(
        warning.contains("prod-db-1"),
        "warning should name the prod pane, got: {warning}"
    );
    assert!(ctrl.pending_broadcast_confirm);
    assert_eq!(ctrl.target_panes_for_input(p_dev), vec![p_dev]);

    // Declining keeps broadcast disabled.
    ctrl.confirm_broadcast_prod(false);
    assert!(!ctrl.pending_broadcast_confirm);
    assert_eq!(ctrl.target_panes_for_input(p_dev), vec![p_dev]);

    // 2. Confirming enables broadcast for BOTH panes in the tab.
    assert!(ctrl.request_toggle_broadcast_state().is_some());
    ctrl.confirm_broadcast_prod(true);
    assert!(!ctrl.pending_broadcast_confirm);
    let targets = ctrl.target_panes_for_input(p_dev);
    assert_eq!(targets.len(), 2);
    assert!(targets.contains(&p_dev));
    assert!(targets.contains(&p_prod));

    // 3. Send keystrokes via `handle_term_key` to `p_dev` and verify BOTH PTYs receive them!
    let cmd = "echo TERMLEDGE_BROADCAST_OK";
    for ch in cmd.chars() {
        let s = ch.to_string();
        assert!(ctrl.handle_term_key(p_dev, &s, false, false, false, false));
    }
    assert!(ctrl.handle_term_key(p_dev, "\n", false, false, false, false));

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_dev = false;
    let mut saw_prod = false;
    while Instant::now() < deadline && !(saw_dev && saw_prod) {
        ctrl.drain_runtime_messages();
        if !saw_dev
            && !ctrl.panes[&p_dev]
                .engine
                .find_visible_matches("TERMLEDGE_BROADCAST_OK", true)
                .is_empty()
        {
            saw_dev = true;
        }
        if !saw_prod
            && !ctrl.panes[&p_prod]
                .engine
                .find_visible_matches("TERMLEDGE_BROADCAST_OK", true)
                .is_empty()
        {
            saw_prod = true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(saw_dev, "expected dev pane PTY to receive broadcast input");
    assert!(saw_prod, "expected prod pane PTY to receive broadcast input");

    // 4. Toggling again turns broadcast off immediately without warning.
    assert!(ctrl.request_toggle_broadcast_state().is_none());
    assert_eq!(ctrl.target_panes_for_input(p_dev), vec![p_dev]);

    ctrl.close_pane(p_prod);
    ctrl.close_pane(p_dev);
}

/// E2E 4: Session logging start -> write command to live local PTY -> stop -> verify log file.
#[test]
fn e2e_session_logging_start_write_stop() {
    let tmp = TempDir::new().expect("tempdir");
    let log_path = tmp.path().join("logs").join("e2e-session.log");

    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut ctrl = AppController::new(store, runtime);

    let pid = ctrl.open_local_tab(Some("/bin/sh"), None);
    assert!(!ctrl.panes[&pid].engine.is_logging());

    let started = ctrl.toggle_session_log(pid, Some(log_path.clone()));
    assert_eq!(started.as_deref(), Some(log_path.as_path()));
    assert!(ctrl.panes[&pid].engine.is_logging());

    let cmd = "echo TERMLEDGE_SESSION_LOG_OK";
    for ch in cmd.chars() {
        let s = ch.to_string();
        assert!(ctrl.handle_term_key(pid, &s, false, false, false, false));
    }
    assert!(ctrl.handle_term_key(pid, "\n", false, false, false, false));

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_marker = false;
    while Instant::now() < deadline && !saw_marker {
        ctrl.drain_runtime_messages();
        if !ctrl.panes[&pid]
            .engine
            .find_visible_matches("TERMLEDGE_SESSION_LOG_OK", true)
            .is_empty()
        {
            saw_marker = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(saw_marker, "expected PTY output marker in terminal grid");

    // Stop logging and verify file contents.
    assert!(ctrl.toggle_session_log(pid, None).is_none());
    assert!(!ctrl.panes[&pid].engine.is_logging());

    let logged = std::fs::read_to_string(&log_path).expect("read session log file");
    assert!(
        logged.contains("TERMLEDGE_SESSION_LOG_OK"),
        "session log file must contain captured PTY output, got: {logged:?}"
    );

    ctrl.close_pane(pid);
}

/// E2E 5: Mouse text selection (double-click word bounds & multi-line drag) + selection highlight rasterization.
#[test]
fn e2e_text_selection_word_select_and_highlight_render() {
    let engine = TerminalEngine::new(60, 8, 500);
    engine.advance(b"ssh deploy@10.0.4.12:/var/log/app.log\r\nsecond line content\r\n");

    let theme = theme_by_id("dark-copper");
    let snap = engine.snapshot(&theme);

    // 1. Word selection around user@host:path token.
    let word_sel = snap.word_bounds_at(0, 12).expect("word bounds expected");
    assert_eq!(
        snap.extract_text(word_sel),
        "deploy@10.0.4.12:/var/log/app.log"
    );

    // 2. Multi-line reverse drag selection.
    let drag_sel = TextSelection {
        anchor: CellPoint { row: 1, col: 5 },
        focus: CellPoint { row: 0, col: 4 },
    };
    assert_eq!(
        snap.extract_text(drag_sel),
        "deploy@10.0.4.12:/var/log/app.log\nsecond"
    );

    // 3. Render plain vs selected vs cleared selection using TerminalRasterizer::render_into.
    let mut rasterizer = TerminalRasterizer::new("Menlo", 13, 1.3, 1.0);
    let mut surface = PaneSurface::default();

    let plain = rasterizer.render_into(
        &mut surface,
        &snap,
        &theme,
        CursorStyle::Block,
        true,
        255,
        &[],
        None,
        None,
    );
    let selected = rasterizer.render_into(
        &mut surface,
        &snap,
        &theme,
        CursorStyle::Block,
        true,
        255,
        &[],
        None,
        Some(word_sel),
    );
    assert_ne!(
        plain.as_slice(),
        selected.as_slice(),
        "selection highlight must visually change rendered pixels"
    );

    let sel_bg = theme.selection_bg;
    let sel_pixels = selected
        .as_slice()
        .iter()
        .filter(|px| px.r == sel_bg.0 && px.g == sel_bg.1 && px.b == sel_bg.2)
        .count();
    assert!(
        sel_pixels > 50,
        "expected pixels filled with theme.selection_bg, found {sel_pixels}"
    );

    // Clearing selection back to None must invalidate & restore original plain frame.
    let cleared = rasterizer.render_into(
        &mut surface,
        &snap,
        &theme,
        CursorStyle::Block,
        true,
        255,
        &[],
        None,
        None,
    );
    assert_eq!(
        plain.as_slice(),
        cleared.as_slice(),
        "clearing selection must restore original unhighlighted pixels"
    );
}
