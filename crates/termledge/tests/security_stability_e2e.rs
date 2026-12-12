use std::sync::{Arc, Mutex};
use termledge::app::{AppController, PaneConnState};
use termledge::renderer::{PaneSurface, TerminalRasterizer};
use termledge_core::model::{CursorStyle, EnvTag, Host, Protocol, ProxyConfig};
use termledge_core::store::Store;
use termledge_core::terminal::TerminalEngine;
use termledge_core::theme::theme_by_id;
use termledge_core::transport::{SessionTransport, TransportError};
use termledge_ssh::client::SshConnectConfig;
use termledge_sync::config::SyncTargetConfig;
#[cfg(unix)]
use termledge_vault::Vault;

struct CapturingTransport {
    written: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl SessionTransport for CapturingTransport {
    fn write(&self, data: &[u8]) -> Result<(), TransportError> {
        self.written.lock().unwrap().push(data.to_vec());
        Ok(())
    }

    fn resize(&self, _cols: u16, _rows: u16) -> Result<(), TransportError> {
        Ok(())
    }

    fn close(&self) {}
}

#[test]
fn security_debug_redacts_all_credentials() {
    let secret = "#D_super_secret_pw_9981!";
    let host = Host {
        id: "h1".into(),
        workspace_id: "ws-personal".into(),
        folder: None,
        name: "prod".into(),
        protocol: Protocol::Ssh,
        hostname: "10.0.0.1".into(),
        port: 22,
        username: "root".into(),
        identity_file: None,
        password: Some(secret.into()),
        proxy: ProxyConfig::Socks5 {
            host: "127.0.0.1".into(),
            port: 1080,
            username: Some("proxy-u".into()),
            password: Some(secret.into()),
        },
        keepalive_secs: 30,
        serial: None,
        env_tag: EnvTag::Prod,
        os_id: None,
        os_pretty_name: None,
        icon_override: None,
        last_remote_dir: None,
        last_local_dir: None,
        created_at: 1,
        updated_at: 1,
    };
    let host_dbg = format!("{host:?}");
    assert!(!host_dbg.contains(secret), "Host Debug leaked secret");
    assert!(host_dbg.contains("[REDACTED]"));

    let ssh_cfg = SshConnectConfig {
        host_label: "prod".into(),
        hostname: "10.0.0.1".into(),
        port: 22,
        username: "root".into(),
        password: Some(secret.into()),
        identity_file: None,
        key_passphrase: Some(secret.into()),
        proxy: ProxyConfig::Http {
            host: "proxy.local".into(),
            port: 8080,
            username: Some("u".into()),
            password: Some(secret.into()),
        },
        keepalive_secs: 30,
        cols: 80,
        rows: 24,
    };
    let ssh_dbg = format!("{ssh_cfg:?}");
    assert!(!ssh_dbg.contains(secret), "SshConnectConfig Debug leaked secret");
    assert!(ssh_dbg.contains("[REDACTED]"));

    for sync_cfg in [
        SyncTargetConfig::WebDav {
            url: "https://dav.example.com/a".into(),
            username: "u".into(),
            password: secret.into(),
        },
        SyncTargetConfig::S3 {
            endpoint: "https://s3.example.com".into(),
            bucket: "b".into(),
            region: "us-east-1".into(),
            access_key: "ak".into(),
            secret_key: secret.into(),
            object_key: "obj".into(),
        },
        SyncTargetConfig::Rest {
            url: "https://api.example.com".into(),
            bearer_token: secret.into(),
        },
        SyncTargetConfig::GoogleDrive {
            client_id: "cid".into(),
            access_token: Some(secret.into()),
            refresh_token: Some(secret.into()),
            file_id: None,
            api_base_url: None,
            token_endpoint: None,
        },
    ] {
        let dbg = format!("{sync_cfg:?}");
        assert!(!dbg.contains(secret), "SyncTargetConfig Debug leaked secret");
        assert!(dbg.contains("[REDACTED]"));
    }
}

#[test]
fn security_explorer_go_to_dir_blocks_control_char_injection() {
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut ctrl = AppController::new(store, rt);

    let pid = ctrl.open_local_tab(Some("/bin/sh"), None);
    let written = Arc::new(Mutex::new(Vec::new()));
    {
        let pane = ctrl.panes.get_mut(&pid).unwrap();
        if let Some(old) = pane.transport.take() {
            old.close();
        }
        pane.transport = Some(Arc::new(CapturingTransport {
            written: written.clone(),
        }));
        pane.conn_state = PaneConnState::Connected;
    }

    // Malicious directory names containing newline, carriage return, NUL, or ESC must be rejected.
    for malicious in [
        "/tmp/foo\nrm -rf /",
        "/tmp/foo\rid",
        "/tmp/foo\0bar",
        "/tmp/foo\x1b]7;file:///etc\x07",
    ] {
        ctrl.explorer_go_to_dir(malicious, true);
    }
    assert!(
        written.lock().unwrap().is_empty(),
        "control-char paths must never be injected into PTY"
    );

    // Legitimate path with spaces and quotes still works safely.
    ctrl.explorer_go_to_dir("/tmp/it's a dir", true);
    assert_eq!(written.lock().unwrap().len(), 1);

    ctrl.close_pane(pid);
}

#[cfg(unix)]
#[test]
fn security_db_and_vault_files_are_owner_only_0600() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("termledge-perms-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("termledge.db");
    let vault_path = dir.join("vault.db");

    let _store = Store::open(&db_path).unwrap();
    let _vault = Vault::open(&vault_path).unwrap();

    let db_mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
    let vault_mode = std::fs::metadata(&vault_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(db_mode, 0o600, "termledge.db must be 0600 on Unix");
    assert_eq!(vault_mode, 0o600, "vault.db must be 0600 on Unix");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stability_terminal_fuzz_osc_overflow_and_resize_thrash() {
    let engine = TerminalEngine::new(80, 24, 2_000);
    let theme = theme_by_id("nord");
    let mut raster = TerminalRasterizer::new("JetBrains Mono", 13, 1.25, 1.0);
    let mut surface = PaneSurface::default();

    // 1. Oversized 128 KB unterminated OSC sequence + BEL terminator must not panic or hang.
    let mut huge_osc = b"\x1b]7;file://host/".to_vec();
    huge_osc.resize(131_072, b'a');
    huge_osc.push(0x07);
    let _ = engine.advance(&huge_osc);
    assert!(
        engine.take_cwd_update().is_none(),
        "overflowed OSC payload must be discarded"
    );

    // 2. Malformed UTF-8, CSI/OSC fragments, wide CJK/emoji, SGR DIM/italic/blink bursts.
    let nasty_chunks: &[&[u8]] = &[
        b"\xff\xfe\xfd\x80\x81\xc0\xaf",
        b"\x1b[99999;99999H\x1b[2;3;4;38;2;255;128;64m\xe4\xb8\xad\xe6\x96\x87\xf0\x9f\x9a\x80\x1b[0m\r\n",
        b"\x1b]9;4;1;999999\x07\x1b]133;C\x07\x1b]133;D;255\x07",
        b"\x1b[?1049hALT SCREEN\x1b[?1049lBACK TO MAIN\r\n",
    ];
    for _ in 0..40 {
        for chunk in nasty_chunks {
            let _ = engine.advance(chunk);
        }
    }

    // 3. Rapid resize thrashing including extreme small & large sizes + rasterization.
    for (cols, rows) in [(2, 2), (1, 1), (220, 60), (40, 12), (100, 30)] {
        engine.resize(cols, rows);
        let snap = engine.snapshot(&theme);
        let pix = raster.render_into(
            &mut surface,
            &snap,
            &theme,
            CursorStyle::Bar,
            true,
            0,
            &[],
            None,
            None,
        );
        assert!(pix.width() > 0 && pix.height() > 0);
    }
}

#[test]
fn stability_rapid_splits_workspace_switch_and_clean_shutdown() {
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut ctrl = AppController::new(store, rt);

    #[cfg(windows)]
    let shell = Some("cmd.exe");
    #[cfg(not(windows))]
    let shell = Some("/bin/sh");

    let mut pids = Vec::new();
    pids.push(ctrl.open_local_tab(shell, None));
    for i in 0..5 {
        pids.push(ctrl.open_local_tab(shell, Some(i % 2 == 0)));
    }
    assert_eq!(ctrl.panes.len(), 6);

    // Close half the panes out of order, verify remaining panes stay healthy.
    ctrl.close_pane(pids[2]);
    ctrl.close_pane(pids[0]);
    ctrl.close_pane(pids[4]);
    assert_eq!(ctrl.panes.len(), 3);

    // Clean shutdown closes all remaining transports without hanging or panicking.
    ctrl.shutdown();
    assert!(ctrl.panes.is_empty());
}
