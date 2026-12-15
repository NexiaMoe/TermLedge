use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use termledge::app::{AppController, PaneConnState, RuntimeMessage};
use termledge_core::model::{EnvTag, ProxyConfig};
use termledge_core::store::Store;
use termledge_core::transport::{SessionTransport, TransportError};
use termledge_ssh::client::SshConnectConfig;
use termledge_ui::{AppWindow, FileTransfer, Overlays, Shell};

fn controller() -> AppController {
    let db = Store::open_in_memory().unwrap();
    // No network tasks run on this runtime without an explicit block_on.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    AppController::new(Arc::new(Mutex::new(db)), rt)
}

fn open(ctrl: &mut AppController, split: Option<bool>) -> u64 {
    let cfg = SshConnectConfig {
        host_label: "test".into(),
        hostname: "localhost".into(),
        port: 22,
        username: "test".into(),
        password: None,
        identity_file: None,
        key_passphrase: None,
        proxy: ProxyConfig::None,
        keepalive_secs: 30,
        cols: 100,
        rows: 30,
    };
    ctrl.open_ssh_pane(None, cfg, "server".into(), EnvTag::None, split)
}

#[test]
fn closing_background_tabs_and_splits_keeps_input_focus() {
    let mut ctrl = controller();
    open(&mut ctrl, None);
    let background = open(&mut ctrl, None);
    open(&mut ctrl, None);
    let middle = open(&mut ctrl, Some(true));
    let focused = open(&mut ctrl, Some(false));
    ctrl.close_pane(background);
    assert_eq!(ctrl.active_focused_pane_id(), Some(focused));
    ctrl.close_pane(middle);
    assert_eq!(ctrl.active_focused_pane_id(), Some(focused));
}

#[cfg(unix)]
#[test]
fn deleting_an_entry_never_trims_its_filename() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctrl = controller();
    ctrl.ft_local_dir = dir.path().to_path_buf();
    let original = dir.path().join("report");
    let selected = dir.path().join("report ");
    std::fs::write(&original, "keep").unwrap();
    std::fs::write(&selected, "delete").unwrap();
    ctrl.refresh_local_entries();
    let entry = ctrl
        .ft_local_entries
        .iter()
        .find(|e| e.name == "report ")
        .unwrap();
    ctrl.ft_delete_entry(false, &entry.path.clone());
    assert!(ctrl.ft_error.is_none());
    assert!(!selected.exists());
    assert_eq!(std::fs::read(&original).unwrap(), b"keep");
}

struct Headless;
impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer))
    }
}

fn headless_window() -> AppWindow {
    thread_local! {
        static PLATFORM: () = slint::platform::set_platform(Box::new(Headless)).unwrap();
    }
    PLATFORM.with(|_| AppWindow::new().unwrap())
}

