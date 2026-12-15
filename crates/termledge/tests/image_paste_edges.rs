use arboard::ImageData;
use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use termledge::app::{AppController, PaneConnState};
use termledge_core::model::{EnvTag, ProxyConfig};
use termledge_core::store::Store;
use termledge_core::transport::{SessionTransport, TransportError};
use termledge_core::workspace::PaneId;
use termledge_ssh::client::SshConnectConfig;
use termledge_ui::{AppWindow, Shell};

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

fn new_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn controller() -> AppController {
    let db = Store::open_in_memory().unwrap();
    AppController::new(Arc::new(Mutex::new(db)), new_runtime())
}

#[derive(Default)]
struct RecordingTransport(Mutex<Vec<u8>>);

impl RecordingTransport {
    fn take(&self) -> Vec<u8> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }

    fn is_empty(&self) -> bool {
        self.0.lock().unwrap().is_empty()
    }
}

impl SessionTransport for RecordingTransport {
    fn write(&self, data: &[u8]) -> Result<(), TransportError> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(())
    }

    fn resize(&self, _: u16, _: u16) -> Result<(), TransportError> {
        Ok(())
    }

    fn close(&self) {}
}

struct CleanupGuard {
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
}

impl CleanupGuard {
    fn new() -> Self {
        Self {
            files: Vec::new(),
            dirs: Vec::new(),
        }
    }

    fn track_file(&mut self, path: PathBuf) {
        self.files.push(path);
    }

    fn track_dir(&mut self, path: PathBuf) {
        self.dirs.push(path);
    }
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        for file in &self.files {
            let _ = std::fs::remove_file(file);
        }
        for dir in &self.dirs {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

fn open_mock_local_pane(
    ctrl: &mut AppController,
    split: Option<bool>,
) -> (PaneId, Arc<RecordingTransport>) {
    // Avoid launching a real shell while retaining platform-specific quoting.
    let shell = if cfg!(windows) {
        "C:/nonexistent/pwsh.exe"
    } else {
        "/nonexistent/termledge-test-sh"
    };
    let pid = ctrl.open_local_tab(Some(shell), split);
    let log = Arc::new(RecordingTransport::default());
    let pane = ctrl.panes.get_mut(&pid).unwrap();
    if let Some(old) = pane.transport.take() {
        old.close();
    }
    pane.transport = Some(log.clone());
    pane.conn_state = PaneConnState::Connected;
    pane.last_error = None;
    (pid, log)
}

fn open_mock_ssh_pane(
    ctrl: &mut AppController,
    split: Option<bool>,
) -> (PaneId, Arc<RecordingTransport>) {
    let cfg = SshConnectConfig {
        host_label: "mock-ssh".into(),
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
    let pid = ctrl.open_ssh_pane(None, cfg, "server".into(), EnvTag::None, split);
    // Discard queued SSH connection task so no networking ever runs.
    ctrl.runtime = new_runtime();
    let log = Arc::new(RecordingTransport::default());
    let pane = ctrl.panes.get_mut(&pid).unwrap();
    pane.transport = Some(log.clone());
    pane.conn_state = PaneConnState::Connected;
    pane.last_error = None;
    (pid, log)
}

fn rgba_image(width: usize, height: usize, seed: u8) -> (ImageData<'static>, Vec<u8>) {
    let mut bytes = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            let r = seed.wrapping_add((x as u8).wrapping_mul(37));
            let g = seed.wrapping_add((y as u8).wrapping_mul(73));
            let b = r ^ g;
            let a = if (x + y) % 2 == 0 { 255 } else { 128 };
            bytes.extend_from_slice(&[r, g, b, a]);
        }
    }
    let img = ImageData {
        width,
        height,
        bytes: Cow::Owned(bytes.clone()),
    };
    (img, bytes)
}

fn drive_once(ctrl: &mut AppController, app: &AppWindow) {
    ctrl.runtime
        .block_on(async { tokio::time::sleep(Duration::from_millis(10)).await });
    ctrl.tick(app);
}

fn wait_for_write(ctrl: &mut AppController, app: &AppWindow, log: &RecordingTransport) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    while log.is_empty() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for image paste output"
        );
        drive_once(ctrl, app);
    }
    String::from_utf8(log.take()).expect("pasted path must be valid UTF-8")
}

