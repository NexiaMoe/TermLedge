use super::{AppController, AppWindow, PaneConnState, PaneId, SplitTree, TabId, TabKind, TabState};
use crate::vnc::{self, Input, Status};
use slint::{ComponentHandle, Image};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};
use termledge_ui::{HostTools, RemoteDesktop};
use tokio::sync::{mpsc, watch};
use zeroize::Zeroizing;

pub(super) struct Desktop {
    pub pane: PaneId,
    pub host: String,
    port: u16,
    title: String,
    input: mpsc::Sender<Input>,
    status: watch::Receiver<Status>,
    task: tokio::task::JoinHandle<()>,
    keys: HashSet<u32>,
    pointer: (u8, u16, u16),
    error: Option<String>,
    clipboard: vnc::clipboard::Clipboard,
    copy_until: Option<Instant>,
    notice_until: Option<Instant>,
    history_pending: bool,
    mac_keys: bool,
    quality: watch::Sender<Option<vnc::Depth>>,
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Desktop {
    pub fn disconnect(&mut self, message: &str) {
        self.task.abort();
        self.error = Some(message.to_owned());
    }
    fn send(&mut self, input: Input) {
        if self.error.is_none() && self.input.try_send(input).is_err() {
            self.disconnect("VNC input interrupted. Reconnect to continue.");
        }
    }
    fn notice(&mut self, ui: &RemoteDesktop<'_>, message: &str) {
        ui.set_clipboard_notice(message.into());
        self.notice_until = Some(Instant::now() + Duration::from_secs(4));
    }

    fn get_remote(&mut self, ui: &RemoteDesktop<'_>) {
        self.copy_until = None;
        let message = match self.clipboard.remote.borrow_and_update().as_ref() {
            Some(Ok(text)) if !text.is_empty() => {
                if ui.invoke_write_clipboard(text.as_str().into()) {
                    "Copied remote text"
                } else {
                    "Cannot write local clipboard"
                }
            }
            Some(Err(message)) => *message,
            _ => "No remote text available",
        };
        self.notice(ui, message);
    }

    fn poll_clipboard(&mut self, ui: &RemoteDesktop<'_>) {
        let now = Instant::now();
        if self.notice_until.is_some_and(|t| now >= t) {
            self.notice_until = None;
            ui.set_clipboard_notice("".into());
        }
        if let Some(until) = self.copy_until {
            if now >= until {
                self.copy_until = None;
                self.notice(ui, "No new clipboard text from server");
            } else if self.clipboard.remote.has_changed().unwrap_or(false)
                && self.clipboard.remote.borrow().is_some()
            {
                self.get_remote(ui);
            }
        }
    }

    fn release(&mut self) {
        for key in std::mem::take(&mut self.keys) {
            self.send(Input::Key(key, false));
        }
        if self.pointer.0 != 0 {
            self.pointer.0 = 0;
            self.send(Input::Pointer(0, self.pointer.1, self.pointer.2));
        }
    }
}

impl AppController {
    pub(super) fn start_desktop(
        &mut self,
        app: &AppWindow,
        pane: PaneId,
        host: String,
        port: u16,
        retry: Option<TabId>,
    ) -> Result<(), String> {
        let ssh = self
            .panes
            .get(&pane)
            .filter(|p| p.conn_state == PaneConnState::Connected)
            .and_then(|p| p.ssh_session.as_ref())
            .ok_or("Reconnect the original SSH session first.")?;
        let handle = ssh.handle();
        let (input, events) = mpsc::channel(512);
        let (state, status) = watch::channel(Status::Connecting);
        let (clipboard, peer) = vnc::clipboard::channel();
        let preferred = retry
            .and_then(|id| self.desktops.get(&id))
            .and_then(|d| *d.quality.borrow());
        let (quality, quality_rx) = watch::channel(preferred);
        let dest = host.clone();
        let task = self.runtime.spawn(async move {
            let result = async {
                let stream = tokio::time::timeout(
                    Duration::from_secs(15),
                    handle.channel_open_direct_tcpip(dest, port.into(), "127.0.0.1", 0),
                )
                .await
                .map_err(|_| anyhow::anyhow!("The VNC server took too long to respond. Check the address and port."))?
                .map_err(|err| {
                    use russh::{ChannelOpenFailure, Error::ChannelOpenFailure as OpenFailed};
                    tracing::warn!(%err, "Could not open the VNC connection over SSH");
                    let message = match err {
                        OpenFailed(ChannelOpenFailure::ConnectFailed) =>
                            "The SSH host couldn’t reach the VNC server. Check the address and port, and make sure VNC is running.",
                        OpenFailed(ChannelOpenFailure::AdministrativelyProhibited) =>
                            "The SSH server denied port forwarding to this destination.",
                        OpenFailed(ChannelOpenFailure::ResourceShortage) =>
                            "The SSH server is out of resources. Try again later.",
                        _ => "Couldn’t open the VNC connection. Check your SSH session and try again.",
                    };
                    anyhow::anyhow!(message)
                })?;
                vnc::run(stream.into_stream(), &state, events, peer, quality_rx).await
            }
            .await;
            let message = result
                .err()
                .map(|e| e.to_string())
                .unwrap_or_else(|| "VNC connection closed.".into());
            state.send_replace(Status::Closed(message));
        });
        let id = retry.unwrap_or_else(|| {
            let id = self.next_tab_id;
            self.next_tab_id += 1;
            let workspace_id = self.settings.active_workspace_id.clone();
            self.tabs.push(TabState {
                id,
                workspace_id: workspace_id.clone(),
                kind: TabKind::Vnc,
                tree: SplitTree::single(0),
                focused_pane: 0,
                broadcast_enabled: false,
            });
            self.active_tab_by_ws.insert(workspace_id, id);
            id
        });
        let destination = if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        let title = format!("{destination} via {}", self.panes[&pane].title);
        let mac_keys = self
            .desktops
            .get(&id)
            .map(|d| d.mac_keys)
            .unwrap_or_else(|| self.panes[&pane].icon_id == "macos" && host == "127.0.0.1");
        self.desktops.insert(
            id,
            Desktop {
                pane,
                host,
                port,
                title,
                input,
                status,
                task,
                keys: HashSet::new(),
                pointer: (0, 0, 0),
                clipboard,
                quality,
                copy_until: None,
                notice_until: None,
                history_pending: true,
                mac_keys,
                error: None,
            },
        );
        if retry.is_some() {
            app.global::<RemoteDesktop>().set_session(0);
        } else {
            self.close_host_panel(app);
        }
        self.sync_ui(app);
        Ok(())
    }