#[test]
fn host_write_failures_keep_the_editor_and_unsaved_changes() {
    let app = headless_window();
    let mut ctrl = controller();
    let shell = app.global::<Shell>();
    let ov = app.global::<Overlays>();
    shell.set_overlay(2);
    ov.set_qc_host("example.org".into());
    ov.set_qc_save(true);
    ov.set_qc_auth_mode(1);
    ov.set_qc_password("draft".into());
    let workspace = std::mem::take(&mut ctrl.settings.active_workspace_id);
    let hosts = ctrl.hosts.len();
    let tabs = ctrl.tabs.len();

    // A missing workspace makes the store reject both inserts and updates.
    ctrl.save_host_from_modal(&app);
    assert_eq!(shell.get_overlay(), 2);
    assert_eq!(ctrl.hosts.len(), hosts);
    assert_eq!(ov.get_qc_password(), "draft");
    let message = ov.get_qc_error().to_lowercase();
    assert!(message.contains("save"));
    assert!(!message.contains("sqlite") && !message.contains("foreign key"));

    ctrl.settings.active_workspace_id = workspace;
    ctrl.save_host_from_modal(&app);
    assert_eq!(shell.get_overlay(), 0);
    assert!(ov.get_qc_error().is_empty());
    let id = ctrl.hosts.last().unwrap().id.clone();

    shell.set_overlay(2);
    ov.set_qc_editing_host_id(id.clone().into());
    ov.set_qc_save(false);
    ov.set_qc_name("Uncommitted".into());
    ctrl.settings.active_workspace_id.clear();
    ctrl.submit_quick_connect(&app);
    assert_eq!(shell.get_overlay(), 2);
    assert!(!ov.get_qc_error().is_empty());
    assert_eq!(ov.get_qc_name(), "Uncommitted");
    assert_eq!(ctrl.hosts.last().unwrap().name, "example.org");
    assert_eq!(ctrl.tabs.len(), tabs);

    let store = ctrl.store.clone();
    std::thread::spawn(move || {
        let _guard = store.lock().unwrap();
        panic!("simulate an interrupted store operation");
    })
    .join()
    .unwrap_err();
    ov.set_qc_error("".into());
    ctrl.delete_host_from_modal(&app, &id);
    assert_eq!(shell.get_overlay(), 2);
    assert!(!ov.get_qc_error().is_empty());
    assert!(ctrl.hosts.iter().any(|host| host.id == id));
    ctrl.store.clear_poison();
    ctrl.delete_host_from_modal(&app, &id);
    assert_eq!(shell.get_overlay(), 0);
    assert!(!ctrl.hosts.iter().any(|host| host.id == id));
}

