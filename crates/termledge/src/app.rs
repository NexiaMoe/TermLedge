mod desktop;
mod host_tools;
mod image_paste;
mod inventory;
pub use host_tools::ForwardAction;

use crate::keymap::encode_terminal_key;
use crate::renderer::{PaneSurface, TerminalRasterizer};
use crate::update::{CURRENT_VERSION, GITHUB_RELEASES_URL, UpdateInfo, check_github_release};
use slint::winit_030::WinitWindowAccessor;
use slint::{Color, ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use termledge_core::model::{
    AppSettings, BackgroundFit, CursorStyle, EnvTag, Host, LayoutMode, Protocol, ProxyConfig,
    SerialConfig, SerialFlowControl, SerialParity, Snippet, ThemeMode, ToolPanelPlacement,
    TunnelConfig, TunnelKind, WindowTint, WorkspaceProfile,
};
use termledge_core::snippets::{extract_variables, render_snippet, snippet_preview};
use termledge_core::ssh_config::import_ssh_config;
use termledge_core::store::{Store, SyncDeletions};
use termledge_core::terminal::{
    CellPoint, ProgressKind, SmartCdTarget, TerminalAttention, TerminalEngine, TextSelection,
    extract_command_from_prompt_line, is_idle_shell_prompt, parse_smart_cd_command,
    resolve_smart_cd_path, summarize_running_command,
};
use termledge_core::theme::{TerminalTheme, builtin_themes, theme_by_id};
use termledge_core::transport::{
    LocalPtySession, SerialSession, SessionEvent, SessionTransport, default_shell,
    list_serial_ports,
};
use termledge_core::workspace::{DividerId, DividerRect, PaneId, SplitTree};
use termledge_sftp::{
    Destination, FileEntryInfo, RemoteEditEvent, RemoteEditManager, SftpClient, TransferDirection,
    TransferQueue, TransferRequest, TransferStatus, clean_local_path, format_size, format_speed,
    format_timestamp, join_remote_path, list_local_dir, local_delete, local_duplicate, local_mkdir,
    local_rename, normalize_local_path, normalize_remote_path, parent_remote_path, shell_quote_single,
};
use termledge_ssh::client::{SshConnectConfig, SshSession, open_sftp_stream};
use termledge_ssh::known_hosts::{HostKeyVerificationRequest, PendingHostKeyPrompt};
use termledge_ssh::reconnect::ReconnectBackoff;
use termledge_ssh::tunnels::TunnelManager;
use termledge_sync::{
    OAuthTokens, SYNC_BUNDLE_VERSION, SyncBundle, SyncKeyMaterial, SyncOutcome, SyncTargetConfig,
    merge_bundles, providers::run_loopback_pkce_flow, sync_workspace,
};
use termledge_ui::{
    AppWindow, DividerItem, ExplorerEntry, FileEntry, FileExplorer, FileTransfer, HostCardItem,
    HostGroupItem, HostOption, HostsHome, Icons, Overlays, PaletteItem, PaneItem, Settings, Shell,
    SnippetItem, SnippetVarItem, Snippets, SyncState, TabItem, Theme, ThemeSwatch, TransferItem,
    TunnelItem, Tunnels, Vault as VaultUi, VaultSecretItem, Workspace, WorkspaceItem,
};
use termledge_vault::{KeypairAlgo, Vault, VaultSecretKind, keychain, keygen};
use tokio::sync::{mpsc, oneshot};

pub type TabId = u64;
pub type WakeCallback = Arc<Mutex<Option<Box<dyn Fn() + Send + Sync>>>>;

pub enum RuntimeMessage {
    Session {
        pane_id: PaneId,
        event: SessionEvent,
    },
    SshConnected {
        pane_id: PaneId,
        session: Arc<SshSession>,
    },
    SshConnectFailed {
        pane_id: PaneId,
        error: String,
    },
    HostKeyPrompt {
        pane_id: PaneId,
        prompt: PendingHostKeyPrompt,
    },
    SftpReady {
        pane_id: PaneId,
        request: uuid::Uuid,
        home: String,
        client: SftpClient,
        path: String,
        entries: Vec<FileEntryInfo>,
    },
    SftpListed {
        pane_id: PaneId,
        request: uuid::Uuid,
        result: Result<(String, Vec<FileEntryInfo>), String>,
        silent: bool,
    },
    SftpError {
        pane_id: PaneId,
        error: String,
    },
    SftpOpDone {
        pane_id: PaneId,
        refresh_remote: bool,
        error: Option<String>,
    },
    RemoteEdit {
        event: RemoteEditEvent,
    },
    TunnelStateChanged {
        tunnel_id: Option<String>,
        error: Option<String>,
    },
    FtDestinationChecked {
        id: uuid::Uuid,
        request: TransferRequest,
        result: Result<Destination, String>,
    },
    TransferQueueUpdated,
    SyncCompleted {
        workspace_id: String,
        outcome: Box<SyncOutcome>,
    },
    SyncFailed {
        workspace_id: String,
        error: String,
    },
    GoogleOAuthCompleted {
        workspace_id: String,
        tokens: OAuthTokens,
    },
    GoogleOAuthFailed {
        workspace_id: String,
        error: String,
    },
    UpdateCheckFinished {
        manual: bool,
        result: Result<UpdateInfo, String>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PaneConnState {
    Connecting,
    Connected,
    Reconnecting,
    Disconnected,
}

// The shell may change the visible title at any time via OSC.
enum PathShell {
    Posix,
    PowerShell,
    Cmd,
}

impl PathShell {
    fn local(shell: &str) -> Self {
        match shell.to_ascii_lowercase().as_str() {
            "cmd" => Self::Cmd,
            "powershell" | "pwsh" => Self::PowerShell,
            _ => Self::Posix,
        }
    }

    fn quote(&self, path: &str) -> Option<String> {
        if path.is_empty() || path.chars().any(char::is_control) {
            return None;
        }
        match self {
            // Escape backslashes outside quotes so a trailing backslash cannot
            // consume the closing quote in fish, even on a remote shell.
            Self::Posix => Some(
                path.split('\\')
                    .map(shell_quote_single)
                    .collect::<Vec<_>>()
                    .join("\\\\"),
            ),
            Self::PowerShell => {
                let mut quoted = String::from("'");
                for ch in path.chars() {
                    // PowerShell also treats smart single quotes as delimiters.
                    if matches!(ch, '\'' | '‘' | '’' | '‚' | '‛') {
                        quoted.push(ch);
                    }
                    quoted.push(ch);
                }
                quoted.push('\'');
                Some(quoted)
            }
            Self::Cmd if path.contains(['"', '%', '!']) => None,
            // Keep the directory separator away from the closing quote for
            // Windows argument parsers. C:\. and C:\ denote the same directory.
            Self::Cmd if path.ends_with('\\') => Some(format!("\"{path}.\"")),
            Self::Cmd => Some(format!("\"{path}\"")),
        }
    }
}

struct ShellCwd {
    path: String,
    previous: Option<String>,
}

pub struct PaneState {
    path_shell: Option<PathShell>,
    pub id: PaneId,
    pub host_id: Option<String>,
    pub title: String,
    pub subtitle: String,
    pub icon_id: String,
    pub env_tag: EnvTag,
    pub engine: Arc<TerminalEngine>,
    pub transport: Option<Arc<dyn SessionTransport>>,
    pub ssh_session: Option<Arc<SshSession>>,
    pub ssh_config: Option<SshConnectConfig>,
    pub conn_state: PaneConnState,
    pub reconnect_backoff: ReconnectBackoff,
    pub reconnect_at: Option<Instant>,
    pub last_reconnect_secs: Option<u64>,
    pub reconnect_attempt: u32,
    pub last_error: Option<String>,
    pub find_open: bool,
    pub find_query: String,
    pub find_case_sensitive: bool,
    pub find_matches: Vec<(usize, usize, usize)>,
    pub find_current: usize,
    pub pending_host_key: Option<(HostKeyVerificationRequest, oneshot::Sender<bool>)>,
    pub selection: Option<TextSelection>,
    pub selecting: bool,
    pub surface: PaneSurface,
    pub frame: Image,
    pub frame_w: f32,
    pub frame_h: f32,
    pub grid_w: f32,
    pub grid_h: f32,
    pub last_resize_sent: Option<(u16, u16)>,
    pub resize_pending_since: Option<Instant>,
    pub last_cmd_enter_at: Option<Instant>,
    pub last_cmd_had_prompt: bool,
    pub last_output_at: Option<Instant>,
    pub output_chunks_since_enter: u32,
    pub pending_cd_sync: Option<(SmartCdTarget, Instant)>,
    // The file panel shows only completed listings. Relative cd commands must
    // also account for a destination still being fetched over SFTP.
    remote_request: Option<uuid::Uuid>,
    pending_remote_cwd: Option<ShellCwd>,
    // Shell cd defaults to logical paths. SFTP realpath and local canonicalize
    // may point at a different parent after entering a symlink.
    shell_cwd: Option<ShellCwd>,
    pub attention: Option<(TerminalAttention, Instant)>,
    pub running_command: Option<(String, Instant)>,
    pub last_tab_cmd_shown: Option<String>,
    pub last_progress_ui: (i32, f32),
}

impl PaneState {
    pub fn can_change_directory(&self) -> bool {
        self.conn_state == PaneConnState::Connected
            && self.pending_host_key.is_none()
            && self.transport.is_some()
            && self.path_shell.is_some()
            && !self.engine.is_alt_screen()
            && !self.engine.shell_command_running()
    }

    fn next_cwd(&self, path: String, fallback: Option<&str>) -> ShellCwd {
        let current = self.pending_remote_cwd.as_ref().or(self.shell_cwd.as_ref());
        let previous = match current {
            Some(cwd) if cwd.path == path => cwd.previous.clone(),
            Some(cwd) => Some(cwd.path.clone()),
            None => fallback.filter(|p| *p != path).map(str::to_owned),
        };
        ShellCwd { path, previous }
    }

    fn accept_cwd(&mut self, cwd: ShellCwd, previous: &mut HashMap<PaneId, String>) {
        if let Some(prev) = &cwd.previous {
            previous.insert(self.id, prev.clone());
        }
        self.shell_cwd = Some(cwd);
    }

    /// The restored SFTP folder may be unrelated to the shell's working directory.
    /// Return the path to list if the shell moved while SFTP was starting.
    fn sftp_ready_cwd(
        &mut self,
        home: &str,
        restored: &str,
        follow: bool,
        previous: &mut HashMap<PaneId, String>,
    ) -> Option<String> {
        let Some(cwd) = &mut self.pending_remote_cwd else {
            self.shell_cwd.get_or_insert_with(|| ShellCwd {
                path: home.to_owned(),
                previous: None,
            });
            return None;
        };
        if cwd.previous.is_none() && cwd.path != home {
            cwd.previous = Some(home.to_owned());
        }
        if follow && cwd.path != restored {
            return Some(cwd.path.clone());
        }
        if let Some(cwd) = self.pending_remote_cwd.take() {
            if follow {
                self.accept_cwd(cwd, previous);
            } else {
                self.shell_cwd = Some(cwd);
            }
        }
        None
    }

    fn follow_input(&mut self) {
        // Selection coordinates are relative to the viewport we are leaving.
        self.selecting = false;
        if self.selection.take().is_some() {
            self.engine.mark_dirty();
        }
        self.engine.scroll_to_bottom();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabKind {
    Terminal,
    Hosts,
    FileTransfer,
    Vnc,
}

pub struct TabState {
    pub id: TabId,
    pub workspace_id: String,
    pub kind: TabKind,
    pub tree: SplitTree,
    pub focused_pane: PaneId,
    pub broadcast_enabled: bool,
}

enum FtPending {
    Checking(uuid::Uuid),
    Conflict(TransferRequest, Destination),
}

pub struct ExplorerTransfer {
    pane_id: PaneId,
    client: SftpClient,
    direction: TransferDirection,
    remote_path: String,
    dialog: rfd::AsyncFileDialog,
}

pub fn parent_dialog(app: &AppWindow, dialog: rfd::AsyncFileDialog) -> rfd::AsyncFileDialog {
    app.window()
        .with_winit_window(|win| dialog.clone().set_parent(win))
        .unwrap_or(dialog)
}

impl ExplorerTransfer {
    pub async fn pick_files(&self, app: &AppWindow) -> Vec<PathBuf> {
        let dialog = parent_dialog(app, self.dialog.clone());
        let files = match self.direction {
            TransferDirection::Download => dialog.save_file().await.into_iter().collect(),
            TransferDirection::Upload => dialog.pick_files().await.unwrap_or_default(),
        };
        files
            .into_iter()
            .map(|file| file.path().to_owned())
            .collect()
    }
}

pub struct AppController {
    pub store: Arc<Mutex<Store>>,
    pub vault: Vault,
    pub runtime: tokio::runtime::Runtime,
    pub settings: AppSettings,
    pub workspaces: Vec<WorkspaceProfile>,
    pub hosts: Vec<Host>,
    pub tunnels: Vec<TunnelConfig>,
    pub snippets: Vec<Snippet>,
    pub pending_snippet_id: Option<String>,
    pub pending_snippet_vars: Vec<(String, String)>,
    pub pending_broadcast_confirm: bool,
    pub sync_in_progress: bool,
    pub sync_last_synced: HashMap<String, i64>,
    pub sync_status_msg: Option<String>,
    pub sync_error: Option<String>,
    pub sync_passphrases: HashMap<String, String>,
    pub sync_ui_dirty: bool,
    pub tunnel_manager: TunnelManager,
    desktops: HashMap<TabId, desktop::Desktop>,
    host_tools: host_tools::HostState,
    image_pastes: image_paste::ImagePastes,
    pub tunnel_errors: HashMap<String, String>,
    pub sftp_clients: HashMap<PaneId, SftpClient>,
    pub sftp_last_dirs: HashMap<PaneId, String>,
    pub sftp_opening: HashSet<PaneId>,
    pub transfer_queue: TransferQueue,
    pub completed_transfer_ids: HashSet<String>,
    pub remote_edit: Option<Arc<RemoteEditManager>>,
    pub ft_active_pane: Option<PaneId>,
    pub ft_local_dir: PathBuf,
    pub ft_remote_dir: String,
    pub ft_local_entries: Vec<FileEntryInfo>,
    pub ft_remote_entries: Vec<FileEntryInfo>,
    pub ft_connecting: bool,
    pub ft_error: Option<String>,
    ft_pending: Option<FtPending>,
    pub tabs: Vec<TabState>,
    pub active_tab_by_ws: HashMap<String, TabId>,
    pub panes: HashMap<PaneId, PaneState>,
    pub hosts_home_filter: String,
    pub explorer_filter: String,
    pub explorer_local_dirs: HashMap<PaneId, PathBuf>,
    pub explorer_local_entries: HashMap<PaneId, Vec<FileEntryInfo>>,
    pub explorer_remote_dirs: HashMap<PaneId, String>,
    pub explorer_remote_entries: HashMap<PaneId, Vec<FileEntryInfo>>,
    pub explorer_home_dirs: HashMap<PaneId, String>,
    pub explorer_prev_dirs: HashMap<PaneId, String>,
    pub explorer_error: HashMap<PaneId, String>,
    pub explorer_last_pane: Option<PaneId>,
    pub workspace_area: (f32, f32),
    pub last_dividers: Vec<DividerRect>,
    pub tab_model: Rc<VecModel<TabItem>>,
    pub hosts_model: Rc<VecModel<HostCardItem>>,
    pub host_groups_model: Rc<VecModel<HostGroupItem>>,
    pub explorer_model: Rc<VecModel<ExplorerEntry>>,
    pub pane_model: Rc<VecModel<PaneItem>>,
    pub rasterizer: TerminalRasterizer,
    pub msg_tx: mpsc::UnboundedSender<RuntimeMessage>,
    pub msg_rx: mpsc::UnboundedReceiver<RuntimeMessage>,
    pub wake_cb: WakeCallback,
    pub wake_pending: Arc<AtomicBool>,
    next_tab_id: TabId,
    next_pane_id: PaneId,
    pub last_applied_blur: Option<(bool, bool)>,
    pub cursor_blink_epoch: Instant,
    pub last_cursor_blink_on: bool,
    pub update_checking: bool,
    pub update_info: Option<UpdateInfo>,
    pub update_status: String,
    pub update_ui_dirty: bool,
    pub ui_dirty: bool,
}

impl AppController {
    pub fn new(store: Arc<Mutex<Store>>, runtime: tokio::runtime::Runtime) -> Self {
        let vault = Vault::open_in_memory().expect("in-memory vault");
        Self::new_with_vault(store, vault, runtime)
    }

    pub fn new_with_vault(
        store: Arc<Mutex<Store>>,
        mut vault: Vault,
        runtime: tokio::runtime::Runtime,
    ) -> Self {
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
            .unwrap_or_else(|| "ws-personal".to_string());
        let mut settings = settings;
        settings.active_workspace_id = active_ws.clone();
        vault.set_auto_lock_mins(settings.vault_auto_lock_mins);

        let (hosts, tunnels, snippets) = store
            .lock()
            .ok()
            .map(|s| {
                (
                    s.list_hosts(&active_ws).unwrap_or_default(),
                    s.list_tunnels_for_workspace(&active_ws).unwrap_or_default(),
                    s.list_snippets(&active_ws).unwrap_or_default(),
                )
            })
            .unwrap_or_default();

        let rasterizer = TerminalRasterizer::new(
            &settings.font_family,
            settings.font_size,
            settings.line_height,
            2.0,
        );
        let (msg_tx, msg_rx) = mpsc::unbounded_channel();
        let wake_cb: WakeCallback = Arc::new(Mutex::new(None));
        let wake_pending = Arc::new(AtomicBool::new(false));

        let transfer_queue = TransferQueue::with_handle(
            usize::from(settings.transfer_concurrency.max(1)),
            runtime.handle().clone(),
        );
        {
            let tx = msg_tx.clone();
            let wcb = wake_cb.clone();
            let wp = wake_pending.clone();
            transfer_queue.set_on_change(move || {
                let _ = tx.send(RuntimeMessage::TransferQueueUpdated);
                trigger_wake(&wcb, &wp);
            });
        }

        let remote_edit = {
            let tx = msg_tx.clone();
            let wcb = wake_cb.clone();
            let wp = wake_pending.clone();
            RemoteEditManager::with_handle(true, runtime.handle().clone(), move |event| {
                let _ = tx.send(RuntimeMessage::RemoteEdit { event });
                trigger_wake(&wcb, &wp);
            })
            .ok()
            .map(Arc::new)
        };

        let ft_local_dir = resolve_default_local_dir(&settings.default_local_dir);

        Self {
            store,
            vault,
            runtime,
            settings,
            workspaces,
            hosts,
            tunnels,
            snippets,
            pending_snippet_id: None,
            pending_snippet_vars: Vec::new(),
            pending_broadcast_confirm: false,
            sync_in_progress: false,
            sync_last_synced: HashMap::new(),
            sync_status_msg: None,
            sync_error: None,
            sync_passphrases: HashMap::new(),
            sync_ui_dirty: true,
            tunnel_manager: TunnelManager::new(),
            desktops: HashMap::new(),
            host_tools: host_tools::HostState::default(),
            image_pastes: image_paste::ImagePastes::default(),
            tunnel_errors: HashMap::new(),
            sftp_clients: HashMap::new(),
            sftp_last_dirs: HashMap::new(),
            sftp_opening: HashSet::new(),
            transfer_queue,
            completed_transfer_ids: HashSet::new(),
            remote_edit,
            ft_active_pane: None,
            ft_local_dir,
            ft_remote_dir: String::new(),
            ft_local_entries: Vec::new(),
            ft_remote_entries: Vec::new(),
            ft_connecting: false,
            ft_error: None,
            ft_pending: None,
            tabs: Vec::new(),
            active_tab_by_ws: HashMap::new(),
            panes: HashMap::new(),
            hosts_home_filter: String::new(),
            explorer_filter: String::new(),
            explorer_local_dirs: HashMap::new(),
            explorer_local_entries: HashMap::new(),
            explorer_remote_dirs: HashMap::new(),
            explorer_remote_entries: HashMap::new(),
            explorer_home_dirs: HashMap::new(),
            explorer_prev_dirs: HashMap::new(),
            explorer_error: HashMap::new(),
            explorer_last_pane: None,
            workspace_area: (1024.0, 720.0),
            last_dividers: Vec::new(),
            tab_model: Rc::new(VecModel::default()),
            hosts_model: Rc::new(VecModel::default()),
            host_groups_model: Rc::new(VecModel::default()),
            explorer_model: Rc::new(VecModel::default()),
            pane_model: Rc::new(VecModel::default()),
            rasterizer,
            msg_tx,
            msg_rx,
            wake_cb,
            wake_pending,
            next_tab_id: 1,
            next_pane_id: 1,
            last_applied_blur: None,
            cursor_blink_epoch: Instant::now(),
            last_cursor_blink_on: true,
            update_checking: false,
            update_info: None,
            update_status: String::new(),
            update_ui_dirty: true,
            ui_dirty: true,
        }
    }

    fn wake_handle(&self) -> (WakeCallback, Arc<AtomicBool>) {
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
        if let Some(id) = self
            .active_workspace()
            .and_then(|w| w.theme_override.as_deref())
            .filter(|s| !s.is_empty())
        {
            return theme_by_id(id);
        }
        let id = if self.effective_is_dark() {
            &self.settings.dark_theme_id
        } else {
            &self.settings.light_theme_id
        };
        theme_by_id(id)
    }

    pub fn sync_theme_to_ui(&self, app: &AppWindow) {
        let t = app.global::<Theme>();
        // Background session updates also sync the palette during a hover.
        let preview = t.get_preview_id();
        let theme = if preview.is_empty() {
            self.active_terminal_theme()
        } else {
            theme_by_id(preview.as_str())
        };
        t.set_dark(theme.is_dark);
        t.set_use_custom_palette(true);
        t.set_palette_chrome(rgb_to_color(theme.chrome));
        t.set_palette_canvas(rgb_to_color(theme.bg));
        t.set_palette_raised(rgb_to_color(theme.raised));
        t.set_palette_backdrop(rgb_to_color(theme.backdrop));
        t.set_palette_text(rgb_to_color(theme.fg));
        t.set_palette_text_2(rgb_to_color(theme.text_2));
        t.set_palette_text_3(rgb_to_color(theme.text_3));
        t.set_palette_accent(rgb_to_color(theme.accent));
        t.set_palette_accent_text(rgb_to_color(theme.accent_text));
    }

    pub fn theme_swatches_for_mode(&self, is_dark: bool, active_id: &str) -> Vec<ThemeSwatch> {
        builtin_themes()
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
            .collect()
    }

    pub fn invalidate_all_panes(&mut self) {
        for p in self.panes.values_mut() {
            p.surface.invalidate();
            p.engine.mark_dirty();
        }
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

        let configured_shell = self.settings.default_shell.trim();
        let effective_shell = shell.or((!configured_shell.is_empty()).then_some(configured_shell));
        let resolved_shell = effective_shell
            .map(String::from)
            .unwrap_or_else(default_shell);
        let (transport, conn_state, last_error): (
            Option<Arc<dyn SessionTransport>>,
            PaneConnState,
            Option<String>,
        ) = match LocalPtySession::spawn(100, 30, Some(&resolved_shell), tx) {
            Ok(pty) => (Some(Arc::new(pty)), PaneConnState::Connected, None),
            Err(e) => {
                engine.advance(format!("Failed to start local shell: {e}\r\n").as_bytes());
                (None, PaneConnState::Disconnected, Some(e.to_string()))
            }
        };

        let shell_label = Path::new(&resolved_shell)
            .file_stem()
            .and_then(|f| f.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("shell");
        let title = format!("local · {shell_label}");

        let pane = PaneState {
            path_shell: Some(PathShell::local(shell_label)),
            id: pane_id,
            host_id: None,
            title,
            subtitle: std::env::var("HOME")
                .or_else(|_| std::env::var("USERPROFILE"))
                .unwrap_or_default(),
            icon_id: "terminal".to_string(),
            env_tag: EnvTag::None,
            engine,
            transport,
            ssh_session: None,
            ssh_config: None,
            conn_state,
            reconnect_backoff: ReconnectBackoff::new(),
            reconnect_at: None,
            last_reconnect_secs: None,
            reconnect_attempt: 0,
            last_error,
            find_open: false,
            find_query: String::new(),
            find_case_sensitive: false,
            find_matches: Vec::new(),
            find_current: 0,
            pending_host_key: None,
            selection: None,
            selecting: false,
            surface: PaneSurface::default(),
            frame: Image::default(),
            frame_w: 0.0,
            frame_h: 0.0,
            grid_w: 0.0,
            grid_h: 0.0,
            last_resize_sent: None,
            resize_pending_since: None,
            last_cmd_enter_at: None,
            last_cmd_had_prompt: false,
            last_output_at: None,
            output_chunks_since_enter: 0,
            pending_cd_sync: None,
            remote_request: None,
            pending_remote_cwd: None,
            shell_cwd: None,
            attention: None,
            running_command: None,
            last_tab_cmd_shown: None,
            last_progress_ui: (0, 0.0),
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
            path_shell: None,
            id: pane_id,
            host_id: None,
            title: cfg.port_name.clone(),
            subtitle: format!("{} baud", cfg.baud_rate),
            icon_id: "serial".to_string(),
            env_tag: EnvTag::None,
            engine,
            transport,
            ssh_session: None,
            ssh_config: None,
            conn_state,
            reconnect_backoff: ReconnectBackoff::new(),
            reconnect_at: None,
            last_reconnect_secs: None,
            reconnect_attempt: 0,
            last_error,
            find_open: false,
            find_query: String::new(),
            find_case_sensitive: false,
            find_matches: Vec::new(),
            find_current: 0,
            pending_host_key: None,
            selection: None,
            selecting: false,
            surface: PaneSurface::default(),
            frame: Image::default(),
            frame_w: 0.0,
            frame_h: 0.0,
            grid_w: 0.0,
            grid_h: 0.0,
            last_resize_sent: None,
            resize_pending_since: None,
            last_cmd_enter_at: None,
            last_cmd_had_prompt: false,
            last_output_at: None,
            output_chunks_since_enter: 0,
            pending_cd_sync: None,
            remote_request: None,
            pending_remote_cwd: None,
            shell_cwd: None,
            attention: None,
            running_command: None,
            last_tab_cmd_shown: None,
            last_progress_ui: (0, 0.0),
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

        let pane = PaneState {
            path_shell: Some(PathShell::Posix),
            id: pane_id,
            host_id,
            title: cfg.host_label.clone(),
            subtitle: format!("{}@{}", cfg.username, cfg.hostname),
            icon_id,
            env_tag,
            engine,
            transport: None,
            ssh_session: None,
            ssh_config: Some(cfg.clone()),
            conn_state: PaneConnState::Connecting,
            reconnect_backoff: ReconnectBackoff::new(),
            reconnect_at: None,
            last_reconnect_secs: None,
            reconnect_attempt: 0,
            last_error: None,
            find_open: false,
            find_query: String::new(),
            find_case_sensitive: false,
            find_matches: Vec::new(),
            find_current: 0,
            pending_host_key: None,
            selection: None,
            selecting: false,
            surface: PaneSurface::default(),
            frame: Image::default(),
            frame_w: 0.0,
            frame_h: 0.0,
            grid_w: 0.0,
            grid_h: 0.0,
            last_resize_sent: None,
            resize_pending_since: None,
            last_cmd_enter_at: None,
            last_cmd_had_prompt: false,
            last_output_at: None,
            output_chunks_since_enter: 0,
            pending_cd_sync: None,
            remote_request: None,
            pending_remote_cwd: None,
            shell_cwd: None,
            attention: None,
            running_command: None,
            last_tab_cmd_shown: None,
            last_progress_ui: (0, 0.0),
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

    pub fn open_hosts_tab(&mut self) -> TabId {
        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        let ws_id = self.settings.active_workspace_id.clone();
        self.tabs.push(TabState {
            id: tab_id,
            workspace_id: ws_id.clone(),
            kind: TabKind::Hosts,
            tree: SplitTree::single(0),
            focused_pane: 0,
            broadcast_enabled: false,
        });
        self.active_tab_by_ws.insert(ws_id, tab_id);
        self.ui_dirty = true;
        tab_id
    }

    fn attach_pane(&mut self, pane_id: PaneId, split_vertical: Option<bool>) {
        if let Some(vertical) = split_vertical {
            if let Some(tab_id) = self.active_tab_id()
                && let Some(tab) = self
                    .tabs
                    .iter_mut()
                    .find(|t| t.id == tab_id && t.kind == TabKind::Terminal)
                && tab.tree.split_pane(tab.focused_pane, pane_id, vertical)
            {
                tab.focused_pane = pane_id;
                self.ui_dirty = true;
                return;
            }
        } else if let Some(tab_id) = self.active_tab_id()
            && let Some(tab) = self.tabs.iter_mut().find(|t| {
                t.id == tab_id
                    && t.workspace_id == self.settings.active_workspace_id
                    && t.kind == TabKind::Hosts
            })
        {
            tab.kind = TabKind::Terminal;
            tab.tree = SplitTree::single(pane_id);
            tab.focused_pane = pane_id;
            tab.broadcast_enabled = false;
            self.ui_dirty = true;
            return;
        }

        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        let ws_id = self.settings.active_workspace_id.clone();
        self.tabs.push(TabState {
            id: tab_id,
            workspace_id: ws_id.clone(),
            kind: TabKind::Terminal,
            tree: SplitTree::single(pane_id),
            focused_pane: pane_id,
            broadcast_enabled: false,
        });
        self.active_tab_by_ws.insert(ws_id, tab_id);
        self.ui_dirty = true;
    }

    /// Tears down all active PTY/SSH/Serial sessions, session logs, SFTP clients, and wake hooks
    /// so the process exits cleanly without lingering child shells or background threads.
    pub fn shutdown(&mut self) {
        self.image_pastes.shutdown(&self.runtime);
        self.desktops.clear();
        self.host_tools = host_tools::HostState::default();
        if let Ok(mut wake) = self.wake_cb.lock() {
            *wake = None;
        }
        let pane_ids: Vec<PaneId> = self.panes.keys().copied().collect();
        for pid in pane_ids {
            if let Some(mut pane) = self.panes.remove(&pid) {
                pane.engine.disable_session_log();
                if let Some(t) = pane.transport.take() {
                    t.close();
                }
                if let Some(s) = pane.ssh_session.take() {
                    s.close();
                }
            }
        }
        self.sftp_clients.clear();
        self.remote_edit = None;
        self.tabs.clear();
    }

    fn cleanup_closed_pane(&mut self, pane_id: PaneId, host_id: Option<String>) {
        self.image_pastes.disconnect(pane_id);
        self.host_tools.disconnect(pane_id);
        self.disconnect_desktops(pane_id);
        self.sftp_clients.remove(&pane_id);
        self.sftp_last_dirs.remove(&pane_id);
        self.sftp_opening.remove(&pane_id);
        self.explorer_local_dirs.remove(&pane_id);
        self.explorer_local_entries.remove(&pane_id);
        self.explorer_remote_dirs.remove(&pane_id);
        self.explorer_remote_entries.remove(&pane_id);
        self.explorer_home_dirs.remove(&pane_id);
        self.explorer_prev_dirs.remove(&pane_id);
        self.explorer_error.remove(&pane_id);
        if self.explorer_last_pane == Some(pane_id) {
            self.explorer_last_pane = None;
        }
        if let Some(ref mgr) = self.remote_edit {
            mgr.close_session(&pane_id.to_string());
        }
        if self.ft_active_pane == Some(pane_id) {
            self.ft_active_pane = None;
            self.ft_pending = None;
            self.ft_remote_dir.clear();
            self.ft_remote_entries.clear();
            self.ft_connecting = false;
        }
        if let Some(hid) = host_id
            && self.find_connected_ssh_for_host(&hid).is_none()
        {
            self.spawn_stop_host_tunnels(hid);
        }
    }

    pub fn close_pane(&mut self, pane_id: PaneId) {
        let closed_host_id = if let Some(mut pane) = self.panes.remove(&pane_id) {
            pane.reconnect_at = None;
            pane.last_reconnect_secs = None;
            pane.pending_host_key = None;
            pane.ssh_session = None;
            if let Some(ref transport) = pane.transport.take() {
                transport.close();
            }
            pane.host_id
        } else {
            None
        };
        self.cleanup_closed_pane(pane_id, closed_host_id);
        let Some(tab_idx) = self
            .tabs
            .iter()
            .position(|t| t.kind == TabKind::Terminal && t.tree.pane_ids().contains(&pane_id))
        else {
            return;
        };
        if let Some(next_focus) = self.tabs[tab_idx].tree.close_pane(pane_id) {
            if self.tabs[tab_idx].focused_pane == pane_id {
                self.tabs[tab_idx].focused_pane = next_focus;
            }
        } else {
            let removed = self.tabs.remove(tab_idx);
            self.select_fallback_after_close(&removed.workspace_id, removed.id);
        }
        self.ui_dirty = true;
    }

    pub fn close_tab(&mut self, tab_id: TabId) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };
        let removed = self.tabs.remove(idx);
        self.desktops.remove(&tab_id);
        if removed.kind == TabKind::Terminal {
            for pid in removed.tree.pane_ids() {
                let closed_host_id = if let Some(mut pane) = self.panes.remove(&pid) {
                    pane.reconnect_at = None;
                    pane.last_reconnect_secs = None;
                    pane.pending_host_key = None;
                    pane.ssh_session = None;
                    if let Some(transport) = pane.transport.take() {
                        transport.close();
                    }
                    pane.host_id
                } else {
                    None
                };
                self.cleanup_closed_pane(pid, closed_host_id);
            }
        }
        self.select_fallback_after_close(&removed.workspace_id, removed.id);
        self.ui_dirty = true;
    }

    fn select_fallback_after_close(&mut self, workspace_id: &str, closed: TabId) {
        if self.active_tab_by_ws.get(workspace_id) != Some(&closed) {
            return;
        }
        if let Some(tab) = self.tabs.iter().find(|t| t.workspace_id == workspace_id) {
            self.active_tab_by_ws
                .insert(workspace_id.to_string(), tab.id);
        } else {
            self.active_tab_by_ws.remove(workspace_id);
        }
    }

    pub fn select_workspace(&mut self, workspace_id: &str) {
        if !self.workspaces.iter().any(|w| w.id == workspace_id) {
            return;
        }
        self.settings.active_workspace_id = workspace_id.to_string();
        self.save_settings();
        let (hosts, tunnels, snippets) = self
            .store
            .lock()
            .ok()
            .map(|s| {
                (
                    s.list_hosts(workspace_id).unwrap_or_default(),
                    s.list_tunnels_for_workspace(workspace_id).unwrap_or_default(),
                    s.list_snippets(workspace_id).unwrap_or_default(),
                )
            })
            .unwrap_or_default();
        self.hosts = hosts;
        self.tunnels = tunnels;
        self.snippets = snippets;
        self.sync_status_msg = None;
        self.sync_error = None;
        self.sync_ui_dirty = true;
        self.invalidate_all_panes();
        if self.active_tab_id().is_none() {
            self.open_hosts_tab();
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
                    password: host.password.clone(),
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
                RuntimeMessage::Session { pane_id, event } => {
                    if !self.panes.contains_key(&pane_id) {
                        continue;
                    }
                    match event {
                        SessionEvent::Output(bytes) => {
                            let mut cwd_update: Option<String> = None;
                            if let Some(pane) = self.panes.get_mut(&pane_id) {
                                let reply = pane.engine.advance(&bytes);
                                pane.last_output_at = Some(Instant::now());
                                if pane.last_cmd_enter_at.is_some() {
                                    pane.output_chunks_since_enter =
                                        pane.output_chunks_since_enter.saturating_add(1);
                                }
                                if !reply.is_empty()
                                    && let Some(ref t) = pane.transport
                                {
                                    let _ = t.write(&reply);
                                }
                                if let Some(new_title) = pane.engine.take_title()
                                    && pane.host_id.is_none()
                                    && !new_title.trim().is_empty()
                                {
                                    pane.title = friendly_terminal_title(&new_title);
                                    self.ui_dirty = true;
                                }
                                if let Some(attn) = pane.engine.take_attention_event() {
                                    let allow = match attn {
                                        TerminalAttention::Question => {
                                            self.settings.terminal_alert_question
                                        }
                                        TerminalAttention::Error => {
                                            self.settings.terminal_alert_error
                                        }
                                    };
                                    if allow {
                                        pane.attention = Some((attn, Instant::now()));
                                        self.ui_dirty = true;
                                    }
                                }
                                if let Some(cwd) = pane.engine.take_cwd_update() {
                                    // OSC 7 / 9;9 / 1337 is authoritative; cancel heuristic cd sync
                                    // and clear fallback busy timer when the shell returns to prompt.
                                    pane.pending_cd_sync = None;
                                    if !pane.engine.shell_command_running() {
                                        pane.last_cmd_enter_at = None;
                                        if !pane.engine.is_alt_screen() {
                                            pane.running_command = None;
                                        }
                                    }
                                    cwd_update = Some(cwd);
                                }
                                if pane.engine.osc133_seen()
                                    && !pane.engine.shell_command_running()
                                    && !pane.engine.is_alt_screen()
                                {
                                    pane.running_command = None;
                                }
                            }
                            if let Some(cwd) = cwd_update {
                                self.apply_terminal_cwd_sync(pane_id, &cwd);
                            }
                        }
                        SessionEvent::Connected => {
                            if let Some(pane) = self.panes.get_mut(&pane_id) {
                                pane.conn_state = PaneConnState::Connected;
                                pane.reconnect_backoff.reset();
                                pane.reconnect_at = None;
                                pane.last_reconnect_secs = None;
                                pane.last_error = None;
                                self.ui_dirty = true;
                            }
                        }
                        SessionEvent::Disconnected(err) => {
                            self.image_pastes.disconnect(pane_id);
                            self.host_tools.disconnect(pane_id);
                            self.disconnect_desktops(pane_id);
                            let mut disconnected_host: Option<String> = None;
                            let mut auto_close_local = false;
                            if let Some(pane) = self.panes.get_mut(&pane_id) {
                                pane.transport = None;
                                pane.ssh_session = None;
                                pane.running_command = None;
                                pane.last_tab_cmd_shown = None;
                                pane.last_cmd_enter_at = None;
                                pane.last_cmd_had_prompt = false;
                                pane.output_chunks_since_enter = 0;
                                pane.attention = None;
                                pane.engine.clear_scraped_progress();
                                pane.engine.clear_osc_progress();
                                disconnected_host = pane.host_id.clone();
                                let is_local_shell = pane.ssh_config.is_none()
                                    && pane.host_id.is_none()
                                    && pane.icon_id == "terminal";
                                if is_local_shell && err.is_none() {
                                    auto_close_local = true;
                                } else if pane.ssh_config.is_some() && self.settings.auto_reconnect
                                {
                                    let (attempt, delay) = pane.reconnect_backoff.next_delay();
                                    pane.conn_state = PaneConnState::Reconnecting;
                                    pane.reconnect_attempt = attempt;
                                    pane.reconnect_at = Some(Instant::now() + delay);
                                    pane.last_reconnect_secs = None;
                                    pane.last_error = err;
                                } else {
                                    pane.conn_state = PaneConnState::Disconnected;
                                    pane.reconnect_at = None;
                                    pane.last_reconnect_secs = None;
                                    pane.last_error = err;
                                }
                                self.ui_dirty = true;
                            }
                            if auto_close_local {
                                self.close_pane(pane_id);
                                if self.active_tab_id().is_none() {
                                    self.open_hosts_tab();
                                }
                            } else {
                                if let Some(pane) = self.panes.get_mut(&pane_id) {
                                    pane.remote_request = None;
                                    pane.pending_remote_cwd = None;
                                    pane.shell_cwd = None;
                                    self.explorer_prev_dirs.remove(&pane_id);
                                    pane.pending_cd_sync = None;
                                }
                                if let Some(client) = self.sftp_clients.remove(&pane_id) {
                                    let last = self.sftp_last_dirs.get(&pane_id).cloned()
                                        .unwrap_or_else(|| client.last_remote_dir());
                                    self.sftp_last_dirs.insert(pane_id, last.clone());
                                    if let Some(ref hid) = disconnected_host {
                                        self.persist_host_remote_dir(hid, &last);
                                    }
                                }
                                self.sftp_opening.remove(&pane_id);
                                if self.ft_active_pane == Some(pane_id) {
                                    self.ft_connecting = false;
                                    self.ft_pending = None;
                                }
                                if let Some(hid) = disconnected_host
                                    && self.find_connected_ssh_for_host(&hid).is_none()
                                {
                                    self.spawn_stop_host_tunnels(hid);
                                }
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
                    }
                }
                RuntimeMessage::SshConnected { pane_id, session } => {
                    let connected_host = if let Some(pane) = self.panes.get_mut(&pane_id) {
                        pane.ssh_session = Some(session.clone());
                        pane.transport = Some(session.clone());
                        // Each new PTY starts with the connection defaults, even on reconnect.
                        pane.last_resize_sent = None;
                        pane.resize_pending_since = Some(Instant::now());
                        pane.conn_state = PaneConnState::Connected;
                        pane.reconnect_backoff.reset();
                        pane.reconnect_at = None;
                        pane.last_reconnect_secs = None;
                        pane.last_error = None;
                        pane.engine.mark_dirty();
                        self.cursor_blink_epoch = Instant::now();
                        self.last_cursor_blink_on = true;
                        self.ui_dirty = true;
                        pane.host_id.clone()
                    } else {
                        session.close();
                        continue;
                    };
                    // Lazily open multiplexed SFTP channel for the File Explorer sidebar (and File Transfer).
                    self.explorer_error.remove(&pane_id);
                    self.ensure_sftp_for_pane(pane_id);
                    // Auto-start any enabled saved tunnels for this host.
                    if let Some(hid) = connected_host {
                        let enabled_for_host: Vec<TunnelConfig> = self
                            .tunnels
                            .iter()
                            .filter(|t| t.host_id == hid && t.enabled)
                            .cloned()
                            .collect();
                        if !enabled_for_host.is_empty() {
                            for t in &enabled_for_host {
                                self.tunnel_errors.remove(&t.id);
                            }
                            self.spawn_start_host_tunnels(enabled_for_host, session);
                        }
                    }
                }
                RuntimeMessage::SshConnectFailed { pane_id, error } => {
                    if let Some(pane) = self.panes.get_mut(&pane_id) {
                        pane.engine
                            .advance(format!("\r\nSSH error: {error}\r\n").as_bytes());
                        if self.settings.auto_reconnect {
                            let (attempt, delay) = pane.reconnect_backoff.next_delay();
                            pane.conn_state = PaneConnState::Reconnecting;
                            pane.reconnect_attempt = attempt;
                            pane.reconnect_at = Some(Instant::now() + delay);
                        } else {
                            pane.conn_state = PaneConnState::Disconnected;
                            pane.reconnect_at = None;
                        }
                        pane.last_reconnect_secs = None;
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
                RuntimeMessage::SftpReady {
                    pane_id,
                    request,
                    home,
                    client,
                    path,
                    entries,
                } => {
                    let Some(pane) = self.panes.get_mut(&pane_id) else { continue };
                    if pane.remote_request != Some(request) { continue; }
                    pane.remote_request = None;
                    let follow = pane.sftp_ready_cwd(
                        &home, &path, self.settings.explorer_follow_cwd, &mut self.explorer_prev_dirs,
                    );
                    self.sftp_opening.remove(&pane_id);
                    if let Some(ref mgr) = self.remote_edit {
                        mgr.update_session_client(&pane_id.to_string(), client.clone());
                    }
                    if self.ft_active_pane == Some(pane_id) {
                        self.ft_pending = None;
                    }
                    self.sftp_clients.insert(pane_id, client);
                    self.sftp_last_dirs.insert(pane_id, path.clone());
                    self.explorer_home_dirs.insert(pane_id, home);
                    self.explorer_remote_dirs.insert(pane_id, path.clone());
                    self.explorer_remote_entries
                        .insert(pane_id, entries.clone());
                    self.explorer_error.remove(&pane_id);
                    if let Some(hid) = self.panes.get(&pane_id).and_then(|p| p.host_id.clone()) {
                        self.persist_host_remote_dir(&hid, &path);
                    }
                    if self.ft_active_pane == Some(pane_id) {
                        self.ft_remote_dir = path;
                        self.ft_remote_entries = entries;
                        self.ft_connecting = false;
                        self.ft_error = None;
                    }
                    if let Some(path) = follow {
                        self.spawn_remote_list_inner(pane_id, path, true);
                    }
                    self.ui_dirty = true;
                }
                RuntimeMessage::SftpListed { pane_id, request, result, silent } => {
                    let Some(pane) = self.panes.get_mut(&pane_id) else { continue };
                    if pane.remote_request != Some(request) { continue; }
                    pane.remote_request = None;
                    let pending = pane.pending_remote_cwd.take();
                    let (path, entries) = match result {
                        Ok(listing) => listing,
                        Err(error) => {
                            self.sftp_opening.remove(&pane_id);
                            if self.ft_active_pane == Some(pane_id) {
                                self.ft_connecting = false;
                                if !silent { self.ft_error = Some(error.clone()); }
                            }
                            if !silent { self.explorer_error.insert(pane_id, error); }
                            self.ui_dirty = true;
                            continue;
                        }
                    };
                    if let Some(cwd) = pending {
                        if !self.settings.explorer_follow_cwd {
                            pane.shell_cwd = Some(cwd);
                            if self.ft_active_pane == Some(pane_id) {
                                self.ft_connecting = false;
                                self.ui_dirty = true;
                            }
                            continue;
                        }
                        pane.accept_cwd(cwd, &mut self.explorer_prev_dirs);
                    } else if pane.shell_cwd.is_none()
                        && let Some(prior) = self.explorer_remote_dirs.get(&pane_id)
                    {
                        pane.shell_cwd = Some(ShellCwd { path: prior.clone(), previous: None });
                    }
                    // Following the shell must not change an independent transfer
                    // destination or dismiss its overwrite confirmation.
                    let update_transfer = self.ft_active_pane == Some(pane_id)
                        && (!silent || self.ft_connecting || self.ft_remote_dir.is_empty());
                    if update_transfer && self.ft_remote_dir != path {
                        self.ft_pending = None;
                    }
                    self.sftp_last_dirs.insert(pane_id, path.clone());
                    self.explorer_remote_dirs.insert(pane_id, path.clone());
                    self.explorer_remote_entries
                        .insert(pane_id, entries.clone());
                    self.explorer_error.remove(&pane_id);
                    if let Some(hid) = self.panes.get(&pane_id).and_then(|p| p.host_id.clone()) {
                        self.persist_host_remote_dir(&hid, &path);
                    }
                    if update_transfer {
                        self.ft_remote_dir = path;
                        self.ft_remote_entries = entries;
                        self.ft_connecting = false;
                        self.ft_error = None;
                    }
                    self.ui_dirty = true;
                }
                RuntimeMessage::SftpError { pane_id, error } => {
                    self.sftp_opening.remove(&pane_id);
                    self.explorer_error.insert(pane_id, error.clone());
                    if self.ft_active_pane == Some(pane_id) {
                        self.ft_connecting = false;
                        self.ft_error = Some(error);
                    }
                    self.ui_dirty = true;
                }
                RuntimeMessage::SftpOpDone {
                    pane_id,
                    refresh_remote,
                    error,
                } => {
                    if let Some(err) = error {
                        self.explorer_error.insert(pane_id, err.clone());
                        if self.ft_active_pane == Some(pane_id) {
                            self.ft_error = Some(err);
                        }
                    } else if refresh_remote {
                        self.explorer_error.remove(&pane_id);
                        if self.ft_active_pane == Some(pane_id) {
                            self.ft_error = None;
                        }
                        let dir = self
                            .explorer_remote_dirs
                            .get(&pane_id)
                            .cloned()
                            .filter(|s| !s.is_empty())
                            .or_else(|| {
                                (self.ft_active_pane == Some(pane_id)
                                    && !self.ft_remote_dir.is_empty())
                                .then(|| self.ft_remote_dir.clone())
                            })
                            .or_else(|| self.sftp_last_dirs.get(&pane_id).cloned())
                            .unwrap_or_else(|| ".".to_string());
                        self.refresh_remote_list(pane_id, dir);
                    }
                    self.ui_dirty = true;
                }
                RuntimeMessage::RemoteEdit { event } => {
                    match event {
                        RemoteEditEvent::Error {
                            session_id,
                            message,
                            ..
                        } => {
                            let msg = format!("Remote edit failed: {message}");
                            if let Ok(pid) = session_id.parse::<PaneId>() {
                                self.explorer_error.insert(pid, msg.clone());
                                if self.ft_active_pane == Some(pid) {
                                    self.ft_error = Some(msg);
                                }
                            }
                        }
                        RemoteEditEvent::Saved { session_id, .. } => {
                            if let Ok(pid) = session_id.parse::<PaneId>()
                                && let Some(dir) = self
                                    .explorer_remote_dirs
                                    .get(&pid)
                                    .cloned()
                                    .filter(|s| !s.is_empty())
                                    .or_else(|| {
                                        (self.ft_active_pane == Some(pid)
                                            && !self.ft_remote_dir.is_empty())
                                        .then(|| self.ft_remote_dir.clone())
                                    })
                                    .or_else(|| self.sftp_last_dirs.get(&pid).cloned())
                            {
                                self.refresh_remote_list(pid, dir);
                            }
                        }
                        RemoteEditEvent::Opened { .. } | RemoteEditEvent::Uploading { .. } => {}
                    }
                    self.ui_dirty = true;
                }
                RuntimeMessage::TunnelStateChanged { tunnel_id, error } => {
                    if let Some(tid) = tunnel_id {
                        if let Some(err) = error {
                            self.tunnel_errors.insert(tid, err);
                        } else {
                            self.tunnel_errors.remove(&tid);
                        }
                    }
                    self.ui_dirty = true;
                }
                RuntimeMessage::FtDestinationChecked { id, request, result } => {
                    if !matches!(self.ft_pending, Some(FtPending::Checking(current)) if current == id) {
                        continue;
                    }
                    self.ft_pending = None;
                    match result {
                        Ok(Destination::Vacant) => {
                            self.transfer_queue.enqueue(request, false);
                        }
                        Ok(existing) => self.ft_pending = Some(FtPending::Conflict(request, existing)),
                        Err(error) => self.ft_error = Some(error),
                    }
                    self.ui_dirty = true;
                }
                RuntimeMessage::TransferQueueUpdated => {
                    let snaps = self.transfer_queue.snapshots();
                    let active_ids: HashSet<String> =
                        snaps.iter().map(|s| s.id.clone()).collect();
                    self.completed_transfer_ids
                        .retain(|id| active_ids.contains(id));

                    let mut refresh_local = false;
                    let mut refresh_remote = false;
                    for snap in &snaps {
                        if snap.status == TransferStatus::Done
                            && self.completed_transfer_ids.insert(snap.id.clone())
                        {
                            match snap.direction {
                                TransferDirection::Upload => refresh_remote = true,
                                TransferDirection::Download => refresh_local = true,
                            }
                        }
                    }
                    if refresh_local {
                        self.refresh_local_entries();
                        if let Some((pid, false)) = self.active_explorer_pane()
                            && let Some(dir) = self.explorer_local_dirs.get(&pid).cloned()
                            && let Ok(entries) = list_local_dir(&dir)
                        {
                            self.explorer_local_entries.insert(pid, entries);
                        }
                    }
                    if refresh_remote {
                        let mut to_refresh: Vec<(PaneId, String)> = Vec::new();
                        if let Some(pid) = self.ft_active_pane
                            && !self.ft_remote_dir.is_empty()
                        {
                            to_refresh.push((pid, self.ft_remote_dir.clone()));
                        }
                        if let Some((pid, true)) = self.active_explorer_pane()
                            && !to_refresh.iter().any(|(p, _)| *p == pid)
                            && let Some(dir) = self
                                .explorer_remote_dirs
                                .get(&pid)
                                .or_else(|| self.sftp_last_dirs.get(&pid))
                                .cloned()
                                .filter(|s| !s.is_empty())
                        {
                            to_refresh.push((pid, dir));
                        }
                        for (pid, dir) in to_refresh {
                            self.refresh_remote_list(pid, dir);
                        }
                    }
                    self.ui_dirty = true;
                }
                RuntimeMessage::SyncCompleted {
                    workspace_id,
                    outcome,
                } => {
                    self.apply_sync_outcome(&workspace_id, *outcome);
                }
                RuntimeMessage::SyncFailed {
                    workspace_id: _,
                    error,
                } => {
                    self.sync_in_progress = false;
                    self.sync_error = Some(error);
                    self.sync_status_msg = None;
                    self.sync_ui_dirty = true;
                    self.ui_dirty = true;
                }
                RuntimeMessage::GoogleOAuthCompleted {
                    workspace_id,
                    tokens,
                } => {
                    if let Some(ws) = self.workspaces.iter_mut().find(|w| w.id == workspace_id) {
                        let existing = SyncTargetConfig::from_json_opt(ws.sync_target.as_deref());
                        let updated = match existing {
                            SyncTargetConfig::GoogleDrive {
                                client_id,
                                refresh_token,
                                file_id,
                                api_base_url,
                                token_endpoint,
                                ..
                            } => SyncTargetConfig::GoogleDrive {
                                client_id,
                                access_token: Some(tokens.access_token),
                                refresh_token: tokens.refresh_token.or(refresh_token),
                                file_id,
                                api_base_url,
                                token_endpoint,
                            },
                            _ => SyncTargetConfig::GoogleDrive {
                                client_id: String::new(),
                                access_token: Some(tokens.access_token),
                                refresh_token: tokens.refresh_token,
                                file_id: None,
                                api_base_url: None,
                                token_endpoint: None,
                            },
                        };
                        ws.sync_target = updated.to_json_opt();
                        let clone = ws.clone();
                        if let Ok(store) = self.store.lock() {
                            let _ = store.upsert_workspace(&clone);
                        }
                    }
                    self.sync_error = None;
                    self.sync_status_msg = Some("Connected to Google Drive".into());
                    self.sync_ui_dirty = true;
                    self.ui_dirty = true;
                }
                RuntimeMessage::GoogleOAuthFailed {
                    workspace_id: _,
                    error,
                } => {
                    self.sync_error = Some(error);
                    self.sync_status_msg = None;
                    self.sync_ui_dirty = true;
                    self.ui_dirty = true;
                }
                RuntimeMessage::UpdateCheckFinished { manual, result } => {
                    self.update_checking = false;
                    match result {
                        Ok(info) => {
                            if info.update_available {
                                self.update_status =
                                    format!("Update available: v{}", info.latest_version);
                            } else if manual {
                                self.update_status = "Up to date".to_string();
                            } else {
                                self.update_status.clear();
                            }
                            self.update_info = Some(info);
                        }
                        Err(err) => {
                            if manual {
                                self.update_status = err;
                            }
                        }
                    }
                    self.update_ui_dirty = true;
                    self.ui_dirty = true;
                }
            }
        }
        changed
    }

    // Native file dialogs on macOS can run Slint timers inside a UI callback.
    // Leave pending work for the next tick if that callback still owns the controller.
    pub fn tick_if_idle(ctrl: &std::cell::RefCell<Self>, app: &AppWindow) {
        if let Ok(mut state) = ctrl.try_borrow_mut() {
            state.tick(app);
        }
    }

    pub fn tick(&mut self, app: &AppWindow) {
        self.wake_pending.store(false, Ordering::Release);
        let _had_msgs = self.drain_runtime_messages();
        self.poll_image_paste(app);
        self.poll_host_panel(app);
        self.sync_desktop(app);
        if self.vault.check_auto_lock() {
            self.ui_dirty = true;
        }
        let now = Instant::now();
        let scale = app.window().scale_factor().max(1.0);

        // Trigger scheduled auto-reconnects, flush debounced PTY resizes (50ms),
        // settle heuristic `cd` syncs, and update pane command progress state.
        self.sync_window_blur(app);
        let mut to_reconnect: Vec<(PaneId, SshConnectConfig)> = Vec::new();
        let mut ready_cd_syncs: Vec<(PaneId, SmartCdTarget)> = Vec::new();
        let alert_settings = self.settings.clone();
        for pane in self.panes.values_mut() {
            if pane.conn_state == PaneConnState::Reconnecting
                && let Some(due) = pane.reconnect_at
            {
                if !self.settings.auto_reconnect {
                    pane.conn_state = PaneConnState::Disconnected;
                    pane.reconnect_at = None;
                    pane.last_reconnect_secs = None;
                    self.ui_dirty = true;
                } else if now >= due {
                    pane.reconnect_at = None;
                    pane.last_reconnect_secs = None;
                    pane.conn_state = PaneConnState::Connecting;
                    if let Some(cfg) = pane.ssh_config.clone() {
                        to_reconnect.push((pane.id, cfg));
                    }
                    self.ui_dirty = true;
                } else {
                    let secs = due.saturating_duration_since(now).as_secs();
                    if pane.last_reconnect_secs != Some(secs) {
                        pane.last_reconnect_secs = Some(secs);
                        self.ui_dirty = true;
                    }
                }
            }

            if let Some(since) = pane.resize_pending_since
                && now.duration_since(since).as_millis() >= 50
                && let Some(ref t) = pane.transport
            {
                pane.resize_pending_since = None;
                let (cols, rows) = pane.engine.dimensions();
                let next = (cols as u16, rows as u16);
                if pane.last_resize_sent != Some(next) && t.resize(next.0, next.1).is_ok() {
                    pane.last_resize_sent = Some(next);
                }
            }

            if let Some((_, queued_at)) = pane.pending_cd_sync.as_ref()
                && now.duration_since(*queued_at) >= Duration::from_millis(180)
                && let Some((target, _)) = pane.pending_cd_sync.take()
            {
                ready_cd_syncs.push((pane.id, target));
            }

            // Clear busy state & scraped percentage immediately if the shell enters alt-screen
            // or returns to an idle prompt.
            if pane.engine.is_alt_screen() {
                pane.last_cmd_enter_at = None;
                pane.last_cmd_had_prompt = false;
                pane.output_chunks_since_enter = 0;
                pane.attention = None;
                pane.engine.clear_scraped_progress();
            } else if let Some(enter_at) = pane.last_cmd_enter_at {
                let output_since_enter = pane.last_output_at.is_some_and(|t| t >= enter_at);
                if output_since_enter
                    && now.saturating_duration_since(enter_at) >= Duration::from_millis(80)
                    && is_idle_shell_prompt(&pane.engine.cursor_line_text())
                {
                    pane.last_cmd_enter_at = None;
                    pane.last_cmd_had_prompt = false;
                    pane.output_chunks_since_enter = 0;
                    pane.running_command = None;
                    pane.engine.clear_scraped_progress();
                } else {
                    let quiet_since = pane.last_output_at.unwrap_or(enter_at).max(enter_at);
                    let max_quiet = if pane.last_cmd_had_prompt {
                        Duration::from_secs(60)
                    } else {
                        Duration::from_millis(1800)
                    };
                    if now.saturating_duration_since(quiet_since) > max_quiet {
                        pane.last_cmd_enter_at = None;
                        pane.last_cmd_had_prompt = false;
                        pane.output_chunks_since_enter = 0;
                        if !pane.last_cmd_had_prompt {
                            pane.running_command = None;
                        }
                    }
                }
            } else if pane.running_command.is_some()
                && !pane.engine.is_alt_screen()
                && is_idle_shell_prompt(&pane.engine.cursor_line_text())
            {
                // Returning from an alt-screen TUI (vim, htop, less) back to the shell prompt.
                pane.running_command = None;
            }

            // Clear a scraped 100% progress bar once it sits idle for 1.5s, or any stale
            // scraped progress after 6s without updates.
            if let Some((pct, updated_at)) = pane.engine.scraped_progress() {
                let stale_after = if pct >= 100 {
                    Duration::from_millis(1500)
                } else {
                    Duration::from_secs(6)
                };
                if now.saturating_duration_since(updated_at) >= stale_after {
                    pane.engine.clear_scraped_progress();
                }
            }

            // Auto-clear a 100% normal OSC 9;4 progress bar after 4s of idle if the tool forgot 9;4;0.
            let osc_prog = pane.engine.osc_progress();
            if osc_prog.kind == ProgressKind::Normal
                && osc_prog.percent >= 100
                && !pane.engine.shell_command_running()
                && pane
                    .engine
                    .osc_progress_updated_at()
                    .is_some_and(|t| now.duration_since(t) >= Duration::from_secs(4))
            {
                pane.engine.clear_osc_progress();
            }

            // Expire Question / Error attention alerts according to configured seconds (0 = until input).
            if let Some((attn, started_at)) = pane.attention {
                let (enabled, secs) = match attn {
                    TerminalAttention::Question => (
                        alert_settings.terminal_alert_question,
                        alert_settings.terminal_alert_question_secs,
                    ),
                    TerminalAttention::Error => (
                        alert_settings.terminal_alert_error,
                        alert_settings.terminal_alert_error_secs,
                    ),
                };
                if !enabled
                    || (secs > 0
                        && now.saturating_duration_since(started_at)
                            >= Duration::from_secs(u64::from(secs)))
                {
                    pane.attention = None;
                }
            }

            let next_prog = compute_pane_progress(pane, &alert_settings, now);
            if pane.last_progress_ui != next_prog {
                pane.last_progress_ui = next_prog;
                self.ui_dirty = true;
            }
            let next_tab_cmd = active_running_command_label(pane, now).map(str::to_string);
            if pane.last_tab_cmd_shown != next_tab_cmd {
                pane.last_tab_cmd_shown = next_tab_cmd;
                self.ui_dirty = true;
            }
        }
        for (pid, target) in ready_cd_syncs {
            self.apply_smart_cd_target(pid, &target);
        }
        for (pid, cfg) in to_reconnect {
            self.spawn_ssh_connect(pid, cfg);
        }

        // Rasterize ONLY dirty panes belonging to the active tab.
        let active_panes: Vec<(PaneId, bool)> = self
            .active_tab_id()
            .and_then(|tid| {
                self.tabs
                    .iter()
                    .find(|t| t.id == tid && t.kind == TabKind::Terminal)
            })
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
        // Keep default terminal cells transparent (`bg_alpha = 0`) because `PaneHost` already
        // paints `Theme.canvas` (at `Theme.window-opacity`) and any background image behind the
        // terminal grid. Drawing non-zero alpha here would double-composite window opacity and
        // create a darker inner rectangle inside translucent panes.
        let bg_alpha: u8 = 0;

        let cursor_blink_on = !self.settings.cursor_blink
            || (now
                .saturating_duration_since(self.cursor_blink_epoch)
                .as_millis()
                / 530)
                .is_multiple_of(2);
        if cursor_blink_on != self.last_cursor_blink_on {
            self.last_cursor_blink_on = cursor_blink_on;
            for &(pid, focused) in &active_panes {
                if focused && let Some(pane) = self.panes.get(&pid) {
                    pane.engine.mark_dirty();
                }
            }
        }

        let mut updated_pane_ids = Vec::new();
        for (pid, focused) in active_panes {
            if let Some(pane) = self.panes.get_mut(&pid)
                && (pane.engine.take_dirty() || pane.frame_w == 0.0)
            {
                let mut snap = pane.engine.snapshot(&theme);
                if pane.conn_state == PaneConnState::Connecting || (focused && !cursor_blink_on) {
                    snap.cursor_visible = false;
                }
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
                    pane.selection,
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
        } else {
            if !updated_pane_ids.is_empty() {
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
            // Keep live active connection counts fresh while the Tunnels panel is visible.
            let sh = app.global::<Shell>();
            if sh.get_overlay() == 6
                && sh.get_active_tool_panel() == 1
                && self.tunnel_manager.active_count() > 0
            {
                self.sync_tunnels_ui(app);
            }
        }
    }

    pub fn sync_ui(&mut self, app: &AppWindow) {
        self.follow_host_focus(app);
        self.sync_desktop(app);
        let scale = app.window().scale_factor().max(1.0);
        let icons = app.global::<Icons>();

        // 1. Theme & Shell globals
        self.sync_theme_to_ui(app);
        let theme_g = app.global::<Theme>();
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
        shell.set_tunnels_active(self.tunnel_manager.active_count() as i32);
        shell.set_vault_locked(!self.vault.is_unlocked());
        let active_tab_id = self.active_tab_id();
        let broadcast_count = active_tab_id
            .and_then(|tid| self.tabs.iter().find(|t| t.id == tid))
            .filter(|t| t.kind == TabKind::Terminal && t.broadcast_enabled)
            .map(|t| t.tree.pane_count() as i32)
            .unwrap_or(0);
        shell.set_broadcast_count(broadcast_count);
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
        let now_ui = Instant::now();
        let mut active_index = 0;
        let mut tab_alerts = false;
        let tab_items: Vec<TabItem> = self
            .tabs
            .iter()
            .filter(|t| t.workspace_id == self.settings.active_workspace_id)
            .enumerate()
            .map(|(index, t)| {
                if Some(t.id) == active_tab_id {
                    active_index = index as i32;
                }
                let (title, icon, connecting, disconnected, attention, progress_state, progress_value) = match t.kind {
                    TabKind::Hosts => (
                        "New Tab".to_string(),
                        icons.get_ssh_host(),
                        false,
                        false,
                        false,
                        0,
                        0.0f32,
                    ),
                    TabKind::Vnc => (
                        self.desktops.get(&t.id).map(|d| format!("VNC · {}", d.host)).unwrap_or_else(|| "VNC".into()),
                        icons.get_theme_system(), false, false, false, 0, 0.0f32,
                    ),
                    TabKind::FileTransfer => {
                        let title = self
                            .ft_active_pane
                            .and_then(|pid| self.panes.get(&pid))
                            .map(|p| format!("Files · {}", p.title))
                            .unwrap_or_else(|| "File Transfer".to_string());
                        (
                            title,
                            icons.get_file_transfer(),
                            self.ft_connecting,
                            false,
                            false,
                            0,
                            0.0f32,
                        )
                    }
                    TabKind::Terminal => {
                        let lead = self.panes.get(&t.focused_pane);
                        let base_title = lead.map(|p| p.title.clone()).unwrap_or_else(|| "Tab".into());
                        let title = if let Some(p) = lead
                            && let Some(cmd_label) = active_running_command_label(p, now_ui)
                        {
                            if p.host_id.is_some() {
                                format!("{base_title} · {cmd_label}")
                            } else {
                                cmd_label.to_string()
                            }
                        } else {
                            base_title
                        };
                        let icon = lead
                            .map(|p| icon_for_id(&icons, &p.icon_id))
                            .unwrap_or_else(|| icons.get_local_terminal());
                        let connecting = lead
                            .map(|p| {
                                matches!(
                                    p.conn_state,
                                    PaneConnState::Connecting | PaneConnState::Reconnecting
                                )
                            })
                            .unwrap_or(false);
                        let disconnected = lead
                            .map(|p| p.conn_state == PaneConnState::Disconnected)
                            .unwrap_or(false);
                        let attention = t.tree.pane_ids().iter().any(|pid| {
                            self.panes
                                .get(pid)
                                .and_then(|p| p.pending_host_key.as_ref())
                                .is_some()
                        });
                        let (ps, pv) = self.aggregate_tab_progress(t, now_ui);
                        (title, icon, connecting, disconnected, attention, ps, pv)
                    }
                };
                tab_alerts |= disconnected || attention || matches!(progress_state, 2 | 5 | 6);
                TabItem {
                    id: t.id as i32,
                    title: title.into(),
                    icon,
                    active: Some(t.id) == active_tab_id,
                    connecting,
                    disconnected,
                    attention,
                    progress_state,
                    progress_value,
                }
            })
            .collect();

        let ws_g = app.global::<Workspace>();
        // Diff-update the persistent `tab_model` in-place so Tab instances and their Close buttons
        // are NEVER torn down and recreated during reconnects or property updates.
        let old_tabs = self.tab_model.row_count();
        let new_tabs = tab_items.len();
        let common_tabs = old_tabs.min(new_tabs);
        let mut tab_iter = tab_items.into_iter();
        for (i, item) in tab_iter.by_ref().take(common_tabs).enumerate() {
            if self.tab_model.row_data(i).as_ref() != Some(&item) {
                self.tab_model.set_row_data(i, item);
            }
        }
        if new_tabs > old_tabs {
            for item in tab_iter {
                self.tab_model.push(item);
            }
        } else if old_tabs > new_tabs {
            for i in (new_tabs..old_tabs).rev() {
                self.tab_model.remove(i);
            }
        }

        ws_g.set_active_tab_index(active_index);
        ws_g.set_tab_alerts(tab_alerts);
        let active_tab_kind = active_tab_id
            .and_then(|tid| self.tabs.iter().find(|t| t.id == tid))
            .map(|t| t.kind);
        ws_g.set_active_tab_kind(match active_tab_kind {
            Some(TabKind::Hosts) => 1,
            Some(TabKind::FileTransfer) => 2,
            Some(TabKind::Vnc) => 3,
            Some(TabKind::Terminal) | None => 0,
        });
        ws_g.set_active_tab_is_sftp(active_tab_kind == Some(TabKind::FileTransfer));

        if active_tab_kind != Some(TabKind::Terminal) {
            if self.pane_model.row_count() > 0 {
                self.pane_model.set_vec(Vec::new());
            }
            ws_g.set_dividers(ModelRc::new(VecModel::from(Vec::<DividerItem>::new())));
            ws_g.set_can_split(false);
        } else if let Some(tab) = active_tab_id.and_then(|tid| self.tabs.iter().find(|t| t.id == tid)) {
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
                    let logging = p.engine.is_logging();
                    let show_header =
                        multi_pane || !env_label.is_empty() || tab.broadcast_enabled || logging;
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
                    let connecting = p.conn_state == PaneConnState::Connecting;
                    let connecting_text = if connecting {
                        p.ssh_config
                            .as_ref()
                            .map(|c| {
                                format!("Connecting to {}@{}:{}", c.username, c.hostname, c.port)
                            })
                            .unwrap_or_else(|| format!("Connecting to {}", p.title))
                    } else {
                        String::new()
                    };
                    let (progress_state, progress_value) =
                        compute_pane_progress(p, &self.settings, now);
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
                        broadcasting: tab.broadcast_enabled,
                        paste_notice: self.image_pastes.notice(p.id).into(),
                        frame: p.frame.clone(),
                        frame_width: p.frame_w,
                        frame_height: p.frame_h,
                        connecting,
                        connecting_text: connecting_text.into(),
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
                        logging,
                        progress_state,
                        progress_value,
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
            if self.pane_model.row_count() > 0 {
                self.pane_model.set_vec(Vec::new());
            }
            ws_g.set_dividers(ModelRc::new(VecModel::from(Vec::<DividerItem>::new())));
            ws_g.set_can_split(false);
        }

        // 3. Hosts Launcher, Single-Pane File Explorer Sidebar & Phase 2/3/4 tool panels
        self.sync_hosts_home(app);
        self.sync_file_explorer(app);
        self.sync_file_transfer_ui(app);
        self.sync_tunnels_ui(app);
        self.sync_snippets_ui(app);
        if app.global::<Shell>().get_overlay() == 7 {
            self.sync_vault_ui(app);
        }
        if self.sync_ui_dirty {
            self.sync_ui_dirty = false;
            self.sync_state_to_ui(app);
        }
        if self.update_ui_dirty {
            self.update_ui_dirty = false;
            self.sync_update_ui(app);
        }
    }

    pub fn sync_update_ui(&self, app: &AppWindow) {
        let s = app.global::<Settings>();
        s.set_auto_check_updates(self.settings.auto_check_updates);
        s.set_current_version(CURRENT_VERSION.into());
        s.set_update_checking(self.update_checking);
        s.set_update_status(self.update_status.clone().into());
        let (available, latest) = match self.update_info.as_ref() {
            Some(info) if info.update_available => (true, info.latest_version.clone()),
            _ => (false, String::new()),
        };
        s.set_update_available(available);
        s.set_update_latest_version(latest.clone().into());
        app.global::<Shell>().set_update_version(latest.into());
    }

    pub fn start_update_check(&mut self, manual: bool) {
        if self.update_checking {
            return;
        }
        self.update_checking = true;
        if manual {
            self.update_status = "Checking…".to_string();
        }
        self.update_ui_dirty = true;
        self.ui_dirty = true;

        let tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            let result = check_github_release(None).await;
            let _ = tx.send(RuntimeMessage::UpdateCheckFinished { manual, result });
            trigger_wake(&wake_cb, &wake_pending);
        });
    }

    pub fn open_update_release(&self) {
        let url = self
            .update_info
            .as_ref()
            .filter(|i| i.update_available)
            .map(|i| i.release_url.as_str())
            .unwrap_or(GITHUB_RELEASES_URL);
        let _ = open::that_detached(url);
    }

    pub fn sync_hosts_home(&self, app: &AppWindow) {
        let icons = app.global::<Icons>();
        let dark = self.effective_is_dark();
        let filter = self.hosts_home_filter.trim().to_ascii_lowercase();

        let hh = app.global::<HostsHome>();
        hh.set_total_host_count(self.hosts.len() as i32);

        let mut matching: Vec<&Host> = self
            .hosts
            .iter()
            .filter(|h| {
                if filter.is_empty() {
                    return true;
                }
                h.name.to_ascii_lowercase().contains(&filter)
                    || h.hostname.to_ascii_lowercase().contains(&filter)
                    || h.username.to_ascii_lowercase().contains(&filter)
                    || h.env_tag.label().to_ascii_lowercase().contains(&filter)
                    || h.folder
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .contains(&filter)
            })
            .collect();

        // Ungrouped hosts first (folder is None/empty), then alphabetically by folder, then by name.
        matching.sort_by(|a, b| {
            let fa = a.folder.as_deref().map(str::trim).unwrap_or("");
            let fb = b.folder.as_deref().map(str::trim).unwrap_or("");
            let a_grouped = !fa.is_empty();
            let b_grouped = !fb.is_empty();
            a_grouped
                .cmp(&b_grouped)
                .then_with(|| fa.to_ascii_lowercase().cmp(&fb.to_ascii_lowercase()))
                .then_with(|| fa.cmp(fb))
                .then_with(|| {
                    a.name
                        .to_ascii_lowercase()
                        .cmp(&b.name.to_ascii_lowercase())
                })
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.id.cmp(&b.id))
        });

        let selected_id = self.hosts_model.row_data(hh.get_selected() as usize).map(|item| item.id);
        let cards: Vec<HostCardItem> = matching
            .into_iter()
            .map(|h| {
                let detail = match h.protocol {
                    Protocol::Ssh => {
                        if h.port != 22 && h.port != 0 {
                            format!("{}@{}:{}", h.username, h.hostname, h.port)
                        } else {
                            format!("{}@{}", h.username, h.hostname)
                        }
                    }
                    Protocol::Serial => h
                        .serial
                        .as_ref()
                        .map(|s| format!("{} · {} baud", s.port_name, s.baud_rate))
                        .unwrap_or_else(|| "Serial".to_string()),
                    Protocol::Local => "Local shell".to_string(),
                };
                HostCardItem {
                    id: h.id.clone().into(),
                    name: h.name.clone().into(),
                    detail: detail.into(),
                    folder: h.folder.as_deref().map(str::trim).unwrap_or("").into(),
                    icon: icon_for_id(&icons, h.effective_icon_id()),
                    env_label: h.env_tag.label().into(),
                    env_tint: env_color(&h.env_tag, dark),
                    protocol: match h.protocol {
                        Protocol::Ssh => 0,
                        Protocol::Serial => 1,
                        Protocol::Local => 2,
                    },
                }
            })
            .collect();

        // Build folder groups for Grid view (matching List view heading rules).
        let mut grouped: Vec<(String, Vec<HostCardItem>)> = Vec::new();
        let mut selection = (0, 0, 0);
        let mut group_start = 0;
        for (index, card) in cards.iter().enumerate() {
            let folder = card.folder.as_str();
            if let Some((last_heading, last_hosts)) = grouped.last_mut()
                && last_heading == folder
            {
                last_hosts.push(card.clone());
            } else {
                group_start = index;
                grouped.push((folder.to_owned(), vec![card.clone()]));
            }
            if selected_id.as_ref() == Some(&card.id) {
                selection = (index as i32, grouped.len() as i32 - 1, group_start as i32);
            }
        }
        hh.set_selected(selection.0);
        hh.set_group_index(selection.1);
        hh.set_group_start(selection.2);

        // Diff-update the persistent `hosts_model` in-place.
        let old_len = self.hosts_model.row_count();
        let new_len = cards.len();
        let common = old_len.min(new_len);
        let mut iter = cards.into_iter();
        for (i, item) in iter.by_ref().take(common).enumerate() {
            if self.hosts_model.row_data(i).as_ref() != Some(&item) {
                self.hosts_model.set_row_data(i, item);
            }
        }
        if new_len > old_len {
            for item in iter {
                self.hosts_model.push(item);
            }
        } else if old_len > new_len {
            for i in (new_len..old_len).rev() {
                self.hosts_model.remove(i);
            }
        }

        // Diff-update the persistent `host_groups_model` in-place to avoid tearing down TouchAreas.
        let old_groups = self.host_groups_model.row_count();
        let new_groups = grouped.len();
        let common_groups = old_groups.min(new_groups);
        let mut g_iter = grouped.into_iter();
        for (i, (heading, items)) in g_iter.by_ref().take(common_groups).enumerate() {
            let unchanged = self.host_groups_model.row_data(i).is_some_and(|existing| {
                existing.heading.as_str() == heading.as_str()
                    && existing.hosts.row_count() == items.len()
                    && (0..items.len()).all(|j| existing.hosts.row_data(j).as_ref() == Some(&items[j]))
            });
            if !unchanged {
                self.host_groups_model.set_row_data(
                    i,
                    HostGroupItem {
                        heading: heading.into(),
                        hosts: ModelRc::new(VecModel::from(items)),
                    },
                );
            }
        }
        if new_groups > old_groups {
            for (heading, items) in g_iter {
                self.host_groups_model.push(HostGroupItem {
                    heading: heading.into(),
                    hosts: ModelRc::new(VecModel::from(items)),
                });
            }
        } else if old_groups > new_groups {
            for i in (new_groups..old_groups).rev() {
                self.host_groups_model.remove(i);
            }
        }
    }

    pub fn active_explorer_pane(&self) -> Option<(PaneId, bool)> {
        let pid = self.active_focused_pane_id()?;
        let is_remote = self.panes.get(&pid)?.ssh_config.is_some();
        Some((pid, is_remote))
    }

    pub fn sync_file_explorer(&mut self, app: &AppWindow) {
        let fe = app.global::<FileExplorer>();
        let active_pid = self.active_focused_pane_id();

        if active_pid != self.explorer_last_pane {
            self.explorer_last_pane = active_pid;
            self.explorer_filter.clear();
            fe.set_selected_path(String::new().into());
            fe.set_menu_open(false);
            fe.set_inline_prompt(0);
            fe.set_filter(String::new().into());
        }

        let Some(pid) = active_pid else {
            fe.set_title(String::new().into());
            fe.set_is_remote(false);
            fe.set_connecting(false);
            fe.set_error(String::new().into());
            if !fe.get_current_path().is_empty() {
                fe.set_current_path(String::new().into());
            }
            if self.explorer_model.row_count() > 0 {
                self.explorer_model.set_vec(Vec::new());
            }
            return;
        };

        let Some((is_remote, title, conn_state, has_ssh_session)) =
            self.panes.get(&pid).map(|p| {
                let remote = p.ssh_config.is_some();
                let title = if remote {
                    p.title.clone()
                } else {
                    "Local".to_string()
                };
                (remote, title, p.conn_state, p.ssh_session.is_some())
            })
        else {
            return;
        };

        let filter = self.explorer_filter.trim().to_ascii_lowercase();
        let (connecting, current_path, error, entries): (bool, String, String, Vec<ExplorerEntry>) =
            if is_remote {
                if conn_state == PaneConnState::Connected
                    && has_ssh_session
                    && !self.sftp_clients.contains_key(&pid)
                    && !self.sftp_opening.contains(&pid)
                    && !self.explorer_error.contains_key(&pid)
                {
                    self.ensure_sftp_for_pane(pid);
                }
                let connecting = matches!(
                    conn_state,
                    PaneConnState::Connecting | PaneConnState::Reconnecting
                ) || self.sftp_opening.contains(&pid);
                let current_path = self
                    .explorer_remote_dirs
                    .get(&pid)
                    .or_else(|| self.sftp_last_dirs.get(&pid))
                    .cloned()
                    .unwrap_or_default();
                let error = self.explorer_error.get(&pid).cloned().unwrap_or_default();
                let editing_paths: HashSet<String> = self
                    .remote_edit
                    .as_ref()
                    .map(|mgr| mgr.editing_remote_paths(&pid.to_string()))
                    .unwrap_or_default();
                let entries = self
                    .explorer_remote_entries
                    .get(&pid)
                    .map(|list| {
                        list.iter()
                            .filter(|e| {
                                filter.is_empty()
                                    || e.name.to_ascii_lowercase().contains(&filter)
                            })
                            .map(|e| ExplorerEntry {
                                name: e.name.clone().into(),
                                path: e.path.clone().into(),
                                is_dir: e.is_dir,
                                size_text: if e.is_dir {
                                    String::new().into()
                                } else {
                                    format_size(e.size).into()
                                },
                                editing: editing_paths.contains(&e.path),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                (connecting, current_path, error, entries)
            } else {
                if !self.explorer_local_dirs.contains_key(&pid) {
                    let dir = resolve_default_local_dir(&self.settings.default_local_dir);
                    self.explorer_local_dirs.insert(pid, dir.clone());
                    match list_local_dir(&dir) {
                        Ok(list) => {
                            self.explorer_local_entries.insert(pid, list);
                            self.explorer_error.remove(&pid);
                        }
                        Err(e) => {
                            self.explorer_local_entries.insert(pid, Vec::new());
                            self.explorer_error
                                .insert(pid, format!("Cannot open folder: {e}"));
                        }
                    }
                } else if !self.explorer_local_entries.contains_key(&pid)
                    && let Some(dir) = self.explorer_local_dirs.get(&pid).cloned()
                {
                    match list_local_dir(&dir) {
                        Ok(list) => {
                            self.explorer_local_entries.insert(pid, list);
                            self.explorer_error.remove(&pid);
                        }
                        Err(e) => {
                            self.explorer_local_entries.insert(pid, Vec::new());
                            self.explorer_error
                                .insert(pid, format!("Cannot open folder: {e}"));
                        }
                    }
                }
                let current_path = self
                    .explorer_local_dirs
                    .get(&pid)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let error = self.explorer_error.get(&pid).cloned().unwrap_or_default();
                let entries = self
                    .explorer_local_entries
                    .get(&pid)
                    .map(|list| {
                        list.iter()
                            .filter(|e| {
                                filter.is_empty()
                                    || e.name.to_ascii_lowercase().contains(&filter)
                            })
                            .map(|e| ExplorerEntry {
                                name: e.name.clone().into(),
                                path: e.path.clone().into(),
                                is_dir: e.is_dir,
                                size_text: if e.is_dir {
                                    String::new().into()
                                } else {
                                    format_size(e.size).into()
                                },
                                editing: false,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                (false, current_path, error, entries)
            };

        fe.set_title(title.into());
        fe.set_is_remote(is_remote);
        fe.set_connecting(connecting);
        fe.set_error(error.into());
        if fe.get_current_path().as_str() != current_path {
            fe.set_selected_path("".into());
            fe.set_menu_open(false);
            fe.set_current_path(current_path.into());
        }

        // Diff-update the persistent `explorer_model` in-place so ExplorerRow/TouchArea
        // instances survive single-click selection and fire double-click reliably.
        let old_len = self.explorer_model.row_count();
        let new_len = entries.len();
        let common = old_len.min(new_len);
        let mut iter = entries.into_iter();
        for (i, item) in iter.by_ref().take(common).enumerate() {
            if self.explorer_model.row_data(i).as_ref() != Some(&item) {
                self.explorer_model.set_row_data(i, item);
            }
        }
        if new_len > old_len {
            for item in iter {
                self.explorer_model.push(item);
            }
        } else if old_len > new_len {
            for i in (new_len..old_len).rev() {
                self.explorer_model.remove(i);
            }
        }
    }

    pub fn explorer_navigate(&mut self, path: &str) {
        let Some((pid, is_remote)) = self.active_explorer_pane() else {
            return;
        };
        if is_remote {
            if !self.sftp_clients.contains_key(&pid) {
                self.explorer_error.remove(&pid);
                self.ensure_sftp_for_pane(pid);
                self.ui_dirty = true;
                return;
            }
            let cur_dir = self
                .explorer_remote_dirs
                .get(&pid)
                .or_else(|| self.sftp_last_dirs.get(&pid))
                .cloned()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| ".".to_string());
            let next = if path.is_empty() {
                cur_dir
            } else if path == ".." {
                parent_remote_path(&cur_dir).unwrap_or_else(|| "/".to_string())
            } else if path == "~" {
                ".".to_string()
            } else if path.starts_with('/') {
                normalize_remote_path(path)
            } else {
                join_remote_path(&cur_dir, path)
            };
            self.explorer_error.remove(&pid);
            self.spawn_remote_list(pid, next);
            self.ui_dirty = true;
            return;
        }

        let cur_dir = self
            .explorer_local_dirs
            .get(&pid)
            .cloned()
            .unwrap_or_else(|| resolve_default_local_dir(&self.settings.default_local_dir));
        let next = if path.is_empty() {
            cur_dir
        } else if path == ".." {
            cur_dir.parent().map(Path::to_path_buf).unwrap_or(cur_dir)
        } else {
            let expanded = expand_local_tilde(path);
            if expanded.is_absolute() {
                normalize_local_path(&expanded)
            } else {
                normalize_local_path(&cur_dir.join(expanded))
            }
        };
        match list_local_dir(&next) {
            Ok(entries) => {
                let canon = clean_local_path(std::fs::canonicalize(&next).unwrap_or(next));
                // Remember the original shell location before independent browsing.
                if let Some(pane) = self.panes.get_mut(&pid)
                    && pane.shell_cwd.is_none()
                    && let Some(start) = self.explorer_local_dirs.get(&pid)
                {
                    pane.shell_cwd = Some(ShellCwd {
                        path: start.to_string_lossy().into_owned(),
                        previous: None,
                    });
                }
                self.explorer_local_dirs.insert(pid, canon);
                self.explorer_local_entries.insert(pid, entries);
                self.explorer_error.remove(&pid);
            }
            Err(e) => {
                self.explorer_error
                    .insert(pid, format!("Cannot open folder: {e}"));
            }
        }
        self.ui_dirty = true;
    }

    pub fn explorer_refresh(&mut self) {
        let Some((pid, is_remote)) = self.active_explorer_pane() else {
            return;
        };
        self.explorer_error.remove(&pid);
        if is_remote {
            if self.sftp_clients.contains_key(&pid) {
                let dir = self
                    .explorer_remote_dirs
                    .get(&pid)
                    .or_else(|| self.sftp_last_dirs.get(&pid))
                    .cloned()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| ".".to_string());
                self.refresh_remote_list(pid, dir);
            } else {
                self.ensure_sftp_for_pane(pid);
            }
        } else {
            let dir = self
                .explorer_local_dirs
                .entry(pid)
                .or_insert_with(|| resolve_default_local_dir(&self.settings.default_local_dir))
                .clone();
            match list_local_dir(&dir) {
                Ok(entries) => {
                    self.explorer_local_entries.insert(pid, entries);
                }
                Err(e) => {
                    self.explorer_error
                        .insert(pid, format!("Cannot open folder: {e}"));
                }
            }
        }
        self.ui_dirty = true;
    }

    pub fn explorer_open_file(&mut self, path: &str) {
        if path.is_empty() {
            return;
        }
        let Some((pid, is_remote)) = self.active_explorer_pane() else {
            return;
        };
        if !is_remote {
            if let Err(e) = open::that_detached(path) {
                self.explorer_error
                    .insert(pid, format!("Failed to open file: {e}"));
                self.ui_dirty = true;
            }
            return;
        }
        let Some(client) = self.sftp_clients.get(&pid).cloned() else {
            self.explorer_error
                .insert(pid, "SFTP session is not ready yet".to_string());
            self.ui_dirty = true;
            return;
        };
        let Some(mgr) = self.remote_edit.clone() else {
            self.explorer_error
                .insert(pid, "Remote file editor is unavailable".to_string());
            self.ui_dirty = true;
            return;
        };
        let remote_path = path.to_string();
        let session_id = pid.to_string();
        let msg_tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            if let Err(e) = mgr.open_remote_file(session_id, client, remote_path).await {
                let _ = msg_tx.send(RuntimeMessage::SftpError {
                    pane_id: pid,
                    error: format!("Failed to open remote file: {e}"),
                });
                trigger_wake(&wake_cb, &wake_pending);
            }
        });
        self.explorer_error.remove(&pid);
        self.ui_dirty = true;
    }

    pub fn explorer_go_to_dir(&mut self, entry_path: &str, is_dir: bool) {
        if entry_path.is_empty() {
            return;
        }
        let Some((pid, is_remote)) = self.active_explorer_pane() else {
            return;
        };
        let dir = if is_dir {
            entry_path.to_string()
        } else if is_remote {
            parent_remote_path(entry_path).unwrap_or_else(|| "/".to_string())
        } else {
            Path::new(entry_path)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| ".".to_string())
        };
        let Some(pane) = self.panes.get_mut(&pid) else { return };
        // Check again at click time. The terminal may have started an editor
        // or another foreground command since the context menu opened.
        if !pane.can_change_directory() {
            pane.pending_cd_sync = None;
            return;
        }
        if let Some(ref transport) = pane.transport {
            let clean_dir = if is_remote {
                dir
            } else {
                clean_local_path(PathBuf::from(&dir))
                    .to_string_lossy()
                    .into_owned()
            };
            let Some(shell) = &pane.path_shell else {
                return;
            };
            let Some(quoted) = shell.quote(&clean_dir) else {
                return;
            };
            let cd = if matches!(shell, PathShell::Cmd) {
                "cd /d"
            } else {
                "cd"
            };
            let cmd = format!("{cd} {quoted}\r");
            if transport.write(cmd.as_bytes()).is_ok() {
                pane.follow_input();
                pane.pending_cd_sync = None;
                // This command bypasses handle_term_key, so no Enter event will
                // trigger the normal cd fallback. Shell reports can still correct it.
                self.apply_terminal_cwd_sync(pid, &clean_dir);
            }
        }
    }

    fn explorer_transfer_client(&mut self) -> Option<(PaneId, SftpClient)> {
        let (pid, true) = self.active_explorer_pane()? else {
            return None;
        };
        let Some(client) = self.sftp_clients.get(&pid).cloned() else {
            self.explorer_error
                .insert(pid, "SFTP session is not ready yet".to_string());
            self.ui_dirty = true;
            return None;
        };
        Some((pid, client))
    }

    pub fn explorer_download_file(&mut self, remote_path: &str) -> Option<ExplorerTransfer> {
        if remote_path.is_empty() {
            return None;
        }
        let (pane_id, client) = self.explorer_transfer_client()?;
        let filename = remote_path.trim_end_matches('/').rsplit('/').next()?;
        if filename.is_empty() {
            self.explorer_error
                .insert(pane_id, "Invalid remote file path".to_string());
            self.ui_dirty = true;
            return None;
        }
        let mut dialog = rfd::AsyncFileDialog::new().set_file_name(filename);
        if self.ft_local_dir.is_dir() {
            dialog = dialog.set_directory(&self.ft_local_dir);
        } else if let Some(dl) = dirs::download_dir().or_else(dirs::home_dir) {
            dialog = dialog.set_directory(dl);
        }
        Some(ExplorerTransfer {
            pane_id,
            client,
            direction: TransferDirection::Download,
            remote_path: remote_path.to_owned(),
            dialog,
        })
    }

    pub fn explorer_upload_here(&mut self) -> Option<ExplorerTransfer> {
        let (pane_id, client) = self.explorer_transfer_client()?;
        let remote_path = self
            .explorer_remote_dirs
            .get(&pane_id)
            .or_else(|| self.sftp_last_dirs.get(&pane_id))
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| client.last_remote_dir());
        let mut dialog = rfd::AsyncFileDialog::new();
        if self.ft_local_dir.is_dir() {
            dialog = dialog.set_directory(&self.ft_local_dir);
        } else if let Some(home) = dirs::home_dir() {
            dialog = dialog.set_directory(home);
        }
        Some(ExplorerTransfer {
            pane_id,
            client,
            direction: TransferDirection::Upload,
            remote_path,
            dialog,
        })
    }

    pub fn finish_explorer_transfer(&mut self, transfer: ExplorerTransfer, paths: Vec<PathBuf>) {
        let pid = transfer.pane_id;
        let Some(first) = paths.first() else {
            return;
        };
        // A reconnect can replace the SFTP session while the chooser is open.
        let Some(client) = self.sftp_clients.get(&pid) else {
            if self.panes.contains_key(&pid) {
                self.explorer_error.insert(
                    pid,
                    "SFTP disconnected. Reconnect and start the transfer again.".into(),
                );
                self.ui_dirty = true;
            }
            return;
        };
        if !Arc::ptr_eq(client.raw_session(), transfer.client.raw_session()) {
            self.explorer_error.insert(
                pid,
                "The SFTP session changed. Start the transfer again.".into(),
            );
            self.ui_dirty = true;
            return;
        }
        match transfer.direction {
            TransferDirection::Download => {
                self.transfer_queue
                    .enqueue_download(transfer.client, transfer.remote_path, first);
            }
            TransferDirection::Upload => {
                for path in paths {
                    if let Some(filename) = path.file_name() {
                        let remote =
                            join_remote_path(&transfer.remote_path, &filename.to_string_lossy());
                        self.transfer_queue
                            .enqueue_upload(client.clone(), path, remote);
                    }
                }
            }
        }
        self.explorer_error.remove(&pid);
        self.ui_dirty = true;
    }

    pub fn explorer_copy_path(&self, path: &str) {
        if !path.is_empty() {
            let _ = copy_to_clipboard(path);
        }
    }

    pub fn explorer_duplicate_entry(&mut self, path: &str, is_dir: bool) {
        if path.is_empty() {
            return;
        }
        let Some((pid, is_remote)) = self.active_explorer_pane() else {
            return;
        };
        if !is_remote {
            match local_duplicate(Path::new(path)) {
                Ok(_) => {
                    self.explorer_error.remove(&pid);
                    self.explorer_refresh();
                }
                Err(e) => {
                    self.explorer_error
                        .insert(pid, format!("Duplicate failed: {e}"));
                }
            }
            self.ui_dirty = true;
            return;
        }
        let Some(client) = self.sftp_clients.get(&pid).cloned() else {
            self.explorer_error
                .insert(pid, "SFTP session is not ready yet".to_string());
            self.ui_dirty = true;
            return;
        };
        let path_owned = path.to_string();
        let msg_tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            let error = client
                .duplicate(&path_owned, is_dir)
                .await
                .err()
                .map(|e| format!("Remote duplicate failed: {e}"));
            let _ = msg_tx.send(RuntimeMessage::SftpOpDone {
                pane_id: pid,
                refresh_remote: error.is_none(),
                error,
            });
            trigger_wake(&wake_cb, &wake_pending);
        });
    }

    pub fn explorer_create_dir(&mut self, name: &str) {
        if name.is_empty() {
            return;
        }
        let Some((pid, is_remote)) = self.active_explorer_pane() else {
            return;
        };
        if name.contains('/') || name.contains('\\') {
            self.explorer_error.insert(
                pid,
                "Folder name cannot contain path separators".to_string(),
            );
            self.ui_dirty = true;
            return;
        }
        if !is_remote {
            let dir = self
                .explorer_local_dirs
                .get(&pid)
                .cloned()
                .unwrap_or_else(|| resolve_default_local_dir(&self.settings.default_local_dir));
            match local_mkdir(&dir.join(name)) {
                Ok(()) => {
                    self.explorer_error.remove(&pid);
                    self.explorer_refresh();
                }
                Err(e) => {
                    self.explorer_error
                        .insert(pid, format!("Create folder failed: {e}"));
                }
            }
            self.ui_dirty = true;
            return;
        }
        let Some(client) = self.sftp_clients.get(&pid).cloned() else {
            return;
        };
        let remote_dir = self
            .explorer_remote_dirs
            .get(&pid)
            .or_else(|| self.sftp_last_dirs.get(&pid))
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| client.last_remote_dir());
        let dest = join_remote_path(&remote_dir, name);
        let msg_tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            let error = client
                .mkdir(&dest)
                .await
                .err()
                .map(|e| format!("Create remote folder failed: {e}"));
            let _ = msg_tx.send(RuntimeMessage::SftpOpDone {
                pane_id: pid,
                refresh_remote: error.is_none(),
                error,
            });
            trigger_wake(&wake_cb, &wake_pending);
        });
    }

    pub fn explorer_rename_entry(&mut self, old_path: &str, new_name: &str) {
        if old_path.is_empty() || new_name.is_empty() {
            return;
        }
        let Some((pid, is_remote)) = self.active_explorer_pane() else {
            return;
        };
        if new_name.contains('/') || new_name.contains('\\') {
            self.explorer_error
                .insert(pid, "Name cannot contain path separators".to_string());
            self.ui_dirty = true;
            return;
        }
        if !is_remote {
            let old = PathBuf::from(old_path);
            let parent = old.parent().map(Path::to_path_buf).unwrap_or_else(|| {
                self.explorer_local_dirs
                    .get(&pid)
                    .cloned()
                    .unwrap_or_else(|| resolve_default_local_dir(&self.settings.default_local_dir))
            });
            match local_rename(&old, &parent.join(new_name)) {
                Ok(()) => {
                    self.explorer_error.remove(&pid);
                    self.explorer_refresh();
                }
                Err(e) => {
                    self.explorer_error
                        .insert(pid, format!("Rename failed: {e}"));
                }
            }
            self.ui_dirty = true;
            return;
        }
        let Some(client) = self.sftp_clients.get(&pid).cloned() else {
            return;
        };
        let parent = parent_remote_path(old_path)
            .or_else(|| self.explorer_remote_dirs.get(&pid).cloned())
            .unwrap_or_else(|| "/".to_string());
        let new_path = join_remote_path(&parent, new_name);
        let old_owned = old_path.to_string();
        let msg_tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            let error = client
                .rename(&old_owned, &new_path)
                .await
                .err()
                .map(|e| format!("Remote rename failed: {e}"));
            let _ = msg_tx.send(RuntimeMessage::SftpOpDone {
                pane_id: pid,
                refresh_remote: error.is_none(),
                error,
            });
            trigger_wake(&wake_cb, &wake_pending);
        });
    }

    pub fn explorer_delete_entry(&mut self, path: &str, is_dir: bool) {
        if path.is_empty() {
            return;
        }
        let Some((pid, is_remote)) = self.active_explorer_pane() else {
            return;
        };
        if !is_remote {
            match local_delete(Path::new(path)) {
                Ok(()) => {
                    self.explorer_error.remove(&pid);
                    self.explorer_refresh();
                }
                Err(e) => {
                    self.explorer_error
                        .insert(pid, format!("Delete failed: {e}"));
                }
            }
            self.ui_dirty = true;
            return;
        }
        let Some(client) = self.sftp_clients.get(&pid).cloned() else {
            return;
        };
        let path_owned = path.to_string();
        let msg_tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            let error = client
                .delete(&path_owned, is_dir)
                .await
                .err()
                .map(|e| format!("Remote delete failed: {e}"));
            let _ = msg_tx.send(RuntimeMessage::SftpOpDone {
                pane_id: pid,
                refresh_remote: error.is_none(),
                error,
            });
            trigger_wake(&wake_cb, &wake_pending);
        });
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
        s.set_auto_check_updates(self.settings.auto_check_updates);
        self.sync_update_ui(app);
        s.set_default_shell(self.settings.default_shell.clone().into());
        s.set_scrollback_lines(self.settings.scrollback_lines as i32);
        s.set_copy_on_select(self.settings.copy_on_select);
        s.set_show_terminal_progress(self.settings.show_terminal_progress);
        s.set_terminal_alert_question(self.settings.terminal_alert_question);
        s.set_terminal_alert_error(self.settings.terminal_alert_error);
        s.set_terminal_alert_speed(i32::from(self.settings.terminal_alert_speed.min(3)));
        s.set_terminal_alert_question_secs(i32::from(self.settings.terminal_alert_question_secs));
        s.set_terminal_alert_error_secs(i32::from(self.settings.terminal_alert_error_secs));
        app.global::<Shell>()
            .set_alert_speed(i32::from(self.settings.terminal_alert_speed.min(3)));
        s.set_keepalive_seconds(i32::from(self.settings.default_keepalive_secs));
        s.set_auto_reconnect(self.settings.auto_reconnect);
        s.set_default_local_dir(self.settings.default_local_dir.clone().into());
        s.set_transfer_concurrency(i32::from(self.settings.transfer_concurrency));
        s.set_sftp_open_in_tab(self.settings.sftp_open_in_tab);
        s.set_explorer_follow_cwd(self.settings.explorer_follow_cwd);
        app.global::<HostsHome>()
            .set_grid_view(self.settings.hosts_grid_view);
        s.set_default_bind_addr(self.settings.default_bind_addr.clone().into());
        s.set_vault_auto_lock_mins(i32::from(self.settings.vault_auto_lock_mins));
        s.set_vault_use_keychain(self.settings.vault_use_keychain);
        self.apply_bg_image_to_ui(app);
        self.sync_theme_to_ui(app);

        let is_dark = self.effective_is_dark();
        let active_theme = self.active_terminal_theme();
        let swatches = self.theme_swatches_for_mode(is_dark, active_theme.id);
        s.set_theme_swatches(ModelRc::new(VecModel::from(swatches)));
        self.sync_state_to_ui(app);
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

        let mac = cfg!(target_os = "macos");
        let actions = [
            ("act:new-tab", "New tab", "Browse saved hosts", "Action", if mac { "⌘T" } else { "Ctrl+Shift+T" }, icons.get_plus()),
            ("act:new-local", "New local terminal", "Open local shell tab", "Action", "", icons.get_local_terminal()),
            ("act:quick-connect", "New connection", "Connect via SSH, Serial, or Local", "Action", "", icons.get_plus()),
            ("act:file-transfer", "Open File Transfer", "Dual-panel SFTP browser and queue", "Tool", "", icons.get_file_transfer()),
            ("act:ports", "Server Ports", "Open or forward a TCP listener", "Tool", "", icons.get_serial_port()),
            ("act:containers", "Containers", "List Docker, Podman or Incus instances", "Tool", "", icons.get_ssh_host()),
            ("act:vnc", "Connect VNC", "Open a remote desktop through SSH", "Tool", "", icons.get_theme_system()),
            ("act:tunnels", "Open Tunnels", "Manage -L / -R / -D port forwarding", "Tool", "", icons.get_tunnel()),
            ("act:snippets", "Open Snippets", "Run or edit saved command snippets", "Tool", "", icons.get_snippet()),
            ("act:vault", "Open Vault", "Manage encrypted credentials and SSH keys", "Tool", "", icons.get_vault_locked()),
            ("act:broadcast", "Toggle broadcast input", "Send keystrokes to all panes in the active tab", "Action", if mac { "⇧⌘I" } else { "Ctrl+Shift+I" }, icons.get_broadcast()),
            ("act:toggle-log", "Toggle session logging", "Start or stop logging active pane output to a file", "Action", "", icons.get_file()),
            ("act:split-right", "Split right", "Open a local shell on the right", "Action", if mac { "⌘D" } else { "Ctrl+Shift+D" }, icons.get_split_right()),
            ("act:split-down", "Split down", "Open a local shell below", "Action", if mac { "⇧⌘D" } else { "Ctrl+Shift+E" }, icons.get_split_down()),
            ("act:toggle-layout", "Toggle Flush / Islands layout", "Switch workspace layout style", "Action", "", icons.get_layout_mode()),
            ("act:export-ssh", "Export hosts to OpenSSH config", "Save active workspace SSH hosts", "Action", "", icons.get_external_link()),
            ("act:sync", "Sync Settings", "Configure per-workspace E2EE sync", "Settings", "", icons.get_sync()),
            ("act:settings", "Open Settings", "Appearance, Terminal, Hosts", "Settings", if mac { "⌘," } else { "Ctrl+Shift+," }, icons.get_settings()),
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
        let Some(src_pane) = self.panes.get(&pane_id) else {
            return false;
        };
        // A terminal can remain the active pane while a file or search field owns the keyboard.
        // Only the terminal focus scope sends these events.
        let clipboard_modifiers = ctrl && !alt && !meta && shift == cfg!(not(target_os = "macos"));
        if clipboard_modifiers {
            if text.eq_ignore_ascii_case("c") {
                self.copy_selection(pane_id);
                return true;
            }
            if text.eq_ignore_ascii_case("v") {
                self.keyboard_paste(pane_id);
                return true;
            }
        }
        // Safety rule: drop keystrokes while offline/reconnecting or awaiting host-key approval.
        if src_pane.conn_state != PaneConnState::Connected || src_pane.pending_host_key.is_some() {
            return true;
        }
        // On macOS, Slint reports physical Ctrl as `meta` and Cmd as `control`.
        #[cfg(target_os = "macos")]
        let (pty_ctrl, pty_meta) = (meta, ctrl);
        #[cfg(not(target_os = "macos"))]
        let (pty_ctrl, pty_meta) = (ctrl, meta);

        let src_app_cursor = src_pane.engine.app_cursor_mode();
        let Some(primary_bytes) =
            encode_terminal_key(text, pty_ctrl, alt, shift, pty_meta, src_app_cursor)
        else {
            return false;
        };

        let plain_escape = text == "\x1b" && !(ctrl || alt || shift || meta);
        if self.image_paste_key(pane_id, &primary_bytes, plain_escape) {
            return true;
        }
        let targets = self.target_panes_for_input(pane_id);
        self.cursor_blink_epoch = Instant::now();
        let force_cursor_show = !self.last_cursor_blink_on;
        self.last_cursor_blink_on = true;
        for pid in targets {
            // Focus can switch before the next tick cancels the prior paste.
            if pid != pane_id && self.image_pastes.pending(pid) {
                continue;
            }
            if let Some(p) = self.panes.get_mut(&pid) {
                if p.conn_state != PaneConnState::Connected || p.pending_host_key.is_some() {
                    continue;
                }
                let bytes = if pid == pane_id {
                    primary_bytes.clone()
                } else {
                    encode_terminal_key(
                        text,
                        pty_ctrl,
                        alt,
                        shift,
                        pty_meta,
                        p.engine.app_cursor_mode(),
                    )
                    .unwrap_or_else(|| primary_bytes.clone())
                };
                if !p
                    .transport
                    .as_ref()
                    .is_some_and(|t| t.write(&bytes).is_ok())
                {
                    continue;
                }
                p.follow_input();
                if force_cursor_show {
                    p.engine.mark_dirty();
                }
                // Typing any key in a pane acknowledges an active Question prompt immediately,
                // and acknowledges an Error wave as soon as the user starts a new command / interrupts.
                if let Some((attn, _)) = p.attention
                    && (attn == TerminalAttention::Question
                        || bytes == b"\r"
                        || bytes == b"\n"
                        || bytes == b"\x03"
                        || bytes == b"\x04"
                        || bytes.iter().any(|b| *b >= 0x20 && *b != 0x7f))
                {
                    p.attention = None;
                    self.ui_dirty = true;
                }
                if bytes == b"\r" || bytes == b"\n" {
                    if !p.engine.is_alt_screen() {
                        let grid_line = p.engine.cursor_line_text();
                        let cmd = extract_command_from_prompt_line(&grid_line);
                        if let Some(cd_target) = parse_smart_cd_command(cmd) {
                            if !p.engine.osc7_seen() && !p.engine.shell_command_running()
                            {
                                p.pending_cd_sync = Some((cd_target, Instant::now()));
                            }
                            p.last_cmd_enter_at = None;
                            p.last_cmd_had_prompt = false;
                            p.output_chunks_since_enter = 0;
                            p.running_command = None;
                            p.engine.clear_scraped_progress();
                        } else if !cmd.trim().is_empty() {
                            let osc_prog = p.engine.osc_progress();
                            if matches!(
                                osc_prog.kind,
                                ProgressKind::Error | ProgressKind::Paused
                            ) || (osc_prog.kind == ProgressKind::Normal && osc_prog.percent >= 100)
                            {
                                p.engine.clear_osc_progress();
                            }
                            p.engine.clear_scraped_progress();
                            let now = Instant::now();
                            p.last_cmd_enter_at = Some(now);
                            p.last_cmd_had_prompt = !grid_line.trim().starts_with(cmd);
                            p.output_chunks_since_enter = 0;
                            p.running_command = summarize_running_command(cmd).map(|s| (s, now));
                        } else {
                            p.last_cmd_enter_at = None;
                            p.last_cmd_had_prompt = false;
                            p.output_chunks_since_enter = 0;
                            p.running_command = None;
                            p.engine.clear_scraped_progress();
                        }
                    }
                } else if bytes == b"\x03" || bytes == b"\x04" {
                    p.pending_cd_sync = None;
                    p.last_cmd_enter_at = None;
                    p.last_cmd_had_prompt = false;
                    p.output_chunks_since_enter = 0;
                    p.running_command = None;
                    p.engine.clear_scraped_progress();
                }
            }
        }
        true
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
            && let Some(tab) = self
                .tabs
                .iter_mut()
                .find(|t| t.id == tid && t.kind == TabKind::Terminal)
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
            Err(err) => {
                let status = if err.kind() == std::io::ErrorKind::NotFound {
                    "No SSH config found at ~/.ssh/config."
                } else {
                    "Could not read ~/.ssh/config. Check its permissions and format."
                };
                app.global::<Settings>().set_import_status(status.into());
                return;
            }
        };
        let imported = import_ssh_config(&content, &self.settings.active_workspace_id);
        let mut added = 0usize;
        let settings = app.global::<Settings>();
        let Ok(store) = self.store.lock() else {
            settings.set_import_status("Cannot access saved hosts. Restart and retry.".into());
            return;
        };
        for host in imported {
            if self.hosts.iter().any(|h| h.name == host.name) {
                continue;
            }
            if let Err(err) = store.upsert_host(&host) {
                tracing::error!(%err, "SSH config import stopped");
                settings.set_import_status(
                    format!("Imported {added}. Could not save the next host. Check disk space and retry.").into(),
                );
                return;
            }
            self.hosts.push(host);
            added += 1;
            self.ui_dirty = true;
        }
        let status = match added {
            0 => "No new hosts found in ~/.ssh/config.".to_owned(),
            1 => "Imported 1 host.".to_owned(),
            _ => format!("Imported {added} hosts."),
        };
        settings.set_import_status(status.into());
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

    pub fn set_bg_image(&mut self, app: &AppWindow, path: Option<&Path>) {
        self.settings.bg_image_path = path.map(|p| p.to_string_lossy().into_owned());
        self.save_settings();
        self.apply_bg_image_to_ui(app);
        for p in self.panes.values_mut() {
            p.surface.invalidate();
            p.engine.mark_dirty();
        }
        self.ui_dirty = true;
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
                        password: None,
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
                let auth_mode = ov.get_qc_auth_mode();
                let (identity_file, password) = if auth_mode == 1 {
                    let pw_s = ov.get_qc_password().to_string();
                    (None, (!pw_s.is_empty()).then_some(pw_s))
                } else {
                    let ident_s = normalize_identity_path(ov.get_qc_identity().as_str());
                    ((!ident_s.is_empty()).then_some(ident_s), None)
                };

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
                        password: password.clone(),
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

    pub fn persist_host(&mut self, host: Host) -> Result<(), &'static str> {
        self.store
            .lock()
            .map_err(|_| "Host storage is unavailable. Restart TermLedge and try again.")?
            .upsert_host(&host)
            .map_err(|err| {
                tracing::error!(%err, "Failed to save host");
                "Could not save the host. Check disk space and permissions, then retry."
            })?;
        // Sync live open panes referencing this host so tab titles, pane headers,
        // and the File Explorer header update immediately.
        for pane in self.panes.values_mut() {
            if pane.host_id.as_deref() == Some(host.id.as_str()) {
                pane.title = host.name.clone();
                pane.env_tag = host.env_tag.clone();
                pane.icon_id = host.effective_icon_id().to_string();
                if host.protocol == Protocol::Ssh {
                    pane.subtitle = format!("{}@{}", host.username, host.hostname);
                    if let Some(ref mut cfg) = pane.ssh_config {
                        cfg.host_label = host.name.clone();
                        cfg.hostname = host.hostname.clone();
                        cfg.port = host.port;
                        cfg.username = host.username.clone();
                        cfg.password = host.password.clone();
                        cfg.identity_file = host.identity_file.clone();
                    }
                }
            }
        }
        if let Some(existing) = self.hosts.iter_mut().find(|h| h.id == host.id) {
            *existing = host;
        } else {
            self.hosts.push(host);
        }
        self.ui_dirty = true;
        Ok(())
    }

    pub fn save_host_from_modal(&mut self, app: &AppWindow) {
        let ov = app.global::<Overlays>();
        if ov.get_qc_protocol() == 2 {
            return;
        }
        match self.build_host_from_modal(app) {
            Ok((host, _)) => {
                if let Err(message) = self.persist_host(host) {
                    ov.set_qc_error(message.into());
                    return;
                }
                ov.set_qc_error(String::new().into());
                ov.set_qc_password(String::new().into());
                app.global::<Shell>().set_overlay(0);
            }
            Err(err) => ov.set_qc_error(err.into()),
        }
    }

    pub fn delete_host(&mut self, host_id: &str) -> Result<(), &'static str> {
        self.store
            .lock()
            .map_err(|_| "Host storage is unavailable. Restart TermLedge and try again.")?
            .delete_host(host_id)
            .map_err(|err| {
                tracing::error!(%err, "Failed to delete host");
                "Could not delete the host. Check disk space and permissions, then retry."
            })?;
        self.spawn_stop_host_tunnels(host_id.to_string());
        self.host_tools.vnc_list_dirty = true;
        self.hosts.retain(|h| h.id != host_id);
        self.tunnels.retain(|t| t.host_id != host_id);
        self.tunnel_errors
            .retain(|tid, _| self.tunnels.iter().any(|t| &t.id == tid));
        self.ui_dirty = true;
        Ok(())
    }

    pub fn delete_host_from_modal(&mut self, app: &AppWindow, host_id: &str) {
        let ov = app.global::<Overlays>();
        if let Err(message) = self.delete_host(host_id) {
            ov.set_qc_error(message.into());
            return;
        }
        ov.set_qc_error(String::new().into());
        ov.set_qc_password(String::new().into());
        app.global::<Shell>().set_overlay(0);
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
        if should_save && let Err(message) = self.persist_host(host.clone()) {
            ov.set_qc_error(message.into());
            return;
        }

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
                self.open_ssh_pane(should_save.then_some(host.id), cfg, icon, host.env_tag, None);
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
        ov.set_qc_auth_mode(0);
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
        if let Some(ref pw) = host.password
            && !pw.is_empty()
        {
            ov.set_qc_auth_mode(1);
            ov.set_qc_password(pw.clone().into());
        } else {
            ov.set_qc_auth_mode(0);
            ov.set_qc_password(String::new().into());
        }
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

    // -----------------------------------------------------------------------
    // Phase 2: Dual-Panel File Transfer (SFTP) & Background Transfer Queue
    // -----------------------------------------------------------------------

    pub fn connected_ssh_panes(&self) -> Vec<(PaneId, String, String)> {
        let mut out: Vec<(PaneId, String, String)> = self
            .panes
            .values()
            .filter(|p| p.ssh_session.is_some() && p.conn_state == PaneConnState::Connected)
            .map(|p| (p.id, p.title.clone(), p.subtitle.clone()))
            .collect();
        out.sort_by_key(|(id, _, _)| *id);
        out
    }

    fn host_name_for_id(&self, host_id: &str) -> String {
        self.hosts
            .iter()
            .find(|h| h.id == host_id)
            .map(|h| h.name.clone())
            .unwrap_or_else(|| host_id.to_string())
    }

    pub fn find_connected_ssh_for_host(&self, host_id: &str) -> Option<Arc<SshSession>> {
        self.panes
            .values()
            .find(|p| {
                p.host_id.as_deref() == Some(host_id)
                    && p.conn_state == PaneConnState::Connected
                    && p.ssh_session.is_some()
            })
            .and_then(|p| p.ssh_session.clone())
    }

    fn persist_host_remote_dir(&mut self, host_id: &str, remote_dir: &str) {
        if let Ok(store) = self.store.lock() {
            let _ = store.update_host_last_dirs(host_id, Some(remote_dir), None);
        }
        if let Some(h) = self.hosts.iter_mut().find(|h| h.id == host_id) {
            h.last_remote_dir = Some(remote_dir.to_string());
        }
    }

    fn persist_host_local_dir(&mut self, host_id: &str, local_dir: &str) {
        if let Ok(store) = self.store.lock() {
            let _ = store.update_host_last_dirs(host_id, None, Some(local_dir));
        }
        if let Some(h) = self.hosts.iter_mut().find(|h| h.id == host_id) {
            h.last_local_dir = Some(local_dir.to_string());
        }
    }

    pub fn rebuild_transfer_queue_if_idle(&mut self) {
        if self.transfer_queue.snapshots().is_empty() {
            let queue = TransferQueue::with_handle(
                usize::from(self.settings.transfer_concurrency.max(1)),
                self.runtime.handle().clone(),
            );
            let tx = self.msg_tx.clone();
            let (wcb, wp) = self.wake_handle();
            queue.set_on_change(move || {
                let _ = tx.send(RuntimeMessage::TransferQueueUpdated);
                trigger_wake(&wcb, &wp);
            });
            self.transfer_queue = queue;
        }
    }

    pub fn refresh_local_entries(&mut self) {
        match list_local_dir(&self.ft_local_dir) {
            Ok(entries) => {
                self.ft_local_entries = entries;
            }
            Err(e) => {
                self.ft_error = Some(format!("Local folder error: {e}"));
            }
        }
    }

    pub fn open_tool_panel(&mut self, app: &AppWindow, idx: i32) {
        let shell = app.global::<Shell>();
        let current = (shell.get_overlay() == 6).then_some(self.ft_active_pane).flatten();
        match idx {
            3..=5 => self.open_host_panel(app, idx),
            0 => self.open_file_transfer(app, current),
            1 => self.open_tunnels_panel(app, false),
            _ => self.open_snippets_panel(app, false),
        }
    }

    fn transfer_target(
        preferred: Option<PaneId>,
        focused: Option<PaneId>,
        previous: Option<PaneId>,
        connected: &[(PaneId, String, String)],
    ) -> Option<PaneId> {
        [preferred, focused, previous]
            .into_iter()
            .flatten()
            .find(|pid| connected.iter().any(|(id, _, _)| id == pid))
            .or_else(|| connected.first().map(|(id, _, _)| *id))
    }

    pub fn select_tab(&mut self, tab_id: TabId) {
        let ws_id = self.settings.active_workspace_id.clone();
        let Some(tab) = self
            .tabs
            .iter()
            .find(|t| t.id == tab_id && t.workspace_id == ws_id)
        else {
            return;
        };
        // Resolve the focused split before changing the active tab to File Transfer.
        if tab.kind == TabKind::FileTransfer && self.active_tab_id() != Some(tab_id) {
            self.prepare_file_transfer(None);
        }
        self.active_tab_by_ws.insert(ws_id, tab_id);
    }

    fn prepare_file_transfer(&mut self, preferred_pane: Option<PaneId>) {
        self.refresh_local_entries();
        let connected = self.connected_ssh_panes();

        let focused = self.active_focused_pane_id();
        let target =
            Self::transfer_target(preferred_pane, focused, self.ft_active_pane, &connected)
                .or_else(|| {
                    // Keep the reconnect banner and let SftpReady resume this pane.
                    [preferred_pane, focused, self.ft_active_pane]
                        .into_iter()
                        .flatten()
                        .find(|pid| {
                            self.panes.get(pid).is_some_and(|pane| {
                                pane.ssh_config.is_some()
                                    && pane.conn_state == PaneConnState::Reconnecting
                            })
                        })
                });

        if let Some(pid) = target {
            if self.ft_active_pane != Some(pid) {
                self.ft_active_pane = Some(pid);
                self.ft_pending = None;
                self.ft_remote_entries.clear();
                self.ft_remote_dir = self.sftp_last_dirs.get(&pid).cloned().unwrap_or_default();
                self.ft_error = None;
            }
            if self.panes[&pid].conn_state == PaneConnState::Connected {
                self.ensure_sftp_for_pane(pid);
            } else {
                self.ft_connecting = false;
            }
        } else {
            self.ft_active_pane = None;
            self.ft_remote_dir.clear();
            self.ft_pending = None;
            self.ft_remote_entries.clear();
            self.ft_connecting = false;
        }
    }

    pub fn open_file_transfer(&mut self, app: &AppWindow, preferred_pane: Option<PaneId>) {
        self.prepare_file_transfer(preferred_pane);
        self.sync_file_transfer_ui(app);

        if self.settings.sftp_open_in_tab {
            let ws_id = self.settings.active_workspace_id.clone();
            let tab_id = if let Some(existing) = self
                .tabs
                .iter()
                .find(|t| t.workspace_id == ws_id && t.kind == TabKind::FileTransfer)
            {
                existing.id
            } else {
                let id = self.next_tab_id;
                self.next_tab_id += 1;
                self.tabs.push(TabState {
                    id,
                    workspace_id: ws_id.clone(),
                    kind: TabKind::FileTransfer,
                    tree: SplitTree::single(0),
                    focused_pane: 0,
                    broadcast_enabled: false,
                });
                id
            };
            self.active_tab_by_ws.insert(ws_id, tab_id);
            app.global::<Shell>().set_overlay(0);
            self.ui_dirty = true;
            self.sync_ui(app);
        } else {
            let sh = app.global::<Shell>();
            sh.set_active_tool_panel(0);
            self.sync_tunnels_ui(app);
            sh.set_overlay(6);
        }
    }

    pub fn toggle_sftp_display_mode(&mut self, app: &AppWindow) {
        self.settings.sftp_open_in_tab = !self.settings.sftp_open_in_tab;
        self.save_settings();
        app.global::<Settings>()
            .set_sftp_open_in_tab(self.settings.sftp_open_in_tab);

        if self.settings.sftp_open_in_tab {
            app.global::<Shell>().set_overlay(0);
            self.open_file_transfer(app, self.ft_active_pane);
        } else {
            let ws_id = self.settings.active_workspace_id.clone();
            let sftp_tab_ids: Vec<TabId> = self
                .tabs
                .iter()
                .filter(|t| t.workspace_id == ws_id && t.kind == TabKind::FileTransfer)
                .map(|t| t.id)
                .collect();
            for tid in sftp_tab_ids {
                self.close_tab(tid);
            }
            self.open_file_transfer(app, self.ft_active_pane);
            self.sync_ui(app);
        }
    }

    pub fn open_tunnels_panel(&mut self, app: &AppWindow, open_new_form: bool) {
        self.sync_tunnels_ui(app);
        if open_new_form {
            let tg = app.global::<Tunnels>();
            tg.set_editing_id(String::new().into());
            tg.set_form_kind(0);
            let bind_addr = if self.settings.default_bind_addr.trim().is_empty() {
                "127.0.0.1".to_string()
            } else {
                self.settings.default_bind_addr.trim().to_string()
            };
            tg.set_form_bind_addr(bind_addr.into());
            tg.set_form_bind_port("8080".into());
            tg.set_form_target_host("127.0.0.1".into());
            tg.set_form_target_port("80".into());
            tg.set_form_error(String::new().into());
            if tg.get_form_host_id().is_empty()
                && let Some(first_ssh) = self.hosts.iter().find(|h| h.protocol == Protocol::Ssh)
            {
                tg.set_form_host_id(first_ssh.id.clone().into());
            }
            tg.set_form_open(true);
        }
        let sh = app.global::<Shell>();
        sh.set_active_tool_panel(1);
        sh.set_overlay(6);
    }

    pub fn ft_select_session(&mut self, session_id: &str) {
        let Ok(pid) = session_id.trim().parse::<PaneId>() else {
            return;
        };
        if !self.panes.contains_key(&pid) {
            return;
        }
        self.ft_pending = None;
        self.ft_active_pane = Some(pid);
        self.ft_error = None;
        self.ft_remote_entries.clear();
        self.ft_remote_dir = self.sftp_last_dirs.get(&pid).cloned().unwrap_or_default();
        self.ensure_sftp_for_pane(pid);
        self.ui_dirty = true;
    }

    pub fn ensure_sftp_for_pane(&mut self, pane_id: PaneId) {
        if let Some(client) = self.sftp_clients.get(&pane_id) {
            let dir = self
                .sftp_last_dirs
                .get(&pane_id)
                .cloned()
                .unwrap_or_else(|| client.last_remote_dir());
            self.refresh_remote_list(pane_id, dir);
            return;
        }
        if self.sftp_opening.contains(&pane_id) {
            if self.ft_active_pane == Some(pane_id) {
                self.ft_connecting = true;
            }
            return;
        }
        let Some(pane) = self.panes.get_mut(&pane_id) else {
            return;
        };
        let Some(ssh) = pane.ssh_session.clone() else {
            if self.ft_active_pane == Some(pane_id) {
                self.ft_connecting = false;
            }
            return;
        };

        let initial_dir = self
            .sftp_last_dirs
            .get(&pane_id)
            .cloned()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                pane.host_id
                    .as_deref()
                    .and_then(|hid| self.hosts.iter().find(|h| h.id == hid))
                    .map(|h| SftpClient::initial_dir_for_host(h).to_string())
            })
            .unwrap_or_else(|| ".".to_string());

        let request = uuid::Uuid::new_v4();
        pane.remote_request = Some(request);
        self.sftp_opening.insert(pane_id);
        if self.ft_active_pane == Some(pane_id) {
            self.ft_connecting = true;
            self.ft_error = None;
        }

        let msg_tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            let handle = ssh.handle();
            let outcome = async {
                let stream = open_sftp_stream(&handle)
                    .await
                    .map_err(|e| format!("Failed to open SFTP subsystem: {e}"))?;
                let client = SftpClient::from_stream(stream)
                    .await
                    .map_err(|e| format!("SFTP initialization failed: {e}"))?;
                let home = client.last_remote_dir();
                let (path, entries) = match client.list_dir(&initial_dir).await {
                    Ok(res) => res,
                    Err(_) if initial_dir != "." => client
                        .list_dir(".")
                        .await
                        .map_err(|e| format!("Failed to list remote folder: {e}"))?,
                    Err(e) => return Err(format!("Failed to list remote folder: {e}")),
                };
                Ok::<_, String>((client, home, path, entries))
            }
            .await;

            match outcome {
                Ok((client, home, path, entries)) => {
                    let _ = msg_tx.send(RuntimeMessage::SftpReady {
                        pane_id,
                        request,
                        home,
                        client,
                        path,
                        entries,
                    });
                }
                Err(error) => {
                    let _ = msg_tx.send(RuntimeMessage::SftpListed {
                        pane_id, request, result: Err(error), silent: false,
                    });
                }
            }
            trigger_wake(&wake_cb, &wake_pending);
        });
    }

    fn refresh_remote_list(&mut self, pane_id: PaneId, path: String) {
        if self.panes.get(&pane_id).is_some_and(|pane| pane.remote_request.is_none()) {
            self.spawn_remote_list(pane_id, path);
        }
    }

    fn spawn_remote_list(&mut self, pane_id: PaneId, path: String) {
        self.spawn_remote_list_inner(pane_id, path, false);
    }

    fn spawn_remote_list_inner(&mut self, pane_id: PaneId, path: String, silent: bool) {
        let Some(client) = self.sftp_clients.get(&pane_id).cloned() else {
            return;
        };
        let Some(pane) = self.panes.get_mut(&pane_id) else { return };
        let request = uuid::Uuid::new_v4();
        pane.remote_request = Some(request);
        if !silent && let Some(cwd) = pane.pending_remote_cwd.take() {
            // Browsing supersedes the listing, but the terminal still changed folders.
            pane.accept_cwd(cwd, &mut self.explorer_prev_dirs);
        }
        if !silent && self.ft_active_pane == Some(pane_id) {
            self.ft_connecting = true;
        }
        let msg_tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            let target = if path.trim().is_empty() {
                ".".to_string()
            } else {
                path
            };
            let result = client.list_dir(&target).await
                .map_err(|e| format!("Remote list failed: {e}"));
            let _ = msg_tx.send(RuntimeMessage::SftpListed {
                pane_id, request, result, silent,
            });
            trigger_wake(&wake_cb, &wake_pending);
        });
    }

    /// Resolves a standalone `cd` target captured by the smart filter and silently syncs the
    /// pane's File Explorer directory (never flashes an error if the directory does not exist).
    pub fn apply_smart_cd_target(&mut self, pane_id: PaneId, target: &SmartCdTarget) {
        let Some(pane) = self.panes.get(&pane_id) else {
            return;
        };
        if pane.engine.osc7_seen() || pane.engine.is_alt_screen() {
            return;
        }
        let is_remote = pane.ssh_config.is_some();
        let shell = pane.pending_remote_cwd.as_ref().or(pane.shell_cwd.as_ref());
        let current_dir = if let Some(cwd) = shell {
            cwd.path.clone()
        } else if is_remote {
            self.explorer_remote_dirs.get(&pane_id)
                .or_else(|| self.sftp_last_dirs.get(&pane_id))
                .cloned()
                .unwrap_or_default()
        } else {
            self.explorer_local_dirs
                .get(&pane_id)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| {
                    resolve_default_local_dir(&self.settings.default_local_dir)
                        .to_string_lossy()
                        .into_owned()
                })
        };
        let home_dir = if is_remote {
            self.explorer_home_dirs.get(&pane_id).cloned()
        } else {
            dirs::home_dir().map(|p| p.to_string_lossy().into_owned())
        };
        let prev_dir = shell.and_then(|cwd| cwd.previous.as_ref())
            .or_else(|| self.explorer_prev_dirs.get(&pane_id));

        if let Some(resolved) = resolve_smart_cd_path(
            target,
            &current_dir,
            home_dir.as_deref(),
            prev_dir.map(String::as_str),
        ) {
            self.apply_terminal_cwd_sync(pane_id, &resolved);
        }
    }

    /// Silently syncs a pane's File Explorer directory to `raw_path` reported by the terminal
    /// (via OSC 7 / 9;9 / 1337 or the smart standalone-`cd` filter).
    pub fn apply_terminal_cwd_sync(&mut self, pane_id: PaneId, raw_path: &str) {
        if raw_path.is_empty() || raw_path.chars().any(|c| c.is_control()) {
            return;
        }
        let Some(pane) = self.panes.get_mut(&pane_id) else { return };
        if pane.ssh_config.is_some() {
            let next = normalize_remote_path(raw_path);
            let current = self.explorer_remote_dirs.get(&pane_id);
            if pane.pending_remote_cwd.as_ref().is_some_and(|cwd| cwd.path == next) {
                return;
            }
            let cwd = pane.next_cwd(next.clone(), current.map(String::as_str));
            if !self.settings.explorer_follow_cwd {
                if pane.pending_remote_cwd.take().is_some() && self.sftp_clients.contains_key(&pane_id) {
                    pane.remote_request = None;
                }
                pane.shell_cwd = Some(cwd);
                return;
            }
            if pane.remote_request.is_none() && current == Some(&next)
                && self.sftp_clients.contains_key(&pane_id)
            {
                pane.accept_cwd(cwd, &mut self.explorer_prev_dirs);
                return;
            }
            pane.pending_remote_cwd = Some(cwd);
            if self.sftp_clients.contains_key(&pane_id) {
                self.spawn_remote_list_inner(pane_id, next, true);
            }
            return;
        }

        let expanded = expand_local_tilde(raw_path);
        let candidate = if expanded.is_absolute() {
            normalize_local_path(&expanded)
        } else {
            let base = self
                .explorer_local_dirs
                .get(&pane_id)
                .cloned()
                .unwrap_or_else(|| resolve_default_local_dir(&self.settings.default_local_dir));
            normalize_local_path(&base.join(expanded))
        };
        if !candidate.is_dir() {
            return;
        }
        let prior = self.explorer_local_dirs.get(&pane_id).map(|p| p.to_string_lossy());
        let cwd = pane.next_cwd(candidate.to_string_lossy().into_owned(), prior.as_deref());
        if !self.settings.explorer_follow_cwd {
            pane.shell_cwd = Some(cwd);
            return;
        }
        let canon = clean_local_path(std::fs::canonicalize(&candidate).unwrap_or(candidate));
        if self.explorer_local_dirs.get(&pane_id) == Some(&canon) {
            pane.accept_cwd(cwd, &mut self.explorer_prev_dirs);
            return;
        }
        if let Ok(entries) = list_local_dir(&canon) {
            pane.accept_cwd(cwd, &mut self.explorer_prev_dirs);
            self.explorer_local_dirs.insert(pane_id, canon);
            self.explorer_local_entries.insert(pane_id, entries);
            self.explorer_error.remove(&pane_id);
            self.ui_dirty = true;
        }
    }

    /// Applies native OS window backdrop blur (macOS `CGSSetWindowBackgroundBlurRadius`,
    /// Windows 11 DWM Acrylic `DWMSBT_TRANSIENTWINDOW` + `DwmExtendFrameIntoClientArea`,
    /// Wayland/Linux blur via winit `Window::set_blur`) whenever blur, opacity, or theme changes.
    pub fn sync_window_blur(&mut self, app: &AppWindow) {
        let want_blur = self.settings.window_blur && self.settings.window_opacity < 0.999;
        let is_dark = self.effective_is_dark();
        let target_state = (want_blur, is_dark);
        if self.last_applied_blur == Some(target_state) {
            return;
        }
        let applied = app
            .window()
            .with_winit_window(|winit_win| {
                #[cfg(target_os = "windows")]
                {
                    apply_windows_backdrop_blur(winit_win, want_blur, is_dark);
                }
                #[cfg(not(target_os = "windows"))]
                {
                    let _ = is_dark;
                    winit_win.set_blur(want_blur);
                }
            })
            .is_some();
        if applied {
            self.last_applied_blur = Some(target_state);
        }
    }

    pub fn effective_pane_progress(&self, pane_id: PaneId, now: Instant) -> (i32, f32) {
        let Some(pane) = self.panes.get(&pane_id) else {
            return (0, 0.0);
        };
        compute_pane_progress(pane, &self.settings, now)
    }

    fn aggregate_tab_progress(&self, tab: &TabState, now: Instant) -> (i32, f32) {
        if !self.settings.show_terminal_progress {
            return (0, 0.0);
        }
        let focused = self.effective_pane_progress(tab.focused_pane, now);
        if focused.0 != 0 {
            return focused;
        }
        let rank = |state: i32| -> u8 {
            match state {
                5 => 6, // question waiting for user input
                6 => 5, // error slow wave needs attention
                2 => 4, // OSC 9;4 error
                1 => 3, // normal determinate
                4 => 2, // paused
                3 => 1, // busy bounce
                _ => 0,
            }
        };
        let mut best = (0, 0.0f32);
        for pid in tab.tree.pane_ids() {
            let p = self.effective_pane_progress(pid, now);
            if rank(p.0) > rank(best.0) {
                best = p;
            }
        }
        best
    }

    pub fn ft_navigate_local(&mut self, target: &str) {
        self.ft_pending = None;
        let next = if target.is_empty() {
            self.ft_local_dir.clone()
        } else if target == ".." {
            self.ft_local_dir
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.ft_local_dir.clone())
        } else {
            let expanded = expand_local_tilde(target);
            if expanded.is_absolute() {
                normalize_local_path(&expanded)
            } else {
                normalize_local_path(&self.ft_local_dir.join(expanded))
            }
        };

        match list_local_dir(&next) {
            Ok(entries) => {
                let canon = clean_local_path(std::fs::canonicalize(&next).unwrap_or(next));
                self.ft_local_dir = canon.clone();
                self.ft_local_entries = entries;
                self.ft_error = None;
                if let Some(pid) = self.ft_active_pane
                    && let Some(hid) = self.panes.get(&pid).and_then(|p| p.host_id.clone())
                {
                    self.persist_host_local_dir(&hid, &canon.to_string_lossy());
                }
            }
            Err(e) => {
                self.ft_error = Some(format!("Cannot open local folder: {e}"));
            }
        }
        self.ui_dirty = true;
    }

    pub fn ft_navigate_remote(&mut self, target: &str) {
        self.ft_pending = None;
        let Some(pid) = self.ft_active_pane else {
            return;
        };
        if !self.sftp_clients.contains_key(&pid) {
            self.ensure_sftp_for_pane(pid);
            return;
        }
        let next = if target.is_empty() {
            if self.ft_remote_dir.is_empty() {
                ".".to_string()
            } else {
                self.ft_remote_dir.clone()
            }
        } else if target == ".." {
            parent_remote_path(&self.ft_remote_dir).unwrap_or_else(|| "/".to_string())
        } else if target == "~" {
            ".".to_string()
        } else if target.starts_with('/') {
            normalize_remote_path(target)
        } else {
            join_remote_path(&self.ft_remote_dir, target)
        };
        self.ft_error = None;
        self.spawn_remote_list(pid, next);
        self.ui_dirty = true;
    }

    pub fn ft_refresh(&mut self) {
        self.ft_error = None;
        self.refresh_local_entries();
        if let Some(pid) = self.ft_active_pane {
            if self.sftp_clients.contains_key(&pid) {
                let dir = if self.ft_remote_dir.is_empty() {
                    ".".to_string()
                } else {
                    self.ft_remote_dir.clone()
                };
                self.refresh_remote_list(pid, dir);
            } else {
                self.ensure_sftp_for_pane(pid);
            }
        }
        self.ui_dirty = true;
    }

    pub fn ft_upload_file(&mut self, local_path: &str) {
        self.ft_transfer(TransferDirection::Upload, local_path);
    }

    pub fn ft_download_file(&mut self, remote_path: &str) {
        self.ft_transfer(TransferDirection::Download, remote_path);
    }

    fn ft_transfer(&mut self, direction: TransferDirection, source: &str) {
        if self.ft_pending.is_some() || source.is_empty() {
            return;
        }
        let Some(client) = self.ft_active_pane.and_then(|pid| self.sftp_clients.get(&pid)) else {
            self.ft_error = Some("Select a connected SSH session first".into());
            return;
        };
        if self.ft_connecting || self.ft_remote_dir.is_empty() {
            self.ft_error = Some("Wait for the remote folder to load".into());
            return;
        }
        let entries = match direction {
            TransferDirection::Upload => &self.ft_local_entries,
            TransferDirection::Download => &self.ft_remote_entries,
        };
        let Some(entry) = entries.iter().find(|e| e.path == source && !e.is_dir) else {
            self.ft_error = Some("Select a file in the current folder".into());
            return;
        };
        let (local_path, remote_path) = match direction {
            TransferDirection::Upload => (
                PathBuf::from(source),
                join_remote_path(&self.ft_remote_dir, &entry.name),
            ),
            TransferDirection::Download => {
                let name = entry.name.as_str();
                if Path::new(name).file_name() != Some(std::ffi::OsStr::new(name))
                    || (cfg!(windows) && name.contains(':'))
                {
                    self.ft_error = Some("This file name is not valid on this computer".into());
                    return;
                }
                (self.ft_local_dir.join(name), source.to_owned())
            }
        };
        let request = TransferRequest {
            client: client.clone(),
            direction,
            local_path,
            remote_path,
        };
        self.ft_check_destination(request, false);
    }

    fn ft_check_destination(&mut self, mut request: TransferRequest, keep_both: bool) {
        let id = uuid::Uuid::new_v4();
        self.ft_pending = Some(FtPending::Checking(id));
        self.ft_error = None;
        let tx = self.msg_tx.clone();
        let queue = self.transfer_queue.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            let result = request
                .prepare(&queue, keep_both)
                .await
                .map_err(|e| format!("Cannot check the destination: {e}"));
            let _ = tx.send(RuntimeMessage::FtDestinationChecked { id, request, result });
            trigger_wake(&wake_cb, &wake_pending);
        });
    }

    pub fn ft_resolve_conflict(&mut self, action: &str) {
        let Some(FtPending::Conflict(request, existing)) = self.ft_pending.take() else {
            return;
        };
        match action {
            "replace" if existing == Destination::File => {
                self.transfer_queue.enqueue(request, true);
            }
            "keep-both" => self.ft_check_destination(request, true),
            _ => {}
        }
    }

    pub fn ft_sync_pending(&self, app: &AppWindow) {
        let ft = app.global::<FileTransfer>();
        ft.set_checking_destination(matches!(self.ft_pending, Some(FtPending::Checking(_))));
        if let Some(FtPending::Conflict(request, existing)) = &self.ft_pending {
            ft.set_conflict_remote(request.direction == TransferDirection::Upload);
            ft.set_conflict_folder(*existing == Destination::Folder);
            ft.set_conflict_name(request.destination_name().into());
        } else {
            ft.set_conflict_name(SharedString::default());
        }
    }

    pub fn ft_edit_remote_file(&mut self, remote_path_str: &str) {
        if remote_path_str.is_empty() {
            return;
        }
        let Some(pid) = self.ft_active_pane else {
            return;
        };
        let Some(client) = self.sftp_clients.get(&pid).cloned() else {
            self.ft_error = Some("SFTP session is not ready yet".to_string());
            self.ui_dirty = true;
            return;
        };
        let Some(mgr) = self.remote_edit.clone() else {
            self.ft_error = Some("Remote file editor is unavailable".to_string());
            self.ui_dirty = true;
            return;
        };

        let remote_path = remote_path_str.to_string();
        let session_id = pid.to_string();
        let msg_tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            if let Err(e) = mgr.open_remote_file(session_id, client, remote_path).await {
                let _ = msg_tx.send(RuntimeMessage::SftpError {
                    pane_id: pid,
                    error: format!("Failed to open remote file: {e}"),
                });
                trigger_wake(&wake_cb, &wake_pending);
            }
        });
        self.ft_error = None;
        self.ui_dirty = true;
    }

    pub fn ft_create_dir(&mut self, is_remote: bool, name: &str) {
        if name.is_empty() {
            return;
        }
        if !is_remote {
            let target = self.ft_local_dir.join(name);
            match local_mkdir(&target) {
                Ok(()) => {
                    self.ft_error = None;
                    self.refresh_local_entries();
                }
                Err(e) => {
                    self.ft_error = Some(format!("Create folder failed: {e}"));
                }
            }
            self.ui_dirty = true;
            return;
        }

        let Some(pid) = self.ft_active_pane else {
            return;
        };
        let Some(client) = self.sftp_clients.get(&pid).cloned() else {
            return;
        };
        let remote_dir = if self.ft_remote_dir.is_empty() {
            client.last_remote_dir()
        } else {
            self.ft_remote_dir.clone()
        };
        let dest = join_remote_path(&remote_dir, name);
        let msg_tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            let error = client
                .mkdir(&dest)
                .await
                .err()
                .map(|e| format!("Create remote folder failed: {e}"));
            let _ = msg_tx.send(RuntimeMessage::SftpOpDone {
                pane_id: pid,
                refresh_remote: error.is_none(),
                error,
            });
            trigger_wake(&wake_cb, &wake_pending);
        });
    }

    pub fn ft_rename_entry(&mut self, is_remote: bool, old_path: &str, new_name: &str) {
        if old_path.is_empty() || new_name.is_empty() {
            return;
        }
        if new_name.contains('/') || new_name.contains('\\') {
            self.ft_error = Some("Name cannot contain path separators".to_string());
            self.ui_dirty = true;
            return;
        }
        if !is_remote {
            let old = PathBuf::from(old_path);
            let parent = old
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.ft_local_dir.clone());
            let new_path = parent.join(new_name);
            match local_rename(&old, &new_path) {
                Ok(()) => {
                    self.ft_error = None;
                    self.refresh_local_entries();
                }
                Err(e) => {
                    self.ft_error = Some(format!("Rename failed: {e}"));
                }
            }
            self.ui_dirty = true;
            return;
        }

        let Some(pid) = self.ft_active_pane else {
            return;
        };
        let Some(client) = self.sftp_clients.get(&pid).cloned() else {
            return;
        };
        let parent = parent_remote_path(old_path).unwrap_or_else(|| self.ft_remote_dir.clone());
        let new_path = join_remote_path(&parent, new_name);
        let old_owned = old_path.to_string();
        let msg_tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            let error = client
                .rename(&old_owned, &new_path)
                .await
                .err()
                .map(|e| format!("Remote rename failed: {e}"));
            let _ = msg_tx.send(RuntimeMessage::SftpOpDone {
                pane_id: pid,
                refresh_remote: error.is_none(),
                error,
            });
            trigger_wake(&wake_cb, &wake_pending);
        });
    }

    pub fn ft_delete_entry(&mut self, is_remote: bool, path: &str) {
        if path.is_empty() {
            return;
        }
        if !is_remote {
            match local_delete(Path::new(path)) {
                Ok(()) => {
                    self.ft_error = None;
                    self.refresh_local_entries();
                }
                Err(e) => {
                    self.ft_error = Some(format!("Delete failed: {e}"));
                }
            }
            self.ui_dirty = true;
            return;
        }

        let Some(pid) = self.ft_active_pane else {
            return;
        };
        let Some(client) = self.sftp_clients.get(&pid).cloned() else {
            return;
        };
        let cached_is_dir = self
            .ft_remote_entries
            .iter()
            .find(|e| e.path == path)
            .map(|e| e.is_dir);
        let path_owned = path.to_string();
        let msg_tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            let is_dir = match cached_is_dir {
                Some(b) => b,
                None => client
                    .metadata(&path_owned)
                    .await
                    .map(|m| m.is_dir)
                    .unwrap_or(false),
            };
            let error = client
                .delete(&path_owned, is_dir)
                .await
                .err()
                .map(|e| format!("Remote delete failed: {e}"));
            let _ = msg_tx.send(RuntimeMessage::SftpOpDone {
                pane_id: pid,
                refresh_remote: error.is_none(),
                error,
            });
            trigger_wake(&wake_cb, &wake_pending);
        });
    }

    pub fn ft_pause_transfer(&mut self, id: &str) {
        self.transfer_queue.pause(id);
        self.ui_dirty = true;
    }

    pub fn ft_resume_transfer(&mut self, id: &str) {
        self.transfer_queue.resume(id);
        self.ui_dirty = true;
    }

    pub fn ft_cancel_transfer(&mut self, id: &str) {
        self.transfer_queue.cancel(id);
        self.ui_dirty = true;
    }

    pub fn ft_clear_completed_transfers(&mut self) {
        self.transfer_queue.clear_completed();
        self.ui_dirty = true;
    }

    pub fn sync_file_transfer_ui(&self, app: &AppWindow) {
        let ft = app.global::<FileTransfer>();
        let sessions: Vec<HostOption> = self
            .connected_ssh_panes()
            .into_iter()
            .map(|(pid, label, _)| HostOption {
                id: pid.to_string().into(),
                label: label.into(),
            })
            .collect();
        ft.set_sessions(ModelRc::new(VecModel::from(sessions)));
        let session_id = self
            .ft_active_pane
            .map(|id| id.to_string())
            .unwrap_or_default();
        if ft.get_active_session_id().as_str() != session_id {
            ft.set_selected_remote_path(String::new().into());
            ft.set_active_session_id(session_id.into());
        }
        ft.set_local_path(self.ft_local_dir.to_string_lossy().into_owned().into());
        ft.set_remote_path(self.ft_remote_dir.clone().into());

        let local_items: Vec<FileEntry> = self
            .ft_local_entries
            .iter()
            .map(|e| FileEntry {
                name: e.name.clone().into(),
                path: e.path.clone().into(),
                is_dir: e.is_dir,
                size_text: if e.is_dir {
                    String::new().into()
                } else {
                    format_size(e.size).into()
                },
                modified: format_timestamp(e.modified_ts).into(),
                permissions: e.permissions.clone().into(),
                editing: false,
            })
            .collect();
        ft.set_local_entries(ModelRc::new(VecModel::from(local_items)));

        let editing_paths: HashSet<String> = self
            .remote_edit
            .as_ref()
            .and_then(|mgr| {
                self.ft_active_pane
                    .map(|pid| mgr.editing_remote_paths(&pid.to_string()))
            })
            .unwrap_or_default();

        let remote_items: Vec<FileEntry> = self
            .ft_remote_entries
            .iter()
            .map(|e| FileEntry {
                name: e.name.clone().into(),
                path: e.path.clone().into(),
                is_dir: e.is_dir,
                size_text: if e.is_dir {
                    String::new().into()
                } else {
                    format_size(e.size).into()
                },
                modified: format_timestamp(e.modified_ts).into(),
                permissions: e.permissions.clone().into(),
                editing: editing_paths.contains(&e.path),
            })
            .collect();
        ft.set_remote_entries(ModelRc::new(VecModel::from(remote_items)));

        ft.set_connecting(self.ft_connecting);
        self.ft_sync_pending(app);
        ft.set_reconnecting(
            self.ft_active_pane
                .and_then(|pid| self.panes.get(&pid))
                .is_some_and(|pane| pane.conn_state == PaneConnState::Reconnecting),
        );
        ft.set_status_error(self.ft_error.clone().unwrap_or_default().into());

        let snaps = self.transfer_queue.snapshots();
        let mut active_n = 0usize;
        let mut paused_n = 0usize;
        let mut done_n = 0usize;
        let transfer_items: Vec<TransferItem> = snaps
            .iter()
            .map(|s| {
                let status_i = match s.status {
                    TransferStatus::Active => {
                        active_n += 1;
                        0
                    }
                    TransferStatus::Paused => {
                        paused_n += 1;
                        1
                    }
                    TransferStatus::Queued => 2,
                    TransferStatus::Done => {
                        done_n += 1;
                        3
                    }
                    TransferStatus::Error => 4,
                };
                let progress = if s.total > 0 {
                    (s.transferred as f32 / s.total as f32).clamp(0.0, 1.0)
                } else if s.status == TransferStatus::Done {
                    1.0
                } else {
                    0.0
                };
                let speed_text = if s.status == TransferStatus::Active && s.bytes_per_sec > 0.0 {
                    format_speed(s.bytes_per_sec)
                } else {
                    String::new()
                };
                let size_text = if s.total > 0 && s.status != TransferStatus::Done {
                    format!("{} / {}", format_size(s.transferred), format_size(s.total))
                } else {
                    format_size(s.total.max(s.transferred))
                };
                TransferItem {
                    id: s.id.clone().into(),
                    filename: s.filename.clone().into(),
                    direction: match s.direction {
                        TransferDirection::Upload => 0,
                        TransferDirection::Download => 1,
                    },
                    progress,
                    speed_text: speed_text.into(),
                    size_text: size_text.into(),
                    status: status_i,
                    error: s.error.clone().unwrap_or_default().into(),
                }
            })
            .collect();

        let summary = if active_n > 0 {
            format!("{active_n} active")
        } else if paused_n > 0 {
            format!("{paused_n} paused")
        } else if done_n > 0 && done_n == snaps.len() {
            format!("{done_n} completed")
        } else if !snaps.is_empty() {
            format!("{} transfers", snaps.len())
        } else {
            String::new()
        };

        ft.set_transfers(ModelRc::new(VecModel::from(transfer_items)));
        ft.set_active_transfer_count(active_n as i32);
        ft.set_transfer_summary(summary.into());
    }

    // -----------------------------------------------------------------------
    // Phase 2: Per-Host Port Forwarding Tunnels (-L / -R / -D)
    // -----------------------------------------------------------------------

    fn spawn_start_tunnel(&self, tunnel: TunnelConfig, ssh: Arc<SshSession>) {
        let mgr = self.tunnel_manager.clone();
        let msg_tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            let tid = tunnel.id.clone();
            let err = mgr
                .start_tunnel(&tunnel, ssh.handle(), ssh.remote_forwards())
                .await
                .err()
                .map(|e| e.to_string());
            let _ = msg_tx.send(RuntimeMessage::TunnelStateChanged {
                tunnel_id: Some(tid),
                error: err,
            });
            trigger_wake(&wake_cb, &wake_pending);
        });
    }

    fn spawn_start_host_tunnels(&self, tunnels: Vec<TunnelConfig>, ssh: Arc<SshSession>) {
        let mgr = self.tunnel_manager.clone();
        let msg_tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            let results = mgr
                .start_host_tunnels(&tunnels, ssh.handle(), ssh.remote_forwards())
                .await;
            for (tid, res) in results {
                let _ = msg_tx.send(RuntimeMessage::TunnelStateChanged {
                    tunnel_id: Some(tid),
                    error: res.err().map(|e| e.to_string()),
                });
            }
            trigger_wake(&wake_cb, &wake_pending);
        });
    }

    fn spawn_stop_tunnel(&self, tunnel_id: String) {
        let mgr = self.tunnel_manager.clone();
        let msg_tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            mgr.stop_tunnel(&tunnel_id).await;
            let _ = msg_tx.send(RuntimeMessage::TunnelStateChanged {
                tunnel_id: Some(tunnel_id),
                error: None,
            });
            trigger_wake(&wake_cb, &wake_pending);
        });
    }

    fn spawn_stop_host_tunnels(&self, host_id: String) {
        let mgr = self.tunnel_manager.clone();
        let msg_tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            mgr.stop_host_tunnels(&host_id).await;
            let _ = msg_tx.send(RuntimeMessage::TunnelStateChanged {
                tunnel_id: None,
                error: None,
            });
            trigger_wake(&wake_cb, &wake_pending);
        });
    }

    pub fn toggle_tunnel(&mut self, tunnel_id: &str, on: bool) {
        let Some(idx) = self.tunnels.iter().position(|t| t.id == tunnel_id) else {
            return;
        };
        self.tunnels[idx].enabled = on;
        let cfg = self.tunnels[idx].clone();
        if let Ok(store) = self.store.lock() {
            let _ = store.upsert_tunnel(&cfg);
        }

        if !on {
            self.tunnel_errors.remove(tunnel_id);
            self.spawn_stop_tunnel(cfg.id);
        } else if let Some(ssh) = self.find_connected_ssh_for_host(&cfg.host_id) {
            self.tunnel_errors.remove(tunnel_id);
            self.spawn_start_tunnel(cfg, ssh);
        } else {
            let host_name = self.host_name_for_id(&cfg.host_id);
            self.tunnel_errors.insert(
                cfg.id,
                format!("Connect to {host_name} first to start this tunnel"),
            );
        }
        self.ui_dirty = true;
    }

    pub fn toggle_host_tunnels(&mut self, host_id: &str, on: bool) {
        let mut affected = Vec::new();
        for t in &mut self.tunnels {
            if t.host_id == host_id {
                t.enabled = on;
                affected.push(t.clone());
            }
        }
        if affected.is_empty() {
            return;
        }
        if let Ok(store) = self.store.lock() {
            for t in &affected {
                let _ = store.upsert_tunnel(t);
            }
        }

        if !on {
            for t in &affected {
                self.tunnel_errors.remove(&t.id);
            }
            self.spawn_stop_host_tunnels(host_id.to_string());
        } else if let Some(ssh) = self.find_connected_ssh_for_host(host_id) {
            for t in &affected {
                self.tunnel_errors.remove(&t.id);
            }
            self.spawn_start_host_tunnels(affected, ssh);
        } else {
            let host_name = self.host_name_for_id(host_id);
            let msg = format!("Connect to {host_name} first to start this tunnel");
            for t in affected {
                self.tunnel_errors.insert(t.id, msg.clone());
            }
        }
        self.ui_dirty = true;
    }

    pub fn save_tunnel_from_modal(&mut self, app: &AppWindow) {
        let tg = app.global::<Tunnels>();
        let editing_id = tg.get_editing_id().trim().to_string();
        let host_id = tg.get_form_host_id().trim().to_string();
        if host_id.is_empty()
            || !self
                .hosts
                .iter()
                .any(|h| h.id == host_id && h.protocol == Protocol::Ssh)
        {
            tg.set_form_error("Choose a saved SSH host".into());
            return;
        }

        let kind = match tg.get_form_kind() {
            1 => TunnelKind::Remote,
            2 => TunnelKind::Dynamic,
            _ => TunnelKind::Local,
        };

        let raw_bind = tg.get_form_bind_addr().trim().to_string();
        let bind_addr = if raw_bind.is_empty() {
            if self.settings.default_bind_addr.trim().is_empty() {
                "127.0.0.1".to_string()
            } else {
                self.settings.default_bind_addr.trim().to_string()
            }
        } else {
            raw_bind
        };

        let bind_port_str = tg.get_form_bind_port().trim().to_string();
        let Ok(bind_port) = bind_port_str.parse::<u16>() else {
            tg.set_form_error("Bind port must be between 1 and 65535".into());
            return;
        };
        if bind_port == 0 {
            tg.set_form_error("Bind port must be between 1 and 65535".into());
            return;
        }

        let (target_host, target_port) = if kind == TunnelKind::Dynamic {
            (String::new(), 0)
        } else {
            let th = tg.get_form_target_host().trim().to_string();
            if th.is_empty() {
                tg.set_form_error("Target host is required".into());
                return;
            }
            let tp_str = tg.get_form_target_port().trim().to_string();
            let Ok(tp) = tp_str.parse::<u16>() else {
                tg.set_form_error("Target port must be between 1 and 65535".into());
                return;
            };
            if tp == 0 {
                tg.set_form_error("Target port must be between 1 and 65535".into());
                return;
            }
            (th, tp)
        };

        let existing = if editing_id.is_empty() {
            None
        } else {
            self.tunnels.iter().find(|t| t.id == editing_id).cloned()
        };
        let id = if editing_id.is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            editing_id
        };
        let enabled = existing.as_ref().map(|t| t.enabled).unwrap_or(false);

        let cfg = TunnelConfig {
            updated_at_us: 0,
            id: id.clone(),
            host_id: host_id.clone(),
            kind,
            bind_addr,
            bind_port,
            target_host,
            target_port,
            enabled,
        };

        if let Ok(store) = self.store.lock()
            && let Err(e) = store.upsert_tunnel(&cfg)
        {
            tg.set_form_error(format!("Failed to save tunnel: {e}").into());
            return;
        }

        if let Some(slot) = self.tunnels.iter_mut().find(|t| t.id == id) {
            *slot = cfg.clone();
        } else {
            self.tunnels.push(cfg.clone());
        }
        self.tunnel_errors.remove(&id);

        if cfg.enabled {
            if let Some(ssh) = self.find_connected_ssh_for_host(&host_id) {
                self.spawn_start_tunnel(cfg, ssh);
            } else {
                self.spawn_stop_tunnel(id);
            }
        }

        tg.set_form_error(String::new().into());
        tg.set_editing_id(String::new().into());
        tg.set_form_open(false);
        self.ui_dirty = true;
    }

    pub fn delete_tunnel(&mut self, tunnel_id: &str) {
        if let Err(err) = self
            .store
            .lock()
            .expect("store lock")
            .delete_tunnel(tunnel_id)
        {
            tracing::error!(%err, "Failed to delete tunnel");
            return;
        }
        self.spawn_stop_tunnel(tunnel_id.to_string());
        self.tunnels.retain(|t| t.id != tunnel_id);
        self.tunnel_errors.remove(tunnel_id);
        self.ui_dirty = true;
    }

    pub fn sync_tunnels_ui(&self, app: &AppWindow) {
        let tg = app.global::<Tunnels>();
        let host_options: Vec<HostOption> = self
            .hosts
            .iter()
            .filter(|h| h.protocol == Protocol::Ssh)
            .map(|h| HostOption {
                id: h.id.clone().into(),
                label: h.name.clone().into(),
            })
            .collect();
        tg.set_hosts(ModelRc::new(VecModel::from(host_options)));

        let mut items: Vec<(String, String, u16, String, TunnelItem)> = self
            .tunnels
            .iter()
            .map(|t| {
                let host_name = self.host_name_for_id(&t.host_id);
                let status = self.tunnel_manager.status(&t.id);
                let error = self
                    .tunnel_errors
                    .get(&t.id)
                    .cloned()
                    .or(status.last_error)
                    .unwrap_or_default();
                let item = TunnelItem {
                    id: t.id.clone().into(),
                    host_id: t.host_id.clone().into(),
                    host_name: host_name.clone().into(),
                    kind: match t.kind {
                        TunnelKind::Local => 0,
                        TunnelKind::Remote => 1,
                        TunnelKind::Dynamic => 2,
                    },
                    bind_addr: t.bind_addr.clone().into(),
                    bind_port: i32::from(t.bind_port),
                    target_host: t.target_host.clone().into(),
                    target_port: i32::from(t.target_port),
                    enabled: t.enabled,
                    active: status.active,
                    active_conns: status.active_connections as i32,
                    error: error.into(),
                };
                (
                    host_name.to_ascii_lowercase(),
                    t.host_id.clone(),
                    t.bind_port,
                    t.id.clone(),
                    item,
                )
            })
            .collect();

        // Sort so each host's tunnels are strictly adjacent (UI renders HostHeading on host_id change).
        items.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.3.cmp(&b.3))
        });

        let sorted: Vec<TunnelItem> = items.into_iter().map(|(_, _, _, _, item)| item).collect();
        tg.set_items(ModelRc::new(VecModel::from(sorted)));
    }

    // -----------------------------------------------------------------------
    // Phase 3: Session Logging, Mouse Selection / Clipboard, Broadcast, Snippets, Vault
    // -----------------------------------------------------------------------

    pub fn active_focused_pane_id(&self) -> Option<PaneId> {
        self.active_tab_id()
            .and_then(|tid| {
                self.tabs
                    .iter()
                    .find(|t| t.id == tid && t.kind == TabKind::Terminal)
            })
            .map(|t| t.focused_pane)
    }

    /// Toggles session output logging on `pane_id`.
    /// Returns `Some(path)` when logging is started, or `None` when stopped or failed.
    pub fn toggle_session_log(
        &mut self,
        pane_id: PaneId,
        custom_path: Option<PathBuf>,
    ) -> Option<PathBuf> {
        let pane = self.panes.get(&pane_id)?;
        if pane.engine.is_logging() {
            pane.engine.disable_session_log();
            self.ui_dirty = true;
            return None;
        }
        let path = custom_path.unwrap_or_else(|| default_session_log_path(&pane.title));
        match pane.engine.enable_session_log(&path) {
            Ok(()) => {
                self.ui_dirty = true;
                Some(path)
            }
            Err(e) => {
                tracing::warn!("Failed to start session log at {}: {e}", path.display());
                None
            }
        }
    }

    /// Returns all panes that should receive input targeted at `pane_id`:
    /// all panes in the containing tab when broadcast is enabled, or just `[pane_id]`.
    pub fn target_panes_for_input(&self, pane_id: PaneId) -> Vec<PaneId> {
        if let Some(tab) = self
            .tabs
            .iter()
            .find(|t| t.kind == TabKind::Terminal && t.tree.pane_ids().contains(&pane_id))
            && tab.broadcast_enabled
        {
            return tab.tree.pane_ids();
        }
        vec![pane_id]
    }

    fn terminal_cell(&self, pane: &PaneState, x: f32, y: f32, scale_factor: f32) -> CellPoint {
        let (cols, rows) = pane.engine.dimensions();
        let scale = scale_factor.max(1.0);
        let cell_w = self.rasterizer.cell_w.max(1) as f32;
        let cell_h = self.rasterizer.cell_h.max(1) as f32;
        CellPoint {
            row: ((y * scale / cell_h) as usize).min(rows - 1),
            col: ((x * scale / cell_w) as usize).min(cols - 1),
        }
    }

    pub fn handle_term_scroll(
        &self,
        pane_id: PaneId,
        delta_px: f32,
        x: f32,
        y: f32,
        scale_factor: f32,
        shift: bool,
    ) {
        let Some(pane) = self.panes.get(&pane_id) else { return };
        let cell = self.terminal_cell(pane, x, y, scale_factor);
        // Wheel input belongs only to the pane under the pointer, even in broadcast mode.
        let local = shift || pane.conn_state != PaneConnState::Connected || pane.pending_host_key.is_some();
        if let Some(bytes) = pane.engine.scroll_wheel(delta_px, cell, local)
            && let Some(transport) = &pane.transport
            && let Err(err) = transport.write(&bytes)
        {
            tracing::warn!(%err, "Could not send terminal scroll input");
        }
    }

    /// Handles pointer interactions in a terminal grid area.
    /// `kind`: 0=left press, 1=left release, 2=drag, 3=right press, 4=middle press, 5=double click.
    pub fn handle_term_pointer(
        &mut self,
        pane_id: PaneId,
        kind: i32,
        x: f32,
        y: f32,
        scale_factor: f32,
    ) {
        if kind == 3 || kind == 4 {
            self.paste_to_pane(pane_id);
            return;
        }

        let Some(pane) = self.panes.get(&pane_id) else { return };
        let pt = self.terminal_cell(pane, x, y, scale_factor);

        let copy_on_select = self.settings.copy_on_select;
        let theme = self.active_terminal_theme();

        match kind {
            0 => {
                // Left press: focus pane and start selection anchor.
                if let Some(tid) = self.active_tab_id()
                    && let Some(tab) = self
                        .tabs
                        .iter_mut()
                        .find(|t| t.id == tid && t.kind == TabKind::Terminal)
                    && tab.tree.pane_ids().contains(&pane_id)
                {
                    tab.focused_pane = pane_id;
                }
                if let Some(pane) = self.panes.get_mut(&pane_id) {
                    pane.selecting = true;
                    pane.selection = Some(TextSelection {
                        anchor: pt,
                        focus: pt,
                    });
                    pane.engine.mark_dirty();
                }
            }
            2 => {
                // Drag: extend active selection focus.
                if let Some(pane) = self.panes.get_mut(&pane_id)
                    && pane.selecting
                {
                    if let Some(ref mut sel) = pane.selection {
                        sel.focus = pt;
                    } else {
                        pane.selection = Some(TextSelection {
                            anchor: pt,
                            focus: pt,
                        });
                    }
                    pane.engine.mark_dirty();
                }
            }
            1 => {
                // Left release: finish selection; clear on click without drag; copy if copy_on_select.
                let mut text_to_copy: Option<String> = None;
                if let Some(pane) = self.panes.get_mut(&pane_id) {
                    pane.selecting = false;
                    if let Some(sel) = pane.selection {
                        if sel.is_empty() {
                            pane.selection = None;
                            pane.engine.mark_dirty();
                        } else if copy_on_select {
                            let snap = pane.engine.snapshot(&theme);
                            let extracted = snap.extract_text(sel);
                            if !extracted.is_empty() {
                                text_to_copy = Some(extracted);
                            }
                        }
                    }
                }
                if let Some(text) = text_to_copy {
                    let _ = copy_to_clipboard(&text);
                }
            }
            5 => {
                // Double click: select word at (row, col) and optionally copy.
                let mut text_to_copy: Option<String> = None;
                if let Some(pane) = self.panes.get_mut(&pane_id) {
                    pane.selecting = false;
                    let snap = pane.engine.snapshot(&theme);
                    pane.selection = snap.word_bounds_at(pt.row, pt.col);
                    if let Some(sel) = pane.selection
                        && copy_on_select
                    {
                        let extracted = snap.extract_text(sel);
                        if !extracted.is_empty() {
                            text_to_copy = Some(extracted);
                        }
                    }
                    pane.engine.mark_dirty();
                }
                if let Some(text) = text_to_copy {
                    let _ = copy_to_clipboard(&text);
                }
            }
            _ => {}
        }
    }

    fn copy_selection(&self, pid: PaneId) {
        let pane = &self.panes[&pid];
        let Some(sel) = pane.selection else {
            return;
        };
        let snap = pane.engine.snapshot(&self.active_terminal_theme());
        let text = snap.extract_text(sel);
        if !text.is_empty()
            && let Err(err) = copy_to_clipboard(&text)
        {
            tracing::warn!(%err, "Could not copy terminal selection");
        }
    }

    pub fn quoted_drop_path(&self, pid: PaneId, path: &str) -> Option<String> {
        let pane = self.panes.get(&pid)?;
        if pane.conn_state != PaneConnState::Connected || pane.pending_host_key.is_some() {
            return None;
        }
        pane.transport.as_ref()?;
        pane.path_shell.as_ref()?.quote(path)
    }

    /// A path drop is a single, literal argument for the pane under the mouse.
    /// It never sends Enter or broadcasts to other terminals.
    pub fn drop_explorer_path(&mut self, pid: PaneId, path: &str) -> bool {
        let Some(quoted) = self.quoted_drop_path(pid, path) else {
            return false;
        };
        self.write_path_to_pane(pid, &quoted)
    }

    fn write_path_to_pane(&mut self, pid: PaneId, path: &str) -> bool {
        let Some(pane) = self.panes.get_mut(&pid) else {
            return false;
        };
        let Some(transport) = &pane.transport else {
            return false;
        };
        let wrapped;
        let payload = if pane.engine.bracketed_paste() {
            wrapped = format!("\x1b[200~{path}\x1b[201~");
            wrapped.as_str()
        } else {
            path
        };
        if transport.write(payload.as_bytes()).is_err() {
            return false;
        }
        pane.follow_input();
        true
    }

    pub fn paste_text_to_pane(&mut self, pane_id: PaneId, text: &str) {
        if text.is_empty() || self.image_pastes.pending(pane_id) {
            return;
        }
        for pid in self.target_panes_for_input(pane_id) {
            if self.image_pastes.pending(pid) {
                continue;
            }
            if let Some(pane) = self.panes.get_mut(&pid) {
                if pane.conn_state != PaneConnState::Connected || pane.pending_host_key.is_some() {
                    continue;
                }
                if let Some(ref transport) = pane.transport {
                    let result = if pane.engine.bracketed_paste() {
                        let wrapped = format!("\x1b[200~{text}\x1b[201~");
                        transport.write(wrapped.as_bytes())
                    } else {
                        transport.write(text.as_bytes())
                    };
                    if result.is_ok() {
                        pane.follow_input();
                    }
                }
            }
        }
    }

    pub fn paste_to_pane(&mut self, pane_id: PaneId) {
        if self.image_pastes.pending(pane_id) {
            return;
        }
        match read_from_clipboard() {
            Ok(text) => self.paste_text_to_pane(pane_id, &text),
            Err(err) => tracing::warn!(%err, "Could not read the clipboard"),
        }
    }

    pub fn active_tab_prod_panes(&self) -> Vec<String> {
        let Some(tid) = self.active_tab_id() else {
            return Vec::new();
        };
        let Some(tab) = self
            .tabs
            .iter()
            .find(|t| t.id == tid && t.kind == TabKind::Terminal)
        else {
            return Vec::new();
        };
        tab.tree
            .pane_ids()
            .into_iter()
            .filter_map(|pid| self.panes.get(&pid))
            .filter(|p| p.env_tag == EnvTag::Prod)
            .map(|p| p.title.clone())
            .collect()
    }

    pub fn has_prod_pane_in_active_tab(&self) -> bool {
        !self.active_tab_prod_panes().is_empty()
    }

    /// Attempts to toggle broadcast input for the active tab.
    /// Returns `Some(warning_message)` when a `prod` pane requires explicit confirmation first;
    /// otherwise updates broadcast state immediately and returns `None`.
    pub fn request_toggle_broadcast_state(&mut self) -> Option<String> {
        let tid = self.active_tab_id()?;
        if self
            .tabs
            .iter()
            .find(|t| t.id == tid)
            .map(|t| t.kind != TabKind::Terminal)
            .unwrap_or(true)
        {
            return None;
        }
        let currently_enabled = self
            .tabs
            .iter()
            .find(|t| t.id == tid)
            .map(|t| t.broadcast_enabled)
            .unwrap_or(false);
        if currently_enabled {
            if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tid) {
                tab.broadcast_enabled = false;
            }
            self.pending_broadcast_confirm = false;
            self.ui_dirty = true;
            return None;
        }

        let prod_names = self.active_tab_prod_panes();
        if !prod_names.is_empty() {
            let pane_count = self
                .tabs
                .iter()
                .find(|t| t.id == tid)
                .map(|t| t.tree.pane_count())
                .unwrap_or(0);
            self.pending_broadcast_confirm = true;
            return Some(format!(
                "Keystrokes will be sent to {pane_count} panes, including production host(s): {}.",
                prod_names.join(", ")
            ));
        }

        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tid) {
            tab.broadcast_enabled = true;
        }
        self.pending_broadcast_confirm = false;
        self.ui_dirty = true;
        None
    }

    pub fn request_toggle_broadcast(&mut self, app: &AppWindow) {
        if let Some(warning) = self.request_toggle_broadcast_state() {
            let sh = app.global::<Shell>();
            sh.set_broadcast_prod_warning(warning.into());
            sh.set_overlay(9);
        } else {
            self.sync_ui(app);
        }
    }

    pub fn confirm_broadcast_prod(&mut self, confirmed: bool) {
        self.pending_broadcast_confirm = false;
        if confirmed
            && let Some(tid) = self.active_tab_id()
            && let Some(tab) = self
                .tabs
                .iter_mut()
                .find(|t| t.id == tid && t.kind == TabKind::Terminal)
        {
            tab.broadcast_enabled = true;
        }
        self.ui_dirty = true;
    }

    // --- Snippets ---

    pub fn open_snippets_panel(&mut self, app: &AppWindow, open_new_form: bool) {
        self.sync_snippets_ui(app);
        if open_new_form {
            let sg = app.global::<Snippets>();
            sg.set_editing_id(String::new().into());
            sg.set_form_name(String::new().into());
            sg.set_form_body(String::new().into());
            sg.set_form_shared(true);
            sg.set_form_error(String::new().into());
            sg.set_form_open(true);
        }
        let sh = app.global::<Shell>();
        sh.set_active_tool_panel(2);
        sh.set_overlay(6);
    }

    pub fn sync_snippets_ui(&self, app: &AppWindow) {
        let sg = app.global::<Snippets>();
        let items: Vec<SnippetItem> = self
            .snippets
            .iter()
            .map(|s| SnippetItem {
                id: s.id.clone().into(),
                name: s.name.clone().into(),
                body: s.body.clone().into(),
                shared: s.workspace_id.is_none(),
                preview: snippet_preview(&s.body, 80).into(),
            })
            .collect();
        sg.set_items(ModelRc::new(VecModel::from(items)));
    }

    pub fn save_snippet_from_modal(&mut self, app: &AppWindow) {
        let sg = app.global::<Snippets>();
        let name = sg.get_form_name().trim().to_string();
        let body = sg.get_form_body().trim().to_string();
        if name.is_empty() {
            sg.set_form_error("Snippet name is required".into());
            return;
        }
        if body.is_empty() {
            sg.set_form_error("Snippet command is required".into());
            return;
        }

        let editing_id = sg.get_editing_id().trim().to_string();
        let id = if editing_id.is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            editing_id
        };
        let shared = sg.get_form_shared();
        let snippet = Snippet {
            updated_at_us: 0,
            id,
            workspace_id: if shared {
                None
            } else {
                Some(self.settings.active_workspace_id.clone())
            },
            name,
            body,
        };

        if let Ok(store) = self.store.lock() {
            if let Err(e) = store.upsert_snippet(&snippet) {
                sg.set_form_error(format!("Failed to save snippet: {e}").into());
                return;
            }
            self.snippets = store
                .list_snippets(&self.settings.active_workspace_id)
                .unwrap_or_default();
        }

        sg.set_form_open(false);
        sg.set_form_error(String::new().into());
        sg.set_editing_id(String::new().into());
        sg.set_form_name(String::new().into());
        sg.set_form_body(String::new().into());
        self.ui_dirty = true;
    }

    pub fn delete_snippet(&mut self, snippet_id: &str) {
        if let Err(err) = self
            .store
            .lock()
            .expect("store lock")
            .delete_snippet(snippet_id)
        {
            tracing::error!(%err, "Failed to delete snippet");
            return;
        }
        self.snippets.retain(|s| s.id != snippet_id);
        self.ui_dirty = true;
    }

    pub fn send_snippet_text(&mut self, rendered: &str) {
        let Some(focused) = self.active_focused_pane_id() else {
            return;
        };
        let payload = if rendered.ends_with('\r') || rendered.ends_with('\n') {
            rendered.to_string()
        } else {
            format!("{rendered}\r")
        };
        for pid in self.target_panes_for_input(focused) {
            if let Some(pane) = self.panes.get_mut(&pid) {
                if pane.conn_state != PaneConnState::Connected || pane.pending_host_key.is_some() {
                    continue;
                }
                if let Some(ref transport) = pane.transport
                    && transport.write(payload.as_bytes()).is_ok()
                {
                    pane.follow_input();
                }
            }
        }
    }

    pub fn run_snippet_ui(&mut self, app: &AppWindow, snippet_id: &str) {
        let Some(snippet) = self.snippets.iter().find(|s| s.id == snippet_id).cloned() else {
            return;
        };
        let vars = extract_variables(&snippet.body);
        if vars.is_empty() {
            self.send_snippet_text(&snippet.body);
            app.global::<Shell>().set_overlay(0);
            return;
        }

        self.pending_snippet_id = Some(snippet.id.clone());
        self.pending_snippet_vars = vars
            .iter()
            .map(|v| (v.name.clone(), v.default_value.clone().unwrap_or_default()))
            .collect();

        let ui_vars: Vec<SnippetVarItem> = vars
            .into_iter()
            .map(|v| {
                let def = v.default_value.unwrap_or_default();
                SnippetVarItem {
                    name: v.name.into(),
                    default_val: def.clone().into(),
                    value: def.into(),
                }
            })
            .collect();

        let sg = app.global::<Snippets>();
        sg.set_prompt_snippet_id(snippet.id.into());
        sg.set_prompt_snippet_name(snippet.name.into());
        sg.set_prompt_vars(ModelRc::new(VecModel::from(ui_vars)));
        app.global::<Shell>().set_overlay(8);
    }

    pub fn set_prompt_snippet_var(&mut self, idx: i32, value: &str) {
        if idx >= 0
            && let Some(slot) = self.pending_snippet_vars.get_mut(idx as usize)
        {
            slot.1 = value.to_string();
        }
    }

    pub fn submit_snippet_vars(&mut self, app: &AppWindow) {
        let Some(snippet_id) = self.pending_snippet_id.take() else {
            app.global::<Shell>().set_overlay(0);
            return;
        };
        let vars = std::mem::take(&mut self.pending_snippet_vars);
        if let Some(snippet) = self.snippets.iter().find(|s| s.id == snippet_id) {
            let map: HashMap<String, String> = vars.into_iter().collect();
            let rendered = render_snippet(&snippet.body, &map);
            self.send_snippet_text(&rendered);
        }
        app.global::<Shell>().set_overlay(0);
    }

    // --- Encrypted Vault & SSH Keypair Generation ---

    pub fn open_vault_modal(&self, app: &AppWindow) {
        self.sync_vault_ui(app);
        app.global::<VaultUi>().set_error(String::new().into());
        app.global::<Shell>().set_overlay(7);
    }

    pub fn sync_vault_ui(&self, app: &AppWindow) {
        let vg = app.global::<VaultUi>();
        let initialized = self.vault.is_initialized().unwrap_or(false);
        let unlocked = self.vault.is_unlocked();
        vg.set_initialized(initialized);
        vg.set_unlocked(unlocked);

        let items: Vec<VaultSecretItem> = self
            .vault
            .list_secrets()
            .unwrap_or_default()
            .into_iter()
            .map(|m| {
                let (kind, detail) = match m.kind {
                    VaultSecretKind::Password => (0, "Password"),
                    VaultSecretKind::SshKey => (1, "SSH Key"),
                    VaultSecretKind::Passphrase => (2, "Passphrase"),
                };
                VaultSecretItem {
                    id: m.id.into(),
                    label: m.label.into(),
                    kind,
                    detail: detail.into(),
                }
            })
            .collect();
        vg.set_items(ModelRc::new(VecModel::from(items)));
        app.global::<Shell>().set_vault_locked(!unlocked);
    }

    pub fn vault_create_from_ui(&mut self, app: &AppWindow) {
        let vg = app.global::<VaultUi>();
        let pw = vg.get_master_password().to_string();
        let confirm = vg.get_confirm_password().to_string();
        if pw != confirm {
            vg.set_error("Passwords do not match".into());
            return;
        }
        match self.vault.create(&pw) {
            Ok(()) => {
                if self.settings.vault_use_keychain
                    && let Some(raw) = self.vault.export_raw_key()
                {
                    let _ = keychain::store_key_hex(&raw);
                }
                vg.set_master_password(String::new().into());
                vg.set_confirm_password(String::new().into());
                vg.set_error(String::new().into());
                self.sync_vault_ui(app);
            }
            Err(e) => {
                vg.set_error(e.to_string().into());
            }
        }
    }

    pub fn vault_unlock_from_ui(&mut self, app: &AppWindow) {
        let vg = app.global::<VaultUi>();
        let pw = vg.get_master_password().to_string();
        vg.set_master_password(String::new().into());
        match self.vault.unlock(&pw) {
            Ok(()) => {
                if self.settings.vault_use_keychain
                    && let Some(raw) = self.vault.export_raw_key()
                {
                    let _ = keychain::store_key_hex(&raw);
                }
                vg.set_error(String::new().into());
                self.sync_vault_ui(app);
            }
            Err(e) => {
                vg.set_error(e.to_string().into());
            }
        }
    }

    pub fn vault_lock_from_ui(&mut self, app: &AppWindow) {
        self.vault.lock();
        let vg = app.global::<VaultUi>();
        vg.set_error(String::new().into());
        vg.set_add_secret_open(false);
        vg.set_keygen_open(false);
        self.sync_vault_ui(app);
    }

    pub fn vault_save_secret_from_ui(&mut self, app: &AppWindow) {
        let vg = app.global::<VaultUi>();
        let label = vg.get_secret_label().trim().to_string();
        let value = vg.get_secret_value().to_string();
        if label.is_empty() {
            vg.set_error("Secret label is required".into());
            return;
        }
        if value.is_empty() {
            vg.set_error("Secret value is required".into());
            return;
        }
        let kind = match vg.get_secret_kind() {
            1 => VaultSecretKind::SshKey,
            2 => VaultSecretKind::Passphrase,
            _ => VaultSecretKind::Password,
        };
        match self.vault.put_secret(None, &label, kind, value.as_bytes()) {
            Ok(_) => {
                vg.set_secret_label(String::new().into());
                vg.set_secret_value(String::new().into());
                vg.set_add_secret_open(false);
                vg.set_error(String::new().into());
                self.sync_vault_ui(app);
            }
            Err(e) => {
                vg.set_error(e.to_string().into());
                self.sync_vault_ui(app);
            }
        }
    }

    pub fn vault_delete_secret_from_ui(&mut self, app: &AppWindow, secret_id: &str) {
        let vg = app.global::<VaultUi>();
        match self.vault.delete_secret(secret_id) {
            Ok(()) => {
                vg.set_error(String::new().into());
            }
            Err(e) => {
                vg.set_error(e.to_string().into());
            }
        }
        self.sync_vault_ui(app);
    }

    pub fn vault_copy_secret_from_ui(&mut self, app: &AppWindow, secret_id: &str) {
        let vg = app.global::<VaultUi>();
        match self.vault.get_secret(secret_id) {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                match copy_to_clipboard(&text) {
                    Ok(()) => vg.set_error(String::new().into()),
                    Err(err) => vg.set_error(format!("Clipboard error: {err}").into()),
                }
            }
            Err(e) => {
                vg.set_error(e.to_string().into());
                self.sync_vault_ui(app);
            }
        }
    }

    pub fn vault_generate_keypair_from_ui(&mut self, app: &AppWindow) {
        let vg = app.global::<VaultUi>();
        let algo = if vg.get_keygen_algo() == 1 {
            KeypairAlgo::Rsa4096
        } else {
            KeypairAlgo::Ed25519
        };
        let raw_name = vg.get_keygen_name().trim().to_string();
        let name = if raw_name.is_empty() {
            if algo == KeypairAlgo::Rsa4096 {
                "id_rsa".to_string()
            } else {
                "id_ed25519".to_string()
            }
        } else {
            raw_name
        };
        let comment = vg.get_keygen_comment().trim().to_string();
        let passphrase = vg.get_keygen_passphrase().to_string();
        let pass_opt = (!passphrase.is_empty()).then_some(passphrase.as_str());
        let ssh_dir = dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".ssh");

        vg.set_keygen_passphrase(String::new().into());
        match keygen::generate_ssh_keypair(algo, &name, &comment, pass_opt, &ssh_dir) {
            Ok(kp) => {
                vg.set_generated_pub_key(kp.public_key_openssh.clone().into());
                vg.set_generated_key_path(kp.private_key_path.to_string_lossy().into_owned().into());
                vg.set_error(String::new().into());
                if self.vault.is_unlocked() {
                    let _ = self.vault.put_secret(
                        None,
                        &name,
                        VaultSecretKind::SshKey,
                        kp.private_key_pem.as_bytes(),
                    );
                }
                self.sync_vault_ui(app);
            }
            Err(e) => {
                vg.set_error(e.to_string().into());
            }
        }
    }

    pub fn vault_copy_public_key_from_ui(&self, app: &AppWindow) {
        let vg = app.global::<VaultUi>();
        let pub_key = vg.get_generated_pub_key().to_string();
        if !pub_key.is_empty() {
            match copy_to_clipboard(&pub_key) {
                Ok(()) => vg.set_error(String::new().into()),
                Err(err) => vg.set_error(format!("Clipboard error: {err}").into()),
            }
        }
    }

    // -----------------------------------------------------------------------
    // Phase 4: Per-Workspace Client-Side E2EE Sync
    // -----------------------------------------------------------------------

    pub fn sync_state_to_ui(&self, app: &AppWindow) {
        let sg = app.global::<SyncState>();
        let Some(ws) = self.active_workspace() else {
            return;
        };
        let ws_id = ws.id.clone();
        sg.set_workspace_name(ws.name.clone().into());

        let cfg = SyncTargetConfig::from_json_opt(ws.sync_target.as_deref());
        match cfg {
            SyncTargetConfig::Off => {
                sg.set_provider_kind(0);
                sg.set_endpoint(String::new().into());
                sg.set_bucket(String::new().into());
                sg.set_region("us-east-1".into());
                sg.set_username(String::new().into());
                sg.set_secret(String::new().into());
                sg.set_google_client_id(String::new().into());
                sg.set_google_connected(false);
            }
            SyncTargetConfig::GoogleDrive {
                client_id,
                access_token,
                refresh_token,
                ..
            } => {
                sg.set_provider_kind(1);
                sg.set_endpoint(String::new().into());
                sg.set_bucket(String::new().into());
                sg.set_region("us-east-1".into());
                sg.set_username(String::new().into());
                sg.set_secret(String::new().into());
                sg.set_google_client_id(client_id.into());
                let connected = access_token.as_deref().is_some_and(|s| !s.is_empty())
                    || refresh_token.as_deref().is_some_and(|s| !s.is_empty());
                sg.set_google_connected(connected);
            }
            SyncTargetConfig::WebDav {
                url,
                username,
                password,
            } => {
                sg.set_provider_kind(2);
                sg.set_endpoint(url.into());
                sg.set_bucket(String::new().into());
                sg.set_region("us-east-1".into());
                sg.set_username(username.into());
                sg.set_secret(password.into());
                sg.set_google_client_id(String::new().into());
                sg.set_google_connected(false);
            }
            SyncTargetConfig::S3 {
                endpoint,
                bucket,
                region,
                access_key,
                secret_key,
                ..
            } => {
                sg.set_provider_kind(3);
                sg.set_endpoint(endpoint.into());
                sg.set_bucket(bucket.into());
                sg.set_region(
                    if region.trim().is_empty() {
                        "us-east-1".to_string()
                    } else {
                        region
                    }
                    .into(),
                );
                sg.set_username(access_key.into());
                sg.set_secret(secret_key.into());
                sg.set_google_client_id(String::new().into());
                sg.set_google_connected(false);
            }
            SyncTargetConfig::Rest { url, bearer_token } => {
                sg.set_provider_kind(4);
                sg.set_endpoint(url.into());
                sg.set_bucket(String::new().into());
                sg.set_region("us-east-1".into());
                sg.set_username(String::new().into());
                sg.set_secret(bearer_token.into());
                sg.set_google_client_id(String::new().into());
                sg.set_google_connected(false);
            }
        }

        let passphrase = self
            .sync_passphrases
            .get(&ws_id)
            .cloned()
            .unwrap_or_default();
        sg.set_passphrase(passphrase.into());
        sg.set_syncing(self.sync_in_progress);

        let last_synced = match self.sync_last_synced.get(&ws_id).copied() {
            Some(ts) => chrono::DateTime::from_timestamp(ts, 0)
                .map(|dt| {
                    dt.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M:%S")
                        .to_string()
                })
                .unwrap_or_else(|| "Just now".to_string()),
            None => "Never".to_string(),
        };
        sg.set_last_synced(last_synced.into());
        sg.set_status_message(self.sync_status_msg.clone().unwrap_or_default().into());
        sg.set_error(self.sync_error.clone().unwrap_or_default().into());
    }

    pub fn save_sync_config_from_ui(&mut self, app: &AppWindow) -> Result<SyncTargetConfig, String> {
        let sg = app.global::<SyncState>();
        let ws_id = self
            .active_workspace()
            .map(|w| w.id.clone())
            .ok_or_else(|| "No active workspace".to_string())?;
        let existing = self
            .active_workspace()
            .map(|w| SyncTargetConfig::from_json_opt(w.sync_target.as_deref()))
            .unwrap_or(SyncTargetConfig::Off);

        let cfg = match sg.get_provider_kind() {
            1 => {
                let (access_token, refresh_token, file_id, api_base_url, token_endpoint) =
                    match existing {
                        SyncTargetConfig::GoogleDrive {
                            access_token,
                            refresh_token,
                            file_id,
                            api_base_url,
                            token_endpoint,
                            ..
                        } => (
                            access_token,
                            refresh_token,
                            file_id,
                            api_base_url,
                            token_endpoint,
                        ),
                        _ => (None, None, None, None, None),
                    };
                SyncTargetConfig::GoogleDrive {
                    client_id: sg.get_google_client_id().trim().to_string(),
                    access_token,
                    refresh_token,
                    file_id,
                    api_base_url,
                    token_endpoint,
                }
            }
            2 => SyncTargetConfig::WebDav {
                url: sg.get_endpoint().trim().to_string(),
                username: sg.get_username().trim().to_string(),
                password: sg.get_secret().to_string(),
            },
            3 => {
                let region_raw = sg.get_region().trim().to_string();
                let region = if region_raw.is_empty() {
                    "us-east-1".to_string()
                } else {
                    region_raw
                };
                let object_key = match existing {
                    SyncTargetConfig::S3 { object_key, .. } if !object_key.trim().is_empty() => {
                        object_key
                    }
                    _ => format!("termledge-{ws_id}.enc.json"),
                };
                SyncTargetConfig::S3 {
                    endpoint: sg.get_endpoint().trim().to_string(),
                    bucket: sg.get_bucket().trim().to_string(),
                    region,
                    access_key: sg.get_username().trim().to_string(),
                    secret_key: sg.get_secret().to_string(),
                    object_key,
                }
            }
            4 => SyncTargetConfig::Rest {
                url: sg.get_endpoint().trim().to_string(),
                bearer_token: sg.get_secret().to_string(),
            },
            _ => SyncTargetConfig::Off,
        };

        let passphrase = sg.get_passphrase().to_string();
        if passphrase.is_empty() {
            self.sync_passphrases.remove(&ws_id);
        } else {
            self.sync_passphrases.insert(ws_id.clone(), passphrase);
        }

        if let Some(ws) = self.workspaces.iter_mut().find(|w| w.id == ws_id) {
            ws.sync_target = cfg.to_json_opt();
            let clone = ws.clone();
            if let Ok(store) = self.store.lock() {
                store
                    .upsert_workspace(&clone)
                    .map_err(|e| format!("Failed to save sync settings: {e}"))?;
            }
        }
        Ok(cfg)
    }

    pub fn save_sync_config_ui(&mut self, app: &AppWindow) {
        match self.save_sync_config_from_ui(app) {
            Ok(_) => {
                self.sync_error = None;
                self.sync_status_msg = Some("Sync configuration saved".to_string());
            }
            Err(e) => {
                self.sync_error = Some(e);
                self.sync_status_msg = None;
            }
        }
        self.sync_state_to_ui(app);
    }

    pub fn build_workspace_sync_bundle(
        &self,
        workspace_id: &str,
    ) -> termledge_core::store::Result<SyncBundle> {
        let store = self.store.lock().expect("store lock");
        let deleted = store.sync_deletions(workspace_id)?;
        Ok(SyncBundle {
            version: SYNC_BUNDLE_VERSION,
            workspace_id: workspace_id.to_string(),
            updated_at: chrono::Utc::now().timestamp(),
            hosts: store.list_hosts(workspace_id)?,
            tunnels: store.list_tunnels_for_workspace(workspace_id)?,
            snippets: store.list_snippets(workspace_id)?,
            deleted_host_ids: deleted.hosts,
            deleted_tunnel_ids: deleted.tunnels,
            deleted_snippet_ids: deleted.snippets,
        })
    }

    fn persist_sync_outcome(
        &mut self,
        workspace_id: &str,
        outcome: &SyncOutcome,
    ) -> termledge_core::store::Result<()> {
        // Reconcile local edits and deletions made while the network request was in flight.
        let local = self.build_workspace_sync_bundle(workspace_id)?;
        let merged = merge_bundles(&local, &outcome.merged);
        let Some(ws) = self.workspaces.iter_mut().find(|w| w.id == workspace_id) else {
            return Ok(());
        };
        let mut updated = ws.clone();
        updated.sync_target = outcome.updated_config.to_json_opt();
        let deleted = SyncDeletions {
            hosts: merged.deleted_host_ids,
            tunnels: merged.deleted_tunnel_ids,
            snippets: merged.deleted_snippet_ids,
        };
        let store = self.store.lock().expect("store lock");
        store.apply_sync(
            &updated,
            &merged.hosts,
            &merged.tunnels,
            &merged.snippets,
            &deleted,
        )?;
        self.host_tools.vnc_list_dirty |= !deleted.hosts.is_empty();
        *ws = updated;
        if workspace_id == self.settings.active_workspace_id {
            self.hosts = store.list_hosts(workspace_id)?;
            self.tunnels = store.list_tunnels_for_workspace(workspace_id)?;
            self.snippets = store.list_snippets(workspace_id)?;
        }
        Ok(())
    }

    pub fn apply_sync_outcome(&mut self, workspace_id: &str, outcome: SyncOutcome) {
        if let Err(err) = self.persist_sync_outcome(workspace_id, &outcome) {
            tracing::error!(%err, "Could not apply synced workspace");
            self.sync_in_progress = false;
            self.sync_error = Some("Could not save the synced workspace locally.".into());
            self.sync_status_msg = None;
            self.sync_ui_dirty = true;
            self.ui_dirty = true;
            return;
        }
        self.sync_last_synced
            .insert(workspace_id.to_string(), outcome.synced_at);
        self.sync_in_progress = false;
        self.sync_error = None;
        self.sync_status_msg = Some(format!(
            "Synced {} hosts, {} tunnels, {} snippets",
            outcome.merged.hosts.len(),
            outcome.merged.tunnels.len(),
            outcome.merged.snippets.len()
        ));
        self.sync_ui_dirty = true;
        self.ui_dirty = true;
    }

    pub fn trigger_sync_now(&mut self, app: &AppWindow) {
        if self.sync_in_progress {
            return;
        }
        let cfg = match self.save_sync_config_from_ui(app) {
            Ok(c) => c,
            Err(e) => {
                self.sync_error = Some(e);
                self.sync_status_msg = None;
                self.sync_state_to_ui(app);
                return;
            }
        };
        if !cfg.is_enabled() {
            self.sync_error = Some("Select a sync provider before syncing".to_string());
            self.sync_status_msg = None;
            self.sync_state_to_ui(app);
            return;
        }

        let passphrase = app.global::<SyncState>().get_passphrase().to_string();
        let key = if !passphrase.is_empty() {
            SyncKeyMaterial::passphrase(passphrase)
        } else if let Some(raw) = self.vault.export_raw_key() {
            SyncKeyMaterial::RawKey(raw)
        } else {
            self.sync_error =
                Some("Enter an encryption passphrase or unlock the Vault first".to_string());
            self.sync_status_msg = None;
            self.sync_state_to_ui(app);
            return;
        };

        let workspace_id = self.settings.active_workspace_id.clone();
        let bundle = match self.build_workspace_sync_bundle(&workspace_id) {
            Ok(bundle) => bundle,
            Err(err) => {
                tracing::error!(%err, "Could not load workspace for sync");
                self.sync_error = Some("Could not read the local workspace.".into());
                self.sync_status_msg = None;
                self.sync_state_to_ui(app);
                return;
            }
        };

        self.sync_in_progress = true;
        self.sync_error = None;
        self.sync_status_msg = Some("Syncing encrypted workspace...".to_string());
        self.sync_state_to_ui(app);

        let msg_tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            match sync_workspace(&bundle, &cfg, &key).await {
                Ok(outcome) => {
                    let _ = msg_tx.send(RuntimeMessage::SyncCompleted {
                        workspace_id,
                        outcome: Box::new(outcome),
                    });
                }
                Err(e) => {
                    let _ = msg_tx.send(RuntimeMessage::SyncFailed {
                        workspace_id,
                        error: e.to_string(),
                    });
                }
            }
            trigger_wake(&wake_cb, &wake_pending);
        });
    }

    pub fn start_google_sign_in(&mut self, app: &AppWindow) {
        let client_id = app
            .global::<SyncState>()
            .get_google_client_id()
            .trim()
            .to_string();
        if client_id.is_empty() {
            self.sync_error = Some("Enter a Google OAuth Client ID first".to_string());
            self.sync_status_msg = None;
            self.sync_state_to_ui(app);
            return;
        }
        if let Err(e) = self.save_sync_config_from_ui(app) {
            self.sync_error = Some(e);
            self.sync_status_msg = None;
            self.sync_state_to_ui(app);
            return;
        }

        let workspace_id = self.settings.active_workspace_id.clone();
        self.sync_error = None;
        self.sync_status_msg = Some("Waiting for Google sign-in in browser...".to_string());
        self.sync_state_to_ui(app);

        let msg_tx = self.msg_tx.clone();
        let (wake_cb, wake_pending) = self.wake_handle();
        self.runtime.spawn(async move {
            match run_loopback_pkce_flow(&client_id, true, None, None).await {
                Ok((_auth_url, handle)) => match handle.await {
                    Ok(Ok(tokens)) => {
                        let _ = msg_tx.send(RuntimeMessage::GoogleOAuthCompleted {
                            workspace_id,
                            tokens,
                        });
                    }
                    Ok(Err(e)) => {
                        let _ = msg_tx.send(RuntimeMessage::GoogleOAuthFailed {
                            workspace_id,
                            error: e.to_string(),
                        });
                    }
                    Err(e) => {
                        let _ = msg_tx.send(RuntimeMessage::GoogleOAuthFailed {
                            workspace_id,
                            error: format!("Google sign-in task failed: {e}"),
                        });
                    }
                },
                Err(e) => {
                    let _ = msg_tx.send(RuntimeMessage::GoogleOAuthFailed {
                        workspace_id,
                        error: e.to_string(),
                    });
                }
            }
            trigger_wake(&wake_cb, &wake_pending);
        });
    }

    pub fn google_sign_out(&mut self, app: &AppWindow) {
        let ws_id = self.settings.active_workspace_id.clone();
        if let Some(ws) = self.workspaces.iter_mut().find(|w| w.id == ws_id)
            && let SyncTargetConfig::GoogleDrive {
                client_id,
                api_base_url,
                token_endpoint,
                ..
            } = SyncTargetConfig::from_json_opt(ws.sync_target.as_deref())
        {
            let updated = SyncTargetConfig::GoogleDrive {
                client_id,
                access_token: None,
                refresh_token: None,
                file_id: None,
                api_base_url,
                token_endpoint,
            };
            ws.sync_target = updated.to_json_opt();
            let clone = ws.clone();
            if let Ok(store) = self.store.lock() {
                let _ = store.upsert_workspace(&clone);
            }
        }
        self.sync_error = None;
        self.sync_status_msg = Some("Disconnected from Google Drive".to_string());
        self.sync_state_to_ui(app);
        self.ui_dirty = true;
    }
}

pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    let mut clipboard = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    clipboard
        .set_text(text.to_string())
        .map_err(|e| e.to_string())
}

pub fn read_from_clipboard() -> Result<String, String> {
    let mut clipboard = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    clipboard.get_text().map_err(|e| e.to_string())
}

pub fn default_session_log_path(title: &str) -> PathBuf {
    let sanitized: String = title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = sanitized.trim_matches('_');
    let stem = if trimmed.is_empty() {
        "session"
    } else {
        trimmed
    };
    let timestamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("termledge")
        .join("logs")
        .join(format!("{stem}-{timestamp}.log"))
}

pub fn normalize_identity_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(stripped) = trimmed.strip_suffix(".pub") {
        let expanded = expand_local_tilde(stripped);
        if expanded.is_file() {
            return stripped.to_string();
        }
    }
    trimmed.to_string()
}

fn expand_local_tilde(raw: &str) -> PathBuf {
    if raw == "~"
        && let Some(home) = dirs::home_dir()
    {
        return home;
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

fn resolve_default_local_dir(configured: &str) -> PathBuf {
    let trimmed = configured.trim();
    if !trimmed.is_empty() {
        let p = expand_local_tilde(trimmed);
        if p.is_dir() {
            return clean_local_path(
                std::fs::canonicalize(&p).unwrap_or_else(|_| normalize_local_path(&p)),
            );
        }
    }
    if let Some(home) = dirs::home_dir() {
        return clean_local_path(std::fs::canonicalize(&home).unwrap_or(home));
    }
    clean_local_path(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

/// Shortens raw Windows executable paths emitted by ConPTY OSC 0/2 (e.g.
/// `C:\WINDOWS\system32\cmd.exe` -> `local · cmd`) while keeping normal titles intact.
fn friendly_terminal_title(raw: &str) -> String {
    let t = raw.trim();
    let lower = t.to_ascii_lowercase();
    if lower.ends_with(".exe") && (t.contains('\\') || t.contains('/')) {
        let stem = t
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(t)
            .strip_suffix(".exe")
            .or_else(|| t.rsplit(['\\', '/']).next().and_then(|s| s.strip_suffix(".EXE")))
            .unwrap_or(t);
        if !stem.is_empty() {
            return format!("local · {stem}");
        }
    }
    t.to_string()
}

#[cfg(target_os = "windows")]
fn apply_windows_backdrop_blur(
    winit_win: &slint::winit_030::winit::window::Window,
    want_blur: bool,
    is_dark: bool,
) {
    use slint::winit_030::winit::platform::windows::{
        BackdropType, CornerPreference, WindowExtWindows,
    };
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use slint::winit_030::winit::window::Theme as WinitTheme;
    use std::ffi::{c_char, c_void};

    #[repr(C)]
    struct AccentPolicy {
        accent_state: u32,
        accent_flags: u32,
        gradient_color: u32,
        animation_id: u32,
    }

    #[repr(C)]
    struct WindowCompositionAttribData {
        attrib: u32,
        pv_data: *mut c_void,
        cb_data: usize,
    }

    type SetWindowCompositionAttributeFn =
        unsafe extern "system" fn(isize, *mut WindowCompositionAttribData) -> i32;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleA(lp_module_name: *const c_char) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *const c_void;
    }

    winit_win.set_theme(Some(if is_dark {
        WinitTheme::Dark
    } else {
        WinitTheme::Light
    }));
    winit_win.set_corner_preference(CornerPreference::Round);
    // Keep DWM system backdrop off so Windows never draws native caption buttons over our
    // frameless title bar; use `SetWindowCompositionAttribute` Acrylic blur instead.
    winit_win.set_system_backdrop(BackdropType::None);

    if let Ok(handle) = winit_win.window_handle()
        && let RawWindowHandle::Win32(win32) = handle.as_raw()
    {
        let hwnd = win32.hwnd.get();
        unsafe {
            let user32 = GetModuleHandleA(c"user32.dll".as_ptr());
            if !user32.is_null() {
                let proc = GetProcAddress(user32, c"SetWindowCompositionAttribute".as_ptr());
                if !proc.is_null() {
                    let set_wca: SetWindowCompositionAttributeFn = std::mem::transmute(proc);
                    // ACCENT_ENABLE_ACRYLICBLURBEHIND (4) requires a non-zero alpha byte in
                    // ABGR `gradient_color` (0x01000000 = minimal 1/255 tint so our Slint theme
                    // controls the true surface color and opacity).
                    let mut policy = if want_blur {
                        AccentPolicy {
                            accent_state: 4,
                            accent_flags: 0,
                            gradient_color: 0x0100_0000,
                            animation_id: 0,
                        }
                    } else {
                        AccentPolicy {
                            accent_state: 0,
                            accent_flags: 0,
                            gradient_color: 0,
                            animation_id: 0,
                        }
                    };
                    let mut data = WindowCompositionAttribData {
                        attrib: 19, // WCA_ACCENT_POLICY
                        pv_data: (&mut policy as *mut AccentPolicy).cast::<c_void>(),
                        cb_data: std::mem::size_of::<AccentPolicy>(),
                    };
                    let _ = set_wca(hwnd, &mut data);
                }
            }
        }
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

fn active_running_command_label(pane: &PaneState, now: Instant) -> Option<&str> {
    if pane.conn_state != PaneConnState::Connected {
        return None;
    }
    let (label, started_at) = pane.running_command.as_ref()?;
    if pane.engine.is_alt_screen()
        || now.saturating_duration_since(*started_at) >= Duration::from_millis(180)
    {
        Some(label.as_str())
    } else {
        None
    }
}

fn compute_pane_progress(pane: &PaneState, settings: &AppSettings, now: Instant) -> (i32, f32) {
    if !settings.show_terminal_progress || pane.conn_state != PaneConnState::Connected {
        return (0, 0.0);
    }
    if !pane.engine.is_alt_screen()
        && let Some((attn, started_at)) = pane.attention
    {
        match attn {
            TerminalAttention::Question if settings.terminal_alert_question => {
                let secs = settings.terminal_alert_question_secs;
                if secs == 0
                    || now.saturating_duration_since(started_at) < Duration::from_secs(u64::from(secs))
                {
                    return (5, 0.0);
                }
            }
            TerminalAttention::Error if settings.terminal_alert_error => {
                let secs = settings.terminal_alert_error_secs;
                if secs == 0
                    || now.saturating_duration_since(started_at) < Duration::from_secs(u64::from(secs))
                {
                    return (6, 0.0);
                }
            }
            _ => {}
        }
    }
    // 1. Explicit OSC 9;4 takes priority over scraped/busy states.
    let osc = pane.engine.osc_progress();
    if osc.kind != ProgressKind::Hidden {
        return osc.to_ui();
    }
    if pane.engine.is_alt_screen() {
        return (0, 0.0);
    }
    // 2. Smart scraped inline progress (`apt update`, `apt install`, `rsync`, `scp`, `curl`, etc.)
    if let Some((pct, updated_at)) = pane.engine.scraped_progress() {
        let age = now.saturating_duration_since(updated_at);
        let cmd_active = pane.engine.shell_command_running() || pane.last_cmd_enter_at.is_some();
        if (cmd_active && age <= Duration::from_secs(6)) || age <= Duration::from_secs(2) {
            return (1, f32::from(pct.min(100)) / 100.0);
        }
    }
    // 3. Authoritative OSC 133;C busy state -> bouncing indeterminate bar after 450ms.
    if pane.engine.shell_command_running() {
        if pane
            .engine
            .command_started_at()
            .is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_millis(450))
        {
            return (3, 0.0);
        }
        return (0, 0.0);
    }
    // 4. Fallback busy state for shells without OSC 133 (e.g. plain SSH bash).
    if !pane.engine.osc133_seen()
        && let Some(enter_at) = pane.last_cmd_enter_at
        && now.saturating_duration_since(enter_at) >= Duration::from_millis(450)
    {
        if pane.last_cmd_had_prompt {
            return (3, 0.0);
        }
        if let Some(out_at) = pane.last_output_at
            && out_at >= enter_at
            && now.saturating_duration_since(out_at) <= Duration::from_millis(1800)
        {
            return (3, 0.0);
        }
    }
    (0, 0.0)
}

fn trigger_wake(wake_cb: &WakeCallback, wake_pending: &Arc<AtomicBool>) {
    if !wake_pending.swap(true, Ordering::AcqRel)
        && let Ok(guard) = wake_cb.lock()
        && let Some(ref f) = *guard
    {
        f();
    }
}

#[cfg(test)]
mod session_selection_tests {
    use super::{AppController, PathShell};

    #[test]
    fn sftp_startup_preserves_shell_history_across_restored_folders() {
        use std::sync::{Arc, Mutex};
        use termledge_core::{ssh_config::import_ssh_config, store::Store, terminal::SmartCdTarget};

        // No SSH task runs on this runtime until block_on.
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let store = Store::open_in_memory().unwrap();
        let mut ctrl = AppController::new(Arc::new(Mutex::new(store)), runtime);
        ctrl.hosts = import_ssh_config("Host demo\n  HostName localhost\n", "ws-personal");
        let id = ctrl.hosts[0].id.clone();
        for restored in ["/last-session", "/repo/sub"] {
            ctrl.open_host(&id, None);
            let pid = ctrl.active_focused_pane_id().unwrap();
            ctrl.apply_terminal_cwd_sync(pid, "/repo");
            ctrl.apply_terminal_cwd_sync(pid, "/repo/sub");
            let pane = ctrl.panes.get_mut(&pid).unwrap();
            let list = pane.sftp_ready_cwd("/home/me", restored, true, &mut ctrl.explorer_prev_dirs);
            assert_eq!(list.as_deref(), (restored != "/repo/sub").then_some("/repo/sub"));
            ctrl.apply_smart_cd_target(pid, &SmartCdTarget::Previous);
            let cwd = ctrl.panes[&pid].pending_remote_cwd.as_ref().unwrap();
            assert_eq!(cwd.path, "/repo");
            assert_eq!(cwd.previous.as_deref(), Some("/repo/sub"));
        }
    }

    #[test]
    fn paths_are_quoted_for_the_original_shell() {
        for shell in ["pwsh", "PowerShell"] {
            let ps = PathShell::local(shell);
            assert_eq!(ps.quote("a'b‘c’d‚e‛").as_deref(), Some("'a''b‘‘c’’d‚‚e‛‛'"));
            assert!(ps.quote("a\rb").is_none());
        }
        let cmd = PathShell::local("CMD");
        assert_eq!(cmd.quote("C:\\").as_deref(), Some("\"C:\\.\""));
        for path in ["a\"b", "%var%", "!var!", "a\nb"] {
            assert!(cmd.quote(path).is_none());
        }
        for shell in ["fish", "bash", "zsh"] {
            let posix = PathShell::local(shell);
            assert_eq!(posix.quote("a'b\\").as_deref(), Some(r"'a'\''b'\\''"));
        }
    }

    #[test]
    fn file_transfer_prefers_the_focused_live_session_unless_explicitly_selected() {
        let live = [(1, "a".into(), "".into()), (2, "b".into(), "".into())];
        let target = AppController::transfer_target;
        assert_eq!(target(None, Some(2), Some(1), &live), Some(2));
        assert_eq!(target(Some(1), Some(2), None, &live), Some(1));
        assert_eq!(target(None, Some(3), Some(2), &live), Some(2));
        assert_eq!(target(None, None, Some(3), &live), Some(1));
        assert_eq!(target(Some(1), Some(2), Some(1), &[]), None);
    }
}
