use super::inventory::{self, Listener};
use super::{AppController, PaneConnState, TabId, TabKind, copy_to_clipboard};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::time::{Duration, Instant};
use termledge_core::store::{Store, StoreError, VncScope};
use termledge_core::workspace::PaneId;
use termledge_ssh::inventory::Inventory;
use termledge_ssh::tunnels::SessionForward;
use termledge_ui::{AppWindow, ForwardRow, HostOption, HostTools, Shell, VncRow};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

struct Forward {
    pane: PaneId,
    host: String,
    port: u16,
    scheme: &'static str,
    listener: SessionForward,
}

enum Response {
    Inventory(Inventory, String),
    Forward(Forward, bool),
}

struct Pending {
    task: JoinHandle<()>,
    rx: oneshot::Receiver<Result<Response, String>>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Default)]
pub(super) struct HostState {
    pending: Option<Pending>,
    selected: Option<PaneId>,
    focus: (Option<TabId>, Option<PaneId>, bool),
    ports: Vec<Listener>,
    forwards: Vec<Forward>,
    last_update: Option<Instant>,
    disconnected: bool,
    pub(super) vnc_list_dirty: bool,
}

impl HostState {
    pub(super) fn disconnect(&mut self, pid: PaneId) {
        self.forwards.retain(|f| f.pane != pid);
        if self.selected == Some(pid) {
            self.pending = None;
            self.ports.clear();
            self.disconnected = true;
        }
    }
}

fn clear_messages(ui: &HostTools<'_>) {
    ui.set_error("".into());
    ui.set_notice("".into());
}

fn open_viewer(ui: &HostTools<'_>, scheme: &str, port: u16) {
    let url = format!("{scheme}://127.0.0.1:{port}");
    if let Err(err) = open::that_detached(&url) {
        ui.set_error(
            format!("Could not open {url}. Copy the local address into your viewer. {err}").into(),
        );
    } else {
        ui.set_notice(format!("Opening {url}").into());
    }
}

impl AppController {
    fn host_focus(&self) -> (Option<TabId>, Option<PaneId>, bool) {
        let tab = self.active_tab_id();
        let pane = tab
            .and_then(|id| self.tabs.iter().find(|t| t.id == id))
            .and_then(|t| match t.kind {
                TabKind::Terminal => Some(t.focused_pane),
                TabKind::FileTransfer => self.ft_active_pane,
                TabKind::Vnc => self.desktops.get(&t.id).map(|d| d.pane),
                TabKind::Hosts => None,
            });
        let connected = pane
            .and_then(|id| self.panes.get(&id))
            .is_some_and(|p| p.ssh_session.is_some() && p.conn_state == PaneConnState::Connected);
        (tab, pane, connected)
    }

    pub(super) fn follow_host_focus(&mut self, app: &AppWindow) {
        let panel = app.global::<Shell>().get_host_panel();
        if panel != 0 && self.host_focus() != self.host_tools.focus {
            self.open_host_panel(app, panel);
        }
    }

    pub fn close_host_panel(&mut self, app: &AppWindow) {
        app.global::<Shell>().set_host_panel(0);
        self.host_tools.pending = None;
        app.global::<HostTools>().set_loading(false);
        let ws = app.global::<termledge_ui::Workspace>();
        ws.set_focus_epoch(ws.get_focus_epoch() + 1);
    }

    pub(super) fn open_host_panel(&mut self, app: &AppWindow, panel: i32) {
        let shell = app.global::<Shell>();
        let focus = self.host_focus();
        // Retain a manually chosen host until the user changes tabs or splits.
        let manual = if shell.get_host_panel() != 0
            && self.host_tools.focus == focus
            && !self.host_tools.disconnected
        {
            self.host_tools.selected
        } else {
            None
        };
        self.host_tools.focus = focus;
        let remote = manual.or(if focus.2 { focus.1 } else { None });
        shell.set_host_panel(panel);
        shell.set_last_host_panel(panel);
        let choice = if panel == 4 && remote.is_none() {
            "local".to_string()
        } else {
            remote.map(|id| id.to_string()).unwrap_or_default()
        };
        self.sync_host_options(app);
        self.choose_tool_host(app, &choice);
    }