#[derive(Default)]
struct ResizeLog(Mutex<Vec<(u16, u16)>>);
impl SessionTransport for ResizeLog {
    fn write(&self, _: &[u8]) -> Result<(), TransportError> {
        Ok(())
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<(), TransportError> {
        self.0.lock().unwrap().push((cols, rows));
        Ok(())
    }

    fn close(&self) {}
}

#[test]
fn session_switch_resize_and_retry_follow_the_current_connection() {
    let app = headless_window();
    let mut ctrl = controller();
    let first = open(&mut ctrl, None);
    let second = open(&mut ctrl, None);
    let ft = app.global::<FileTransfer>();
    ctrl.ft_select_session(&first.to_string());
    ctrl.sync_file_transfer_ui(&app);
    ft.set_selected_remote_path("/old/selection".into());
    ctrl.sync_file_transfer_ui(&app);
    assert_eq!(ft.get_selected_remote_path(), "/old/selection");
    ctrl.ft_select_session(&second.to_string());
    ctrl.sync_file_transfer_ui(&app);
    assert!(ft.get_selected_remote_path().is_empty());

    let pane = ctrl.panes.get_mut(&first).unwrap();
    pane.engine.resize(132, 47);
    pane.resize_pending_since = Some(Instant::now() - Duration::from_secs(1));
    ctrl.tick(&app);
    let log = Arc::new(ResizeLog::default());
    ctrl.panes.get_mut(&first).unwrap().transport = Some(log.clone());
    ctrl.tick(&app);
    assert_eq!(*log.0.lock().unwrap(), [(132, 47)]);

    let fail = || RuntimeMessage::SshConnectFailed {
        pane_id: second,
        error: "offline".into(),
    };
    ctrl.settings.auto_reconnect = true;
    ctrl.msg_tx.send(fail()).unwrap();
    ctrl.drain_runtime_messages();
    assert!(ctrl.panes[&second].reconnect_at.is_some());
    ctrl.sync_file_transfer_ui(&app);
    assert!(ft.get_reconnecting());
    ctrl.settings.auto_reconnect = false;
    ctrl.tick(&app);
    assert!(ctrl.panes[&second].reconnect_at.is_none());
    ctrl.sync_file_transfer_ui(&app);
    assert!(!ft.get_reconnecting());
    ctrl.msg_tx.send(fail()).unwrap();
    ctrl.drain_runtime_messages();
    assert!(ctrl.panes[&second].conn_state == PaneConnState::Disconnected);
    assert!(ctrl.panes[&second].reconnect_at.is_none());
    ctrl.sync_file_transfer_ui(&app);
    assert!(!ft.get_reconnecting());
}

#[test]
fn nested_dialog_ticks_defer_work_until_the_controller_is_available() {
    use std::cell::RefCell;
    use std::sync::atomic::Ordering;

    let app = headless_window();
    let ctrl = RefCell::new(controller());
    let pending = ctrl.borrow().wake_pending.clone();
    pending.store(true, Ordering::Release);
    {
        let _dialog = ctrl.borrow_mut();
        AppController::tick_if_idle(&ctrl, &app);
        assert!(pending.load(Ordering::Acquire));
    }
    AppController::tick_if_idle(&ctrl, &app);
    assert!(!pending.load(Ordering::Acquire));
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn sftp_server_path() -> Option<&'static str> {
    if cfg!(target_os = "macos") {
        return Some("/usr/libexec/sftp-server");
    }
    let path = [
        "/usr/lib/openssh/sftp-server",
        "/usr/libexec/openssh/sftp-server",
        "/usr/lib/ssh/sftp-server",
    ]
    .into_iter()
    .find(|path| std::path::Path::new(path).is_file());
    if path.is_none() {
        eprintln!("Skipping local SFTP test because OpenSSH sftp-server is unavailable.");
    }
    path
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
// Use the system SFTP server over pipes. No SSH login or network is needed.
async fn sftp_session(executable: &str) -> (tokio::process::Child, termledge_sftp::SftpClient) {
    use termledge_sftp::SftpClient;
    use tokio::process::Command;
    let mut server = Command::new(executable)
        .arg("-R")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let stream = tokio::io::join(server.stdout.take().unwrap(), server.stdin.take().unwrap());
    (server, SftpClient::from_stream(stream).await.unwrap())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn remote_go_to_directory_and_fast_cd_use_the_latest_shell_path() {
    let Some(executable) = sftp_server_path() else {
        return;
    };
    let mut ctrl = controller();
    let pid = open(&mut ctrl, None);
    // Discard the queued SSH task. Only drive the local SFTP subprocess.
    ctrl.runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (_server, client) = ctrl.runtime.block_on(sftp_session(executable));
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let nested = base.join("a space").join("it's here");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("entry"), "ok").unwrap();
    let pane = ctrl.panes.get_mut(&pid).unwrap();
    pane.transport = Some(Arc::new(InputLog::default()));
    pane.conn_state = PaneConnState::Connected;
    ctrl.sftp_clients.insert(pid, client);
    ctrl.explorer_remote_dirs
        .insert(pid, base.to_string_lossy().into_owned());
    let wait_for = |ctrl: &mut AppController, path: &std::path::Path| {
        let deadline = Instant::now() + Duration::from_secs(4);
        while ctrl.explorer_remote_dirs[&pid] != path.to_string_lossy() {
            assert!(
                Instant::now() < deadline,
                "stuck at {:?}",
                ctrl.explorer_remote_dirs
            );
            ctrl.runtime
                .block_on(async { tokio::time::sleep(Duration::from_millis(10)).await });
            ctrl.drain_runtime_messages();
        }
    };
    ctrl.ft_active_pane = Some(pid);
    ctrl.ft_remote_dir = "/transfer".into();
    ctrl.explorer_go_to_dir(&nested.to_string_lossy(), true);
    // No I/O has completed yet. Resolve cd .. against the directory we just entered.
    ctrl.panes[&pid]
        .engine
        .advance(b"root@lab:/workspace# cd ..");
    assert!(ctrl.handle_term_key(pid, "\n", false, false, false, false));
    let command = ctrl
        .panes
        .get_mut(&pid)
        .unwrap()
        .pending_cd_sync
        .as_mut()
        .unwrap();
    command.1 -= Duration::from_secs(1);
    let app = headless_window();
    ctrl.tick(&app);
    ctrl.explorer_refresh();
    wait_for(&mut ctrl, nested.parent().unwrap());
    assert_eq!(ctrl.explorer_prev_dirs[&pid], nested.to_string_lossy());
    ctrl.apply_smart_cd_target(pid, &termledge_core::terminal::SmartCdTarget::Previous);
    wait_for(&mut ctrl, &nested);
    assert!(
        ctrl.explorer_remote_entries[&pid]
            .iter()
            .any(|entry| entry.name == "entry")
    );
    ctrl.explorer_go_to_dir(&base.to_string_lossy(), true);
    ctrl.apply_terminal_cwd_sync(pid, &nested.to_string_lossy());
    ctrl.runtime
        .block_on(async { tokio::time::sleep(Duration::from_millis(100)).await });
    ctrl.drain_runtime_messages();
    assert_eq!(ctrl.explorer_remote_dirs[&pid], nested.to_string_lossy());
    assert_eq!(ctrl.ft_remote_dir, "/transfer");

    let links = base.join("links");
    std::fs::create_dir(&links).unwrap();
    let link = links.join("workspace");
    std::os::unix::fs::symlink(&nested, &link).unwrap();
    ctrl.explorer_go_to_dir(&base.to_string_lossy(), true);
    wait_for(&mut ctrl, &base);
    ctrl.explorer_go_to_dir(&link.to_string_lossy(), true);
    wait_for(&mut ctrl, &nested);
    ctrl.apply_smart_cd_target(
        pid,
        &termledge_core::terminal::SmartCdTarget::Path("..".into()),
    );
    wait_for(&mut ctrl, &links);

    // Browsing twice did not change the shell's $PWD. A jump to the visible
    // folder still has to update $OLDPWD even though no new listing is needed.
    ctrl.explorer_navigate(&base.to_string_lossy());
    wait_for(&mut ctrl, &base);
    ctrl.explorer_navigate(&nested.to_string_lossy());
    wait_for(&mut ctrl, &nested);
    ctrl.explorer_go_to_dir(&nested.join("entry").to_string_lossy(), false);
    assert_eq!(ctrl.explorer_prev_dirs[&pid], links.to_string_lossy());
    ctrl.apply_smart_cd_target(pid, &termledge_core::terminal::SmartCdTarget::Previous);
    wait_for(&mut ctrl, &links);
    assert_eq!(ctrl.ft_remote_dir, nested.to_string_lossy());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn sidebar_download_uses_the_original_session_and_only_queues_after_save() {
    let Some(executable) = sftp_server_path() else {
        return;
    };
    let mut ctrl = controller();
    let (_first, client) = ctrl.runtime.block_on(sftp_session(executable));
    let (_second, replacement) = ctrl.runtime.block_on(sftp_session(executable));
    let pane = open(&mut ctrl, None);
    ctrl.sftp_clients.insert(pane, client);
    let remote = "/report 1.txt";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("local copy.txt");

    let cancel = ctrl.explorer_download_file(remote).unwrap();
    ctrl.finish_explorer_transfer(cancel, vec![]);
    assert!(ctrl.transfer_queue.snapshots().is_empty());

    let stale = ctrl.explorer_download_file(remote).unwrap();
    ctrl.sftp_clients.insert(pane, replacement);
    ctrl.finish_explorer_transfer(stale, vec![path.clone()]);
    assert!(ctrl.transfer_queue.snapshots().is_empty());
    assert!(ctrl.explorer_error.contains_key(&pane));

    let save = ctrl.explorer_download_file(remote).unwrap();
    ctrl.finish_explorer_transfer(save, vec![path.clone()]);
    let tasks = ctrl.transfer_queue.snapshots();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].remote_path, remote);
    assert_eq!(tasks[0].local_path, path.to_string_lossy());
    assert!(!ctrl.explorer_error.contains_key(&pane));

    let upload = ctrl.explorer_upload_here().unwrap();
    let client = ctrl.sftp_clients.remove(&pane).unwrap();
    ctrl.finish_explorer_transfer(upload, vec![path.clone()]);
    assert!(ctrl.explorer_error[&pane].contains("disconnected"));
    assert_eq!(ctrl.transfer_queue.snapshots().len(), 1);

    ctrl.sftp_clients.insert(pane, client);
    ctrl.explorer_remote_dirs.insert(pane, "/original".into());
    let upload = ctrl.explorer_upload_here().unwrap();
    ctrl.explorer_remote_dirs.insert(pane, "/other".into());
    ctrl.finish_explorer_transfer(upload, vec![path, dir.path().join("two.txt")]);
    let tasks = ctrl.transfer_queue.snapshots();
    assert_eq!(tasks.len(), 3);
    for expected in ["/original/local copy.txt", "/original/two.txt"] {
        assert!(tasks.iter().any(|t| t.remote_path == expected));
    }
    assert!(!ctrl.explorer_error.contains_key(&pane));
}

#[derive(Default)]
struct InputLog(Mutex<Vec<u8>>);

impl SessionTransport for InputLog {
    fn write(&self, data: &[u8]) -> Result<(), TransportError> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(())
    }
    fn resize(&self, _: u16, _: u16) -> Result<(), TransportError> {
        Ok(())
    }
    fn close(&self) {}
}

