use crate::keymap::encode_terminal_key;
use crate::renderer::{PaneSurface, TerminalRasterizer};
use slint::{Color, ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use termledge_core::model::{
    AppSettings, BackgroundFit, CursorStyle, EnvTag, Host, LayoutMode, Protocol, ProxyConfig,
    SerialConfig, SerialFlowControl, SerialParity, ThemeMode, ToolPanelPlacement, WindowTint,
    WorkspaceProfile,
};
use termledge_core::ssh_config::{export_ssh_config, import_ssh_config};
use termledge_core::store::Store;
use termledge_core::terminal::TerminalEngine;
use termledge_core::theme::{TerminalTheme, builtin_themes, theme_by_id};
use termledge_core::transport::{
    LocalPtySession, SerialSession, SessionEvent, SessionTransport, list_serial_ports,
};
use termledge_core::workspace::{DividerId, DividerRect, PaneId, SplitTree};
use termledge_ssh::client::{SshConnectConfig, SshSession};
use termledge_ssh::known_hosts::{HostKeyVerificationRequest, PendingHostKeyPrompt};
use termledge_ssh::reconnect::ReconnectBackoff;
use termledge_ui::{
    AppWindow, DividerItem, Icons, Overlays, PaletteItem, PaneItem, Settings, Shell, SidebarRow,
    SidebarState, TabItem, Theme, ThemeSwatch, Workspace, WorkspaceItem,
};
use tokio::sync::{mpsc, oneshot};

pub type TabId = u64;

pub enum RuntimeMessage {
    Session {
        pane_id: PaneId,
        event: SessionEvent,
    },
    SshConnected {
        pane_id: PaneId,
        session: Arc<dyn SessionTransport>,
    },
    SshConnectFailed {
        pane_id: PaneId,
        error: String,
    },
    HostKeyPrompt {
        pane_id: PaneId,
        prompt: PendingHostKeyPrompt,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PaneConnState {
    Connecting,
    Connected,
    Reconnecting,
    Disconnected,
}

pub struct PaneState {
    pub id: PaneId,
    pub host_id: Option<String>,
    pub title: String,
    pub subtitle: String,
    pub icon_id: String,
    pub env_tag: EnvTag,
    pub engine: Arc<TerminalEngine>,
    pub transport: Option<Arc<dyn SessionTransport>>,
    pub ssh_config: Option<SshConnectConfig>,
    pub conn_state: PaneConnState,
    pub reconnect_backoff: ReconnectBackoff,
    pub reconnect_at: Option<Instant>,
    pub reconnect_attempt: u32,
    pub last_error: Option<String>,
    pub find_open: bool,
    pub find_query: String,
    pub find_case_sensitive: bool,
    pub find_matches: Vec<(usize, usize, usize)>,
    pub find_current: usize,
    pub pending_host_key: Option<(HostKeyVerificationRequest, oneshot::Sender<bool>)>,
    pub surface: PaneSurface,
    pub frame: Image,
    pub frame_w: f32,
    pub frame_h: f32,
    pub grid_w: f32,
    pub grid_h: f32,
    pub last_resize_sent: Option<(u16, u16)>,
    pub resize_pending_since: Option<Instant>,
}

pub struct TabState {
    pub id: TabId,
    pub workspace_id: String,
    pub tree: SplitTree,
    pub focused_pane: PaneId,
}

pub struct AppController {
    pub store: Arc<Mutex<Store>>,
    pub runtime: tokio::runtime::Runtime,
    pub settings: AppSettings,
    pub workspaces: Vec<WorkspaceProfile>,
    pub hosts: Vec<Host>,
    pub tabs: Vec<TabState>,
    pub active_tab_by_ws: HashMap<String, TabId>,
    pub panes: HashMap<PaneId, PaneState>,
    pub collapsed_folders: HashSet<String>,
    pub selected_sidebar_id: Option<String>,
    pub sidebar_filter: String,
    pub workspace_area: (f32, f32),
    pub last_dividers: Vec<DividerRect>,
    pub pane_model: Rc<VecModel<PaneItem>>,
    pub rasterizer: TerminalRasterizer,
    pub msg_tx: mpsc::UnboundedSender<RuntimeMessage>,
    pub msg_rx: mpsc::UnboundedReceiver<RuntimeMessage>,
    pub wake_cb: Arc<Mutex<Option<Box<dyn Fn() + Send + Sync>>>>,
    pub wake_pending: Arc<AtomicBool>,
    next_tab_id: TabId,
    next_pane_id: PaneId,
    pub ui_dirty: bool,
}

impl AppController {
    pub fn new(store: Arc<Mutex<Store>>, runtime: tokio::runtime::Runtime) -> Self {
        let (settings, workspaces) = {
            let guard = store.lock().expect("store lock");
            let s = guard.load_settings().unwrap_or_default();
            let ws = guard.list_workspaces().unwrap_or_default();
            (s, ws)
        };
        let active_ws = workspaces
            .iter()
            .find(|w| w.id == settings.active_workspace_id)
            .or_else(|| workspaces.first())
            .map(|w| w.id.clone())
            .unwrap_or_else(|| "ws-work".to_string());
        let mut settings = settings;
        settings.active_workspace_id = active_ws.clone();

        let hosts = store
            .lock()
            .ok()
            .and_then(|s| s.list_hosts(&active_ws).ok())
            .unwrap_or_default();

        let rasterizer = TerminalRasterizer::new(
            &settings.font_family,
            settings.font_size,
            settings.line_height,
            2.0,
        );
        let (msg_tx, msg_rx) = mpsc::unbounded_channel();

        Self {
            store,
            runtime,
            settings,
            workspaces,
            hosts,
            tabs: Vec::new(),
            active_tab_by_ws: HashMap::new(),
            panes: HashMap::new(),
            collapsed_folders: HashSet::new(),
            selected_sidebar_id: None,
            sidebar_filter: String::new(),
            workspace_area: (1024.0, 720.0),
            last_dividers: Vec::new(),
            pane_model: Rc::new(VecModel::default()),
            rasterizer,
            msg_tx,
            msg_rx,
            wake_cb: Arc::new(Mutex::new(None)),
            wake_pending: Arc::new(AtomicBool::new(false)),
            next_tab_id: 1,
            next_pane_id: 1,
            ui_dirty: true,
        }
    }

    fn wake_handle(&self) -> (Arc<Mutex<Option<Box<dyn Fn() + Send + Sync>>>>, Arc<AtomicBool>) {
        (self.wake_cb.clone(), self.wake_pending.clone())
    }

    pub fn active_workspace(&self) -> Option<&WorkspaceProfile> {
        self.workspaces
            .iter()
            .find(|w| w.id == self.settings.active_workspace_id)
            .or_else(|| self.workspaces.first())
    }

    pub fn effective_is_dark(&self) -> bool {
        match self.settings.theme_mode {
            ThemeMode::Light => false,
            ThemeMode::Dark | ThemeMode::System => true,
        }
    }

    pub fn active_terminal_theme(&self) -> TerminalTheme {
        let id = if self.effective_is_dark() {
            &self.settings.dark_theme_id
        } else {
            &self.settings.light_theme_id
        };
        theme_by_id(id)
    }

    pub fn save_settings(&self) {
        if let Ok(store) = self.store.lock() {
            let _ = store.save_settings(&self.settings);
        }
    }

    pub fn active_tab_id(&self) -> Option<TabId> {
        self.active_tab_by_ws
            .get(&self.settings.active_workspace_id)
            .copied()
            .or_else(|| {
                self.tabs
                    .iter()
                    .find(|t| t.workspace_id == self.settings.active_workspace_id)
                    .map(|t| t.id)
            })
    }

    pub fn open_local_tab(&mut self, shell: Option<&str>, split_vertical: Option<bool>) -> PaneId {
        let pane_id = self.next_pane_id;
        self.next_pane_id += 1;

        let scrollback = self.settings.scrollback_lines as usize;
        let engine = Arc::new(TerminalEngine::new(100, 30, scrollback));
        let (tx, mut rx) = mpsc::unbounded_channel::<SessionEvent>();
        let fwd_tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            while let Some(event) = rx.recv().await {
                if fwd_tx
                    .send(RuntimeMessage::Session { pane_id, event })
                    .is_err()
                {
                    break;
                }
                trigger_wake(&wake_cb, &wake_pending);
            }
        });

        let default_shell = self.settings.default_shell.trim();
        let effective_shell = shell.or((!default_shell.is_empty()).then_some(default_shell));
        let (transport, conn_state, last_error): (
            Option<Arc<dyn SessionTransport>>,
            PaneConnState,
            Option<String>,
        ) = match LocalPtySession::spawn(100, 30, effective_shell, tx) {
            Ok(pty) => (Some(Arc::new(pty)), PaneConnState::Connected, None),
            Err(e) => {
                engine.advance(format!("Failed to start local shell: {e}\r\n").as_bytes());
                (None, PaneConnState::Disconnected, Some(e.to_string()))
            }
        };

        let title = shell
            .and_then(|s| PathBuf::from(s).file_name().map(|f| f.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "local · zsh".to_string());

        let pane = PaneState {
            id: pane_id,
            host_id: None,
            title,
            subtitle: std::env::var("HOME").unwrap_or_default(),
            icon_id: "terminal".to_string(),
            env_tag: EnvTag::None,
            engine,
            transport,
            ssh_config: None,
            conn_state,
            reconnect_backoff: ReconnectBackoff::new(),
            reconnect_at: None,
            reconnect_attempt: 0,
            last_error,
            find_open: false,
            find_query: String::new(),
            find_case_sensitive: false,
            find_matches: Vec::new(),
            find_current: 0,
            pending_host_key: None,
            surface: PaneSurface::default(),
            frame: Image::default(),
            frame_w: 0.0,
            frame_h: 0.0,
            grid_w: 0.0,
            grid_h: 0.0,
            last_resize_sent: None,
            resize_pending_since: None,
        };
        self.panes.insert(pane_id, pane);
        self.attach_pane(pane_id, split_vertical);
        pane_id
    }

    pub fn open_serial_tab(&mut self, cfg: SerialConfig, split_vertical: Option<bool>) -> PaneId {
        let pane_id = self.next_pane_id;
        self.next_pane_id += 1;

        let scrollback = self.settings.scrollback_lines as usize;
        let engine = Arc::new(TerminalEngine::new(100, 30, scrollback));
        let (tx, mut rx) = mpsc::unbounded_channel::<SessionEvent>();
        let fwd_tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            while let Some(event) = rx.recv().await {
                if fwd_tx
                    .send(RuntimeMessage::Session { pane_id, event })
                    .is_err()
                {
                    break;
                }
                trigger_wake(&wake_cb, &wake_pending);
            }
        });

        let (transport, conn_state, last_error): (
            Option<Arc<dyn SessionTransport>>,
            PaneConnState,
            Option<String>,
        ) = match SerialSession::open(&cfg, tx) {
            Ok(s) => (Some(Arc::new(s)), PaneConnState::Connected, None),
            Err(e) => {
                engine.advance(format!("Failed to open serial port {}: {e}\r\n", cfg.port_name).as_bytes());
                (None, PaneConnState::Disconnected, Some(e.to_string()))
            }
        };

        let pane = PaneState {
            id: pane_id,
            host_id: None,
            title: cfg.port_name.clone(),
            subtitle: format!("{} baud", cfg.baud_rate),
            icon_id: "serial".to_string(),
            env_tag: EnvTag::None,
            engine,
            transport,
            ssh_config: None,
            conn_state,
            reconnect_backoff: ReconnectBackoff::new(),
            reconnect_at: None,
            reconnect_attempt: 0,
            last_error,
            find_open: false,
            find_query: String::new(),
            find_case_sensitive: false,
            find_matches: Vec::new(),
            find_current: 0,
            pending_host_key: None,
            surface: PaneSurface::default(),
            frame: Image::default(),
            frame_w: 0.0,
            frame_h: 0.0,
            grid_w: 0.0,
            grid_h: 0.0,
            last_resize_sent: None,
            resize_pending_since: None,
        };
        self.panes.insert(pane_id, pane);
        self.attach_pane(pane_id, split_vertical);
        pane_id
    }

    pub fn open_ssh_pane(
        &mut self,
        host_id: Option<String>,
        cfg: SshConnectConfig,
        icon_id: String,
        env_tag: EnvTag,
        split_vertical: Option<bool>,
    ) -> PaneId {
        let pane_id = self.next_pane_id;
        self.next_pane_id += 1;

        let scrollback = self.settings.scrollback_lines as usize;
        let engine = Arc::new(TerminalEngine::new(100, 30, scrollback));
        engine.advance(
            format!(
                "Connecting to {}@{}:{}...\r\n",
                cfg.username, cfg.hostname, cfg.port
            )
            .as_bytes(),
        );

        let pane = PaneState {
            id: pane_id,
            host_id,
            title: cfg.host_label.clone(),
            subtitle: format!("{}@{}", cfg.username, cfg.hostname),
            icon_id,
            env_tag,
            engine,
            transport: None,
            ssh_config: Some(cfg.clone()),
            conn_state: PaneConnState::Connecting,
            reconnect_backoff: ReconnectBackoff::new(),
            reconnect_at: None,
            reconnect_attempt: 0,
            last_error: None,
            find_open: false,
            find_query: String::new(),
            find_case_sensitive: false,
            find_matches: Vec::new(),
            find_current: 0,
            pending_host_key: None,
            surface: PaneSurface::default(),
            frame: Image::default(),
            frame_w: 0.0,
            frame_h: 0.0,
            grid_w: 0.0,
            grid_h: 0.0,
            last_resize_sent: None,
            resize_pending_since: None,
        };
        self.panes.insert(pane_id, pane);
        self.attach_pane(pane_id, split_vertical);
        self.spawn_ssh_connect(pane_id, cfg);
        pane_id
    }

    pub fn spawn_ssh_connect(&self, pane_id: PaneId, cfg: SshConnectConfig) {
        let store = self.store.clone();
        let msg_tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
            let fwd_ev = msg_tx.clone();
            let (wcb_ev, wp_ev) = (wake_cb.clone(), wake_pending.clone());
            tokio::spawn(async move {
                while let Some(event) = ev_rx.recv().await {
                    if fwd_ev
                        .send(RuntimeMessage::Session { pane_id, event })
                        .is_err()
                    {
                        break;
                    }
                    trigger_wake(&wcb_ev, &wp_ev);
                }
            });

            let (prompt_tx, mut prompt_rx) = mpsc::unbounded_channel::<PendingHostKeyPrompt>();
            let fwd_prompt = msg_tx.clone();
            let (wcb_p, wp_p) = (wake_cb.clone(), wake_pending.clone());
            tokio::spawn(async move {
                while let Some(prompt) = prompt_rx.recv().await {
                    if fwd_prompt
                        .send(RuntimeMessage::HostKeyPrompt { pane_id, prompt })
                        .is_err()
                    {
                        break;
                    }
                    trigger_wake(&wcb_p, &wp_p);
                }
            });

            match SshSession::connect(cfg, store, prompt_tx, ev_tx).await {
                Ok(session) => {
                    let _ = msg_tx.send(RuntimeMessage::SshConnected {
                        pane_id,
                        session: Arc::new(session),
                    });
                }
                Err(e) => {
                    let _ = msg_tx.send(RuntimeMessage::SshConnectFailed {
                        pane_id,
                        error: e.to_string(),
                    });
                }
            }
            trigger_wake(&wake_cb, &wake_pending);
        });
    }

    fn attach_pane(&mut self, pane_id: PaneId, split_vertical: Option<bool>) {
        if let Some(vertical) = split_vertical
            && let Some(tab_id) = self.active_tab_id()
            && let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id)
        {
            if tab.tree.split_pane(tab.focused_pane, pane_id, vertical) {
                tab.focused_pane = pane_id;
                self.ui_dirty = true;
                return;
            }
        }

        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        let ws_id = self.settings.active_workspace_id.clone();
        self.tabs.push(TabState {
            id: tab_id,
            workspace_id: ws_id.clone(),
            tree: SplitTree::single(pane_id),
            focused_pane: pane_id,
        });
        self.active_tab_by_ws.insert(ws_id, tab_id);
        self.ui_dirty = true;
    }

    pub fn close_pane(&mut self, pane_id: PaneId) {
        if let Some(mut pane) = self.panes.remove(&pane_id)
            && let Some(ref transport) = pane.transport.take()
        {
            transport.close();
        }
        let Some(tab_idx) = self
            .tabs
            .iter()
            .position(|t| t.tree.pane_ids().contains(&pane_id))
        else {
            return;
        };
        if let Some(next_focus) = self.tabs[tab_idx].tree.close_pane(pane_id) {
            self.tabs[tab_idx].focused_pane = next_focus;
        } else {
            let removed = self.tabs.remove(tab_idx);
            let fallback = self
                .tabs
                .iter()
                .find(|t| t.workspace_id == removed.workspace_id)
                .map(|t| t.id);
            if let Some(id) = fallback {
                self.active_tab_by_ws.insert(removed.workspace_id, id);
            } else {
                self.active_tab_by_ws.remove(&removed.workspace_id);
            }
        }
        self.ui_dirty = true;
    }

    pub fn close_tab(&mut self, tab_id: TabId) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };
        let removed = self.tabs.remove(idx);
        for pid in removed.tree.pane_ids() {
            if let Some(mut pane) = self.panes.remove(&pid)
                && let Some(transport) = pane.transport.take()
            {
                transport.close();
            }
        }
        if self.active_tab_by_ws.get(&removed.workspace_id) == Some(&tab_id) {
            let next = self
                .tabs
                .iter()
                .find(|t| t.workspace_id == removed.workspace_id)
                .map(|t| t.id);
            if let Some(n) = next {
                self.active_tab_by_ws.insert(removed.workspace_id, n);
            } else {
                self.active_tab_by_ws.remove(&removed.workspace_id);
            }
        }
        self.ui_dirty = true;
    }

    pub fn select_workspace(&mut self, workspace_id: &str) {
        if !self.workspaces.iter().any(|w| w.id == workspace_id) {
            return;
        }
        self.settings.active_workspace_id = workspace_id.to_string();
        self.save_settings();
        self.hosts = self
            .store
            .lock()
            .ok()
            .and_then(|s| s.list_hosts(workspace_id).ok())
            .unwrap_or_default();
        if self.active_tab_id().is_none() {
            self.open_local_tab(None, None);
        }
        self.ui_dirty = true;
    }

    pub fn open_host(&mut self, host_id: &str, split_vertical: Option<bool>) {
        let Some(host) = self.hosts.iter().find(|h| h.id == host_id).cloned() else {
            return;
        };
        match host.protocol {
            Protocol::Local => {
                self.open_local_tab(None, split_vertical);
            }
            Protocol::Serial => {
                let cfg = host.serial.unwrap_or_default();
                self.open_serial_tab(cfg, split_vertical);
            }
            Protocol::Ssh => {
                let icon = host.effective_icon_id().to_string();
                let resolved_proxy = self.resolve_proxy(&host.proxy);
                let cfg = SshConnectConfig {
                    host_label: host.name.clone(),
                    hostname: host.hostname.clone(),
                    port: host.port,
                    username: host.username.clone(),
                    password: None,
                    identity_file: host.identity_file.clone(),
                    key_passphrase: None,
                    proxy: resolved_proxy,
                    keepalive_secs: host.keepalive_secs,
                    cols: 100,
                    rows: 30,
                };
                self.open_ssh_pane(Some(host.id), cfg, icon, host.env_tag, split_vertical);
            }
        }
    }

    pub fn drain_runtime_messages(&mut self) -> bool {
        let mut changed = false;
        while let Ok(msg) = self.msg_rx.try_recv() {
            changed = true;
            match msg {
                RuntimeMessage::Session { pane_id, event } => match event {
                    SessionEvent::Output(bytes) => {
                        if let Some(pane) = self.panes.get_mut(&pane_id) {
                            let reply = pane.engine.advance(&bytes);
                            if !reply.is_empty()
                                && let Some(ref t) = pane.transport
                            {
                                let _ = t.write(&reply);
                            }
                            if let Some(new_title) = pane.engine.take_title()
                                && pane.host_id.is_none()
                                && !new_title.trim().is_empty()
                            {
                                pane.title = new_title;
                                self.ui_dirty = true;
                            }
                        }
                    }
                    SessionEvent::Connected => {
                        if let Some(pane) = self.panes.get_mut(&pane_id) {
                            pane.conn_state = PaneConnState::Connected;
                            pane.reconnect_backoff.reset();
                            pane.reconnect_at = None;
                            pane.last_error = None;
                            self.ui_dirty = true;
                        }
                    }
                    SessionEvent::Disconnected(err) => {
                        if let Some(pane) = self.panes.get_mut(&pane_id) {
                            pane.transport = None;
                            if pane.ssh_config.is_some() && self.settings.auto_reconnect {
                                let (attempt, delay) = pane.reconnect_backoff.next_delay();
                                pane.conn_state = PaneConnState::Reconnecting;
                                pane.reconnect_attempt = attempt;
                                pane.reconnect_at = Some(Instant::now() + delay);
                                pane.last_error = err;
                            } else {
                                pane.conn_state = PaneConnState::Disconnected;
                                pane.last_error = err;
                            }
                            self.ui_dirty = true;
                        }
                    }
                    SessionEvent::OsDetected {
                        os_id,
                        pretty_name,
                    } => {
                        if let Some(pane) = self.panes.get_mut(&pane_id) {
                            pane.icon_id = os_id.clone();
                            if let Some(ref hid) = pane.host_id {
                                if let Ok(store) = self.store.lock() {
                                    let _ = store.update_host_os(
                                        hid,
                                        &os_id,
                                        pretty_name.as_deref(),
                                    );
                                }
                                if let Some(h) = self.hosts.iter_mut().find(|h| &h.id == hid) {
                                    h.os_id = Some(os_id);
                                    h.os_pretty_name = pretty_name;
                                }
                            }
                            self.ui_dirty = true;
                        }
                    }
                },
                RuntimeMessage::SshConnected { pane_id, session } => {
                    if let Some(pane) = self.panes.get_mut(&pane_id) {
                        pane.transport = Some(session);
                        pane.conn_state = PaneConnState::Connected;
                        pane.reconnect_backoff.reset();
                        pane.reconnect_at = None;
                        pane.last_error = None;
                        self.ui_dirty = true;
                    }
                }
                RuntimeMessage::SshConnectFailed { pane_id, error } => {
                    if let Some(pane) = self.panes.get_mut(&pane_id) {
                        pane.engine
                            .advance(format!("\r\nSSH error: {error}\r\n").as_bytes());
                        let (attempt, delay) = pane.reconnect_backoff.next_delay();
                        pane.conn_state = PaneConnState::Reconnecting;
                        pane.reconnect_attempt = attempt;
                        pane.reconnect_at = Some(Instant::now() + delay);
                        pane.last_error = Some(error);
                        self.ui_dirty = true;
                    }
                }
                RuntimeMessage::HostKeyPrompt { pane_id, prompt } => {
                    if let Some(pane) = self.panes.get_mut(&pane_id) {
                        pane.pending_host_key = Some((prompt.request, prompt.responder));
                        self.ui_dirty = true;
                    }
                }
            }
        }
        changed
    }

    pub fn tick(&mut self, app: &AppWindow) {
        self.wake_pending.store(false, Ordering::Release);
        let _had_msgs = self.drain_runtime_messages();
        let now = Instant::now();
        let scale = app.window().scale_factor().max(1.0);

        // Trigger scheduled auto-reconnects and flush debounced PTY resizes (50ms).
        let mut to_reconnect: Vec<(PaneId, SshConnectConfig)> = Vec::new();
        for pane in self.panes.values_mut() {
            if pane.conn_state == PaneConnState::Reconnecting
                && let Some(due) = pane.reconnect_at
            {
                if now >= due {
                    pane.reconnect_at = None;
                    pane.conn_state = PaneConnState::Connecting;
                    if let Some(cfg) = pane.ssh_config.clone() {
                        to_reconnect.push((pane.id, cfg));
                    }
                    self.ui_dirty = true;
                } else {
                    self.ui_dirty = true;
                }
            }

            if let Some(since) = pane.resize_pending_since
                && now.duration_since(since).as_millis() >= 50
            {
                pane.resize_pending_since = None;
                let (cols, rows) = pane.engine.dimensions();
                let next = (cols as u16, rows as u16);
                if pane.last_resize_sent != Some(next)
                    && let Some(ref t) = pane.transport
                {
                    let _ = t.resize(next.0, next.1);
                    pane.last_resize_sent = Some(next);
                }
            }
        }
        for (pid, cfg) in to_reconnect {
            self.spawn_ssh_connect(pid, cfg);
        }

        // Rasterize ONLY dirty panes belonging to the active tab.
        let active_panes: Vec<(PaneId, bool)> = self
            .active_tab_id()
            .and_then(|tid| self.tabs.iter().find(|t| t.id == tid))
            .map(|tab| {
                tab.tree
                    .pane_ids()
                    .into_iter()
                    .map(|pid| (pid, pid == tab.focused_pane))
                    .collect()
            })
            .unwrap_or_default();

        if self.rasterizer.reconfigure(
            &self.settings.font_family,
            self.settings.font_size,
            self.settings.line_height,
            scale,
        ) {
            for p in self.panes.values_mut() {
                p.surface.invalidate();
                p.engine.mark_dirty();
            }
        }
        let theme = self.active_terminal_theme();
        let bg_alpha = if self.settings.bg_image_path.is_some() {
            ((1.0 - self.settings.bg_image_opacity.clamp(0.0, 0.85)) * 255.0) as u8
        } else {
            (self.settings.window_opacity.clamp(0.5, 1.0) * 255.0) as u8
        };

        let mut updated_pane_ids = Vec::new();
        for (pid, focused) in active_panes {
            if let Some(pane) = self.panes.get_mut(&pid)
                && (pane.engine.take_dirty() || pane.frame_w == 0.0)
            {
                let snap = pane.engine.snapshot(&theme);
                let active_match = if pane.find_matches.is_empty() {
                    None
                } else {
                    Some(pane.find_current.min(pane.find_matches.len() - 1))
                };
                let pix = self.rasterizer.render_into(
                    &mut pane.surface,
                    &snap,
                    &theme,
                    self.settings.cursor_style,
                    focused,
                    bg_alpha,
                    &pane.find_matches,
                    active_match,
                );
                let pw = pix.width() as f32 / scale;
                let ph = pix.height() as f32 / scale;
                pane.frame = Image::from_rgba8(pix);
                pane.frame_w = pw;
                pane.frame_h = ph;
                updated_pane_ids.push(pid);
            }
        }

        if self.ui_dirty {
            self.ui_dirty = false;
            self.sync_ui(app);
        } else if !updated_pane_ids.is_empty() {
            // Fast path: update ONLY the changed pane frame in-place without rebuilding models,
            // sidebar, tabs, or recreating FocusScope instances.
            let count = self.pane_model.row_count();
            for idx in 0..count {
                if let Some(mut item) = self.pane_model.row_data(idx) {
                    let pid = item.id as u64;
                    if updated_pane_ids.contains(&pid)
                        && let Some(p) = self.panes.get(&pid)
                    {
                        item.frame = p.frame.clone();
                        item.frame_width = p.frame_w;
                        item.frame_height = p.frame_h;
                        self.pane_model.set_row_data(idx, item);
                    }
                }
            }
        }
    }

    pub fn sync_ui(&mut self, app: &AppWindow) {
        let scale = app.window().scale_factor().max(1.0);
        let icons = app.global::<Icons>();

        // 1. Theme & Shell globals
        let theme_g = app.global::<Theme>();
        theme_g.set_dark(self.effective_is_dark());
        theme_g.set_islands(self.settings.layout_mode == LayoutMode::Islands);
        theme_g.set_window_opacity(self.settings.window_opacity);
        if let Some(ws) = self.active_workspace() {
            theme_g.set_window_tint(tint_to_int(ws.window_tint));
        }

        let shell = app.global::<Shell>();
        shell.set_tool_panels_mode(match self.settings.tool_panels {
            ToolPanelPlacement::Sidebar => 0,
            ToolPanelPlacement::Modal => 1,
        });
        if let Some(ws) = self.active_workspace() {
            shell.set_active_workspace_name(ws.name.clone().into());
            shell.set_active_workspace_color(parse_hex_color(&ws.badge_color));
        }
        let ws_items: Vec<WorkspaceItem> = self
            .workspaces
            .iter()
            .map(|w| {
                let tab_count = self.tabs.iter().filter(|t| t.workspace_id == w.id).count();
                let detail = if tab_count == 0 {
                    "No open tabs".to_string()
                } else if tab_count == 1 {
                    "1 tab".to_string()
                } else {
                    format!("{tab_count} tabs")
                };
                WorkspaceItem {
                    id: w.id.clone().into(),
                    name: w.name.clone().into(),
                    badge_color: parse_hex_color(&w.badge_color),
                    detail: detail.into(),
                    active: w.id == self.settings.active_workspace_id,
                }
            })
            .collect();
        shell.set_workspaces(ModelRc::new(VecModel::from(ws_items)));

        // 2. Tabs & Active Tab Panes/Dividers
        let active_tab_id = self.active_tab_id();
        let tab_items: Vec<TabItem> = self
            .tabs
            .iter()
            .filter(|t| t.workspace_id == self.settings.active_workspace_id)
            .map(|t| {
                let lead = self.panes.get(&t.focused_pane);
                let title = lead.map(|p| p.title.clone()).unwrap_or_else(|| "Tab".into());
                let icon = lead
                    .map(|p| icon_for_id(&icons, &p.icon_id))
                    .unwrap_or_else(|| icons.get_local_terminal());
                let connecting = lead
                    .map(|p| matches!(p.conn_state, PaneConnState::Connecting | PaneConnState::Reconnecting))
                    .unwrap_or(false);
                let disconnected = lead
                    .map(|p| p.conn_state == PaneConnState::Disconnected)
                    .unwrap_or(false);
                let attention = t
                    .tree
                    .pane_ids()
                    .iter()
                    .any(|pid| self.panes.get(pid).and_then(|p| p.pending_host_key.as_ref()).is_some());
                TabItem {
                    id: t.id as i32,
                    title: title.into(),
                    icon,
                    active: Some(t.id) == active_tab_id,
                    connecting,
                    disconnected,
                    attention,
                }
            })
            .collect();

        let ws_g = app.global::<Workspace>();
        ws_g.set_tabs(ModelRc::new(VecModel::from(tab_items)));

        if let Some(tab) = active_tab_id.and_then(|tid| self.tabs.iter().find(|t| t.id == tid)) {
            let (area_w, area_h) = self.workspace_area;
            let (rects, divs) = tab
                .tree
                .solve(area_w, area_h, scale, self.settings.layout_mode);
            let multi_pane = rects.len() > 1;
            self.last_dividers = divs.clone();

            let now = Instant::now();
            let pane_items: Vec<PaneItem> = rects
                .iter()
                .filter_map(|r| {
                    let p = self.panes.get(&r.pane_id)?;
                    let env_label = p.env_tag.label().to_string();
                    let env_tint = env_color(&p.env_tag, self.effective_is_dark());
                    let show_header = multi_pane || !env_label.is_empty();
                    let reconnecting = p.conn_state == PaneConnState::Reconnecting;
                    let reconnect_text = if reconnecting {
                        let secs = p
                            .reconnect_at
                            .map(|at| at.saturating_duration_since(now).as_secs().max(1))
                            .unwrap_or(0);
                        format!(
                            "Connection lost. Reconnecting in {} s (attempt {})",
                            secs, p.reconnect_attempt
                        )
                    } else {
                        String::new()
                    };
                    let find_count_text = if p.find_query.is_empty() {
                        String::new()
                    } else if p.find_matches.is_empty() {
                        "0 matches".to_string()
                    } else {
                        format!("{} of {}", p.find_current + 1, p.find_matches.len())
                    };
                    let (hk_active, hk_changed, hk_host, hk_type, hk_fp, hk_saved_fp, hk_saved_on) =
                        match &p.pending_host_key {
                            Some((req, _)) => (
                                true,
                                req.changed,
                                req.host_label.clone(),
                                req.key_type.clone(),
                                req.fingerprint.clone(),
                                req.saved_fingerprint.clone().unwrap_or_default(),
                                req.saved_on.clone().unwrap_or_default(),
                            ),
                            None => (
                                false,
                                false,
                                String::new(),
                                String::new(),
                                String::new(),
                                String::new(),
                                String::new(),
                            ),
                        };
                    Some(PaneItem {
                        id: p.id as i32,
                        title: p.title.clone().into(),
                        subtitle: p.subtitle.clone().into(),
                        env_label: env_label.into(),
                        env_tint,
                        x: r.x,
                        y: r.y,
                        width: r.width,
                        height: r.height,
                        focused: p.id == tab.focused_pane,
                        show_header,
                        broadcasting: false,
                        frame: p.frame.clone(),
                        frame_width: p.frame_w,
                        frame_height: p.frame_h,
                        reconnecting,
                        reconnect_text: reconnect_text.into(),
                        find_open: p.find_open,
                        find_count_text: find_count_text.into(),
                        host_key_active: hk_active,
                        host_key_changed: hk_changed,
                        host_key_host: hk_host.into(),
                        host_key_type: hk_type.into(),
                        host_key_fp: hk_fp.into(),
                        host_key_saved_fp: hk_saved_fp.into(),
                        host_key_saved_on: hk_saved_on.into(),
                    })
                })
                .collect();

            let div_items: Vec<DividerItem> = divs
                .iter()
                .map(|d| DividerItem {
                    id: d.divider_id as i32,
                    vertical: d.vertical,
                    x: d.x,
                    y: d.y,
                    span: d.span,
                })
                .collect();

            // Diff-update the persistent `pane_model` in-place so existing PaneHost/FocusScope
            // instances are preserved whenever pane count matches.
            if self.pane_model.row_count() == pane_items.len() {
                for (i, item) in pane_items.into_iter().enumerate() {
                    self.pane_model.set_row_data(i, item);
                }
            } else {
                self.pane_model.set_vec(pane_items);
            }
            ws_g.set_dividers(ModelRc::new(VecModel::from(div_items)));
            ws_g.set_can_split(tab.tree.can_split(
                tab.focused_pane,
                true,
                area_w,
                area_h,
                self.settings.layout_mode,
            ));
        } else {
            self.pane_model.set_vec(Vec::new());
            ws_g.set_dividers(ModelRc::new(VecModel::from(Vec::<DividerItem>::new())));
        }

        // 3. Flattened Sidebar rows
        self.sync_sidebar(app);
    }

    pub fn sync_sidebar(&self, app: &AppWindow) {
        let icons = app.global::<Icons>();
        let filter = self.sidebar_filter.trim().to_ascii_lowercase();
        let mut rows = Vec::new();

        rows.push(SidebarRow {
            id: "hosts".into(),
            kind: 0,
            depth: 0,
            label: "Hosts".into(),
            detail: String::new().into(),
            icon: Image::default(),
            has_icon: false,
            expandable: false,
            expanded: true,
            selected: false,
            has_switch: false,
            switch_on: false,
        });

        let mut seen_folders: Vec<Option<String>> = Vec::new();
        for h in &self.hosts {
            if !seen_folders.contains(&h.folder) {
                seen_folders.push(h.folder.clone());
            }
        }

        for folder in seen_folders {
            let matching: Vec<&Host> = self
                .hosts
                .iter()
                .filter(|h| h.folder == folder)
                .filter(|h| {
                    filter.is_empty()
                        || h.name.to_ascii_lowercase().contains(&filter)
                        || h.hostname.to_ascii_lowercase().contains(&filter)
                        || h.env_tag.label().to_ascii_lowercase().contains(&filter)
                })
                .collect();
            if matching.is_empty() {
                continue;
            }
            let depth = if let Some(ref fname) = folder {
                let fid = format!("folder:{fname}");
                let expanded = !self.collapsed_folders.contains(&fid) || !filter.is_empty();
                rows.push(SidebarRow {
                    id: fid.clone().into(),
                    kind: 1,
                    depth: 0,
                    label: fname.clone().into(),
                    detail: String::new().into(),
                    icon: Image::default(),
                    has_icon: false,
                    expandable: true,
                    expanded,
                    selected: self.selected_sidebar_id.as_deref() == Some(fid.as_str()),
                    has_switch: false,
                    switch_on: false,
                });
                if !expanded {
                    continue;
                }
                1
            } else {
                0
            };

            for h in matching {
                let rid = format!("host:{}", h.id);
                rows.push(SidebarRow {
                    id: rid.clone().into(),
                    kind: 2,
                    depth,
                    label: h.name.clone().into(),
                    detail: if h.protocol == Protocol::Ssh {
                        h.hostname.clone().into()
                    } else {
                        String::new().into()
                    },
                    icon: icon_for_id(&icons, h.effective_icon_id()),
                    has_icon: true,
                    expandable: false,
                    expanded: false,
                    selected: self.selected_sidebar_id.as_deref() == Some(rid.as_str()),
                    has_switch: false,
                    switch_on: false,
                });
            }
        }

        if self.settings.tool_panels == ToolPanelPlacement::Sidebar {
            rows.push(SidebarRow {
                id: "file-transfer".into(),
                kind: 0,
                depth: 0,
                label: "File Transfer".into(),
                detail: String::new().into(),
                icon: Image::default(),
                has_icon: false,
                expandable: false,
                expanded: true,
                selected: false,
                has_switch: false,
                switch_on: false,
            });
            rows.push(SidebarRow {
                id: "tunnels".into(),
                kind: 0,
                depth: 0,
                label: "Tunnels".into(),
                detail: String::new().into(),
                icon: Image::default(),
                has_icon: false,
                expandable: false,
                expanded: true,
                selected: false,
                has_switch: false,
                switch_on: false,
            });
            rows.push(SidebarRow {
                id: "snippets".into(),
                kind: 0,
                depth: 0,
                label: "Snippets".into(),
                detail: String::new().into(),
                icon: Image::default(),
                has_icon: false,
                expandable: false,
                expanded: true,
                selected: false,
                has_switch: false,
                switch_on: false,
            });
        }

        app.global::<SidebarState>()
            .set_rows(ModelRc::new(VecModel::from(rows)));
    }

    pub fn sync_settings_ui(&self, app: &AppWindow) {
        let s = app.global::<Settings>();
        s.set_theme_mode(match self.settings.theme_mode {
            ThemeMode::System => 0,
            ThemeMode::Light => 1,
            ThemeMode::Dark => 2,
        });
        s.set_layout_mode(match self.settings.layout_mode {
            LayoutMode::Flush => 0,
            LayoutMode::Islands => 1,
        });
        s.set_tool_panels_mode(match self.settings.tool_panels {
            ToolPanelPlacement::Sidebar => 0,
            ToolPanelPlacement::Modal => 1,
        });
        s.set_font_family(self.settings.font_family.clone().into());
        s.set_font_families(ModelRc::new(VecModel::from(vec![
            SharedString::from("Menlo"),
            SharedString::from("SF Mono"),
            SharedString::from("JetBrains Mono"),
            SharedString::from("Cascadia Mono"),
            SharedString::from("Fira Code"),
            SharedString::from("Consolas"),
        ])));
        s.set_font_size(i32::from(self.settings.font_size));
        s.set_line_height(self.settings.line_height);
        s.set_cursor_style(match self.settings.cursor_style {
            CursorStyle::Block => 0,
            CursorStyle::Bar => 1,
            CursorStyle::Underline => 2,
        });
        s.set_cursor_blink(self.settings.cursor_blink);
        s.set_window_opacity_pct((self.settings.window_opacity * 100.0).round() as i32);
        s.set_window_blur(self.settings.window_blur);
        s.set_bg_image_opacity_pct((self.settings.bg_image_opacity * 100.0).round() as i32);
        s.set_bg_image_fit(match self.settings.bg_image_fit {
            BackgroundFit::Cover => 0,
            BackgroundFit::Contain => 1,
            BackgroundFit::Center => 2,
        });
        s.set_restore_tabs(self.settings.restore_tabs);
        s.set_confirm_close(self.settings.confirm_close);
        s.set_default_shell(self.settings.default_shell.clone().into());
        s.set_scrollback_lines(self.settings.scrollback_lines as i32);
        s.set_copy_on_select(self.settings.copy_on_select);
        s.set_keepalive_seconds(i32::from(self.settings.default_keepalive_secs));
        s.set_auto_reconnect(self.settings.auto_reconnect);
        self.apply_bg_image_to_ui(app);

        let is_dark = self.effective_is_dark();
        let active_id = if is_dark {
            &self.settings.dark_theme_id
        } else {
            &self.settings.light_theme_id
        };
        let swatches: Vec<ThemeSwatch> = builtin_themes()
            .into_iter()
            .filter(|t| t.is_dark == is_dark)
            .map(|t| ThemeSwatch {
                id: t.id.into(),
                name: t.name.into(),
                bg: rgb_to_color(t.bg),
                fg: rgb_to_color(t.fg),
                c1: rgb_to_color(t.ansi[1]),
                c2: rgb_to_color(t.ansi[2]),
                c3: rgb_to_color(t.ansi[3]),
                c4: rgb_to_color(t.ansi[4]),
                c5: rgb_to_color(t.ansi[5]),
                c6: rgb_to_color(t.ansi[6]),
                c7: rgb_to_color(t.ansi[7]),
                active: t.id == active_id,
            })
            .collect();
        s.set_theme_swatches(ModelRc::new(VecModel::from(swatches)));
    }

    pub fn update_palette(&self, app: &AppWindow, query: &str) {
        let icons = app.global::<Icons>();
        let q = query.trim().to_ascii_lowercase();
        let mut items = Vec::new();

        for h in &self.hosts {
            if q.is_empty()
                || h.name.to_ascii_lowercase().contains(&q)
                || h.hostname.to_ascii_lowercase().contains(&q)
            {
                items.push(PaletteItem {
                    id: format!("host:{}", h.id).into(),
                    title: h.name.clone().into(),
                    detail: if h.protocol == Protocol::Ssh {
                        format!("{}@{}", h.username, h.hostname).into()
                    } else {
                        String::new().into()
                    },
                    kind_label: "Host".into(),
                    shortcut: String::new().into(),
                    icon: icon_for_id(&icons, h.effective_icon_id()),
                });
            }
        }

        let actions = [
            ("act:new-local", "New local terminal", "Open local shell tab", "Action", "⌘T", icons.get_local_terminal()),
            ("act:quick-connect", "New connection", "Connect via SSH, Serial, or Local", "Action", "", icons.get_plus()),
            ("act:split-right", "Split right", "Split active pane vertically", "Action", "⌘D", icons.get_split_right()),
            ("act:split-down", "Split down", "Split active pane horizontally", "Action", "⇧⌘D", icons.get_split_down()),
            ("act:toggle-layout", "Toggle Flush / Islands layout", "Switch workspace layout style", "Action", "", icons.get_layout_mode()),
            ("act:export-ssh", "Export hosts to OpenSSH config", "Save active workspace SSH hosts", "Action", "", icons.get_external_link()),
            ("act:settings", "Open Settings", "Appearance, Terminal, Hosts", "Settings", "⌘,", icons.get_settings()),
        ];

        for (id, title, detail, kind, shortcut, icon) in actions {
            if q.is_empty()
                || title.to_ascii_lowercase().contains(&q)
                || detail.to_ascii_lowercase().contains(&q)
            {
                items.push(PaletteItem {
                    id: id.into(),
                    title: title.into(),
                    detail: detail.into(),
                    kind_label: kind.into(),
                    shortcut: shortcut.into(),
                    icon,
                });
            }
        }

        if let Some(target) = q.strip_prefix("ssh ")
            && !target.trim().is_empty()
        {
            items.insert(
                0,
                PaletteItem {
                    id: format!("quick-ssh:{}", target.trim()).into(),
                    title: format!("Connect to {}", target.trim()).into(),
                    detail: "SSH".into(),
                    kind_label: "Connect".into(),
                    shortcut: "↵".into(),
                    icon: icons.get_ssh_host(),
                },
            );
        }

        app.global::<Overlays>()
            .set_palette_items(ModelRc::new(VecModel::from(items)));
    }

    pub fn handle_term_key(
        &mut self,
        pane_id: PaneId,
        text: &str,
        ctrl: bool,
        alt: bool,
        shift: bool,
        meta: bool,
    ) -> bool {
        let Some(pane) = self.panes.get(&pane_id) else {
            return false;
        };
        // Safety rule: drop keystrokes while offline/reconnecting or awaiting host-key approval.
        if pane.conn_state != PaneConnState::Connected || pane.pending_host_key.is_some() {
            return true;
        }
        // On macOS, Slint reports physical Ctrl as `meta` and Cmd as `control`.
        #[cfg(target_os = "macos")]
        let (pty_ctrl, pty_meta) = (meta, ctrl);
        #[cfg(not(target_os = "macos"))]
        let (pty_ctrl, pty_meta) = (ctrl, meta);

        let app_cursor = pane.engine.app_cursor_mode();
        if let Some(bytes) = encode_terminal_key(text, pty_ctrl, alt, shift, pty_meta, app_cursor) {
            if let Some(ref transport) = pane.transport {
                let _ = transport.write(&bytes);
            }
            return true;
        }
        false
    }

    pub fn handle_pane_resized(&mut self, pane_id: PaneId, grid_w: f32, grid_h: f32, scale: f32) {
        let (cols, rows) = self.rasterizer.grid_size_for(grid_w, grid_h, scale);
        if let Some(pane) = self.panes.get_mut(&pane_id) {
            pane.grid_w = grid_w;
            pane.grid_h = grid_h;
            let (cur_c, cur_r) = pane.engine.dimensions();
            if cur_c != cols || cur_r != rows {
                pane.engine.resize(cols, rows);
                pane.resize_pending_since = Some(Instant::now());
            }
        }
    }

    pub fn handle_divider_drag(&mut self, divider_id: DividerId, pos: f32) {
        let Some(div) = self
            .last_dividers
            .iter()
            .find(|d| d.divider_id == divider_id)
            .copied()
        else {
            return;
        };
        if div.axis_extent <= 1.0 {
            return;
        }
        let ratio = (pos - div.axis_origin) / div.axis_extent;
        if let Some(tid) = self.active_tab_id()
            && let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tid)
        {
            tab.tree.set_divider_ratio(divider_id, ratio);
            self.ui_dirty = true;
        }
    }

    pub fn import_default_ssh_config(&mut self, app: &AppWindow) {
        let Some(home) = dirs::home_dir() else {
            app.global::<Settings>()
                .set_import_status("Could not locate home directory".into());
            return;
        };
        let path = home.join(".ssh").join("config");
        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) => {
                app.global::<Settings>()
                    .set_import_status(format!("Read error: {e}").into());
                return;
            }
        };
        let imported = import_ssh_config(&content, &self.settings.active_workspace_id);
        let mut added = 0usize;
        if let Ok(store) = self.store.lock() {
            for host in imported {
                if !self.hosts.iter().any(|h| h.name == host.name) {
                    if store.upsert_host(&host).is_ok() {
                        self.hosts.push(host);
                        added += 1;
                    }
                }
            }
        }
        app.global::<Settings>()
            .set_import_status(format!("Imported {added} hosts from ~/.ssh/config").into());
        self.ui_dirty = true;
    }

    pub fn resolve_proxy(&self, proxy: &ProxyConfig) -> ProxyConfig {
        match proxy {
            ProxyConfig::JumpHost { target } => {
                if let Some(jump) = self
                    .hosts
                    .iter()
                    .find(|h| h.protocol == Protocol::Ssh && h.name == *target)
                {
                    ProxyConfig::JumpHost {
                        target: format!("{}@{}:{}", jump.username, jump.hostname, jump.port),
                    }
                } else {
                    proxy.clone()
                }
            }
            _ => proxy.clone(),
        }
    }

    pub fn apply_bg_image_to_ui(&self, app: &AppWindow) {
        let ws = app.global::<Workspace>();
        let s = app.global::<Settings>();
        ws.set_bg_image_opacity(self.settings.bg_image_opacity);
        ws.set_bg_image_fit(match self.settings.bg_image_fit {
            BackgroundFit::Cover => 0,
            BackgroundFit::Contain => 1,
            BackgroundFit::Center => 2,
        });
        if let Some(ref p) = self.settings.bg_image_path {
            let path = PathBuf::from(p);
            if let Ok(img) = Image::load_from_path(&path) {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| p.clone());
                ws.set_bg_image(img);
                ws.set_has_bg_image(true);
                s.set_bg_image_name(name.into());
                return;
            }
        }
        ws.set_bg_image(Image::default());
        ws.set_has_bg_image(false);
        s.set_bg_image_name(String::new().into());
    }

    pub fn choose_bg_image(&mut self, app: &AppWindow) {
        let picked = rfd::FileDialog::new()
            .add_filter("Images", &["png", "jpg", "jpeg", "webp"])
            .pick_file();
        if let Some(path) = picked {
            self.settings.bg_image_path = Some(path.to_string_lossy().into_owned());
            self.save_settings();
            self.apply_bg_image_to_ui(app);
            for p in self.panes.values_mut() {
                p.surface.invalidate();
                p.engine.mark_dirty();
            }
            self.ui_dirty = true;
        }
    }

    pub fn remove_bg_image(&mut self, app: &AppWindow) {
        self.settings.bg_image_path = None;
        self.save_settings();
        self.apply_bg_image_to_ui(app);
        for p in self.panes.values_mut() {
            p.surface.invalidate();
            p.engine.mark_dirty();
        }
        self.ui_dirty = true;
    }

    pub fn choose_identity_file(&self, app: &AppWindow) {
        let mut dialog = rfd::FileDialog::new();
        if let Some(home) = dirs::home_dir() {
            let ssh_dir = home.join(".ssh");
            if ssh_dir.exists() {
                dialog = dialog.set_directory(ssh_dir);
            }
        }
        if let Some(path) = dialog.pick_file() {
            app.global::<Overlays>()
                .set_qc_identity(path.to_string_lossy().into_owned().into());
        }
    }

    pub fn export_hosts_ssh_config(&self) {
        let content = export_ssh_config(&self.hosts);
        let mut dialog = rfd::FileDialog::new().set_file_name("ssh_config");
        if let Some(home) = dirs::home_dir() {
            dialog = dialog.set_directory(home);
        }
        if let Some(path) = dialog.save_file() {
            let _ = std::fs::write(path, content);
        }
    }

    fn build_host_from_modal(&self, app: &AppWindow) -> Result<(Host, Option<String>), String> {
        let ov = app.global::<Overlays>();
        let proto_i = ov.get_qc_protocol();
        let editing_id = ov.get_qc_editing_host_id().to_string();
        let existing = if !editing_id.is_empty() {
            self.hosts.iter().find(|h| h.id == editing_id)
        } else {
            None
        };

        let now = chrono::Utc::now().timestamp();
        let id = if !editing_id.is_empty() {
            editing_id
        } else {
            uuid::Uuid::new_v4().to_string()
        };
        let raw_name = ov.get_qc_name().trim().to_string();
        let raw_folder = ov.get_qc_folder().trim().to_string();
        let folder = (!raw_folder.is_empty()).then_some(raw_folder);
        let env_tag = match ov.get_qc_env_tag() {
            1 => EnvTag::Prod,
            2 => EnvTag::Staging,
            3 => EnvTag::Dev,
            _ => EnvTag::None,
        };

        match proto_i {
            1 => {
                let port_name = ov.get_qc_serial_port().trim().to_string();
                if port_name.is_empty() {
                    return Err("Enter a serial port device path".to_string());
                }
                let data_bits = ov.get_qc_serial_data_bits().clamp(5, 8) as u8;
                let stop_bits = if ov.get_qc_serial_stop_bits() == 2 { 2 } else { 1 };
                let parity = match ov.get_qc_serial_parity() {
                    1 => SerialParity::Odd,
                    2 => SerialParity::Even,
                    _ => SerialParity::None,
                };
                let flow_control = match ov.get_qc_serial_flow() {
                    1 => SerialFlowControl::Software,
                    2 => SerialFlowControl::Hardware,
                    _ => SerialFlowControl::None,
                };
                let serial = SerialConfig {
                    port_name: port_name.clone(),
                    baud_rate: ov.get_qc_baud().max(300) as u32,
                    data_bits,
                    stop_bits,
                    parity,
                    flow_control,
                };
                let name = if raw_name.is_empty() {
                    port_name
                } else {
                    raw_name
                };
                Ok((
                    Host {
                        id,
                        workspace_id: self.settings.active_workspace_id.clone(),
                        folder,
                        name,
                        protocol: Protocol::Serial,
                        hostname: String::new(),
                        port: 0,
                        username: String::new(),
                        identity_file: None,
                        proxy: ProxyConfig::None,
                        keepalive_secs: 0,
                        serial: Some(serial),
                        env_tag,
                        os_id: None,
                        os_pretty_name: None,
                        icon_override: existing.and_then(|h| h.icon_override.clone()),
                        last_remote_dir: None,
                        last_local_dir: None,
                        created_at: existing.map(|h| h.created_at).unwrap_or(now),
                        updated_at: now,
                    },
                    None,
                ))
            }
            _ => {
                let hostname = ov.get_qc_host().trim().to_string();
                if hostname.is_empty() {
                    return Err("Host is required".to_string());
                }
                let port_s = ov.get_qc_port().trim().to_string();
                let port = if port_s.is_empty() {
                    22
                } else {
                    port_s
                        .parse::<u16>()
                        .map_err(|_| "Port must be a number between 1 and 65535".to_string())?
                };
                if port == 0 {
                    return Err("Port must be between 1 and 65535".to_string());
                }
                let raw_user = ov.get_qc_user().trim().to_string();
                let username = if raw_user.is_empty() {
                    std::env::var("USER").unwrap_or_else(|_| "root".to_string())
                } else {
                    raw_user
                };
                let ka_s = ov.get_qc_keepalive().trim().to_string();
                let keepalive_secs = if ka_s.is_empty() {
                    self.settings.default_keepalive_secs
                } else {
                    ka_s.parse::<u16>()
                        .map_err(|_| "Keep-alive must be a whole number of seconds".to_string())?
                };
                let ident_s = ov.get_qc_identity().trim().to_string();
                let identity_file = (!ident_s.is_empty()).then_some(ident_s);
                let pw_s = ov.get_qc_password().to_string();
                let password = (!pw_s.is_empty()).then_some(pw_s);

                let proxy = match ov.get_qc_proxy_mode() {
                    1 => {
                        let target = ov.get_qc_jump_host().trim().to_string();
                        if target.is_empty() {
                            return Err("Jump host is required when Jump Host is selected".into());
                        }
                        ProxyConfig::JumpHost { target }
                    }
                    2 | 3 => {
                        let phost = ov.get_qc_proxy_host().trim().to_string();
                        if phost.is_empty() {
                            return Err("Proxy host is required".into());
                        }
                        let pport_s = ov.get_qc_proxy_port().trim().to_string();
                        let default_pport = if ov.get_qc_proxy_mode() == 2 { 8080 } else { 1080 };
                        let pport = if pport_s.is_empty() {
                            default_pport
                        } else {
                            pport_s
                                .parse::<u16>()
                                .map_err(|_| "Proxy port must be a valid port number".to_string())?
                        };
                        let puser = {
                            let s = ov.get_qc_proxy_user().trim().to_string();
                            (!s.is_empty()).then_some(s)
                        };
                        let ppass = {
                            let s = ov.get_qc_proxy_pass().to_string();
                            (!s.is_empty()).then_some(s)
                        };
                        if ov.get_qc_proxy_mode() == 2 {
                            ProxyConfig::Http {
                                host: phost,
                                port: pport,
                                username: puser,
                                password: ppass,
                            }
                        } else {
                            ProxyConfig::Socks5 {
                                host: phost,
                                port: pport,
                                username: puser,
                                password: ppass,
                            }
                        }
                    }
                    _ => ProxyConfig::None,
                };

                let name = if raw_name.is_empty() {
                    hostname.clone()
                } else {
                    raw_name
                };

                Ok((
                    Host {
                        id,
                        workspace_id: self.settings.active_workspace_id.clone(),
                        folder,
                        name,
                        protocol: Protocol::Ssh,
                        hostname,
                        port,
                        username,
                        identity_file,
                        proxy,
                        keepalive_secs,
                        serial: None,
                        env_tag,
                        os_id: existing.and_then(|h| h.os_id.clone()),
                        os_pretty_name: existing.and_then(|h| h.os_pretty_name.clone()),
                        icon_override: existing.and_then(|h| h.icon_override.clone()),
                        last_remote_dir: existing.and_then(|h| h.last_remote_dir.clone()),
                        last_local_dir: existing.and_then(|h| h.last_local_dir.clone()),
                        created_at: existing.map(|h| h.created_at).unwrap_or(now),
                        updated_at: now,
                    },
                    password,
                ))
            }
        }
    }

    fn persist_host(&mut self, host: Host) {
        if let Ok(store) = self.store.lock() {
            let _ = store.upsert_host(&host);
        }
        if let Some(existing) = self.hosts.iter_mut().find(|h| h.id == host.id) {
            *existing = host;
        } else {
            self.hosts.push(host);
        }
    }

    pub fn save_host_from_modal(&mut self, app: &AppWindow) {
        let ov = app.global::<Overlays>();
        if ov.get_qc_protocol() == 2 {
            app.global::<Shell>().set_overlay(0);
            return;
        }
        match self.build_host_from_modal(app) {
            Ok((host, _)) => {
                self.persist_host(host);
                ov.set_qc_error(String::new().into());
                ov.set_qc_password(String::new().into());
                app.global::<Shell>().set_overlay(0);
                self.ui_dirty = true;
            }
            Err(err) => ov.set_qc_error(err.into()),
        }
    }

    pub fn delete_host_from_modal(&mut self, app: &AppWindow, host_id: &str) {
        if let Ok(store) = self.store.lock() {
            let _ = store.delete_host(host_id);
        }
        self.hosts.retain(|h| h.id != host_id);
        app.global::<Shell>().set_overlay(0);
        self.ui_dirty = true;
    }

    pub fn submit_quick_connect(&mut self, app: &AppWindow) {
        let ov = app.global::<Overlays>();
        if ov.get_qc_protocol() == 2 {
            let shell_str = ov.get_qc_shell().to_string();
            let shell_opt = (!shell_str.trim().is_empty()).then_some(shell_str.as_str());
            self.open_local_tab(shell_opt, None);
            app.global::<Shell>().set_overlay(0);
            self.ui_dirty = true;
            return;
        }

        let (host, password) = match self.build_host_from_modal(app) {
            Ok(pair) => pair,
            Err(err) => {
                ov.set_qc_error(err.into());
                return;
            }
        };

        let is_editing = !ov.get_qc_editing_host_id().is_empty();
        let should_save = ov.get_qc_save() || is_editing;
        let saved_id = if should_save {
            let id = host.id.clone();
            self.persist_host(host.clone());
            Some(id)
        } else {
            None
        };

        match host.protocol {
            Protocol::Serial => {
                self.open_serial_tab(host.serial.unwrap_or_default(), None);
            }
            Protocol::Ssh => {
                let icon = host.effective_icon_id().to_string();
                let resolved_proxy = self.resolve_proxy(&host.proxy);
                let cfg = SshConnectConfig {
                    host_label: host.name.clone(),
                    hostname: host.hostname.clone(),
                    port: host.port,
                    username: host.username.clone(),
                    password,
                    identity_file: host.identity_file.clone(),
                    key_passphrase: None,
                    proxy: resolved_proxy,
                    keepalive_secs: host.keepalive_secs,
                    cols: 100,
                    rows: 30,
                };
                self.open_ssh_pane(saved_id, cfg, icon, host.env_tag, None);
            }
            Protocol::Local => {
                self.open_local_tab(None, None);
            }
        }

        ov.set_qc_error(String::new().into());
        ov.set_qc_password(String::new().into());
        app.global::<Shell>().set_overlay(0);
        self.ui_dirty = true;
    }

    pub fn prepare_quick_connect(&self, app: &AppWindow) {
        let ov = app.global::<Overlays>();
        let ports: Vec<SharedString> = list_serial_ports().into_iter().map(Into::into).collect();
        ov.set_qc_serial_ports(ModelRc::new(VecModel::from(ports)));
        ov.set_qc_editing_host_id(String::new().into());
        ov.set_qc_protocol(0);
        ov.set_qc_name(String::new().into());
        ov.set_qc_folder(String::new().into());
        ov.set_qc_env_tag(0);
        ov.set_qc_host(String::new().into());
        ov.set_qc_port("22".into());
        ov.set_qc_user(std::env::var("USER").unwrap_or_default().into());
        ov.set_qc_keepalive(self.settings.default_keepalive_secs.to_string().into());
        ov.set_qc_password(String::new().into());
        ov.set_qc_identity(String::new().into());
        ov.set_qc_proxy_mode(0);
        ov.set_qc_jump_host(String::new().into());
        ov.set_qc_proxy_host(String::new().into());
        ov.set_qc_proxy_port("1080".into());
        ov.set_qc_proxy_user(String::new().into());
        ov.set_qc_proxy_pass(String::new().into());
        ov.set_qc_serial_port(String::new().into());
        ov.set_qc_baud(115200);
        ov.set_qc_serial_data_bits(8);
        ov.set_qc_serial_stop_bits(1);
        ov.set_qc_serial_parity(0);
        ov.set_qc_serial_flow(0);
        ov.set_qc_save(true);
        ov.set_qc_error(String::new().into());
    }

    pub fn prepare_edit_host(&self, app: &AppWindow, host_id: &str) -> bool {
        let Some(host) = self.hosts.iter().find(|h| h.id == host_id) else {
            return false;
        };
        let ov = app.global::<Overlays>();
        let ports: Vec<SharedString> = list_serial_ports().into_iter().map(Into::into).collect();
        ov.set_qc_serial_ports(ModelRc::new(VecModel::from(ports)));
        ov.set_qc_editing_host_id(host.id.clone().into());
        ov.set_qc_protocol(match host.protocol {
            Protocol::Ssh => 0,
            Protocol::Serial => 1,
            Protocol::Local => 2,
        });
        ov.set_qc_name(host.name.clone().into());
        ov.set_qc_folder(host.folder.clone().unwrap_or_default().into());
        ov.set_qc_env_tag(match host.env_tag {
            EnvTag::Prod => 1,
            EnvTag::Staging => 2,
            EnvTag::Dev => 3,
            _ => 0,
        });
        ov.set_qc_host(host.hostname.clone().into());
        ov.set_qc_port(if host.port == 0 {
            "22".into()
        } else {
            host.port.to_string().into()
        });
        ov.set_qc_user(host.username.clone().into());
        ov.set_qc_keepalive(host.keepalive_secs.to_string().into());
        ov.set_qc_password(String::new().into());
        ov.set_qc_identity(host.identity_file.clone().unwrap_or_default().into());

        match &host.proxy {
            ProxyConfig::None => {
                ov.set_qc_proxy_mode(0);
                ov.set_qc_jump_host(String::new().into());
                ov.set_qc_proxy_host(String::new().into());
                ov.set_qc_proxy_port("1080".into());
                ov.set_qc_proxy_user(String::new().into());
                ov.set_qc_proxy_pass(String::new().into());
            }
            ProxyConfig::JumpHost { target } => {
                ov.set_qc_proxy_mode(1);
                ov.set_qc_jump_host(target.clone().into());
                ov.set_qc_proxy_host(String::new().into());
                ov.set_qc_proxy_port("1080".into());
                ov.set_qc_proxy_user(String::new().into());
                ov.set_qc_proxy_pass(String::new().into());
            }
            ProxyConfig::Http {
                host: ph,
                port: pp,
                username: pu,
                password: pw,
            } => {
                ov.set_qc_proxy_mode(2);
                ov.set_qc_jump_host(String::new().into());
                ov.set_qc_proxy_host(ph.clone().into());
                ov.set_qc_proxy_port(pp.to_string().into());
                ov.set_qc_proxy_user(pu.clone().unwrap_or_default().into());
                ov.set_qc_proxy_pass(pw.clone().unwrap_or_default().into());
            }
            ProxyConfig::Socks5 {
                host: ph,
                port: pp,
                username: pu,
                password: pw,
            } => {
                ov.set_qc_proxy_mode(3);
                ov.set_qc_jump_host(String::new().into());
                ov.set_qc_proxy_host(ph.clone().into());
                ov.set_qc_proxy_port(pp.to_string().into());
                ov.set_qc_proxy_user(pu.clone().unwrap_or_default().into());
                ov.set_qc_proxy_pass(pw.clone().unwrap_or_default().into());
            }
        }

        if let Some(ref sc) = host.serial {
            ov.set_qc_serial_port(sc.port_name.clone().into());
            ov.set_qc_baud(sc.baud_rate as i32);
            ov.set_qc_serial_data_bits(i32::from(sc.data_bits));
            ov.set_qc_serial_stop_bits(i32::from(sc.stop_bits));
            ov.set_qc_serial_parity(match sc.parity {
                SerialParity::None => 0,
                SerialParity::Odd => 1,
                SerialParity::Even => 2,
            });
            ov.set_qc_serial_flow(match sc.flow_control {
                SerialFlowControl::None => 0,
                SerialFlowControl::Software => 1,
                SerialFlowControl::Hardware => 2,
            });
        }
        ov.set_qc_save(true);
        ov.set_qc_error(String::new().into());
        true
    }
}

