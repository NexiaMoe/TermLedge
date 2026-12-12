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
use termledge_ui::{AppWindow, FileTransfer};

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
    slint::platform::set_platform(Box::new(Headless)).unwrap();
    let app = AppWindow::new().unwrap();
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