#[test]
fn dropping_a_file_or_directory_pastes_one_literal_path_only_in_the_target_split() {
    let mut ctrl = controller();
    let first = open(&mut ctrl, None);
    let second = open(&mut ctrl, Some(true));
    let one = Arc::new(InputLog::default());
    let two = Arc::new(InputLog::default());
    for (pid, log) in [(first, one.clone()), (second, two.clone())] {
        let pane = ctrl.panes.get_mut(&pid).unwrap();
        pane.conn_state = PaneConnState::Connected;
        pane.transport = Some(log);
    }
    ctrl.request_toggle_broadcast_state();
    assert_eq!(ctrl.target_panes_for_input(first).len(), 2);
    assert!(ctrl.drop_explorer_path(first, "/project notes/it's here.txt"));
    assert_eq!(
        *one.0.lock().unwrap(),
        br"'/project notes/it'\''s here.txt'"
    );
    assert!(two.0.lock().unwrap().is_empty());
    ctrl.panes[&second].engine.advance(b"\x1b[?2004h");
    assert!(ctrl.drop_explorer_path(second, "/folder name/"));
    assert!(!ctrl.drop_explorer_path(second, "/unsafe\nname"));
    assert!(!ctrl.drop_explorer_path(second, "/bad\x1b[201~"));
    ctrl.panes.get_mut(&second).unwrap().conn_state = PaneConnState::Disconnected;
    assert!(!ctrl.drop_explorer_path(second, "/offline"));
    assert_eq!(*two.0.lock().unwrap(), b"\x1b[200~'/folder name/'\x1b[201~");

    let serial = ctrl.open_serial_tab(Default::default(), None);
    let pane = ctrl.panes.get_mut(&serial).unwrap();
    pane.conn_state = PaneConnState::Connected;
    pane.transport = Some(Arc::new(InputLog::default()));
    assert!(ctrl.quoted_drop_path(serial, "/file").is_none());
    assert!(!ctrl.drop_explorer_path(serial, "/file"));
}