    fn sync_host_options(&self, app: &AppWindow) {
        let mut options = Vec::new();
        if app.global::<Shell>().get_host_panel() == 4 {
            options.push(HostOption {
                id: "local".into(),
                label: "This computer".into(),
            });
        }
        for (pid, title, details) in self.connected_ssh_panes() {
            options.push(HostOption {
                id: pid.to_string().into(),
                label: format!("{title} · {details} · #{pid}").into(),
            });
        }
        let ui = app.global::<HostTools>();
        if !ui.get_hosts().iter().eq(options.iter().cloned()) {
            ui.set_hosts(ModelRc::new(VecModel::from(options)));
        }
    }

    pub fn choose_tool_host(&mut self, app: &AppWindow, id: &str) {
        let ui = app.global::<HostTools>();
        if id != ui.get_host_id().as_str() {
            ui.set_destination("127.0.0.1".into());
            ui.set_vnc_port("5900".into());
        }
        ui.set_local_port("".into());
        ui.set_host_id(id.into());
        self.host_tools.selected = id.parse().ok();
        self.host_tools.disconnected = false;
        self.refresh_host_panel(app);
    }

    fn vnc_scope(&self, pid: PaneId) -> Option<VncScope> {
        let pane = self.panes.get(&pid)?;
        let workspace = &self
            .tabs
            .iter()
            .find(|t| t.kind == TabKind::Terminal && t.tree.pane_ids().contains(&pid))?
            .workspace_id;
        let ssh = pane.ssh_config.as_ref()?;
        Some(match &pane.host_id {
            Some(id) => VncScope::saved(workspace, id),
            None => VncScope::quick(workspace, &ssh.username, &ssh.hostname, ssh.port),
        })
    }