    pub fn change_desktop_destination(&mut self, app: &AppWindow) {
        let Some(d) = self.active_desktop() else {
            return;
        };
        let (pane, host, port) = (d.pane, d.host.clone(), d.port);
        // A different tab or a manual host selection may have changed the form.
        self.close_host_panel(app);
        self.open_host_panel(app, 5);
        let ui = app.global::<HostTools>();
        if ui.get_host_id().as_str() == pane.to_string() {
            ui.set_destination(host.into());
            ui.set_vnc_port(port.to_string().into());
        }
    }

    pub fn reconnect_desktop(&mut self, app: &AppWindow) {
        let Some(id) = self.active_tab_id() else {
            return;
        };
        let Some(d) = self.desktops.get(&id) else {
            return;
        };
        if let Err(err) = self.start_desktop(app, d.pane, d.host.clone(), d.port, Some(id)) {
            if let Some(d) = self.desktops.get_mut(&id) {
                d.disconnect(&err);
            }
            self.sync_desktop(app);
        }
    }

    pub(super) fn disconnect_desktops(&mut self, pid: PaneId) {
        for d in self.desktops.values_mut().filter(|d| d.pane == pid) {
            d.disconnect("SSH disconnected. Reconnect the SSH session first.");
        }
    }

    pub(super) fn sync_desktop(&mut self, app: &AppWindow) {
        // The first decoded frame confirms login, including when another tab is active.
        let connected: Vec<_> = self
            .desktops
            .values_mut()
            .filter_map(|d| {
                if d.history_pending && matches!(*d.status.borrow(), Status::Desktop(..)) {
                    d.history_pending = false;
                    Some((d.pane, d.host.clone(), d.port))
                } else {
                    None
                }
            })
            .collect();
        for (pid, address, port) in connected {
            self.record_vnc(app, pid, &address, port);
        }
        let ui = app.global::<RemoteDesktop>();
        let active = self
            .active_tab_id()
            .filter(|id| self.desktops.contains_key(id));
        let previous = ui.get_session() as TabId;
        let current = active.unwrap_or(0);
        if previous != current {
            if let Some(d) = self.desktops.get_mut(&previous) {
                d.copy_until = None;
                d.release();
            }
            ui.set_clipboard_notice("".into());
            ui.set_session(current as i32);
            ui.set_frame(Image::default());
            ui.set_login(false);
            ui.set_error("".into());
        }
        let Some(d) = self.desktops.get_mut(&current) else {
            return;
        };
        if previous != current {
            ui.set_mac_keys(d.mac_keys);
            ui.set_quality(d.quality.borrow().map_or(0, |q| q as i32));
        }
        if d.error.is_none() && matches!(*d.status.borrow(), Status::Desktop(..)) {
            d.poll_clipboard(&ui);
        }
        if previous == current && !d.status.has_changed().unwrap_or(true) && d.error.is_none() {
            return;
        }
        if d.status.has_changed().is_err() && d.error.is_none() {
            let message = match &*d.status.borrow() {
                Status::Closed(e) => e.clone(),
                _ => "VNC connection closed.".into(),
            };
            d.error = Some(message);
        }
        ui.set_target(d.title.clone().into());
        if let Some(err) = &d.error {
            if ui.get_error().as_str() != err {
                ui.set_error(err.clone().into());
                ui.set_login(false);
                ui.set_frame(Image::default());
            }
            return;
        }
        let state = d.status.borrow_and_update();
        ui.set_login(matches!(*state, Status::Password));
        ui.set_error("".into());
        match &*state {
            Status::Desktop(frame, depth) => {
                ui.set_depth(*depth as i32);
                ui.set_frame(Image::from_rgba8(frame.clone()));
            }
            Status::Closed(e) => {
                ui.set_error(e.clone().into());
                ui.set_frame(Image::default());
            }
            _ => ui.set_frame(Image::default()),
        }
    }