#[test]
fn codex_wheel_tracks_the_hovered_pane_and_respects_app_mouse_modes() {
    let mut ctrl = controller();
    let first = open(&mut ctrl, None);
    let second = open(&mut ctrl, Some(true));
    let one = Arc::new(InputLog::default());
    let two = Arc::new(InputLog::default());
    for (pid, log) in [(first, one.clone()), (second, two.clone())] {
        let pane = ctrl.panes.get_mut(&pid).unwrap();
        pane.conn_state = PaneConnState::Connected;
        pane.transport = Some(log);
        // Codex CLI 0.177.4 enters the alternate screen, disables cursor-key
        // scrolling and asks for SGR mouse reports.
        pane.engine
            .advance(b"\x1b[?1049h\x1b[?1007l\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h");
    }
    ctrl.request_toggle_broadcast_state();
    assert_eq!(ctrl.target_panes_for_input(first).len(), 2);
    let x = 2.25 * ctrl.rasterizer.cell_w.max(1) as f32;
    let y = 1.25 * ctrl.rasterizer.cell_h.max(1) as f32;
    for _ in 0..5 {
        ctrl.handle_term_scroll(first, 3.0, x, y, 2.0, false);
    }
    ctrl.handle_term_scroll(second, 3.0, x, y, 2.0, false);
    assert!(one.0.lock().unwrap().is_empty());
    ctrl.handle_term_scroll(first, 3.0, x, y, 2.0, false);
    ctrl.handle_term_scroll(first, -36.0, x, y, 2.0, false);
    assert_eq!(
        *one.0.lock().unwrap(),
        b"\x1b[<64;5;3M\x1b[<65;5;3M\x1b[<65;5;3M"
    );
    assert!(two.0.lock().unwrap().is_empty());
    assert_eq!(ctrl.active_focused_pane_id(), Some(second));
    one.0.lock().unwrap().clear();
    ctrl.handle_term_scroll(first, 18.0, x, y, 2.0, true);
    ctrl.panes.get_mut(&first).unwrap().conn_state = PaneConnState::Reconnecting;
    ctrl.handle_term_scroll(first, 18.0, x, y, 2.0, false);
    assert!(one.0.lock().unwrap().is_empty());
}