fn drive_for(ctrl: &mut AppController, app: &AppWindow, duration: Duration) {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        drive_once(ctrl, app);
    }
}

fn wait_until_gone(ctrl: &mut AppController, app: &AppWindow, path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for cleanup of {}",
            path.display()
        );
        drive_once(ctrl, app);
    }
}

fn parse_pasted_path(payload: &str, expect_bracketed: bool) -> PathBuf {
    assert!(
        !payload.contains('\r') && !payload.contains('\n'),
        "image paste must not send Enter: {payload:?}"
    );
    let inner = if expect_bracketed {
        payload
            .strip_prefix("\x1b[200~")
            .and_then(|s| s.strip_suffix("\x1b[201~"))
            .unwrap_or_else(|| panic!("expected bracketed paste wrapper, got {payload:?}"))
    } else {
        assert!(
            !payload.contains("\x1b[200~") && !payload.contains("\x1b[201~"),
            "unexpected bracketed paste wrapper: {payload:?}"
        );
        payload
    };
    assert!(!inner.is_empty(), "pasted path must not be empty");
    assert!(
        !inner.chars().any(char::is_control),
        "pasted path must not contain control characters: {inner:?}"
    );
    let unquoted = if let Some(s) = inner.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        if cfg!(windows) {
            s.replace("''", "'")
        } else {
            s.replace("'\\''", "'")
        }
    } else if let Some(s) = inner.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        s.to_owned()
    } else {
        inner.to_owned()
    };
    let path = PathBuf::from(&unquoted);
    assert!(
        path.is_absolute(),
        "pasted path should be absolute: {unquoted:?}"
    );
    assert_eq!(
        path.extension().and_then(|e| e.to_str()),
        Some("png"),
        "pasted path should have .png extension: {unquoted:?}"
    );
    path
}

fn assert_valid_png_rgba(path: &Path, expected_w: u32, expected_h: u32, expected_rgba: &[u8]) {
    let data = std::fs::read(path)
        .unwrap_or_else(|e| panic!("failed to read PNG at {}: {e}", path.display()));
    assert!(
        data.starts_with(b"\x89PNG\r\n\x1a\n"),
        "file does not start with PNG signature"
    );
    let decoder = png::Decoder::new(std::io::Cursor::new(&data));
    let mut reader = decoder.read_info().expect("valid PNG header");
    let mut buf = vec![0; reader.output_buffer_size().expect("PNG buffer size")];
    let info = reader.next_frame(&mut buf).expect("decode PNG frame");
    assert_eq!(info.width, expected_w);
    assert_eq!(info.height, expected_h);
    assert_eq!(info.color_type, png::ColorType::Rgba);
    assert_eq!(info.bit_depth, png::BitDepth::Eight);
    assert_eq!(&buf[..info.buffer_size()], expected_rgba);
}

#[cfg(unix)]
fn assert_owner_only_mode(path: &Path, expected_mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::symlink_metadata(path)
        .unwrap_or_else(|e| panic!("metadata for {}: {e}", path.display()))
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        mode,
        expected_mode,
        "unexpected permissions for {}: got {mode:#o}, expected {expected_mode:#o}",
        path.display()
    );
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
    .find(|path| Path::new(path).is_file());
    if path.is_none() {
        eprintln!(
            "Skipping local SFTP image paste test because OpenSSH sftp-server is unavailable."
        );
    }
    path
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
// A real SSH connection lets us drop just the upload subsystem without
// disrupting the shell or the sidebar's separate SFTP channel.
mod loopback {
    use super::*;
    use russh::{
        Channel, ChannelId,
        keys::{PrivateKey, ssh_key::Algorithm},
        server,
    };
    type Pause = std::sync::mpsc::Sender<(PathBuf, tokio::sync::oneshot::Sender<()>)>;