    fn load_vnc_destinations(&self, ui: &HostTools<'_>) {
        ui.set_vnc_history(ModelRc::default());
        ui.set_vnc_saved(ModelRc::default());
        let Some(scope) = self.host_tools.selected.and_then(|pid| self.vnc_scope(pid)) else {
            return;
        };
        let rows = self
            .store
            .lock()
            .expect("store lock")
            .vnc_destinations(&scope);
        let rows = match rows {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(%e,"Cannot read VNC destinations");
                ui.set_error("Could not load VNC shortcuts and history.".into());
                return;
            }
        };
        let (history, saved): (Vec<_>, Vec<_>) = rows
            .into_iter()
            .map(|row| {
                let endpoint = if row.address.contains(':') {
                    format!("[{}]:{}", row.address, row.port)
                } else {
                    format!("{}:{}", row.address, row.port)
                };
                VncRow {
                    address: row.address.into(),
                    port: row.port.to_string().into(),
                    endpoint: endpoint.into(),
                    name: row.name.into(),
                }
            })
            .partition(|row| row.name.is_empty());
        ui.set_vnc_history(ModelRc::new(VecModel::from(history)));
        ui.set_vnc_saved(ModelRc::new(VecModel::from(saved)));
    }

    pub(super) fn record_vnc(&self, app: &AppWindow, pid: PaneId, address: &str, port: u16) {
        let Some(scope) = self.vnc_scope(pid) else {
            return;
        };
        let result = self
            .store
            .lock()
            .expect("store lock")
            .remember_vnc(&scope, address, port, None);
        if let Err(e) = result {
            if !matches!(e, StoreError::MissingVncHost) {
                tracing::warn!(%e,"Cannot save VNC history");
            }
        } else if self.host_tools.selected == Some(pid)
            && app.global::<Shell>().get_host_panel() == 5
        {
            self.load_vnc_destinations(&app.global::<HostTools>());
        }
    }

    fn update_vnc_list(
        &self,
        app: &AppWindow,
        change: impl FnOnce(&Store, &VncScope) -> Result<(), StoreError>,
    ) -> bool {
        let ui = app.global::<HostTools>();
        clear_messages(&ui);
        let Some(scope) = self
            .host_tools
            .selected
            .filter(|pid| {
                self.panes.get(pid).is_some_and(|p| {
                    p.conn_state == PaneConnState::Connected && p.ssh_session.is_some()
                })
            })
            .and_then(|pid| self.vnc_scope(pid))
        else {
            ui.set_error("Select a connected SSH host.".into());
            return false;
        };
        let result = change(&self.store.lock().expect("store lock"), &scope);
        if let Err(err) = result {
            let message = match err {
                StoreError::InvalidShortcutName
                | StoreError::ShortcutLimit
                | StoreError::MissingVncHost => err.to_string(),
                _ => {
                    tracing::warn!(%err,"Cannot update VNC destinations");
                    "Could not update VNC shortcuts and history.".into()
                }
            };
            ui.set_error(message.into());
            return false;
        }
        self.load_vnc_destinations(&ui);
        true
    }

    pub fn save_vnc(&self, app: &AppWindow, name: &str) -> bool {
        let ui = app.global::<HostTools>();
        let (address, port) = match inventory::vnc_target(&ui.get_destination(), &ui.get_vnc_port())
        {
            Ok(target) => target,
            Err(err) => {
                ui.set_error(err.into());
                return false;
            }
        };
        self.update_vnc_list(app, |store, scope| {
            store.remember_vnc(scope, &address, port, Some(name))
        })
    }

    pub fn remove_vnc(&self, app: &AppWindow, row: &VncRow) {
        let ui = app.global::<HostTools>();
        if !ui
            .get_vnc_saved()
            .iter()
            .chain(ui.get_vnc_history().iter())
            .any(|r| &r == row)
        {
            return;
        }
        if let Ok(port) = row.port.parse() {
            self.update_vnc_list(app, |store, scope| {
                store.remove_vnc(scope, &row.address, port)
            });
        }
    }

    pub fn clear_vnc_history(&self, app: &AppWindow) {
        self.update_vnc_list(app, Store::clear_vnc_history);
    }

    fn run_host_job(
        &mut self,
        app: &AppWindow,
        work: impl Future<Output = Result<Response, String>> + Send + 'static,
    ) {
        let (tx, rx) = oneshot::channel();
        let task = self.runtime.spawn(async move {
            let _ = tx.send(work.await);
        });
        self.host_tools.pending = Some(Pending { task, rx });
        app.global::<HostTools>().set_loading(true);
    }

    pub fn reload_ports(&mut self, app: &AppWindow) {
        if app.global::<Shell>().get_host_panel() == 3 && self.host_tools.pending.is_none() {
            self.load_inventory(app, true);
        }
    }

    pub fn refresh_host_panel(&mut self, app: &AppWindow) {
        self.load_inventory(app, false);
    }

    fn load_inventory(&mut self, app: &AppWindow, keep_rows: bool) {
        let ui = app.global::<HostTools>();
        let panel = app.global::<Shell>().get_host_panel();
        self.host_tools.pending = None;
        if !keep_rows {
            self.host_tools.ports.clear();
            ui.set_rows(ModelRc::default());
        }
        self.sync_forwards(app);
        clear_messages(&ui);
        ui.set_loading(false);
        ui.set_vnc_history(ModelRc::default());
        ui.set_vnc_saved(ModelRc::default());
        if ui.get_host_id().is_empty() {
            if panel == 5 {
                ui.set_error("Select a connected SSH host to use VNC.".into());
            }
            return;
        }
        let session = match self.host_tools.selected {
            Some(pid) => {
                let Some(ssh) = self
                    .panes
                    .get(&pid)
                    .filter(|p| p.conn_state == PaneConnState::Connected)
                    .and_then(|p| p.ssh_session.clone())
                else {
                    ui.set_error("That SSH session disconnected. Choose a connected host.".into());
                    return;
                };
                Some(ssh)
            }
            None if panel == 4 && ui.get_host_id() == "local" => None,
            _ => return,
        };
        let query = match panel {
            5 => {
                self.load_vnc_destinations(&ui);
                return;
            }
            3 => Inventory::Listeners,
            4 => match ui.get_engine() {
                1 => Inventory::Podman,
                2 => Inventory::Incus,
                _ => Inventory::Docker,
            },
            _ => return,
        };
        self.run_host_job(app, async move {
            let output = query.fetch(session.as_deref()).await?;
            Ok(Response::Inventory(query, output))
        });
    }

    pub(super) fn poll_host_panel(&mut self, app: &AppWindow) {
        let sh = app.global::<Shell>();
        if sh.get_host_panel() == 0 {
            if self.host_tools.pending.take().is_some() {
                app.global::<HostTools>().set_loading(false);
            }
            return;
        }
        self.follow_host_focus(app);
        let ui = app.global::<HostTools>();
        if self.ui_dirty {
            self.sync_host_options(app);
        }
        if std::mem::take(&mut self.host_tools.vnc_list_dirty) && sh.get_host_panel() == 5 {
            self.load_vnc_destinations(&ui);
        }
        if self.host_tools.disconnected {
            self.host_tools.disconnected = false;
            self.host_tools.selected = None;
            ui.set_host_id("".into());
            ui.set_vnc_history(ModelRc::default());
            ui.set_vnc_saved(ModelRc::default());
            ui.set_rows(ModelRc::default());
            ui.set_loading(false);
            ui.set_notice("".into());
            ui.set_error("SSH disconnected. Choose a session to continue.".into());
            self.sync_forwards(app);
        }
        if !self.host_tools.forwards.is_empty()
            && self
                .host_tools
                .last_update
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            self.sync_forwards(app);
        }
        let Some(job) = self.host_tools.pending.as_mut() else {
            return;
        };
        let result = match job.rx.try_recv() {
            Ok(result) => result,
            Err(oneshot::error::TryRecvError::Empty) => return,
            Err(_) => Err("The host request was interrupted.".into()),
        };
        self.host_tools.pending = None;
        ui.set_loading(false);
        match result {
            Err(e) => ui.set_error(e.into()),
            Ok(Response::Inventory(query, text)) => {
                let rows = if query == Inventory::Listeners {
                    self.host_tools.ports = inventory::listeners(&text);
                    self.host_tools.ports.iter().map(Listener::row).collect()
                } else {
                    inventory::instances(query, &text)
                };
                if !ui.get_rows().iter().eq(rows.iter().cloned()) {
                    ui.set_rows(ModelRc::new(VecModel::from(rows)));
                }
            }
            Ok(Response::Forward(f, launch)) => {
                let port = f.listener.local_port;
                let scheme = f.scheme;
                self.host_tools.forwards.push(f);
                self.sync_forwards(app);
                ui.set_local_port("".into());
                if launch {
                    open_viewer(&ui, scheme, port);
                } else {
                    ui.set_notice(
                        format!(
                            "Forwarding on 127.0.0.1:{port} until you stop it or disconnect SSH."
                        )
                        .into(),
                    );
                }
            }
        }
    }

    fn sync_forwards(&mut self, app: &AppWindow) {
        self.host_tools.last_update = Some(Instant::now());
        let items: Vec<_> = self
            .host_tools
            .forwards
            .iter()
            .filter(|f| Some(f.pane) == self.host_tools.selected)
            .map(|f| ForwardRow {
                port: i32::from(f.listener.local_port),
                scheme: f.scheme.to_ascii_uppercase().into(),
                remote: if f.host.contains(':') {
                    format!("[{}]:{}", f.host, f.port)
                } else {
                    format!("{}:{}", f.host, f.port)
                }
                .into(),
                error: f.listener.last_error().unwrap_or_default().into(),
            })
            .collect();
        let ui = app.global::<HostTools>();
        if !ui.get_forwards().iter().eq(items.iter().cloned()) {
            ui.set_forwards(ModelRc::new(VecModel::from(items)));
        }
    }

    pub fn copy_remote_port(&self, app: &AppWindow, index: i32) {
        let Some(row) = self.host_tools.ports.get(index as usize) else {
            return;
        };
        let ui = app.global::<HostTools>();
        clear_messages(&ui);
        let address = if row.address.contains(':') {
            format!("[{}]:{}", row.address, row.port)
        } else {
            format!("{}:{}", row.address, row.port)
        };
        match copy_to_clipboard(&address) {
            Ok(()) => ui.set_notice("Copied server address.".into()),
            Err(err) => ui.set_error(err.into()),
        }
    }

    pub fn open_embedded_vnc(&mut self, app: &AppWindow, index: i32) {
        let ui = app.global::<HostTools>();
        clear_messages(&ui);
        let Some(pane) = self.host_tools.selected else {
            ui.set_error("Choose an SSH host.".into());
            return;
        };
        let target = match app.global::<Shell>().get_host_panel() {
            5 if index == -1 => inventory::vnc_target(&ui.get_destination(), &ui.get_vnc_port()),
            3 => self
                .host_tools
                .ports
                .get(index as usize)
                .map(|r| (r.target(), r.port))
                .ok_or_else(|| "Refresh the ports list.".to_string()),
            _ => return,
        };
        if let Err(err) =
            target.and_then(|(host, port)| self.start_desktop(app, pane, host, port, None))
        {
            ui.set_error(err.into());
        }
    }

    pub fn forward_host_port(&mut self, app: &AppWindow, index: i32, launch: bool) {
        if self.host_tools.pending.is_some() {
            return;
        }
        let ui = app.global::<HostTools>();
        clear_messages(&ui);
        if let Err(message) = self.start_host_forward(app, index, launch) {
            ui.set_error(message.into());
        }
    }

    fn start_host_forward(
        &mut self,
        app: &AppWindow,
        index: i32,
        launch: bool,
    ) -> Result<(), String> {
        let ui = app.global::<HostTools>();
        let pane = self
            .host_tools
            .selected
            .ok_or("Select a connected SSH host.")?;
        let session = self
            .panes
            .get(&pane)
            .filter(|p| p.conn_state == PaneConnState::Connected)
            .and_then(|p| p.ssh_session.clone())
            .ok_or("The SSH session disconnected.")?;
        let (host, port, scheme, local_port) = if index == -1
            && app.global::<Shell>().get_host_panel() == 5
        {
            let (host, port) = inventory::vnc_target(&ui.get_destination(), &ui.get_vnc_port())?;
            (host, port, "vnc", 0)
        } else {
            let row = self
                .host_tools
                .ports
                .get(index as usize)
                .ok_or("Refresh the list and select a port.")?;
            let scheme = match ui.get_protocol() {
                1 => "https",
                2 => "vnc",
                _ => "http",
            };
            let local = ui.get_local_port();
            let bind = if local.trim().is_empty() {
                0
            } else {
                local
                    .trim()
                    .parse::<u16>()
                    .ok()
                    .filter(|p| *p > 0)
                    .ok_or("Enter a local port from 1 to 65535 or leave it blank.")?
            };
            (row.target(), row.port, scheme, bind)
        };
        if let Some(f) = self.host_tools.forwards.iter_mut().find(|f| {
            f.pane == pane
                && f.host == host
                && f.port == port
                && (local_port == 0 || local_port == f.listener.local_port)
        }) {
            f.scheme = scheme;
            let bound = f.listener.local_port;
            self.sync_forwards(app);
            if launch {
                open_viewer(&ui, scheme, bound);
            } else {
                ui.set_notice(format!("Already forwarding on 127.0.0.1:{bound}").into());
            }
            return Ok(());
        }
        self.run_host_job(app, async move {
            let listener = SessionForward::start(&session, &host, port, local_port)
                .await
                .map_err(|e| e.to_string())?;
            Ok(Response::Forward(
                Forward {
                    pane,
                    host,
                    port,
                    scheme,
                    listener,
                },
                launch,
            ))
        });
        Ok(())
    }

    pub fn forward_action(&mut self, app: &AppWindow, port: i32, action: ForwardAction) {
        let Some(idx) = self.host_tools.forwards.iter().position(|f| {
            Some(f.pane) == self.host_tools.selected && i32::from(f.listener.local_port) == port
        }) else {
            return;
        };
        let ui = app.global::<HostTools>();
        clear_messages(&ui);
        match action {
            ForwardAction::Stop => {
                self.host_tools.forwards.remove(idx);
                self.sync_forwards(app);
            }
            ForwardAction::Copy => match copy_to_clipboard(&format!("127.0.0.1:{port}")) {
                Ok(()) => ui.set_notice("Copied local address.".into()),
                Err(e) => ui.set_error(e.into()),
            },
            ForwardAction::Open => {
                open_viewer(&ui, self.host_tools.forwards[idx].scheme, port as u16)
            }
        }
    }
}

pub enum ForwardAction {
    Stop,
    Copy,
    Open,
}