#[test]
fn wheel_preserves_shell_scrollback_and_honors_alternate_scroll_toggle() {
    use termledge_core::terminal::{CellPoint, TerminalEngine};
    let ctrl = controller();
    let theme = ctrl.active_terminal_theme();
    let engine = TerminalEngine::new(100, 24, 100);
    engine.advance("line\r\n".repeat(100).as_bytes());
    let cell = CellPoint { row: 4, col: 2 };
    let wheel = |delta| engine.scroll_wheel(delta, cell, false);
    for _ in 0..9 {
        assert_eq!(wheel(4.0), None);
    }
    assert_eq!(engine.snapshot(&theme).display_offset, 2);
    assert_eq!(wheel(-36.0), None);
    assert_eq!(engine.snapshot(&theme).display_offset, 0);
    engine.advance(b"\x1b[?1049h\x1b[?1007h");
    assert_eq!(wheel(18.0).unwrap(), b"\x1b[A");
    engine.advance(b"\x1b[?1h");
    assert_eq!(wheel(-18.0).unwrap(), b"\x1bOB");
    engine.advance(b"\x1b[?1007l");
    assert_eq!(wheel(18.0), None);
    engine.advance(b"\x1b[?1000h");
    assert_eq!(wheel(18.0).unwrap(), b"\x1b[M\x60\x23\x25");
    engine.advance(b"\x1b[?1000l\x1b[?1049l");
    assert_eq!(wheel(18.0), None);
    assert_eq!(engine.snapshot(&theme).display_offset, 1);
}