pub fn icon_for_id(icons: &Icons<'_>, id: &str) -> Image {
    match id {
        "ubuntu" => icons.get_os_ubuntu(),
        "debian" => icons.get_os_debian(),
        "fedora" => icons.get_os_fedora(),
        "arch" => icons.get_os_arch(),
        "centos" => icons.get_os_centos(),
        "rhel" => icons.get_os_rhel(),
        "rocky" => icons.get_os_rocky(),
        "almalinux" => icons.get_os_almalinux(),
        "opensuse" => icons.get_os_opensuse(),
        "alpine" => icons.get_os_alpine(),
        "mint" => icons.get_os_mint(),
        "manjaro" => icons.get_os_manjaro(),
        "gentoo" => icons.get_os_gentoo(),
        "nixos" => icons.get_os_nixos(),
        "raspbian" => icons.get_os_raspbian(),
        "proxmox" => icons.get_os_proxmox(),
        "freebsd" => icons.get_os_freebsd(),
        "linux" => icons.get_os_linux(),
        "macos" => icons.get_os_macos(),
        "windows" => icons.get_os_windows(),
        "laptop" => icons.get_device_laptop(),
        "terminal" => icons.get_local_terminal(),
        "serial" => icons.get_serial_port(),
        "folder" | "file-transfer" => icons.get_file_transfer(),
        _ => icons.get_ssh_host(),
    }
}

