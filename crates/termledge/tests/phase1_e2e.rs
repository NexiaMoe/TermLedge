use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use termledge::app::AppController;
use termledge::renderer::{PaneSurface, TerminalRasterizer};
use termledge_core::model::{
    AppSettings, CursorStyle, EnvTag, Host, LayoutMode, Protocol, ProxyConfig, SerialConfig,
    SerialFlowControl, SerialParity, WindowTint, WorkspaceProfile,
};
use termledge_core::ssh_config::{export_ssh_config, import_ssh_config};
use termledge_core::store::Store;
use termledge_core::terminal::TerminalEngine;
use termledge_core::theme::{TerminalTheme, builtin_themes};
use termledge_core::transport::{LocalPtySession, SessionEvent, SessionTransport};
use termledge_core::workspace::SplitTree;
use tokio::sync::mpsc;

fn theme_by_id(id: &str) -> TerminalTheme {
    builtin_themes()
        .into_iter()
        .find(|t| t.id == id)
        .expect("theme exists")
}

fn make_ssh_host(workspace_id: impl Into<String>, name: &str, hostname: &str, username: &str) -> Host {
    Host {
        id: uuid::Uuid::new_v4().to_string(),
        workspace_id: workspace_id.into(),
        folder: None,
        name: name.into(),
        protocol: Protocol::Ssh,
        hostname: hostname.into(),
        port: 22,
        username: username.into(),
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

/// E2E 1: Real Local PTY -> TerminalEngine (alacritty_terminal) -> Incremental RGBA8 Rasterizer.
#[test]
fn e2e_local_pty_terminal_engine_and_rasterizer() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let pty = LocalPtySession::spawn(80, 24, Some("/bin/sh"), tx).expect("spawn local pty");
    let engine = TerminalEngine::new(80, 24, 2_000);
    let theme = theme_by_id("dark-copper");

    pty.write(b"echo TERMLEDGE_E2E_PTY_OK\r")
        .expect("write marker command");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_marker = false;
    while Instant::now() < deadline && !saw_marker {
        while let Ok(ev) = rx.try_recv() {
            if let SessionEvent::Output(bytes) = ev {
                engine.advance(&bytes);
            }
        }
        if !engine
            .find_visible_matches("TERMLEDGE_E2E_PTY_OK", true)
            .is_empty()
        {
            saw_marker = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    assert!(saw_marker, "expected PTY output marker in terminal grid");

    let snap = engine.snapshot(&theme);
    let mut rasterizer = TerminalRasterizer::new("Menlo", 13, 1.3, 1.0);
    let mut surface = PaneSurface::default();
    let buf1 = rasterizer.render_into(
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
    assert_eq!(buf1.width(), (snap.cols as u32) * rasterizer.cell_w);
    assert_eq!(buf1.height(), (snap.rows as u32) * rasterizer.cell_h);

    // Must contain non-background pixels (rendered text & cursor).
    let bg = theme.bg;
    let non_bg = buf1
        .as_slice()
        .iter()
        .filter(|px| px.r != bg.0 || px.g != bg.1 || px.b != bg.2)
        .count();
    assert!(
        non_bg > 50,
        "expected visible rendered text pixels, found only {non_bg}"
    );

    // Incremental second render with unchanged snapshot must remain identical.
    let buf2 = rasterizer.render_into(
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
    assert_eq!(buf1.as_slice(), buf2.as_slice());

    pty.close();
}

/// E2E 2: Split pane layout engine across Flush and Islands modes (split, drag, reset, close).
#[test]
fn e2e_split_tree_flush_and_islands() {
    let mut tree = SplitTree::single(1);
    assert!(tree.split_pane(1, 2, true));
    assert!(tree.split_pane(2, 3, false));
    assert_eq!(tree.pane_count(), 3);

    for mode in [LayoutMode::Flush, LayoutMode::Islands] {
        let (rects, divs) = tree.solve(1200.0, 800.0, 2.0, mode);
        assert_eq!(rects.len(), 3);
        assert_eq!(divs.len(), 2);

        // No pair of panes may overlap.
        for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                let a = rects[i];
                let b = rects[j];
                let overlap_x = a.x < b.x + b.width && a.x + a.width > b.x;
                let overlap_y = a.y < b.y + b.height && a.y + a.height > b.y;
                assert!(
                    !(overlap_x && overlap_y),
                    "panes {a:?} and {b:?} overlap in mode {mode:?}"
                );
            }
        }
    }

    // Drag first divider to 30% and verify pane 1 narrows, then reset back to 50%.
    let (_, divs_before) = tree.solve(1200.0, 800.0, 1.0, LayoutMode::Islands);
    let div_id = divs_before[0].divider_id;
    assert!(tree.set_divider_ratio(div_id, 0.30));
    let (rects_dragged, _) = tree.solve(1200.0, 800.0, 1.0, LayoutMode::Islands);
    let p1 = rects_dragged.iter().find(|r| r.pane_id == 1).unwrap();
    assert!(p1.width < 400.0, "expected pane 1 narrowed, got {}", p1.width);

    assert!(tree.reset_divider(div_id));
    let (rects_reset, _) = tree.solve(1200.0, 800.0, 1.0, LayoutMode::Islands);
    let p1_reset = rects_reset.iter().find(|r| r.pane_id == 1).unwrap();
    assert!(
        (p1_reset.width - 596.0).abs() <= 4.0,
        "expected pane 1 reset near half width, got {}",
        p1_reset.width
    );

    // Close pane 2 and verify remaining panes expand cleanly.
    assert!(tree.close_pane(2).is_some());
    assert_eq!(tree.pane_count(), 2);
}

/// E2E 3: Workspaces isolation & SQLite persistence (separate host lists, tints, delete cascade).
#[test]
fn e2e_workspaces_isolation_and_persistence() {
    let store = Store::open_in_memory().expect("open in-memory store");
    let workspaces = store.list_workspaces().expect("default workspaces");
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0].id, "ws-personal");
    assert_eq!(workspaces[0].name, "Personal");
    let personal_id = workspaces[0].id.clone();

    // Explicitly create a 2nd workspace ("Work") and a 3rd workspace ("Acme Corp")
    let work_ws = WorkspaceProfile {
        id: "ws-work".into(),
        name: "Work".into(),
        badge_color: "#D4845A".into(),
        window_tint: WindowTint::Midnight,
        theme_override: None,
        bg_image_override: None,
        sync_target: None,
        sort_order: 1,
    };
    store.upsert_workspace(&work_ws).unwrap();
    let work_id = work_ws.id.clone();

    let client_ws = WorkspaceProfile {
        id: "ws-acme".into(),
        name: "Acme Corp".into(),
        badge_color: "#3FB9A8".into(),
        window_tint: WindowTint::Forest,
        theme_override: None,
        bg_image_override: None,
        sync_target: None,
        sort_order: 2,
    };
    store.upsert_workspace(&client_ws).unwrap();

    let initial_work = store.list_hosts(&work_id).unwrap().len();
    let initial_personal = store.list_hosts(&personal_id).unwrap().len();
    assert_eq!(initial_personal, 0, "ws-personal must start with 0 seeded hosts");
    assert_eq!(initial_work, 0);

    let mut h_work = make_ssh_host(work_id.clone(), "prod-db-1", "10.0.4.12", "deploy");
    h_work.env_tag = EnvTag::Prod;
    h_work.folder = Some("Production".into());
    store.upsert_host(&h_work).unwrap();

    let h_personal = make_ssh_host(personal_id.clone(), "pve-node-1", "192.168.10.250", "nexia");
    store.upsert_host(&h_personal).unwrap();

    let h_acme = make_ssh_host("ws-acme", "acme-bastion", "198.51.100.10", "ops");
    store.upsert_host(&h_acme).unwrap();

    let work_hosts = store.list_hosts(&work_id).unwrap();
    assert_eq!(work_hosts.len(), initial_work + 1);
    assert!(work_hosts.iter().any(|h| h.name == "prod-db-1"));
    assert!(!work_hosts.iter().any(|h| h.name == "pve-node-1"));

    let personal_hosts = store.list_hosts(&personal_id).unwrap();
    assert_eq!(personal_hosts.len(), initial_personal + 1);
    assert!(personal_hosts.iter().any(|h| h.name == "pve-node-1"));
    assert!(!personal_hosts.iter().any(|h| h.name == "prod-db-1"));
    assert_eq!(store.list_hosts("ws-acme").unwrap().len(), 1);

    // Deleting a workspace cascades its hosts without touching other workspaces.
    store.delete_workspace("ws-acme").unwrap();
    assert!(store.list_hosts("ws-acme").unwrap().is_empty());
    assert_eq!(store.list_hosts(&work_id).unwrap().len(), initial_work + 1);
    assert_eq!(
        store.list_hosts(&personal_id).unwrap().len(),
        initial_personal + 1
    );
}

/// E2E 4: Host CRUD with Jump Host / HTTP / SOCKS5 proxies, Serial framing, Settings roundtrip,
/// and `AppController::resolve_proxy` saved-host alias expansion.
#[test]
fn e2e_host_crud_proxies_serial_and_settings_persistence() {
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let ws_id = store.lock().unwrap().list_workspaces().unwrap()[0].id.clone();

    let mut bastion = make_ssh_host(ws_id.clone(), "bastion", "10.0.0.1", "jumpuser");
    bastion.port = 2222;
    bastion.keepalive_secs = 20;

    let mut internal = make_ssh_host(ws_id.clone(), "internal-db", "10.0.4.20", "dbadmin");
    internal.proxy = ProxyConfig::JumpHost {
        target: "bastion".into(),
    };
    internal.folder = Some("Production".into());
    internal.env_tag = EnvTag::Prod;
    internal.identity_file = Some("~/.ssh/id_ed25519".into());

    let mut socks_host = make_ssh_host(ws_id.clone(), "socks-node", "172.16.1.5", "ops");
    socks_host.proxy = ProxyConfig::Socks5 {
        host: "127.0.0.1".into(),
        port: 1080,
        username: Some("proxyu".into()),
        password: Some("proxyp".into()),
    };

    let mut http_host = make_ssh_host(ws_id.clone(), "http-node", "172.16.1.6", "ops");
    http_host.proxy = ProxyConfig::Http {
        host: "proxy.corp".into(),
        port: 8080,
        username: None,
        password: None,
    };

    let serial_host = Host {
        id: "serial-1".into(),
        workspace_id: ws_id.clone(),
        folder: Some("Lab".into()),
        name: "router-console".into(),
        protocol: Protocol::Serial,
        hostname: String::new(),
        port: 0,
        username: String::new(),
        identity_file: None,
        password: None,
        proxy: ProxyConfig::None,
        keepalive_secs: 0,
        serial: Some(SerialConfig {
            port_name: "/dev/ttyUSB0".into(),
            baud_rate: 57_600,
            data_bits: 7,
            stop_bits: 2,
            parity: SerialParity::Even,
            flow_control: SerialFlowControl::Hardware,
        }),
        env_tag: EnvTag::Dev,
        os_id: None,
        os_pretty_name: None,
        icon_override: None,
        last_remote_dir: None,
        last_local_dir: None,
        created_at: 1,
        updated_at: 1,
    };

    let initial_count = store.lock().unwrap().list_hosts(&ws_id).unwrap().len();
    assert_eq!(initial_count, 0, "ws-personal must start with 0 seeded hosts");
    {
        let s = store.lock().unwrap();
        for h in [&bastion, &internal, &socks_host, &http_host, &serial_host] {
            s.upsert_host(h).unwrap();
        }
        let settings = AppSettings {
            layout_mode: LayoutMode::Islands,
            window_opacity: 0.88,
            bg_image_path: Some("/tmp/wallpaper.png".into()),
            bg_image_opacity: 0.42,
            restore_tabs: false,
            confirm_close: false,
            default_shell: "/bin/zsh".into(),
            scrollback_lines: 25_000,
            copy_on_select: true,
            default_keepalive_secs: 45,
            auto_reconnect: false,
            ..Default::default()
        };
        s.save_settings(&settings).unwrap();
    }

    // Reload via AppController and confirm proxy alias resolution + settings persistence.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let ctrl = AppController::new(store.clone(), runtime);
    assert_eq!(ctrl.hosts.len(), initial_count + 5);
    assert_eq!(ctrl.settings.layout_mode, LayoutMode::Islands);
    assert!(!ctrl.settings.restore_tabs);
    assert_eq!(ctrl.settings.default_shell, "/bin/zsh");
    assert_eq!(ctrl.settings.scrollback_lines, 25_000);
    assert_eq!(ctrl.settings.default_keepalive_secs, 45);
    assert!(!ctrl.settings.auto_reconnect);

    let resolved = ctrl.resolve_proxy(&internal.proxy);
    assert_eq!(
        resolved,
        ProxyConfig::JumpHost {
            target: "jumpuser@10.0.0.1:2222".into()
        }
    );

    let reloaded_serial = ctrl.hosts.iter().find(|h| h.id == "serial-1").unwrap();
    let sc = reloaded_serial.serial.as_ref().unwrap();
    assert_eq!(sc.baud_rate, 57_600);
    assert_eq!(sc.data_bits, 7);
    assert_eq!(sc.stop_bits, 2);
    assert_eq!(sc.parity, SerialParity::Even);
    assert_eq!(sc.flow_control, SerialFlowControl::Hardware);

    // Edit & delete verification
    {
        let s = store.lock().unwrap();
        let mut edited = http_host.clone();
        edited.name = "http-node-renamed".into();
        s.upsert_host(&edited).unwrap();
        s.delete_host(&socks_host.id).unwrap();
        let hosts = s.list_hosts(&ws_id).unwrap();
        assert_eq!(hosts.len(), initial_count + 4);
        assert!(hosts.iter().any(|h| h.name == "http-node-renamed"));
        assert!(!hosts.iter().any(|h| h.id == socks_host.id));
    }
}

/// E2E 5: `~/.ssh/config` import + export round-trip with `Host *` defaults and `ProxyJump`.
#[test]
fn e2e_ssh_config_import_export_roundtrip() {
    let raw = r#"
Host *
    User defaultops
    ServerAliveInterval 25

Host bastion
    HostName 10.0.0.1
    Port 2222
    IdentityFile ~/.ssh/id_bastion

Host prod-api
    HostName 10.0.4.50
    User deploy
    ProxyJump bastion
"#;
    let imported = import_ssh_config(raw, "ws-personal");
    assert_eq!(imported.len(), 2);
    let b = imported.iter().find(|h| h.name == "bastion").unwrap();
    assert_eq!(b.username, "defaultops");
    assert_eq!(b.port, 2222);
    assert_eq!(b.keepalive_secs, 25);
    assert_eq!(b.identity_file.as_deref(), Some("~/.ssh/id_bastion"));

    let p = imported.iter().find(|h| h.name == "prod-api").unwrap();
    assert_eq!(p.username, "deploy");
    assert_eq!(
        p.proxy,
        ProxyConfig::JumpHost {
            target: "bastion".into()
        }
    );

    let exported = export_ssh_config(&imported);
    let reimported = import_ssh_config(&exported, "ws-personal");
    assert_eq!(reimported.len(), 2);
    let p2 = reimported.iter().find(|h| h.name == "prod-api").unwrap();
    assert_eq!(p2.hostname, "10.0.4.50");
    assert_eq!(p2.proxy, p.proxy);
}

/// E2E 6: FindBar search (case-sensitive & case-insensitive) + highlighted rasterization.
#[test]
fn e2e_find_search_and_highlight_render() {
    let engine = TerminalEngine::new(60, 10, 500);
    engine.advance(b"ERROR failed to connect\r\nerror retry succeeded\r\n");

    let ci = engine.find_visible_matches("error", false);
    assert_eq!(ci.len(), 2);

    let cs = engine.find_visible_matches("ERROR", true);
    assert_eq!(cs.len(), 1);
    assert_eq!(cs[0], (0, 0, 5));

    let theme = theme_by_id("dark-copper");
    let snap = engine.snapshot(&theme);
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
    let highlighted = rasterizer.render_into(
        &mut surface,
        &snap,
        &theme,
        CursorStyle::Block,
        true,
        255,
        &ci,
        Some(0),
        None,
    );
    assert_ne!(
        plain.as_slice(),
        highlighted.as_slice(),
        "find matches must visually highlight terminal cells"
    );
}

/// E2E 7: Automated Phase 1 Slint Callback Coverage Audit.
/// Parses every `callback ...` inside `export global` blocks in `crates/termledge-ui/ui/*.slint`
/// and fails the test if any Phase 1 callback is missing a `.on_<snake_name>(` handler in `main.rs`.
#[test]
fn e2e_all_phase1_slint_callbacks_are_wired() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let ui_dir = manifest_dir.join("../termledge-ui/ui");
    let main_rs_path = manifest_dir.join("src/main.rs");
    let main_src = std::fs::read_to_string(&main_rs_path).expect("read main.rs");

    // Explicitly documented Slint-default / lifecycle-only callbacks:
    let allowed_unwired: BTreeSet<&str> = [
        // Slint provides default implementation in chrome.slint (`toggle-sidebar => { ... }`)
        "Shell.toggle_sidebar",
        // Lifecycle notification after `Shell.hide-overlay()` sets overlay = 0
        "Shell.close_overlay",
    ]
    .into_iter()
    .collect();

    let mut discovered = Vec::new();
    for entry in std::fs::read_dir(&ui_dir).expect("read ui dir") {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("slint") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read slint file");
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
                        discovered.push((gname.clone(), cb_snake));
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
        discovered.len() >= 45,
        "expected >= 45 global callbacks across Slint UI, found {}",
        discovered.len()
    );

    let mut missing = Vec::new();
    for (global, cb_snake) in &discovered {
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
        "Phase 1 Slint callbacks missing handlers in crates/termledge/src/main.rs: {missing:?}"
    );
}