#[test]
fn input_returns_to_live_output_without_erasing_scrollback() {
    let mut ctrl = controller();
    let pid = open(&mut ctrl, None);
    let theme = ctrl.active_terminal_theme();
    let pane = ctrl.panes.get_mut(&pid).unwrap();
    pane.conn_state = PaneConnState::Connected;
    pane.transport = Some(Arc::new(InputLog::default()));
    let engine = pane.engine.clone();
    engine.advance("line\r\n".repeat(160).as_bytes());
    let offset = || engine.snapshot(&theme).display_offset;
    engine.scroll_lines(999);
    let history = offset();
    assert!(history > 5);
    assert!(ctrl.handle_term_key(pid, "x", false, false, false, false));
    assert_eq!(offset(), 0);
    engine.scroll_lines(999);
    assert_eq!(offset(), history);
    engine.scroll_lines(-3);
    assert!(offset() > 0);
    ctrl.paste_text_to_pane(pid, "paste");
    assert_eq!(offset(), 0);
    engine.scroll_lines(5);
    assert!(ctrl.drop_explorer_path(pid, "/test"));
    assert_eq!(offset(), 0);
}

#[test]
fn reconnecting_file_transfer_survives_tab_and_modal_navigation() {
    let app = headless_window();
    let mut ctrl = controller();
    let dir = tempfile::tempdir().unwrap();
    ctrl.ft_local_dir = dir.path().to_owned();
    let previous = open(&mut ctrl, None);
    let terminal = ctrl.active_tab_id().unwrap();
    let focused = open(&mut ctrl, Some(true));
    for pid in [previous, focused] {
        ctrl.panes.get_mut(&pid).unwrap().conn_state = PaneConnState::Reconnecting;
    }
    ctrl.settings.sftp_open_in_tab = false;
    ctrl.open_tool_panel(&app, 0);
    assert_eq!(ctrl.ft_active_pane, Some(focused));
    assert!(app.global::<FileTransfer>().get_reconnecting());
    ctrl.ft_select_session(&previous.to_string());
    ctrl.open_tool_panel(&app, 1);
    ctrl.open_tool_panel(&app, 0);
    assert_eq!(ctrl.ft_active_pane, Some(previous));
    assert!(app.global::<FileTransfer>().get_reconnecting());

    ctrl.toggle_sftp_display_mode(&app);
    let transfer = ctrl.active_tab_id().unwrap();
    assert_ne!(transfer, terminal);
    assert_eq!(ctrl.ft_active_pane, Some(previous));
    ctrl.select_tab(terminal);
    ctrl.select_tab(transfer);
    assert_eq!(ctrl.ft_active_pane, Some(focused));
    ctrl.sync_file_transfer_ui(&app);
    assert!(app.global::<FileTransfer>().get_reconnecting());
}

#[test]
fn file_transfer_tab_and_tools_clear_an_unavailable_session_on_open() {
    let app = headless_window();
    let mut ctrl = controller();
    let dir = tempfile::tempdir().unwrap();
    ctrl.ft_local_dir = dir.path().to_owned();
    let previous = open(&mut ctrl, None);
    let terminal = ctrl.active_tab_id().unwrap();
    let focused = open(&mut ctrl, Some(true));
    ctrl.settings.sftp_open_in_tab = true;
    ctrl.open_tool_panel(&app, 0);
    let transfer = ctrl.active_tab_id().unwrap();
    assert_ne!(terminal, transfer);

    ctrl.select_tab(terminal);
    assert_eq!(ctrl.active_focused_pane_id(), Some(focused));
    ctrl.ft_active_pane = Some(previous);
    ctrl.ft_remote_dir = "/old".into();
    ctrl.select_tab(transfer);
    assert_eq!(ctrl.active_tab_id(), Some(transfer));
    assert!(ctrl.ft_active_pane.is_none());
    assert!(ctrl.ft_remote_dir.is_empty());

    ctrl.select_tab(terminal);
    ctrl.ft_active_pane = Some(previous);
    ctrl.settings.sftp_open_in_tab = false;
    ctrl.open_tool_panel(&app, 0);
    assert_eq!(ctrl.active_tab_id(), Some(terminal));
    assert_eq!(app.global::<Shell>().get_overlay(), 6);
    assert!(ctrl.ft_active_pane.is_none());
}

