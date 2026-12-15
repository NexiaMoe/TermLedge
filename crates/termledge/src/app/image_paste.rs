use super::{
    AppController, PaneConnState, PaneId, PathShell, SessionTransport, Shell, SshSession,
    open_sftp_stream,
};
use arboard::ImageData;
use slint::ComponentHandle;
use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use termledge_sftp::ImageSession;
use tokio::sync::{Mutex, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const LIFETIME: Duration = Duration::from_secs(3600);
const MAX_PIXELS: usize = 32 * 1024 * 1024;
const MAX_PNG: usize = 32 * 1024 * 1024;
type PasteResult = Result<String, &'static str>;

#[derive(Default)]
pub(super) struct ImagePastes {
    jobs: Vec<Job>,
    notices: HashMap<PaneId, (&'static str, Instant)>,
    clients: HashMap<PaneId, Arc<Mutex<Weak<ImageSession>>>>,
}

struct Job {
    pane: PaneId,
    transport: Weak<dyn SessionTransport>,
    alt_screen: bool,
    find_open: bool,
    result: Option<oneshot::Receiver<PasteResult>>,
    // Dropping this sender releases the file, including during an upload.
    release: Option<oneshot::Sender<()>>,
    worker: JoinHandle<()>,
}

impl ImagePastes {
    pub(super) fn pending(&self, pid: PaneId) -> bool {
        self.jobs
            .iter()
            .any(|job| job.pane == pid && job.result.is_some())
    }

    pub(super) fn notice(&self, pid: PaneId) -> &'static str {
        self.notices.get(&pid).map_or("", |n| n.0)
    }

    pub(super) fn disconnect(&mut self, pid: PaneId) {
        self.clients.remove(&pid);
        self.notices.remove(&pid);
        for job in self.jobs.iter_mut().filter(|j| j.pane == pid) {
            job.release.take();
            job.result.take();
        }
    }

    pub(super) fn shutdown(&mut self, runtime: &tokio::runtime::Runtime) {
        if self.jobs.is_empty() {
            return;
        }
        for job in &mut self.jobs {
            job.result.take();
            job.release.take();
        }
        let jobs = std::mem::take(&mut self.jobs);
        self.clients.clear();
        let cleanup = async move {
            for job in jobs {
                if let Err(err) = job.worker.await {
                    tracing::warn!(%err, "Image cleanup failed");
                }
            }
        };
        // shutdown runs on the UI thread before the SSH handles are closed.
        if tokio::runtime::Handle::try_current().is_ok() {
            runtime.spawn(cleanup);
        } else if runtime
            .block_on(async { timeout(Duration::from_secs(3), cleanup).await })
            .is_err()
        {
            tracing::warn!("Timed out removing temporary images");
        }
    }
}

struct Remote {
    session: Arc<SshSession>,
    channel: Arc<Mutex<Weak<ImageSession>>>,
}

impl Remote {
    // Share a channel while files need cleanup, without keeping idle sessions
    // open after the last image expires. A closed subsystem can be reopened
    // on the same SSH connection without reconnecting the shell.
    async fn client(&self) -> anyhow::Result<Arc<ImageSession>> {
        let mut slot = self.channel.lock().await;
        if let Some(client) = slot.upgrade()
            && client.is_alive().await
        {
            return Ok(client);
        }
        let stream = open_sftp_stream(&self.session.handle()).await?;
        let client = Arc::new(ImageSession::connect(stream).await?);
        *slot = Arc::downgrade(&client);
        Ok(client)
    }
}

fn encode(image: ImageData<'_>) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, image.width as u32, image.height as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&image.bytes)?;
    writer.finish()?;
    Ok(bytes)
}

fn save_local(bytes: &[u8]) -> std::io::Result<tempfile::TempPath> {
    let mut file = tempfile::Builder::new()
        .prefix("termledge-")
        .rand_bytes(20)
        .suffix(".png")
        .tempfile()?;
    file.write_all(bytes)?;
    file.flush()?;
    Ok(file.into_temp_path())
}

async fn stage(
    image: ImageData<'static>,
    remote: Option<Remote>,
    done: oneshot::Sender<PasteResult>,
    mut release: oneshot::Receiver<()>,
) {
    let bytes = match tokio::task::spawn_blocking(move || encode(image)).await {
        Ok(Ok(bytes)) if bytes.len() <= MAX_PNG => bytes,
        Ok(Ok(_)) => {
            let _ = done.send(Err("The PNG exceeds 32 MiB. Try a smaller image."));
            return;
        }
        err => {
            tracing::warn!(?err, "Could not encode clipboard image");
            let _ = done.send(Err("Could not convert the clipboard image to PNG."));
            return;
        }
    };
    if done.is_closed() {
        return;
    }
    let Some(remote) = remote else {
        let file = match tokio::task::spawn_blocking(move || save_local(&bytes)).await {
            Ok(Ok(file)) => file,
            _ => {
                let _ = done.send(Err("Could not save the image in the temporary folder."));
                return;
            }
        };
        let Some(path) = file.to_str() else {
            let _ = done.send(Err("The temporary folder path is not valid text."));
            return;
        };
        if done.send(Ok(path.to_owned())).is_ok() {
            let _ = timeout(LIFETIME, release).await;
        }
        return;
    };
    let client = tokio::select! {
        biased;
        _ = &mut release => return,
        result = timeout(Duration::from_secs(15), remote.client()) => match result {
            Ok(Ok(client)) => client,
            _ => {
                let _ = done.send(Err("Could not open SFTP to paste the image."));
                return;
            }
        }
    };
    if done.is_closed() {
        return;
    }
    let file = match client.create().await {
        Ok(file) => file,
        Err(err) => {
            tracing::warn!(%err, "Could not create remote image directory");
            let _ = done.send(Err(
                "Could not create a private image under /tmp on this host.",
            ));
            return;
        }
    };
    let result = tokio::select! {
        biased;
        _ = &mut release => None,
        value = timeout(Duration::from_secs(90), client.upload(&file, &bytes)) => Some(match value {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => {
                tracing::warn!(%err, "Image upload failed");
                Err("Could not save a private image on this host.")
            }
            Err(_) => Err("The image upload timed out."),
        }),
    };
    drop(bytes);
    // CLOSE is required even when an in-flight write is canceled.
    let closed = client.close(&file).await;
    if let Some(result) = result {
        let result =
            result.and(closed.map_err(|_| "Could not finish saving the image on this host."));
        let success = result.is_ok();
        if done.send(result).is_ok() && success {
            let _ = timeout(LIFETIME, release).await;
        }
    }
    if let Err(err) = client.remove(&file).await {
        // An idle timeout may have closed the SFTP channel while the user
        // was working. Retry cleanup only on the original SSH connection.
        drop(client);
        let retry = async {
            remote.client().await?.remove(&file).await?;
            Ok::<_, anyhow::Error>(())
        };
        if !matches!(timeout(Duration::from_secs(15), retry).await, Ok(Ok(()))) {
            tracing::warn!(%err, "Could not remove the temporary image");
        }
    }
}

impl AppController {
    fn image_notice(&mut self, pid: PaneId, text: &'static str) {
        self.image_pastes
            .notices
            .insert(pid, (text, Instant::now()));
        self.ui_dirty = true;
    }

    pub(super) fn keyboard_paste(&mut self, pid: PaneId) {
        if self.active_focused_pane_id() != Some(pid)
            || self.panes.get(&pid).is_none_or(|p| {
                p.conn_state != PaneConnState::Connected
                    || p.pending_host_key.is_some()
                    || p.transport.is_none()
            })
        {
            return;
        }
        if self.image_pastes.pending(pid) {
            self.image_notice(pid, "Wait for the image or press Esc to cancel.");
            return;
        }
        // Rich text can also offer an image preview. Keep existing text paste
        // behavior and never upload previews behind the user's back.
        let Ok(mut clipboard) = arboard::Clipboard::new() else {
            self.image_notice(pid, "Could not open the clipboard.");
            return;
        };
        match clipboard.get_text() {
            Ok(text) if !text.is_empty() => self.paste_text_to_pane(pid, &text),
            Ok(_) | Err(arboard::Error::ContentNotAvailable) => match clipboard.get_image() {
                Ok(image) => self.paste_image_to_pane(pid, image),
                Err(arboard::Error::ContentNotAvailable) => (),
                Err(_) => self.image_notice(pid, "Could not read the clipboard image."),
            },
            Err(_) => self.image_notice(pid, "Could not read the clipboard."),
        }
    }

    pub fn paste_image_to_pane(&mut self, pid: PaneId, image: ImageData<'static>) {
        if self.active_focused_pane_id() != Some(pid) || self.image_pastes.pending(pid) {
            return;
        }
        let Some(pane) = self.panes.get(&pid) else {
            return;
        };
        if pane.conn_state != PaneConnState::Connected || pane.pending_host_key.is_some() {
            return;
        }
        let Some(transport) = &pane.transport else {
            return;
        };
        if pane.path_shell.is_none() {
            self.image_notice(pid, "Image paste is unavailable in serial sessions.");
            return;
        }
        let pixels = image.width.checked_mul(image.height).unwrap_or(0);
        if pixels == 0 || pixels > MAX_PIXELS || pixels * 4 != image.bytes.len() {
            self.image_notice(pid, "Use a valid image of up to 32 megapixels.");
            return;
        }
        if self.image_pastes.jobs.len() >= 32 {
            self.image_notice(
                pid,
                "Temporary image limit reached. Close unused sessions or try again later.",
            );
            return;
        }
        let remote = if pane.ssh_config.is_some() {
            let Some(session) = pane.ssh_session.clone() else {
                self.image_notice(pid, "Wait for SSH to connect before pasting an image.");
                return;
            };
            Some(Remote {
                session,
                channel: self.image_pastes.clients.entry(pid).or_default().clone(),
            })
        } else {
            None
        };
        let message = if remote.is_some() {
            "Uploading image… Esc to cancel"
        } else {
            "Preparing image… Esc to cancel"
        };
        let (done, result) = oneshot::channel();
        let (release, cancel) = oneshot::channel();
        let worker = self.runtime.spawn(stage(image, remote, done, cancel));
        self.image_pastes.jobs.push(Job {
            pane: pid,
            transport: Arc::downgrade(transport),
            alt_screen: pane.engine.is_alt_screen(),
            find_open: pane.find_open,
            result: Some(result),
            release: Some(release),
            worker,
        });
        self.image_notice(pid, message);
    }

    pub(super) fn image_paste_key(
        &mut self,
        pid: PaneId,
        bytes: &[u8],
        plain_escape: bool,
    ) -> bool {
        if !self.image_pastes.pending(pid) {
            return false;
        }
        if plain_escape {
            for job in self
                .image_pastes
                .jobs
                .iter_mut()
                .filter(|j| j.pane == pid && j.result.is_some())
            {
                job.result.take();
                job.release.take();
            }
            self.image_notice(pid, "Image paste canceled.");
            return true;
        }
        // Never submit an incomplete prompt while an attachment is in flight.
        bytes.iter().any(|b| matches!(b, b'\r' | b'\n'))
    }

    pub(super) fn poll_image_paste(&mut self, app: &termledge_ui::AppWindow) {
        use oneshot::error::TryRecvError;
        let mut jobs = std::mem::take(&mut self.image_pastes.jobs);
        for job in &mut jobs {
            let Some(rx) = job.result.as_mut() else {
                continue;
            };
            let pid = job.pane;
            let valid = self.active_focused_pane_id() == Some(pid)
                && app.global::<Shell>().get_overlay() == 0
                && self.panes.get(&pid).is_some_and(|p| {
                    p.conn_state == PaneConnState::Connected
                        && p.pending_host_key.is_none()
                        && p.find_open == job.find_open
                        && p.engine.is_alt_screen() == job.alt_screen
                        && p.transport
                            .as_ref()
                            .is_some_and(|t| job.transport.ptr_eq(&Arc::downgrade(t)))
                });
            let result = if valid {
                match rx.try_recv() {
                    Ok(result) => result,
                    Err(TryRecvError::Empty) => continue,
                    Err(TryRecvError::Closed) => Err("Image paste was interrupted."),
                }
            } else {
                Err("Image paste canceled because the terminal changed.")
            };
            job.result.take();
            let failure = match result {
                Ok(path) if self.insert_image_path(pid, &path) => {
                    self.image_pastes.notices.remove(&pid);
                    self.ui_dirty = true;
                    continue;
                }
                Ok(_) => "Could not paste the image path.",
                Err(message) => message,
            };
            job.release.take();
            self.image_notice(pid, failure);
        }
        jobs.retain(|job| job.result.is_some() || !job.worker.is_finished());
        self.image_pastes.jobs = jobs;
        let old_len = self.image_pastes.notices.len();
        self.image_pastes.notices.retain(|pid, (_, at)| {
            at.elapsed() < Duration::from_secs(5)
                || self
                    .image_pastes
                    .jobs
                    .iter()
                    .any(|j| j.pane == *pid && j.result.is_some())
        });
        self.ui_dirty |= self.image_pastes.notices.len() != old_len;
    }

    fn insert_image_path(&mut self, pid: PaneId, path: &str) -> bool {
        if path.is_empty() || path.chars().any(char::is_control) {
            return false;
        }
        // A bare path in one bracketed paste lets TUIs recognize an attachment.
        // Unusual temporary directory names still need the shell's quoting rules.
        let windows_shell = matches!(
            self.panes.get(&pid).and_then(|p| p.path_shell.as_ref()),
            Some(PathShell::PowerShell | PathShell::Cmd)
        );
        if path.bytes().all(|b| {
            b.is_ascii_alphanumeric() || b"/._-:".contains(&b) || (windows_shell && b == b'\\')
        }) {
            self.write_path_to_pane(pid, path)
        } else {
            self.drop_explorer_path(pid, path)
        }
    }
}