    fn active_desktop(&mut self) -> Option<&mut Desktop> {
        let id = self.active_tab_id()?;
        self.desktops.get_mut(&id)
    }
    pub fn desktop_password(&mut self, password: &str) {
        if let Some(d) = self.active_desktop()
            && matches!(*d.status.borrow(), Status::Password)
        {
            d.send(Input::Password(Zeroizing::new(password.to_owned())));
        }
    }
    pub fn desktop_quality(&mut self, app: &AppWindow, value: i32) {
        if let Some(d) = self.active_desktop() {
            let preferred = vnc::Depth::from_menu(value);
            d.quality.send_replace(preferred);
            app.global::<RemoteDesktop>()
                .set_quality(preferred.map_or(0, |q| q as i32));
        }
    }

    pub fn desktop_mac_keys(&mut self, app: &AppWindow, enabled: bool) {
        if let Some(d) = self.active_desktop() {
            d.release();
            d.mac_keys = enabled;
            app.global::<RemoteDesktop>().set_mac_keys(enabled);
        }
    }

    pub fn desktop_clipboard(&mut self, app: &AppWindow, action: &str, shift: bool) {
        let Some(d) = self.active_desktop() else {
            return;
        };
        if d.error.is_some() || !matches!(*d.status.borrow(), Status::Desktop(..)) {
            return;
        }
        let ui = app.global::<RemoteDesktop>();
        d.copy_until = None;
        let action = action.to_ascii_lowercase();
        match action.as_str() {
            "send" | "v" => {
                match d.clipboard.prepare(&ui.invoke_read_clipboard()) {
                    Ok(paste) => {
                        d.send(Input::Paste(paste));
                        d.notice(&ui, "Sent local text");
                    }
                    Err(err) => {
                        d.notice(&ui, err);
                        return;
                    }
                }
                if action == "send" {
                    return;
                }
            }
            "get" => {
                d.get_remote(&ui);
                return;
            }
            "c" | "x" => {
                // Only a fresh response to a local copy gesture may replace
                // the system clipboard. Other updates stay in this tab.
                d.clipboard.remote.borrow_and_update();
                d.copy_until = Some(Instant::now() + Duration::from_secs(3));
                d.notice(&ui, "Waiting for remote text…");
            }
            _ => return,
        }
        // Some backends only report modifiers on the letter event.
        let modifier = if d.mac_keys { 0xffeb } else { 0xffe3 };
        let add_modifier = !d.keys.contains(&modifier);
        let add_shift = shift && !d.keys.contains(&0xffe1) && !d.keys.contains(&0xffe2);
        if add_modifier {
            d.send(Input::Key(modifier, true));
        }
        if add_shift {
            d.send(Input::Key(0xffe1, true));
        }
        let key = u32::from(action.as_bytes()[0]);
        d.send(Input::Key(key, true));
        d.send(Input::Key(key, false));
        if add_shift {
            d.send(Input::Key(0xffe1, false));
        }
        if add_modifier {
            d.send(Input::Key(modifier, false));
        }
    }

    pub fn desktop_key(&mut self, text: &str, down: bool) {
        let Some(d) = self.active_desktop() else {
            return;
        };
        for ch in text.chars() {
            let Some(mut code) = vnc::keysym(ch) else {
                continue;
            };
            if matches!(ch, '\x11' | '\x16') {
                code = if d.mac_keys { 0xffeb } else { 0xffe3 };
            }
            if down {
                d.keys.insert(code);
            } else if !d.keys.remove(&code) {
                continue;
            }
            d.send(Input::Key(code, down));
        }
    }
    pub fn desktop_release(&mut self) {
        if let Some(d) = self.active_desktop() {
            d.release();
        }
    }
    pub fn desktop_pointer(&mut self, kind: i32, x: f32, y: f32) {
        let Some(d) = self.active_desktop() else {
            return;
        };
        let (w, h) = match &*d.status.borrow() {
            Status::Desktop(f, _) => (f.width(), f.height()),
            _ => return,
        };
        let pixel = |v: f32, n: u32| ((v * n as f32) as u16).min(n as u16 - 1);
        let (x, y) = (pixel(x, w), pixel(y, h));
        let mut mask = d.pointer.0;
        match kind {
            1 | 2 | 4 => mask |= kind as u8,
            -1 | -2 | -4 => mask &= !((-kind) as u8),
            8 | 16 => d.send(Input::Pointer(mask | kind as u8, x, y)),
            _ => {}
        }
        d.pointer = (mask, x, y);
        d.send(Input::Pointer(mask, x, y));
    }
}