    // Relay the setup requests in order, holding the OPEN reply until
    // the test has canceled the paste. No writes are pipelined yet.
    async fn pause_at_open(
        io: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
        pipes: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
        pause: Pause,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        const SSH_FXP_OPEN: u8 = 3;
        const SSH_FXP_HANDLE: u8 = 102;
        loop {
            let mut request = vec![0; io.read_u32().await.unwrap() as usize];
            io.read_exact(&mut request).await.unwrap();
            pipes.write_u32(request.len() as u32).await.unwrap();
            pipes.write_all(&request).await.unwrap();
            let mut reply = vec![0; pipes.read_u32().await.unwrap() as usize];
            pipes.read_exact(&mut reply).await.unwrap();
            let opening = request[0] == SSH_FXP_OPEN;
            if opening {
                assert_eq!(reply[0], SSH_FXP_HANDLE);
                let len = u32::from_be_bytes(request[5..9].try_into().unwrap()) as usize;
                let path = std::str::from_utf8(&request[9..9 + len]).unwrap();
                let (resume, wait) = tokio::sync::oneshot::channel();
                pause.send((path.into(), resume)).unwrap();
                wait.await.unwrap();
            }
            io.write_u32(reply.len() as u32).await.unwrap();
            io.write_all(&reply).await.unwrap();
            if opening {
                break;
            }
        }
    }