#[test]
fn scrollback_follows_only_splits_receiving_input_and_drops_stale_selections() {
    let mut ctrl = controller();
    let first = open(&mut ctrl, None);
    let second = open(&mut ctrl, Some(true));
    let theme = ctrl.active_terminal_theme();
    for id in [first, second] {
        let pane = ctrl.panes.get_mut(&id).unwrap();
        pane.conn_state = PaneConnState::Connected;
        pane.transport = Some(Arc::new(InputLog::default()));
        pane.engine.advance("line\r\n".repeat(100).as_bytes());
        pane.engine.scroll_lines(10);
    }
    let offset =
        |ctrl: &AppController, pid| ctrl.panes[&pid].engine.snapshot(&theme).display_offset;
    let copy_uses_shift = cfg!(not(target_os = "macos"));
    assert!(ctrl.handle_term_key(first, "c", true, false, copy_uses_shift, false));
    ctrl.paste_text_to_pane(first, "");
    assert_eq!(offset(&ctrl, first), 10);
    assert!(ctrl.handle_term_key(first, "a", false, false, false, false));
    assert_eq!(offset(&ctrl, first), 0);
    assert_eq!(offset(&ctrl, second), 10);

    // Selection coordinates belong to the scrolled viewport, not the live screen.
    ctrl.handle_term_pointer(second, 0, 0.0, 0.0, 1.0);
    assert!(ctrl.panes[&second].selection.is_some());
    ctrl.panes[&first].engine.scroll_lines(5);
    ctrl.request_toggle_broadcast_state();
    ctrl.paste_text_to_pane(first, "input");
    assert_eq!(offset(&ctrl, first), 0);
    assert_eq!(offset(&ctrl, second), 0);
    assert!(ctrl.panes[&second].selection.is_none());
    assert!(!ctrl.panes[&second].selecting);

    let pane = ctrl.panes.get_mut(&second).unwrap();
    pane.engine.scroll_lines(4);
    pane.transport = None;
    assert!(ctrl.handle_term_key(first, "a", false, false, false, false));
    assert_eq!(offset(&ctrl, second), 4);
    let pane = ctrl.panes.get_mut(&second).unwrap();
    pane.transport = Some(Arc::new(InputLog::default()));
    pane.conn_state = PaneConnState::Reconnecting;
    assert!(ctrl.handle_term_key(first, "b", false, false, false, false));
    assert_eq!(offset(&ctrl, second), 4);
}

#[test]
fn vnc_shortcuts_survive_restart_and_follow_saved_host_identity() {
    use termledge_core::{ssh_config::import_ssh_config, store::VncScope};

    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("termledge.db");
    let mut hosts = import_ssh_config(
        "Host alpha beta\n  HostName lab.internal\n  User me\n",
        "ws-personal",
    );
    assert_eq!(hosts.len(), 2);
    let scope = VncScope::saved("ws-personal", &hosts[0].id);
    let other = VncScope::saved("ws-personal", &hosts[1].id);
    {
        let db = Store::open(&path).unwrap();
        for host in &hosts {
            db.upsert_host(host).unwrap();
        }
        db.remember_vnc(&scope, "127.0.0.1", 5900, Some("Console"))
            .unwrap();
        db.remember_vnc(&scope, "host.lan", 5901, None).unwrap();
        hosts[0].name = "Renamed".into();
        db.upsert_host(&hosts[0]).unwrap();
    }
    let db = Store::open(&path).unwrap();
    let rows = db.vnc_destinations(&scope).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].name, "Console");
    assert_eq!(rows[1].address, "host.lan");
    assert!(db.vnc_destinations(&other).unwrap().is_empty());
    db.delete_host(&hosts[0].id).unwrap();
    assert!(matches!(
        db.remember_vnc(&scope, "host.lan", 5901, None),
        Err(termledge_core::store::StoreError::MissingVncHost)
    ));
    assert!(db.vnc_destinations(&scope).unwrap().is_empty());
}