fn rgb_to_color(rgb: termledge_core::theme::Rgb) -> Color {
    Color::from_rgb_u8(rgb.0, rgb.1, rgb.2)
}

fn env_color(tag: &EnvTag, dark: bool) -> Color {
    match tag {
        EnvTag::Prod => {
            if dark {
                Color::from_rgb_u8(0xE5, 0x48, 0x4D)
            } else {
                Color::from_rgb_u8(0xCD, 0x2B, 0x31)
            }
        }
        EnvTag::Staging => {
            if dark {
                Color::from_rgb_u8(0xE2, 0xB9, 0x3B)
            } else {
                Color::from_rgb_u8(0x9A, 0x6B, 0x00)
            }
        }
        EnvTag::Dev => {
            if dark {
                Color::from_rgb_u8(0x46, 0xA7, 0x58)
            } else {
                Color::from_rgb_u8(0x2F, 0x7D, 0x32)
            }
        }
        EnvTag::Custom { .. } => Color::from_rgb_u8(0x5E, 0x9E, 0xFF),
        EnvTag::None => Color::from_argb_u8(0, 0, 0, 0),
    }
}

pub fn tint_to_int(t: WindowTint) -> i32 {
    match t {
        WindowTint::Slate => 0,
        WindowTint::Midnight => 1,
        WindowTint::Forest => 2,
        WindowTint::Charcoal => 3,
        WindowTint::Espresso => 4,
        WindowTint::Plum => 5,
    }
}