    struct Loopback {
        pause: Option<Pause>,
        password: String,
        channels: std::collections::HashMap<ChannelId, Channel<server::Msg>>,
        sftps: Vec<ChannelId>,
        log: Arc<RecordingTransport>,
        executable: &'static str,
        events: std::sync::mpsc::Sender<(server::Handle, ChannelId)>,
    }
    impl server::Handler for Loopback {
        type Error = russh::Error;
        async fn auth_password(
            &mut self,
            _: &str,
            password: &str,
        ) -> Result<server::Auth, Self::Error> {
            Ok(if self.password == password {
                server::Auth::Accept
            } else {
                server::Auth::reject()
            })
        }
        async fn channel_open_session(
            &mut self,
            ch: Channel<server::Msg>,
            reply: server::ChannelOpenHandle,
            _: &mut server::Session,
        ) -> Result<(), Self::Error> {
            self.channels.insert(ch.id(), ch);
            reply.accept().await;
            Ok(())
        }
        async fn exec_request(
            &mut self,
            id: ChannelId,
            _: &[u8],
            s: &mut server::Session,
        ) -> Result<(), Self::Error> {
            s.channel_success(id)?;
            s.eof(id)?;
            s.close(id)
        }
        async fn data(
            &mut self,
            id: ChannelId,
            bytes: &[u8],
            _: &mut server::Session,
        ) -> Result<(), Self::Error> {
            if !self.sftps.contains(&id) {
                self.log.write(bytes).unwrap();
            }
            Ok(())
        }
        async fn subsystem_request(
            &mut self,
            id: ChannelId,
            name: &str,
            s: &mut server::Session,
        ) -> Result<(), Self::Error> {
            assert_eq!(name, "sftp");
            let mut io = self.channels.remove(&id).unwrap().into_stream();
            self.sftps.push(id);
            s.channel_success(id)?;
            self.events.send((s.handle(), id)).unwrap();
            let executable = self.executable;
            let pause = if self.sftps.len() == 2 {
                self.pause.take()
            } else {
                None
            };
            tokio::spawn(async move {
                let mut child = tokio::process::Command::new(executable)
                    .args(["-u", "0000"])
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()
                    .unwrap();
                let mut pipes =
                    tokio::io::join(child.stdout.take().unwrap(), child.stdin.take().unwrap());
                if let Some(pause) = pause {
                    pause_at_open(&mut io, &mut pipes, pause).await;
                }
                let _ = tokio::io::copy_bidirectional(&mut io, &mut pipes).await;
            });
            Ok(())
        }
    }
    pub(super) struct Connection {
        pub ctrl: AppController,
        pub pid: PaneId,
        pub log: Arc<RecordingTransport>,
        pub events: std::sync::mpsc::Receiver<(server::Handle, ChannelId)>,
    }
    pub(super) fn open(
        app: &AppWindow,
        executable: &'static str,
        pause: Option<Pause>,
    ) -> Connection {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let log = Arc::new(RecordingTransport::default());
        let (events, rx) = std::sync::mpsc::channel();
        let sock = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let port = sock.local_addr().unwrap().port();
        let password = uuid::Uuid::new_v4().to_string();
        let server = Loopback {
            pause,
            password: password.clone(),
            executable,
            log: log.clone(),
            events,
            channels: Default::default(),
            sftps: vec![],
        };
        rt.spawn(async move {
            let mut config = server::Config::default();
            config
                .keys
                .push(PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap());
            let (stream, _) = sock.accept().await.unwrap();
            let _ = server::run_stream(Arc::new(config), stream, server)
                .await
                .unwrap()
                .await;
        });
        let mut ctrl =
            AppController::new(Arc::new(Mutex::new(Store::open_in_memory().unwrap())), rt);
        let pid = ctrl.open_ssh_pane(
            None,
            SshConnectConfig {
                hostname: "127.0.0.1".into(),
                port,
                host_label: "test".into(),
                username: "test".into(),
                password: Some(password),
                identity_file: None,
                key_passphrase: None,
                proxy: ProxyConfig::None,
                keepalive_secs: 0,
                cols: 90,
                rows: 24,
            },
            "server".into(),
            EnvTag::None,
            None,
        );
        let start = Instant::now();
        while !ctrl.sftp_clients.contains_key(&pid) {
            ctrl.tick(app);
            if let Some((_, tx)) = ctrl.panes.get_mut(&pid).unwrap().pending_host_key.take() {
                tx.send(true).unwrap();
            }
            assert!(
                start.elapsed() < Duration::from_secs(8),
                "no SFTP {:?}",
                ctrl.explorer_error
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        rx.try_recv().expect("sidebar SFTP opened");
        Connection {
            ctrl,
            pid,
            log,
            events: rx,
        }
    }
}

#[test]
fn local_image_paste_writes_private_png_respects_bracketed_paste_and_cleans_up_on_close() {
    let app = headless_window();
    let mut ctrl = controller();
    let (pid, log) = open_mock_local_pane(&mut ctrl, None);
    ctrl.runtime = new_runtime();
    assert_eq!(ctrl.active_focused_pane_id(), Some(pid));

    let mut guard = CleanupGuard::new();

    // Plain paste (bracketed paste disabled).
    let (img1, rgba1) = rgba_image(3, 2, 11);
    ctrl.paste_image_to_pane(pid, img1);
    let payload1 = wait_for_write(&mut ctrl, &app, &log);
    let path1 = parse_pasted_path(&payload1, false);
    guard.track_file(path1.clone());
    assert_valid_png_rgba(&path1, 3, 2, &rgba1);
    #[cfg(unix)]
    assert_owner_only_mode(&path1, 0o600);

    // Bracketed paste enabled.
    ctrl.panes[&pid].engine.advance(b"\x1b[?2004h");
    let (img2, rgba2) = rgba_image(2, 4, 97);
    ctrl.paste_image_to_pane(pid, img2);
    let payload2 = wait_for_write(&mut ctrl, &app, &log);
    let path2 = parse_pasted_path(&payload2, true);
    guard.track_file(path2.clone());
    assert_ne!(path1, path2, "each pasted image must use a unique path");
    assert_valid_png_rgba(&path2, 2, 4, &rgba2);
    #[cfg(unix)]
    assert_owner_only_mode(&path2, 0o600);

    ctrl.close_pane(pid);
    wait_until_gone(&mut ctrl, &app, &path1);
    wait_until_gone(&mut ctrl, &app, &path2);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn ssh_image_paste_uploads_private_tmp_png_and_cleans_up_on_close() {
    let Some(executable) = sftp_server_path() else {
        return;
    };
    let app = headless_window();
    let loopback::Connection {
        mut ctrl,
        pid,
        log,
        events,
    } = loopback::open(&app, executable, None);
    assert_eq!(ctrl.active_focused_pane_id(), Some(pid));

    let mut guard = CleanupGuard::new();

    // Plain SSH paste (bracketed paste disabled).
    let (img1, rgba1) = rgba_image(4, 3, 42);
    ctrl.paste_image_to_pane(pid, img1);
    let payload1 = wait_for_write(&mut ctrl, &app, &log);
    let remote_path1 = parse_pasted_path(&payload1, false);
    let remote_str1 = remote_path1.to_str().expect("UTF-8 remote path");
    assert!(
        remote_str1.starts_with("/tmp/"),
        "SSH image path must live under /tmp, got {remote_str1:?}"
    );
    let remote_dir1 = remote_path1
        .parent()
        .expect("remote image parent dir")
        .to_path_buf();
    assert_ne!(
        remote_dir1,
        Path::new("/tmp"),
        "SSH image should live in a unique private subdir under /tmp"
    );
    guard.track_file(remote_path1.clone());
    guard.track_dir(remote_dir1.clone());

    assert_valid_png_rgba(&remote_path1, 4, 3, &rgba1);
    assert_owner_only_mode(&remote_path1, 0o600);
    assert_owner_only_mode(&remote_dir1, 0o700);

    // Simulate a server-side idle timeout. The next paste must reconnect
    // on this SSH session and still be able to clean up the original file.
    let (handle, channel) = events.try_recv().expect("image SFTP opened");
    ctrl.runtime.block_on(handle.close(channel)).unwrap();
    drive_for(&mut ctrl, &app, Duration::from_millis(100));
    assert!(ctrl.panes[&pid].conn_state == PaneConnState::Connected);

    ctrl.panes[&pid].engine.advance(b"\x1b[?2004h");
    // Exercise several batches of pipelined writes with incompressible pixels.
    use rand::{Rng, SeedableRng};
    let mut rgba2 = vec![0u8; 512 * 512 * 4];
    rand::rngs::StdRng::seed_from_u64(88).fill_bytes(&mut rgba2);
    let img2 = ImageData {
        width: 512,
        height: 512,
        bytes: Cow::Owned(rgba2.clone()),
    };
    ctrl.paste_image_to_pane(pid, img2);
    let payload2 = wait_for_write(&mut ctrl, &app, &log);
    let remote_path2 = parse_pasted_path(&payload2, true);
    let remote_str2 = remote_path2.to_str().expect("UTF-8 remote path");
    assert!(
        remote_str2.starts_with("/tmp/"),
        "SSH image path must live under /tmp, got {remote_str2:?}"
    );
    let remote_dir2 = remote_path2
        .parent()
        .expect("remote image parent dir")
        .to_path_buf();
    assert_ne!(remote_dir1, remote_dir2);
    guard.track_file(remote_path2.clone());
    guard.track_dir(remote_dir2.clone());

    assert!(std::fs::metadata(&remote_path2).unwrap().len() > 512 * 1024);
    assert_valid_png_rgba(&remote_path2, 512, 512, &rgba2);
    assert_owner_only_mode(&remote_path2, 0o600);
    assert_owner_only_mode(&remote_dir2, 0o700);

    events.try_recv().expect("image SFTP reopened");
    ctrl.close_pane(pid);
    wait_until_gone(&mut ctrl, &app, &remote_path1);
    wait_until_gone(&mut ctrl, &app, &remote_dir1);
    wait_until_gone(&mut ctrl, &app, &remote_path2);
    wait_until_gone(&mut ctrl, &app, &remote_dir2);
}

#[test]
fn image_paste_never_broadcasts_or_sends_enter() {
    let app = headless_window();
    let mut ctrl = controller();
    let (first, log_first) = open_mock_local_pane(&mut ctrl, None);
    let (second, log_second) = open_mock_local_pane(&mut ctrl, Some(true));
    ctrl.runtime = new_runtime();
    assert_eq!(ctrl.active_focused_pane_id(), Some(second));

    ctrl.request_toggle_broadcast_state();
    assert_eq!(ctrl.target_panes_for_input(second).len(), 2);

    // Pasting to an unfocused pane must be ignored even with broadcast active.
    let (ignored_img, _) = rgba_image(2, 2, 1);
    ctrl.paste_image_to_pane(first, ignored_img);
    drive_for(&mut ctrl, &app, Duration::from_millis(120));
    assert!(log_first.is_empty());
    assert!(log_second.is_empty());

    let mut guard = CleanupGuard::new();
    let (img, rgba) = rgba_image(2, 2, 55);
    ctrl.paste_image_to_pane(second, img);
    let payload = wait_for_write(&mut ctrl, &app, &log_second);
    let path = parse_pasted_path(&payload, false);
    guard.track_file(path.clone());
    assert_valid_png_rgba(&path, 2, 2, &rgba);
    assert!(
        log_first.is_empty(),
        "image paste must never broadcast to sibling splits"
    );

    ctrl.paste_image_to_pane(second, rgba_image(2, 2, 56).0);
    ctrl.handle_term_pointer(first, 0, 0., 0., 1.);
    assert!(ctrl.handle_term_key(first, "\r", false, false, false, false));
    assert_eq!(log_first.take(), b"\r");
    assert!(
        log_second.is_empty(),
        "broadcast Enter must skip a pending pane"
    );
    ctrl.close_pane(second);
    wait_until_gone(&mut ctrl, &app, &path);
}

#[test]
fn disconnected_missing_sftp_serial_and_invalid_images_are_rejected() {
    let app = headless_window();
    let mut ctrl = controller();

    // Disconnected, reconnecting, and transport-less local panes.
    let (local_pid, local_log) = open_mock_local_pane(&mut ctrl, None);
    ctrl.runtime = new_runtime();

    ctrl.panes.get_mut(&local_pid).unwrap().conn_state = PaneConnState::Disconnected;
    ctrl.paste_image_to_pane(local_pid, rgba_image(2, 2, 1).0);
    ctrl.panes.get_mut(&local_pid).unwrap().conn_state = PaneConnState::Reconnecting;
    ctrl.paste_image_to_pane(local_pid, rgba_image(2, 2, 2).0);
    ctrl.panes.get_mut(&local_pid).unwrap().conn_state = PaneConnState::Connected;
    ctrl.panes.get_mut(&local_pid).unwrap().transport = None;
    ctrl.paste_image_to_pane(local_pid, rgba_image(2, 2, 3).0);
    drive_for(&mut ctrl, &app, Duration::from_millis(120));
    assert!(local_log.is_empty());

    // Invalid image payloads on a connected focused local pane.
    ctrl.panes.get_mut(&local_pid).unwrap().transport = Some(local_log.clone());
    let invalid_images = [
        ImageData {
            width: 0,
            height: 2,
            bytes: Cow::Borrowed(&[]),
        },
        ImageData {
            width: 2,
            height: 0,
            bytes: Cow::Borrowed(&[]),
        },
        ImageData {
            width: 2,
            height: 2,
            bytes: Cow::Owned(vec![0u8; 15]),
        },
        ImageData {
            width: usize::MAX,
            height: 2,
            bytes: Cow::Borrowed(&[]),
        },
        ImageData {
            width: 8192,
            height: 4097,
            bytes: Cow::Borrowed(&[]),
        },
    ];
    for bad in invalid_images {
        ctrl.paste_image_to_pane(local_pid, bad);
    }
    drive_for(&mut ctrl, &app, Duration::from_millis(120));
    assert!(
        local_log.is_empty(),
        "invalid images must never write to transport"
    );

    // Connected SSH pane with no SFTP client and no live SSH session must not fall back to local disk.
    let (ssh_pid, ssh_log) = open_mock_ssh_pane(&mut ctrl, None);
    assert_eq!(ctrl.active_focused_pane_id(), Some(ssh_pid));
    ctrl.paste_image_to_pane(ssh_pid, rgba_image(2, 2, 9).0);
    drive_for(&mut ctrl, &app, Duration::from_millis(150));
    assert!(
        ssh_log.is_empty(),
        "SSH pane without SFTP must never paste a local path"
    );

    // Connected focused serial pane must reject image paste.
    let serial_pid = ctrl.open_serial_tab(Default::default(), None);
    ctrl.runtime = new_runtime();
    let serial_log = Arc::new(RecordingTransport::default());
    {
        let pane = ctrl.panes.get_mut(&serial_pid).unwrap();
        pane.transport = Some(serial_log.clone());
        pane.conn_state = PaneConnState::Connected;
    }
    assert_eq!(ctrl.active_focused_pane_id(), Some(serial_pid));
    ctrl.paste_image_to_pane(serial_pid, rgba_image(2, 2, 12).0);
    drive_for(&mut ctrl, &app, Duration::from_millis(120));
    assert!(
        serial_log.is_empty(),
        "serial session must never accept image paste"
    );
}

#[test]
fn stale_target_changes_before_tick_abort_delivery() {
    let app = headless_window();

    // 1. Pane closed while staged result is awaiting tick delivery.
    {
        let mut ctrl = controller();
        let (pid, log) = open_mock_local_pane(&mut ctrl, None);
        ctrl.runtime = new_runtime();
        ctrl.paste_image_to_pane(pid, rgba_image(2, 2, 1).0);
        ctrl.runtime
            .block_on(async { tokio::time::sleep(Duration::from_millis(50)).await });
        ctrl.close_pane(pid);
        drive_for(&mut ctrl, &app, Duration::from_millis(120));
        ctrl.shutdown();
        assert!(log.is_empty(), "closed pane must not receive stale paste");
    }

    // 2. Pane disconnected before tick delivery.
    {
        let mut ctrl = controller();
        let (pid, log) = open_mock_local_pane(&mut ctrl, None);
        ctrl.runtime = new_runtime();
        ctrl.paste_image_to_pane(pid, rgba_image(2, 2, 2).0);
        ctrl.runtime
            .block_on(async { tokio::time::sleep(Duration::from_millis(50)).await });
        ctrl.panes.get_mut(&pid).unwrap().conn_state = PaneConnState::Disconnected;
        drive_for(&mut ctrl, &app, Duration::from_millis(120));
        ctrl.shutdown();
        assert!(
            log.is_empty(),
            "disconnected pane must not receive stale paste"
        );
    }

    // 3. Transport replaced (reconnect) before tick delivery.
    {
        let mut ctrl = controller();
        let (pid, old_log) = open_mock_local_pane(&mut ctrl, None);
        ctrl.runtime = new_runtime();
        ctrl.paste_image_to_pane(pid, rgba_image(2, 2, 3).0);
        ctrl.runtime
            .block_on(async { tokio::time::sleep(Duration::from_millis(50)).await });
        let new_log = Arc::new(RecordingTransport::default());
        ctrl.panes.get_mut(&pid).unwrap().transport = Some(new_log.clone());
        drive_for(&mut ctrl, &app, Duration::from_millis(120));
        ctrl.shutdown();
        assert!(old_log.is_empty());
        assert!(
            new_log.is_empty(),
            "replacement transport must not receive stale paste"
        );
    }

    // 4. Focus switched to another split before tick delivery.
    {
        let mut ctrl = controller();
        let (first, log_first) = open_mock_local_pane(&mut ctrl, None);
        ctrl.runtime = new_runtime();
        ctrl.paste_image_to_pane(first, rgba_image(2, 2, 4).0);
        ctrl.runtime
            .block_on(async { tokio::time::sleep(Duration::from_millis(50)).await });
        let (_second, log_second) = open_mock_local_pane(&mut ctrl, Some(true));
        drive_for(&mut ctrl, &app, Duration::from_millis(120));
        ctrl.shutdown();
        assert!(
            log_first.is_empty(),
            "unfocused pane must not receive stale paste"
        );
        assert!(
            log_second.is_empty(),
            "newly focused split must not receive previous pane's paste"
        );
    }

    // 5. Alternate screen state or overlay changed before tick delivery.
    {
        let mut ctrl = controller();
        let (pid, log) = open_mock_local_pane(&mut ctrl, None);
        ctrl.runtime = new_runtime();
        ctrl.paste_image_to_pane(pid, rgba_image(2, 2, 5).0);
        ctrl.runtime
            .block_on(async { tokio::time::sleep(Duration::from_millis(50)).await });
        ctrl.panes[&pid].engine.advance(b"\x1b[?1049h");
        drive_for(&mut ctrl, &app, Duration::from_millis(120));
        assert!(
            log.is_empty(),
            "pane that switched to alternate screen must not receive stale paste"
        );

        ctrl.paste_image_to_pane(pid, rgba_image(2, 2, 6).0);
        ctrl.runtime
            .block_on(async { tokio::time::sleep(Duration::from_millis(50)).await });
        app.global::<Shell>().set_overlay(2);
        drive_for(&mut ctrl, &app, Duration::from_millis(120));
        app.global::<Shell>().set_overlay(0);
        ctrl.shutdown();
        assert!(
            log.is_empty(),
            "pane behind an open modal overlay must not receive stale paste"
        );
    }
}

#[test]
fn in_flight_paste_blocks_enter_and_cancels_on_escape() {
    let app = headless_window();
    let mut ctrl = controller();
    let (pid, log) = open_mock_local_pane(&mut ctrl, None);
    ctrl.runtime = new_runtime();

    ctrl.paste_image_to_pane(pid, rgba_image(2, 2, 13).0);
    let mac = cfg!(target_os = "macos");
    for key in ["m", "j"] {
        assert!(ctrl.handle_term_key(pid, key, !mac, false, false, mac));
    }
    ctrl.paste_text_to_pane(pid, "unexpected\n");
    ctrl.paste_to_pane(pid);
    assert!(ctrl.handle_term_key(pid, "\r", false, false, false, false));
    assert!(ctrl.handle_term_key(pid, "\n", false, false, false, false));
    assert!(
        log.is_empty(),
        "Enter must be suppressed while an image paste is pending"
    );

    assert!(ctrl.handle_term_key(pid, "\x1b", false, true, false, false));
    assert!(
        !log.take().is_empty(),
        "modified Escape should reach the terminal"
    );
    assert!(ctrl.handle_term_key(pid, "\r", false, false, false, false));
    assert!(
        log.is_empty(),
        "modified Escape should leave the upload pending"
    );
    assert!(ctrl.handle_term_key(pid, "\x1b", false, false, false, false));
    drive_for(&mut ctrl, &app, Duration::from_millis(120));
    ctrl.shutdown();
    assert!(
        log.is_empty(),
        "Esc must cancel the pending image paste without writing to the terminal"
    );
}

#[test]
fn shutdown_removes_staged_local_image() {
    let app = headless_window();
    let mut ctrl = controller();
    let (pid, log) = open_mock_local_pane(&mut ctrl, None);
    ctrl.runtime = new_runtime();

    let mut guard = CleanupGuard::new();
    let (img, rgba) = rgba_image(2, 2, 77);
    ctrl.paste_image_to_pane(pid, img);
    let payload = wait_for_write(&mut ctrl, &app, &log);
    let path = parse_pasted_path(&payload, false);
    guard.track_file(path.clone());
    assert_valid_png_rgba(&path, 2, 2, &rgba);

    ctrl.shutdown();
    assert!(
        !path.exists(),
        "shutdown should remove staged local image {}",
        path.display()
    );
}

#[test]
fn rejected_terminal_write_releases_image_immediately() {
    struct FailedWrite(Arc<RecordingTransport>);
    impl SessionTransport for FailedWrite {
        fn write(&self, data: &[u8]) -> Result<(), TransportError> {
            self.0.write(data)?;
            Err(TransportError::Closed)
        }
        fn resize(&self, _: u16, _: u16) -> Result<(), TransportError> {
            Ok(())
        }
        fn close(&self) {}
    }

    let app = headless_window();
    let mut ctrl = controller();
    let (pid, log) = open_mock_local_pane(&mut ctrl, None);
    ctrl.runtime = new_runtime();
    ctrl.panes.get_mut(&pid).unwrap().transport = Some(Arc::new(FailedWrite(log.clone())));
    ctrl.paste_image_to_pane(pid, rgba_image(3, 2, 27).0);
    let payload = wait_for_write(&mut ctrl, &app, &log);
    let path = parse_pasted_path(&payload, false);
    wait_until_gone(&mut ctrl, &app, &path);
    assert!(ctrl.panes.contains_key(&pid));
}

#[test]
fn paste_from_terminal_with_find_open_only_cancels_on_state_change() {
    let app = headless_window();
    let mut ctrl = controller();
    let (pid, log) = open_mock_local_pane(&mut ctrl, None);
    ctrl.runtime = new_runtime();
    ctrl.paste_image_to_pane(pid, rgba_image(2, 2, 5).0);
    ctrl.panes.get_mut(&pid).unwrap().find_open = true;
    drive_for(&mut ctrl, &app, Duration::from_millis(100));
    assert!(log.is_empty());
    let (img, rgba) = rgba_image(2, 2, 6);
    ctrl.paste_image_to_pane(pid, img);
    let path = parse_pasted_path(&wait_for_write(&mut ctrl, &app, &log), false);
    assert_valid_png_rgba(&path, 2, 2, &rgba);
    ctrl.shutdown();
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn cancel_after_server_creates_file_before_open_reply_cleans_up() {
    let Some(executable) = sftp_server_path() else {
        return;
    };
    let app = headless_window();
    let (pause, rx) = std::sync::mpsc::channel();
    let mut conn = loopback::open(&app, executable, Some(pause));
    conn.ctrl
        .paste_image_to_pane(conn.pid, rgba_image(12, 12, 3).0);
    let (path, resume) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let dir = path.parent().unwrap();
    let mut guard = CleanupGuard::new();
    guard.track_file(path.clone());
    guard.track_dir(dir.into());
    assert_owner_only_mode(dir, 0o700);
    assert_owner_only_mode(&path, 0o600);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
    assert!(
        conn.ctrl
            .handle_term_key(conn.pid, "\x1b", false, false, false, false)
    );
    resume.send(()).unwrap();
    wait_until_gone(&mut conn.ctrl, &app, dir);
    assert!(conn.log.is_empty());
    conn.ctrl.shutdown();
}
