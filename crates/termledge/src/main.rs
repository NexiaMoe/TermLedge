#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use slint::{ComponentHandle, ModelRc, Timer, TimerMode, VecModel};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use termledge::app::{
    self, AppController, color_to_hex, int_to_tint, parse_hex_color, tint_to_int,
};
use termledge_core::model::{
    BackgroundFit, CursorStyle, LayoutMode, ThemeMode, ToolPanelPlacement, WindowTint,
    WorkspaceProfile,
};
use termledge_core::store::Store;
use termledge_ssh::client::SshConnectConfig;
use termledge_ssh::dialer::parse_user_host_port;
use termledge_ui::{
    AppWindow, FileExplorer, FileTransfer, HostsHome, Overlays, Settings, Shell, Snippets,
    SyncState, Theme, Tunnels, Vault as VaultUi, Workspace,
};
use termledge_vault::{Vault, keychain};

thread_local! {
    static MAIN_CTRL: RefCell<Option<Rc<RefCell<AppController>>>> = const { RefCell::new(None) };
}

fn configure_platform_backend() {
    #[cfg(target_os = "macos")]
    {
        use slint::winit_030::winit::platform::macos::WindowAttributesExtMacOS;
        let _ = slint::BackendSelector::new()
            .with_winit_window_attributes_hook(|attrs| {
                attrs
                    .with_titlebar_transparent(true)
                    .with_title_hidden(true)
                    .with_fullsize_content_view(true)
            })
            .select();
    }
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,termledge=info")),
        )
        .init();

    configure_platform_backend();

    let data_dir = dirs::data_local_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("termledge");
    let db_path = data_dir.join("termledge.db");
    let vault_db_path = data_dir.join("vault.db");
    let store = Arc::new(Mutex::new(Store::open(&db_path)?));
    let vault = Vault::open(&vault_db_path)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("termledge-io")
        .build()?;

    let app = AppWindow::new()?;
    let platform = if cfg!(target_os = "macos") {
        0
    } else if cfg!(target_os = "windows") {
        1
    } else {
        2
    };
    app.global::<Shell>().set_platform(platform);

    let ctrl = Rc::new(RefCell::new(AppController::new_with_vault(
        store, vault, runtime,
    )));
    MAIN_CTRL.with(|slot| *slot.borrow_mut() = Some(ctrl.clone()));
    {
        let mut c = ctrl.borrow_mut();
        if c.settings.vault_use_keychain
            && c.vault.is_initialized().unwrap_or(false)
            && let Ok(Some(key)) = keychain::load_key_hex()
        {
            let _ = c.vault.unlock_with_raw_key(*key);
        }
        app.global::<Workspace>()
            .set_tabs(ModelRc::from(c.tab_model.clone()));
        app.global::<Workspace>()
            .set_panes(ModelRc::from(c.pane_model.clone()));
        app.global::<HostsHome>()
            .set_hosts(ModelRc::from(c.hosts_model.clone()));
        app.global::<HostsHome>()
            .set_host_groups(ModelRc::from(c.host_groups_model.clone()));
        app.global::<FileExplorer>()
            .set_entries(ModelRc::from(c.explorer_model.clone()));
        app.global::<Workspace>()
            .set_ime_preedit(String::new().into());
        let wake_weak = app.as_weak();
        let wake_flag = c.wake_pending.clone();
        *c.wake_cb.lock().expect("wake lock") = Some(Box::new(move || {
            let weak = wake_weak.clone();
            let flag = wake_flag.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(a) = weak.upgrade() {
                    MAIN_CTRL.with(|slot| {
                        if let Some(ctrl_rc) = slot.borrow().as_ref() {
                            AppController::tick_if_idle(ctrl_rc, &a);
                        }
                    });
                } else {
                    flag.store(false, std::sync::atomic::Ordering::Release);
                }
            });
        }));
        c.open_hosts_tab();
        c.sync_settings_ui(&app);
        c.sync_ui(&app);
        if c.settings.auto_check_updates {
            c.start_update_check(false);
        }
    }

    wire_shell(&app, ctrl.clone());
    wire_workspace(&app, ctrl.clone());
    wire_hosts_home(&app, ctrl.clone());
    wire_file_explorer(&app, ctrl.clone());
    wire_settings(&app, ctrl.clone());
    wire_overlays(&app, ctrl.clone());
    wire_file_transfer(&app, ctrl.clone());
    wire_host_tools(&app, ctrl.clone());
    wire_tunnels(&app, ctrl.clone());
    wire_snippets(&app, ctrl.clone());
    wire_vault(&app, ctrl.clone());
    wire_sync(&app, ctrl.clone());

    // Low-frequency housekeeping timer for 50ms resize debounce & reconnect countdowns.
    // Terminal output wakes `tick` immediately via `invoke_from_event_loop`.
    let timer = Timer::default();
    let tick_ctrl = ctrl.clone();
    let tick_weak = app.as_weak();
    timer.start(TimerMode::Repeated, Duration::from_millis(50), move || {
        if let Some(a) = tick_weak.upgrade() {
            AppController::tick_if_idle(&tick_ctrl, &a);
        }
    });

    app.window().on_close_requested(|| {
        let _ = slint::quit_event_loop();
        slint::CloseRequestResponse::HideWindow
    });

    app.run()?;

    timer.stop();
    ctrl.borrow_mut().shutdown();
    MAIN_CTRL.with(|slot| *slot.borrow_mut() = None);
    std::process::exit(0);
}