pub fn int_to_tint(v: i32) -> WindowTint {
    match v {
        1 => WindowTint::Midnight,
        2 => WindowTint::Forest,
        3 => WindowTint::Charcoal,
        4 => WindowTint::Espresso,
        5 => WindowTint::Plum,
        _ => WindowTint::Slate,
    }
}

pub fn parse_hex_color(hex: &str) -> Color {
    let clean = hex.trim().trim_start_matches('#');
    if clean.len() == 6
        && let Ok(v) = u32::from_str_radix(clean, 16)
    {
        return Color::from_rgb_u8(((v >> 16) & 0xFF) as u8, ((v >> 8) & 0xFF) as u8, (v & 0xFF) as u8);
    }
    Color::from_rgb_u8(0xD4, 0x84, 0x5A)
}

pub fn color_to_hex(c: Color) -> String {
    format!("#{:02X}{:02X}{:02X}", c.red(), c.green(), c.blue())
}

fn trigger_wake(
    wake_cb: &Arc<Mutex<Option<Box<dyn Fn() + Send + Sync>>>>,
    wake_pending: &Arc<AtomicBool>,
) {
    if !wake_pending.swap(true, Ordering::AcqRel)
        && let Ok(guard) = wake_cb.lock()
        && let Some(ref f) = *guard
    {
        f();
    }
}