fn wire_shell(app: &AppWindow, ctrl: Rc<RefCell<AppController>>) {
    let shell = app.global::<Shell>();

    let c = ctrl.clone();
    shell.on_open_update_release(move || {
        c.borrow().open_update_release();
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    shell.on_route_key(move |text, control, alt, shift, meta| {
        let Some(a) = w.upgrade() else {
            return false;
        };
        let overlay_open = a.global::<Shell>().get_overlay() != 0;
        let ch = text.to_ascii_lowercase();

        // On macOS Slint maps Cmd -> `control`. On Win/Linux require Ctrl+Shift for terminal-safe shortcuts.
        #[cfg(target_os = "macos")]
        let primary = control && !alt && !meta;
        #[cfg(not(target_os = "macos"))]
        let primary = control && shift && !alt && !meta;

        let _ = (alt, meta);

        if primary {
            match ch.as_str() {
                "k" if !shift || cfg!(not(target_os = "macos")) => {
                    a.global::<Overlays>().set_palette_query("".into());
                    a.global::<Shell>().set_overlay(1);
                    c.borrow().update_palette(&a, "");
                    return true;
                }
                "t" => {
                    if !overlay_open {
                        let mut st = c.borrow_mut();
                        st.open_hosts_tab();
                        st.sync_ui(&a);
                        return true;
                    }
                }
                "w" => {
                    if !overlay_open {
                        let mut st = c.borrow_mut();
                        if let Some(tid) = st.active_tab_id()
                            && let Some((kind, pid)) = st
                                .tabs
                                .iter()
                                .find(|t| t.id == tid)
                                .map(|t| (t.kind, t.focused_pane))
                        {
                            if kind != app::TabKind::Terminal {
                                st.close_tab(tid);
                            } else {
                                st.close_pane(pid);
                            }
                            st.sync_ui(&a);
                        }
                        return true;
                    }
                }
                "d" => {
                    if !overlay_open {
                        let mut st = c.borrow_mut();
                        // macOS: Cmd+D splits right (vertical=true), Cmd+Shift+D splits down (false).
                        // Win/Linux: Ctrl+Shift+D splits right (vertical=true); Ctrl+Shift+E splits down.
                        #[cfg(target_os = "macos")]
                        let vertical = !shift;
                        #[cfg(not(target_os = "macos"))]
                        let vertical = true;
                        st.open_local_tab(None, Some(vertical));
                        st.sync_ui(&a);
                        return true;
                    }
                }
                #[cfg(not(target_os = "macos"))]
                "e" => {
                    if !overlay_open {
                        let mut st = c.borrow_mut();
                        st.open_local_tab(None, Some(false));
                        st.sync_ui(&a);
                        return true;
                    }
                }
                "i" if shift => {
                    if !overlay_open {
                        c.borrow_mut().request_toggle_broadcast(&a);
                        return true;
                    }
                }
                "b" => {
                    let sh = a.global::<Shell>();
                    sh.set_sidebar_visible(!sh.get_sidebar_visible());
                    return true;
                }
                "f" => {
                    if !overlay_open {
                        let mut st = c.borrow_mut();
                        if let Some(pid) = st.active_focused_pane_id()
                            && let Some(pane) = st.panes.get_mut(&pid)
                        {
                            pane.find_open = !pane.find_open;
                            if !pane.find_open {
                                pane.find_query.clear();
                                pane.find_matches.clear();
                                pane.engine.mark_dirty();
                            }
                            st.ui_dirty = true;
                        }
                        return true;
                    }
                }
                "," => {
                    c.borrow().sync_settings_ui(&a);
                    a.global::<Shell>().set_overlay(3);
                    return true;
                }
                _ => {}
            }
        }
        false
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    shell.on_select_workspace(move |ws_id| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.hosts_home_filter.clear();
            a.global::<HostsHome>().set_filter(String::new().into());
            st.select_workspace(ws_id.as_str());
            st.sync_settings_ui(&a);
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    shell.on_open_new_workspace(move || {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            let idx = st.workspaces.len() + 1;
            let new_ws = WorkspaceProfile {
                id: uuid::Uuid::new_v4().to_string(),
                name: format!("Workspace {idx}"),
                badge_color: "#3FB9A8".to_string(),
                window_tint: WindowTint::Forest,
                theme_override: None,
                bg_image_override: None,
                sync_target: None,
                sort_order: idx as i32,
            };
            if let Ok(store) = st.store.lock() {
                let _ = store.upsert_workspace(&new_ws);
            }
            let new_id = new_ws.id.clone();
            st.workspaces.push(new_ws);
            st.select_workspace(&new_id);
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    shell.on_open_workspace_settings(move || {
        if let Some(a) = w.upgrade() {
            let st = c.borrow();
            if let Some(ws) = st.active_workspace() {
                let ov = a.global::<Overlays>();
                let ws_theme_id = ws.theme_override.clone().unwrap_or_default();
                let swatches = st.theme_swatches_for_mode(st.effective_is_dark(), &ws_theme_id);
                ov.set_ws_id(ws.id.clone().into());
                ov.set_ws_name(ws.name.clone().into());
                ov.set_ws_tint(tint_to_int(ws.window_tint));
                ov.set_ws_theme_id(ws_theme_id.into());
                ov.set_ws_theme_swatches(ModelRc::new(VecModel::from(swatches)));
                ov.set_ws_badge(parse_hex_color(&ws.badge_color));
                ov.set_ws_can_delete(st.workspaces.len() > 1);
            }
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    shell.on_open_overlay(move |which| {
        if let Some(a) = w.upgrade() {
            match which {
                1 => {
                    a.global::<Overlays>().set_palette_query("".into());
                    c.borrow().update_palette(&a, "");
                }
                2 => c.borrow().prepare_quick_connect(&a),
                3 => c.borrow().sync_settings_ui(&a),
                6 => {
                    let active = a.global::<Shell>().get_active_tool_panel();
                    c.borrow_mut().open_tool_panel(&a, active);
                }
                7 => {
                    let st = c.borrow();
                    st.sync_vault_ui(&a);
                    a.global::<VaultUi>().set_error(String::new().into());
                }
                _ => {}
            }
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    shell.on_open_tool_panel(move |idx| {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().open_tool_panel(&a, idx);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    shell.on_vault_clicked(move || {
        if let Some(a) = w.upgrade() {
            c.borrow().open_vault_modal(&a);
        }
    });

    let w = app.as_weak();
    shell.on_minimize(move || {
        if let Some(a) = w.upgrade() {
            a.window().set_minimized(true);
        }
    });

    let w = app.as_weak();
    shell.on_toggle_maximize(move || {
        if let Some(a) = w.upgrade() {
            let win = a.window();
            win.set_maximized(!win.is_maximized());
        }
    });

    let w = app.as_weak();
    shell.on_close_window(move || {
        if let Some(a) = w.upgrade() {
            let _ = a.hide();
        }
        let _ = slint::quit_event_loop();
    });

    let w = app.as_weak();
    shell.on_start_window_drag(move || {
        if let Some(a) = w.upgrade() {
            use slint::winit_030::WinitWindowAccessor;
            let _ = a.window().with_winit_window(|win| {
                let _ = win.drag_window();
            });
        }
    });
}

fn wire_workspace(app: &AppWindow, ctrl: Rc<RefCell<AppController>>) {
    let ws = app.global::<Workspace>();

    let w = app.as_weak();
    let c = ctrl.clone();
    ws.on_select_tab(move |id| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.select_tab(id as u64);
            st.sync_ui(&a);
            let wg = a.global::<Workspace>();
            wg.set_focus_epoch(wg.get_focus_epoch() + 1);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ws.on_close_tab(move |id| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.close_tab(id as u64);
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ws.on_new_tab(move || {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.open_hosts_tab();
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ws.on_split_pane(move |split_down| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            // Slint `split-pane(true)` means split down (horizontal divider -> vertical=false).
            st.open_local_tab(None, Some(!split_down));
            st.sync_ui(&a);
            let wg = a.global::<Workspace>();
            wg.set_focus_epoch(wg.get_focus_epoch() + 1);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ws.on_close_pane(move |pane_id| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.close_pane(pane_id as u64);
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ws.on_workspace_resized(move |width, height| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.workspace_area = (width, height);
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ws.on_pane_resized(move |pane_id, grid_w, grid_h| {
        if let Some(a) = w.upgrade() {
            let scale = a.window().scale_factor().max(1.0);
            c.borrow_mut()
                .handle_pane_resized(pane_id as u64, grid_w, grid_h, scale);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ws.on_divider_dragged(move |div_id, pos| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.handle_divider_drag(div_id as u64, pos);
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ws.on_divider_reset(move |div_id| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            if let Some(tid) = st.active_tab_id()
                && let Some(tab) = st
                    .tabs
                    .iter_mut()
                    .find(|t| t.id == tid && t.kind == app::TabKind::Terminal)
            {
                tab.tree.reset_divider(div_id as u64);
                st.sync_ui(&a);
            }
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ws.on_pane_focused(move |pane_id| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            if let Some(tid) = st.active_tab_id() {
                let target = pane_id as u64;
                if let Some(tab) = st
                    .tabs
                    .iter_mut()
                    .find(|t| t.id == tid && t.kind == app::TabKind::Terminal)
                {
                    tab.focused_pane = target;
                }
                if let Some(p) = st.panes.get(&target) {
                    p.engine.mark_dirty();
                }
                st.sync_ui(&a);
            }
        }
    });

    let c = ctrl.clone();
    ws.on_term_key(move |pane_id, text, control, alt, shift, meta| {
        c.borrow_mut()
            .handle_term_key(pane_id as u64, text.as_str(), control, alt, shift, meta)
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ws.on_term_scroll(move |pane_id, delta_px, x, y, shift| {
        if let Some(a) = w.upgrade() {
            c.borrow().handle_term_scroll(
                pane_id as u64, delta_px, x, y, a.window().scale_factor(), shift,
            );
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ws.on_term_pointer(move |pane_id, kind, x, y| {
        if let Some(a) = w.upgrade() {
            let scale = a.window().scale_factor().max(1.0);
            c.borrow_mut()
                .handle_term_pointer(pane_id as u64, kind, x, y, scale);
        }
    });

    let c = ctrl.clone();
    ws.on_reconnect_now(move |pane_id| {
        let mut st = c.borrow_mut();
        let cfg = st.panes.get_mut(&(pane_id as u64)).and_then(|p| {
            p.reconnect_at = None;
            p.last_reconnect_secs = None;
            p.conn_state = app::PaneConnState::Connecting;
            p.ssh_config.clone()
        });
        if let Some(cfg) = cfg {
            st.spawn_ssh_connect(pane_id as u64, cfg);
            st.ui_dirty = true;
        }
    });

    let c = ctrl.clone();
    ws.on_find_changed(move |pane_id, query, case_sensitive| {
        let mut st = c.borrow_mut();
        if let Some(p) = st.panes.get_mut(&(pane_id as u64)) {
            p.find_query = query.to_string();
            p.find_case_sensitive = case_sensitive;
            p.find_matches = p.engine.find_visible_matches(&p.find_query, case_sensitive);
            p.find_current = 0;
            p.engine.mark_dirty();
            st.ui_dirty = true;
        }
    });

    let c = ctrl.clone();
    ws.on_find_step(move |pane_id, forward| {
        let mut st = c.borrow_mut();
        if let Some(p) = st.panes.get_mut(&(pane_id as u64))
            && !p.find_matches.is_empty()
        {
            let len = p.find_matches.len();
            p.find_current = if forward {
                (p.find_current + 1) % len
            } else {
                (p.find_current + len - 1) % len
            };
            p.engine.mark_dirty();
            st.ui_dirty = true;
        }
    });

    let c = ctrl.clone();
    ws.on_find_close(move |pane_id| {
        let mut st = c.borrow_mut();
        if let Some(p) = st.panes.get_mut(&(pane_id as u64)) {
            p.find_open = false;
            p.find_query.clear();
            p.find_matches.clear();
            p.engine.mark_dirty();
            st.ui_dirty = true;
        }
    });

    let c = ctrl.clone();
    ws.on_host_key_respond(move |pane_id, accept| {
        let mut st = c.borrow_mut();
        if let Some(p) = st.panes.get_mut(&(pane_id as u64))
            && let Some((_, responder)) = p.pending_host_key.take()
        {
            let _ = responder.send(accept);
            st.ui_dirty = true;
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ws.on_toggle_broadcast(move || {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().request_toggle_broadcast(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ws.on_confirm_broadcast_prod(move |confirmed| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.confirm_broadcast_prod(confirmed);
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ws.on_toggle_session_log(move |pane_id| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.toggle_session_log(pane_id as u64, None);
            st.sync_ui(&a);
        }
    });
}

fn wire_hosts_home(app: &AppWindow, ctrl: Rc<RefCell<AppController>>) {
    let hh = app.global::<HostsHome>();

    let w = app.as_weak();
    let c = ctrl.clone();
    hh.on_filter_changed(move |text| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.hosts_home_filter = text.to_string();
            st.sync_hosts_home(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    hh.on_connect_host(move |host_id, in_split| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.open_host(host_id.as_str(), in_split.then_some(true));
            st.sync_ui(&a);
            let wg = a.global::<Workspace>();
            wg.set_focus_epoch(wg.get_focus_epoch() + 1);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    hh.on_edit_host(move |host_id| {
        if let Some(a) = w.upgrade()
            && c.borrow().prepare_edit_host(&a, host_id.as_str())
        {
            a.global::<Shell>().set_overlay(2);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    hh.on_add_server(move || {
        if let Some(a) = w.upgrade() {
            c.borrow().prepare_quick_connect(&a);
            a.global::<Shell>().set_overlay(2);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    hh.on_open_local_terminal(move || {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.open_local_tab(None, None);
            st.sync_ui(&a);
            let wg = a.global::<Workspace>();
            wg.set_focus_epoch(wg.get_focus_epoch() + 1);
        }
    });

    let c = ctrl.clone();
    hh.on_set_grid_view(move |grid| {
        let mut st = c.borrow_mut();
        st.settings.hosts_grid_view = grid;
        st.save_settings();
    });
}

// Only one native sheet at a time. Return from the UI callback and release
// controller borrows before the OS starts its nested event loop.
fn show_file_dialog<F: Future<Output = ()> + 'static>(
    app: &AppWindow,
    show: impl FnOnce(AppWindow) -> F + 'static,
) {
    thread_local! {
        static OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if OPEN.replace(true) {
        return;
    }
    let weak = app.as_weak();
    if let Err(err) = slint::spawn_local(async move {
        if let Some(app) = weak.upgrade() {
            show(app).await;
        }
        OPEN.set(false);
    }) {
        OPEN.set(false);
        tracing::error!("Could not open file dialog: {err}");
    }
}

fn show_explorer_dialog(
    app: &AppWindow,
    ctrl: &Rc<RefCell<AppController>>,
    transfer: Option<app::ExplorerTransfer>,
) {
    let Some(transfer) = transfer else { return };
    let ctrl = ctrl.clone();
    show_file_dialog(app, move |a| async move {
        let paths = transfer.pick_files(&a).await;
        ctrl.borrow_mut().finish_explorer_transfer(transfer, paths);
    });
}

fn wire_file_explorer(app: &AppWindow, ctrl: Rc<RefCell<AppController>>) {
    let fe = app.global::<FileExplorer>();

    // In-process data keeps remote paths out of the OS file drag protocol.
    struct ExplorerPath(String);
    fe.on_path_data(|path| {
        let mut data = slint::DataTransfer::default();
        data.set_user_data(Rc::new(ExplorerPath(path.to_string())));
        data
    });
    let c = ctrl.clone();
    fe.on_accepts_path(move |id, data| {
        let Some(item) = data.user_data() else {
            return false;
        };
        let Some(path) = item.downcast_ref::<ExplorerPath>() else {
            return false;
        };
        c.try_borrow()
            .is_ok_and(|st| st.quoted_drop_path(id as u64, &path.0).is_some())
    });
    let c = ctrl.clone();
    fe.on_drop_path(move |id, data| {
        let Some(item) = data.user_data() else {
            return false;
        };
        let Some(path) = item.downcast_ref::<ExplorerPath>() else {
            return false;
        };
        c.borrow_mut().drop_explorer_path(id as u64, &path.0)
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    fe.on_navigate(move |path| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.explorer_navigate(path.as_str());
            st.sync_file_explorer(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    fe.on_filter_changed(move |text| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.explorer_filter = text.to_string();
            st.sync_file_explorer(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    fe.on_refresh(move || {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.explorer_refresh();
            st.sync_file_explorer(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    fe.on_open_file(move |path| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.explorer_open_file(path.as_str());
            st.sync_file_explorer(&a);
        }
    });

    let c = ctrl.clone();
    fe.on_can_go_to_dir(move || {
        let Ok(st) = c.try_borrow() else { return false };
        st.active_focused_pane_id()
            .and_then(|pid| st.panes.get(&pid))
            .is_some_and(|pane| pane.can_change_directory())
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    fe.on_go_to_dir(move |entry_path, is_dir| {
        if let Some(a) = w.upgrade() {
            c.borrow_mut()
                .explorer_go_to_dir(entry_path.as_str(), is_dir);
            let wg = a.global::<Workspace>();
            wg.set_focus_epoch(wg.get_focus_epoch() + 1);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    fe.on_download_file(move |remote_path| {
        if let Some(a) = w.upgrade() {
            let transfer = c.borrow_mut().explorer_download_file(remote_path.as_str());
            show_explorer_dialog(&a, &c, transfer);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    fe.on_upload_here(move || {
        if let Some(a) = w.upgrade() {
            let transfer = c.borrow_mut().explorer_upload_here();
            show_explorer_dialog(&a, &c, transfer);
        }
    });

    let c = ctrl.clone();
    fe.on_copy_path(move |path| {
        c.borrow().explorer_copy_path(path.as_str());
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    fe.on_duplicate_entry(move |path, is_dir| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.explorer_duplicate_entry(path.as_str(), is_dir);
            st.sync_file_explorer(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    fe.on_create_dir(move |name| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.explorer_create_dir(name.as_str());
            st.sync_file_explorer(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    fe.on_rename_entry(move |old_path, new_name| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.explorer_rename_entry(old_path.as_str(), new_name.as_str());
            a.global::<FileExplorer>()
                .set_selected_path(String::new().into());
            st.sync_file_explorer(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    fe.on_delete_entry(move |path, is_dir| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.explorer_delete_entry(path.as_str(), is_dir);
            a.global::<FileExplorer>()
                .set_selected_path(String::new().into());
            st.sync_file_explorer(&a);
        }
    });
}

fn wire_settings(app: &AppWindow, ctrl: Rc<RefCell<AppController>>) {
    let s = app.global::<Settings>();

    let w = app.as_weak();
    let c = ctrl.clone();
    app.global::<Theme>().on_refresh_palette(move || {
        if let Some(a) = w.upgrade() {
            c.borrow().sync_theme_to_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    s.on_set_theme_mode(move |mode| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.settings.theme_mode = match mode {
                0 => ThemeMode::System,
                1 => ThemeMode::Light,
                _ => ThemeMode::Dark,
            };
            let is_dark = st.effective_is_dark();
            let active_ws_id = st.settings.active_workspace_id.clone();
            if let Some(ws) = st.workspaces.iter_mut().find(|w| w.id == active_ws_id)
                && let Some(ref ov_id) = ws.theme_override
                && !ov_id.is_empty()
                && termledge_core::theme::theme_by_id(ov_id).is_dark != is_dark
            {
                ws.theme_override = None;
                let clone = ws.clone();
                if let Ok(store) = st.store.lock() {
                    let _ = store.upsert_workspace(&clone);
                }
            }
            st.save_settings();
            st.invalidate_all_panes();
            st.sync_settings_ui(&a);
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    s.on_set_layout_mode(move |mode| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.settings.layout_mode = if mode == 1 {
                LayoutMode::Islands
            } else {
                LayoutMode::Flush
            };
            st.save_settings();
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    s.on_set_tool_panels_mode(move |mode| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.settings.tool_panels = if mode == 1 {
                ToolPanelPlacement::Modal
            } else {
                ToolPanelPlacement::Sidebar
            };
            st.save_settings();
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    s.on_set_theme(move |theme_id| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            let chosen = termledge_core::theme::theme_by_id(theme_id.as_str());
            if chosen.is_dark {
                st.settings.dark_theme_id = theme_id.to_string();
            } else {
                st.settings.light_theme_id = theme_id.to_string();
            }
            let active_ws_id = st.settings.active_workspace_id.clone();
            if let Some(ws) = st.workspaces.iter_mut().find(|w| w.id == active_ws_id)
                && ws.theme_override.as_deref().is_some_and(|s| !s.is_empty())
            {
                ws.theme_override = Some(theme_id.to_string());
                let clone = ws.clone();
                if let Ok(store) = st.store.lock() {
                    let _ = store.upsert_workspace(&clone);
                }
            }
            st.save_settings();
            st.invalidate_all_panes();
            st.sync_settings_ui(&a);
            st.sync_ui(&a);
        }
    });

    let c = ctrl.clone();
    s.on_set_font_family(move |family| {
        let mut st = c.borrow_mut();
        st.settings.font_family = family.to_string();
        st.save_settings();
        for p in st.panes.values() {
            p.engine.mark_dirty();
        }
    });

    let c = ctrl.clone();
    s.on_set_font_size(move |size| {
        let mut st = c.borrow_mut();
        st.settings.font_size = size.clamp(8, 32) as u16;
        st.save_settings();
        for p in st.panes.values() {
            p.engine.mark_dirty();
        }
    });

    let c = ctrl.clone();
    s.on_set_line_height(move |lh| {
        let mut st = c.borrow_mut();
        st.settings.line_height = lh.clamp(1.0, 1.8);
        st.save_settings();
        for p in st.panes.values() {
            p.engine.mark_dirty();
        }
    });

    let c = ctrl.clone();
    s.on_set_cursor_style(move |style| {
        let mut st = c.borrow_mut();
        st.settings.cursor_style = match style {
            1 => CursorStyle::Bar,
            2 => CursorStyle::Underline,
            _ => CursorStyle::Block,
        };
        st.save_settings();
        for p in st.panes.values() {
            p.engine.mark_dirty();
        }
    });

    let c = ctrl.clone();
    s.on_set_cursor_blink(move |blink| {
        let mut st = c.borrow_mut();
        st.settings.cursor_blink = blink;
        st.cursor_blink_epoch = std::time::Instant::now();
        st.last_cursor_blink_on = true;
        st.save_settings();
        for p in st.panes.values() {
            p.engine.mark_dirty();
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    s.on_set_window_opacity(move |pct| {
        let mut st = c.borrow_mut();
        st.settings.window_opacity = (pct.clamp(30, 100) as f32) / 100.0;
        st.save_settings();
        if let Some(a) = w.upgrade() {
            st.sync_window_blur(&a);
        }
        for p in st.panes.values() {
            p.engine.mark_dirty();
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    s.on_set_window_blur(move |blur| {
        let mut st = c.borrow_mut();
        st.settings.window_blur = blur;
        st.save_settings();
        if let Some(a) = w.upgrade() {
            st.sync_window_blur(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    s.on_choose_bg_image(move || {
        if let Some(a) = w.upgrade() {
            let ctrl = c.clone();
            show_file_dialog(&a, move |a| async move {
                let dialog = rfd::AsyncFileDialog::new()
                    .add_filter("Images", &["png", "jpg", "jpeg", "webp"]);
                if let Some(file) = app::parent_dialog(&a, dialog).pick_file().await {
                    let mut st = ctrl.borrow_mut();
                    st.set_bg_image(&a, Some(file.path()));
                    st.sync_ui(&a);
                }
            });
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    s.on_remove_bg_image(move || {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.set_bg_image(&a, None);
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    s.on_set_bg_image_opacity(move |pct| {
        let mut st = c.borrow_mut();
        st.settings.bg_image_opacity = (pct.clamp(0, 100) as f32) / 100.0;
        st.save_settings();
        if let Some(a) = w.upgrade() {
            a.global::<Workspace>()
                .set_bg_image_opacity(st.settings.bg_image_opacity);
        }
        for p in st.panes.values() {
            p.engine.mark_dirty();
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    s.on_set_bg_image_fit(move |fit| {
        let mut st = c.borrow_mut();
        st.settings.bg_image_fit = match fit {
            1 => BackgroundFit::Contain,
            2 => BackgroundFit::Center,
            _ => BackgroundFit::Cover,
        };
        st.save_settings();
        if let Some(a) = w.upgrade() {
            a.global::<Workspace>().set_bg_image_fit(fit);
        }
    });

    let c = ctrl.clone();
    s.on_set_restore_tabs(move |on| {
        let mut st = c.borrow_mut();
        st.settings.restore_tabs = on;
        st.save_settings();
    });

    let c = ctrl.clone();
    s.on_set_confirm_close(move |on| {
        let mut st = c.borrow_mut();
        st.settings.confirm_close = on;
        st.save_settings();
    });

    let c = ctrl.clone();
    s.on_set_auto_check_updates(move |on| {
        let mut st = c.borrow_mut();
        st.settings.auto_check_updates = on;
        st.save_settings();
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    s.on_check_for_updates(move || {
        let mut st = c.borrow_mut();
        st.start_update_check(true);
        if let Some(a) = w.upgrade() {
            st.sync_update_ui(&a);
        }
    });

    let c = ctrl.clone();
    s.on_open_update_release(move || {
        c.borrow().open_update_release();
    });

    let c = ctrl.clone();
    s.on_set_default_shell(move |shell| {
        let mut st = c.borrow_mut();
        st.settings.default_shell = shell.to_string();
        st.save_settings();
    });

    let c = ctrl.clone();
    s.on_set_scrollback_lines(move |lines| {
        let mut st = c.borrow_mut();
        st.settings.scrollback_lines = lines.clamp(1_000, 100_000) as u32;
        st.save_settings();
    });

    let c = ctrl.clone();
    s.on_set_copy_on_select(move |on| {
        let mut st = c.borrow_mut();
        st.settings.copy_on_select = on;
        st.save_settings();
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    s.on_set_show_terminal_progress(move |on| {
        let mut st = c.borrow_mut();
        st.settings.show_terminal_progress = on;
        st.save_settings();
        if let Some(a) = w.upgrade() {
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    s.on_set_terminal_alert_question(move |on| {
        let mut st = c.borrow_mut();
        st.settings.terminal_alert_question = on;
        st.save_settings();
        if let Some(a) = w.upgrade() {
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    s.on_set_terminal_alert_error(move |on| {
        let mut st = c.borrow_mut();
        st.settings.terminal_alert_error = on;
        st.save_settings();
        if let Some(a) = w.upgrade() {
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    s.on_set_terminal_alert_speed(move |speed| {
        let clamped = speed.clamp(0, 3);
        let mut st = c.borrow_mut();
        st.settings.terminal_alert_speed = clamped as u8;
        st.save_settings();
        if let Some(a) = w.upgrade() {
            a.global::<Shell>().set_alert_speed(clamped);
        }
    });

    let c = ctrl.clone();
    s.on_set_terminal_alert_question_secs(move |secs| {
        let mut st = c.borrow_mut();
        st.settings.terminal_alert_question_secs = secs.clamp(0, 120) as u16;
        st.save_settings();
    });

    let c = ctrl.clone();
    s.on_set_terminal_alert_error_secs(move |secs| {
        let mut st = c.borrow_mut();
        st.settings.terminal_alert_error_secs = secs.clamp(0, 120) as u16;
        st.save_settings();
    });

    let c = ctrl.clone();
    s.on_set_keepalive_seconds(move |secs| {
        let mut st = c.borrow_mut();
        st.settings.default_keepalive_secs = secs.clamp(0, 300) as u16;
        st.save_settings();
    });

    let c = ctrl.clone();
    s.on_set_auto_reconnect(move |on| {
        let mut st = c.borrow_mut();
        st.settings.auto_reconnect = on;
        st.save_settings();
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    s.on_import_ssh_config(move || {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.import_default_ssh_config(&a);
            st.sync_ui(&a);
        }
    });

    let c = ctrl.clone();
    s.on_set_default_local_dir(move |dir| {
        let mut st = c.borrow_mut();
        st.settings.default_local_dir = dir.to_string();
        st.save_settings();
    });

    let c = ctrl.clone();
    s.on_set_transfer_concurrency(move |n| {
        let mut st = c.borrow_mut();
        st.settings.transfer_concurrency = n.clamp(1, 8) as u16;
        st.save_settings();
        st.rebuild_transfer_queue_if_idle();
    });

    let c = ctrl.clone();
    s.on_set_sftp_open_in_tab(move |open_in_tab| {
        let mut st = c.borrow_mut();
        st.settings.sftp_open_in_tab = open_in_tab;
        st.save_settings();
    });

    let c = ctrl.clone();
    s.on_set_explorer_follow_cwd(move |follow| {
        let mut st = c.borrow_mut();
        st.settings.explorer_follow_cwd = follow;
        st.save_settings();
    });

    let c = ctrl.clone();
    s.on_set_default_bind_addr(move |addr| {
        let mut st = c.borrow_mut();
        st.settings.default_bind_addr = addr.to_string();
        st.save_settings();
    });

    let c = ctrl.clone();
    s.on_set_vault_auto_lock_mins(move |mins| {
        let mut st = c.borrow_mut();
        let clamped = mins.clamp(0, 120) as u16;
        st.settings.vault_auto_lock_mins = clamped;
        st.vault.set_auto_lock_mins(clamped);
        st.save_settings();
    });

    let c = ctrl.clone();
    s.on_set_vault_use_keychain(move |on| {
        let mut st = c.borrow_mut();
        st.settings.vault_use_keychain = on;
        st.save_settings();
        if on {
            if let Some(raw) = st.vault.export_raw_key() {
                let _ = keychain::store_key_hex(&raw);
            }
        } else {
            let _ = keychain::delete_key();
        }
    });
}

fn wire_overlays(app: &AppWindow, ctrl: Rc<RefCell<AppController>>) {
    let ov = app.global::<Overlays>();

    let w = app.as_weak();
    let c = ctrl.clone();
    ov.on_palette_query_changed(move |q| {
        if let Some(a) = w.upgrade() {
            c.borrow().update_palette(&a, q.as_str());
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ov.on_palette_activated(move |id| {
        if let Some(a) = w.upgrade() {
            a.global::<Shell>().set_overlay(0);
            let mut st = c.borrow_mut();
            let id_s = id.as_str();
            if let Some(hid) = id_s.strip_prefix("host:") {
                st.open_host(hid, None);
            } else if let Some(target) = id_s.strip_prefix("quick-ssh:") {
                let default_user = std::env::var("USER").unwrap_or_else(|_| "root".into());
                let (user, host, port) = parse_user_host_port(target, &default_user);
                let cfg = SshConnectConfig {
                    host_label: host.clone(),
                    hostname: host,
                    port,
                    username: user,
                    password: None,
                    identity_file: None,
                    key_passphrase: None,
                    proxy: termledge_core::model::ProxyConfig::None,
                    keepalive_secs: 30,
                    cols: 100,
                    rows: 30,
                };
                st.open_ssh_pane(
                    None,
                    cfg,
                    "server".into(),
                    termledge_core::model::EnvTag::None,
                    None,
                );
            } else {
                match id_s {
                    "act:new-tab" => {
                        st.open_hosts_tab();
                    }
                    "act:new-local" => {
                        st.open_local_tab(None, None);
                    }
                    "act:quick-connect" => {
                        st.prepare_quick_connect(&a);
                        a.global::<Shell>().set_overlay(2);
                    }
                    "act:file-transfer" => {
                        st.open_file_transfer(&a, None);
                    }
                    "act:ports" => st.open_tool_panel(&a, 3),
                    "act:containers" => st.open_tool_panel(&a, 4),
                    "act:vnc" => st.open_tool_panel(&a, 5),
                    "act:tunnels" => {
                        st.open_tool_panel(&a, 1);
                    }
                    "act:snippets" => {
                        st.open_tool_panel(&a, 2);
                    }
                    "act:vault" => {
                        st.open_vault_modal(&a);
                    }
                    "act:broadcast" => {
                        st.request_toggle_broadcast(&a);
                    }
                    "act:toggle-log" => {
                        if let Some(pid) = st.active_focused_pane_id() {
                            st.toggle_session_log(pid, None);
                        }
                    }
                    "act:split-right" => {
                        st.open_local_tab(None, Some(true));
                    }
                    "act:split-down" => {
                        st.open_local_tab(None, Some(false));
                    }
                    "act:toggle-layout" => {
                        st.settings.layout_mode = match st.settings.layout_mode {
                            LayoutMode::Flush => LayoutMode::Islands,
                            LayoutMode::Islands => LayoutMode::Flush,
                        };
                        st.save_settings();
                    }
                    "act:sync" => {
                        a.global::<Settings>().set_category(7);
                        st.sync_settings_ui(&a);
                        a.global::<Shell>().set_overlay(3);
                    }
                    "act:settings" => {
                        st.sync_settings_ui(&a);
                        a.global::<Shell>().set_overlay(3);
                    }
                    "act:export-ssh" => {
                        let content = termledge_core::ssh_config::export_ssh_config(&st.hosts);
                        show_file_dialog(&a, move |a| async move {
                            let mut dialog =
                                rfd::AsyncFileDialog::new().set_file_name("ssh_config");
                            if let Some(home) = dirs::home_dir() {
                                dialog = dialog.set_directory(home);
                            }
                            if let Some(file) = app::parent_dialog(&a, dialog).save_file().await
                                && let Err(err) = std::fs::write(file.path(), content)
                            {
                                tracing::error!("Could not export SSH configuration: {err}");
                            }
                        });
                    }
                    _ => {}
                }
            }
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ov.on_quick_connect(move || {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.submit_quick_connect(&a);
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ov.on_qc_save_host(move || {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.save_host_from_modal(&a);
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ov.on_qc_delete_host(move |host_id| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.delete_host_from_modal(&a, host_id.as_str());
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    ov.on_qc_choose_identity(move || {
        if let Some(a) = w.upgrade() {
            let host = a.global::<Overlays>().get_qc_editing_host_id();
            show_file_dialog(&a, move |a| async move {
                let mut dialog = rfd::AsyncFileDialog::new();
                if let Some(dir) = dirs::home_dir()
                    .map(|p| p.join(".ssh"))
                    .filter(|p| p.is_dir())
                {
                    dialog = dialog.set_directory(dir);
                }
                if let Some(file) = app::parent_dialog(&a, dialog).pick_file().await
                    && a.global::<Shell>().get_overlay() == 2
                    && a.global::<Overlays>().get_qc_editing_host_id() == host
                {
                    let path = app::normalize_identity_path(&file.path().to_string_lossy());
                    a.global::<Overlays>().set_qc_identity(path.into());
                }
            });
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ov.on_ws_rename(move |ws_id, name| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            if let Some(ws) = st.workspaces.iter_mut().find(|w| w.id == ws_id.as_str()) {
                ws.name = name.to_string();
                let clone = ws.clone();
                if let Ok(store) = st.store.lock() {
                    let _ = store.upsert_workspace(&clone);
                }
            }
            st.sync_ui_dirty = true;
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ov.on_ws_set_tint(move |ws_id, tint| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            if let Some(ws) = st.workspaces.iter_mut().find(|w| w.id == ws_id.as_str()) {
                ws.window_tint = int_to_tint(tint);
                let clone = ws.clone();
                if let Ok(store) = st.store.lock() {
                    let _ = store.upsert_workspace(&clone);
                }
            }
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ov.on_ws_set_theme(move |ws_id, theme_id| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            let next = (!theme_id.trim().is_empty()).then(|| theme_id.trim().to_string());
            if let Some(ws) = st.workspaces.iter_mut().find(|w| w.id == ws_id.as_str()) {
                ws.theme_override = next;
                let clone = ws.clone();
                if let Ok(store) = st.store.lock() {
                    let _ = store.upsert_workspace(&clone);
                }
            }
            st.invalidate_all_panes();
            st.sync_settings_ui(&a);
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ov.on_ws_set_badge(move |ws_id, color| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            if let Some(ws) = st.workspaces.iter_mut().find(|w| w.id == ws_id.as_str()) {
                ws.badge_color = color_to_hex(color);
                let clone = ws.clone();
                if let Ok(store) = st.store.lock() {
                    let _ = store.upsert_workspace(&clone);
                }
            }
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ov.on_ws_delete(move |ws_id| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            if st.workspaces.len() <= 1 {
                return;
            }
            let id_s = ws_id.to_string();
            st.workspaces.retain(|w| w.id != id_s);
            let tab_ids: Vec<u64> = st
                .tabs
                .iter()
                .filter(|t| t.workspace_id == id_s)
                .map(|t| t.id)
                .collect();
            for tid in tab_ids {
                st.close_tab(tid);
            }
            if let Ok(store) = st.store.lock() {
                let _ = store.delete_workspace(&id_s);
            }
            if let Some(first_id) = st.workspaces.first().map(|w| w.id.clone()) {
                st.select_workspace(&first_id);
            }
            st.sync_ui(&a);
        }
    });
}

fn wire_host_tools(app: &AppWindow, ctrl: Rc<RefCell<AppController>>) {
    use app::ForwardAction;
    let tools = app.global::<termledge_ui::HostTools>();
    let w = app.as_weak();
    let c = ctrl.clone();
    app.global::<Shell>().on_close_host_panel(move || {
        if let Some(a) = w.upgrade() { c.borrow_mut().close_host_panel(&a); }
    });
    let w = app.as_weak();
    let c = ctrl.clone();
    tools.on_save_vnc(move |name| {
        w.upgrade().is_some_and(|a| c.borrow().save_vnc(&a, &name))
    });
    let w = app.as_weak();
    let c = ctrl.clone();
    tools.on_remove_vnc(move |row| {
        if let Some(a) = w.upgrade() { c.borrow().remove_vnc(&a, &row); }
    });
    let w = app.as_weak();
    let c = ctrl.clone();
    tools.on_clear_vnc_history(move || {
        if let Some(a) = w.upgrade() { c.borrow().clear_vnc_history(&a); }
    });
    let w = app.as_weak();
    let c = ctrl.clone();
    tools.on_embedded(move |index| {
        if let Some(a) = w.upgrade() { c.borrow_mut().open_embedded_vnc(&a,index); }
    });
    let w = app.as_weak();
    let c = ctrl.clone();
    tools.on_copy_remote(move |index| {
        if let Some(a) = w.upgrade() { c.borrow().copy_remote_port(&a,index); }
    });
    let w = app.as_weak();
    let c = ctrl.clone();
    tools.on_reload_ports(move || {
        if let Some(a) = w.upgrade() { c.borrow_mut().reload_ports(&a); }
    });
    let desktop = app.global::<termledge_ui::RemoteDesktop>();
    let c = ctrl.clone();
    desktop.on_password(move |value| c.borrow_mut().desktop_password(&value));
    let w = app.as_weak();
    let c = ctrl.clone();
    desktop.on_reconnect(move || {
        if let Some(a) = w.upgrade() { c.borrow_mut().reconnect_desktop(&a); }
    });
    let w = app.as_weak();
    let c = ctrl.clone();
    desktop.on_change_destination(move || {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().change_desktop_destination(&a);
        }
    });
    let c = ctrl.clone();
    desktop.on_key(move |text,down| c.borrow_mut().desktop_key(&text,down));
    let w = app.as_weak();
    let c = ctrl.clone();
    desktop.on_set_quality(move |value| {
        if let Some(a) = w.upgrade() { c.borrow_mut().desktop_quality(&a,value); }
    });
    desktop.on_read_clipboard(|| app::read_from_clipboard().unwrap_or_default().into());
    desktop.on_write_clipboard(|text| app::copy_to_clipboard(&text).is_ok());
    let w = app.as_weak();
    let c = ctrl.clone();
    desktop.on_clipboard(move |action,shift| {
        if let Some(a) = w.upgrade() { c.borrow_mut().desktop_clipboard(&a, &action, shift); }
    });
    let w = app.as_weak();
    let c = ctrl.clone();
    desktop.on_set_mac_keys(move |enabled| {
        if let Some(a) = w.upgrade() { c.borrow_mut().desktop_mac_keys(&a, enabled); }
    });
    let c = ctrl.clone();
    desktop.on_pointer(move |kind,x,y| c.borrow_mut().desktop_pointer(kind,x,y));
    let c = ctrl.clone();
    desktop.on_release(move || {
        if let Ok(mut st) = c.try_borrow_mut() { st.desktop_release(); }
    });
    let w = app.as_weak();
    let c = ctrl.clone();
    tools.on_choose_host(move |id| {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().choose_tool_host(&a, &id);
        }
    });
    let w = app.as_weak();
    let c = ctrl.clone();
    tools.on_refresh(move || {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().refresh_host_panel(&a);
        }
    });
    let w = app.as_weak();
    let c = ctrl.clone();
    tools.on_forward(move |index, launch| {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().forward_host_port(&a, index, launch);
        }
    });
    let w = app.as_weak();
    let c = ctrl.clone();
    tools.on_stop(move |port| {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().forward_action(&a, port, ForwardAction::Stop);
        }
    });
    let w = app.as_weak();
    let c = ctrl.clone();
    tools.on_copy_address(move |port| {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().forward_action(&a, port, ForwardAction::Copy);
        }
    });
    let w = app.as_weak();
    tools.on_open_address(move |port| {
        if let Some(a) = w.upgrade() {
            ctrl.borrow_mut().forward_action(&a, port, ForwardAction::Open);
        }
    });
}

fn wire_file_transfer(app: &AppWindow, ctrl: Rc<RefCell<AppController>>) {
    let ft = app.global::<FileTransfer>();

    let w = app.as_weak();
    let c = ctrl.clone();
    ft.on_select_session(move |session_id| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.ft_select_session(session_id.as_str());
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ft.on_navigate_local(move |target| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.ft_navigate_local(target.as_str());
            st.sync_file_transfer_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ft.on_navigate_remote(move |target| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.ft_navigate_remote(target.as_str());
            st.sync_file_transfer_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ft.on_refresh(move || {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.ft_refresh();
            st.sync_file_transfer_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ft.on_upload_file(move |local_path| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.ft_upload_file(local_path.as_str());
            st.sync_file_transfer_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ft.on_download_file(move |remote_path| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.ft_download_file(remote_path.as_str());
            st.sync_file_transfer_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ft.on_resolve_conflict(move |action| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.ft_resolve_conflict(action.as_str());
            st.ft_sync_pending(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ft.on_edit_remote_file(move |remote_path| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.ft_edit_remote_file(remote_path.as_str());
            st.sync_file_transfer_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ft.on_create_dir(move |is_remote, name| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.ft_create_dir(is_remote, name.as_str());
            st.sync_file_transfer_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ft.on_rename_entry(move |is_remote, old_path, new_name| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.ft_rename_entry(is_remote, old_path.as_str(), new_name.as_str());
            if is_remote {
                a.global::<FileTransfer>()
                    .set_selected_remote_path(String::new().into());
            } else {
                a.global::<FileTransfer>()
                    .set_selected_local_path(String::new().into());
            }
            st.sync_file_transfer_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ft.on_delete_entry(move |is_remote, path| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.ft_delete_entry(is_remote, path.as_str());
            if is_remote {
                a.global::<FileTransfer>()
                    .set_selected_remote_path(String::new().into());
            } else {
                a.global::<FileTransfer>()
                    .set_selected_local_path(String::new().into());
            }
            st.sync_file_transfer_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ft.on_pause_transfer(move |id| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.ft_pause_transfer(id.as_str());
            st.sync_file_transfer_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ft.on_resume_transfer(move |id| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.ft_resume_transfer(id.as_str());
            st.sync_file_transfer_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ft.on_cancel_transfer(move |id| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.ft_cancel_transfer(id.as_str());
            st.sync_file_transfer_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ft.on_clear_completed_transfers(move || {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.ft_clear_completed_transfers();
            st.sync_file_transfer_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    ft.on_toggle_display_mode(move || {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().toggle_sftp_display_mode(&a);
        }
    });
}

fn wire_tunnels(app: &AppWindow, ctrl: Rc<RefCell<AppController>>) {
    let tg = app.global::<Tunnels>();

    let w = app.as_weak();
    let c = ctrl.clone();
    tg.on_toggle_tunnel(move |tunnel_id, on| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.toggle_tunnel(tunnel_id.as_str(), on);
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    tg.on_toggle_host_tunnels(move |host_id, on| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.toggle_host_tunnels(host_id.as_str(), on);
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    tg.on_save_tunnel(move || {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.save_tunnel_from_modal(&a);
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    tg.on_delete_tunnel(move |tunnel_id| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.delete_tunnel(tunnel_id.as_str());
            st.sync_ui(&a);
        }
    });
}

fn wire_snippets(app: &AppWindow, ctrl: Rc<RefCell<AppController>>) {
    let sg = app.global::<Snippets>();

    let w = app.as_weak();
    let c = ctrl.clone();
    sg.on_save_snippet(move || {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.save_snippet_from_modal(&a);
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    sg.on_delete_snippet(move |id| {
        if let Some(a) = w.upgrade() {
            let mut st = c.borrow_mut();
            st.delete_snippet(id.as_str());
            st.sync_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    sg.on_run_snippet(move |id| {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().run_snippet_ui(&a, id.as_str());
        }
    });

    let c = ctrl.clone();
    sg.on_set_prompt_var(move |idx, val| {
        c.borrow_mut().set_prompt_snippet_var(idx, val.as_str());
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    sg.on_submit_snippet_vars(move || {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().submit_snippet_vars(&a);
        }
    });
}

fn wire_vault(app: &AppWindow, ctrl: Rc<RefCell<AppController>>) {
    let vg = app.global::<VaultUi>();

    let w = app.as_weak();
    let c = ctrl.clone();
    vg.on_create_vault(move || {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().vault_create_from_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    vg.on_unlock_vault(move || {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().vault_unlock_from_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    vg.on_lock_vault(move || {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().vault_lock_from_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    vg.on_save_secret(move || {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().vault_save_secret_from_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    vg.on_delete_secret(move |id| {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().vault_delete_secret_from_ui(&a, id.as_str());
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    vg.on_copy_secret(move |id| {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().vault_copy_secret_from_ui(&a, id.as_str());
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    vg.on_generate_keypair(move || {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().vault_generate_keypair_from_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    vg.on_copy_public_key(move || {
        if let Some(a) = w.upgrade() {
            c.borrow().vault_copy_public_key_from_ui(&a);
        }
    });
}

fn wire_sync(app: &AppWindow, ctrl: Rc<RefCell<AppController>>) {
    let sg = app.global::<SyncState>();

    let w = app.as_weak();
    let c = ctrl.clone();
    sg.on_save_config(move || {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().save_sync_config_ui(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    sg.on_sync_now(move || {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().trigger_sync_now(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    sg.on_google_sign_in(move || {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().start_google_sign_in(&a);
        }
    });

    let w = app.as_weak();
    let c = ctrl.clone();
    sg.on_google_sign_out(move || {
        if let Some(a) = w.upgrade() {
            c.borrow_mut().google_sign_out(&a);
        }
    });
}
