//! Exercise the desktop tab over an actual loopback SSH channel. No real
//! hosts, accounts, OS commands, or VNC installation are involved.
use russh::{
    Channel, ChannelId,
    keys::{PrivateKey, ssh_key::Algorithm},
    server,
};
use slint::{
    ComponentHandle, LogicalPosition, Model, PhysicalSize,
    platform::{
        Platform, PointerEventButton, WindowAdapter, WindowEvent,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};
use termledge::app::{AppController, PaneConnState, TabKind};
use termledge_core::{
    model::{EnvTag, ProxyConfig},
    store::Store,
};
use termledge_ssh::client::SshConnectConfig;
use termledge_ui::{AppWindow, HostTools, RemoteDesktop, Shell, Workspace};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

struct Headless(Rc<MinimalSoftwareWindow>);
impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

struct Host(mpsc::Sender<Vec<u8>>);
impl server::Handler for Host {
    type Error = russh::Error;
    async fn auth_password(&mut self, _: &str, _: &str) -> Result<server::Auth, Self::Error> {
        Ok(server::Auth::Accept)
    }
    async fn channel_open_session(
        &mut self,
        _: Channel<server::Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut server::Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }
    async fn exec_request(
        &mut self,
        id: ChannelId,
        cmd: &[u8],
        s: &mut server::Session,
    ) -> Result<(), Self::Error> {
        s.channel_success(id)?;
        if cmd.starts_with(b"sh -c 'PATH=") {
            s.data(id, b"LISTEN 0 10 127.0.0.1:5900 0.0.0.0:*\n".as_slice())?;
        }
        s.eof(id)?;
        s.exit_status_request(id, 0)?;
        s.close(id)
    }
    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<server::Msg>,
        host: &str,
        port: u32,
        _: &str,
        _: u32,
        reply: server::ChannelOpenHandle,
        _: &mut server::Session,
    ) -> Result<(), Self::Error> {
        if (host, port) == ("127.0.0.1", 5900) {
            reply.reject(russh::ChannelOpenFailure::ConnectFailed).await;
            return Ok(());
        }
        assert_eq!((host, port), ("192.0.2.5", 5901));
        reply.accept().await;
        let events = self.0.clone();
        tokio::spawn(async move {
            let mut io = channel.into_stream();
            io.write_all(b"RFB 003.008\n").await.unwrap();
            let mut banner = [0; 12];
            io.read_exact(&mut banner).await.unwrap();
            assert_eq!(&banner, b"RFB 003.008\n");
            io.write_all(&[2, 1, 2]).await.unwrap();
            assert_eq!(io.read_u8().await.unwrap(), 2);
            io.write_all(b"abcdefghijklmnop").await.unwrap();
            let mut response = [0; 16];
            io.read_exact(&mut response).await.unwrap();
            assert_eq!(
                response,
                [
                    0x98, 0x34, 0xf2, 0x5f, 0xaf, 0x59, 0x74, 0x04, 0xc3, 0x68, 0xbf, 0x05, 0xa4,
                    0xb5, 0x09, 0x3c
                ]
            );
            io.write_u32(0).await.unwrap();
            assert_eq!(io.read_u8().await.unwrap(), 1);
            io.write_all(&[0, 100, 0, 50]).await.unwrap();
            io.write_all(&[0; 20]).await.unwrap();
            let mut setup = [0; 50];
            io.read_exact(&mut setup).await.unwrap();
            assert_eq!(&setup[36..40], &[0xc0, 0xa1, 0xe5, 0xce]);
            assert_eq!(&setup[40..], &[3, 0, 0, 0, 0, 0, 0, 100, 0, 50]);
            io.write_all(&[0, 0, 0, 1, 0, 0, 0, 0, 0, 100, 0, 50, 0, 0, 0, 0])
                .await
                .unwrap();
            io.write_all(&[12, 70, 130, 0].repeat(5000)).await.unwrap();
            // An unsolicited clipboard update must stay in the session.
            io.write_all(b"\x03\0\0\0\0\0\0\x05hello").await.unwrap();
            let mut bpp = 32;
            while let Ok(msg) = io.read_u8().await {
                if msg == 6 {
                    let mut pad = [0; 3];
                    io.read_exact(&mut pad).await.unwrap();
                    let len = io.read_u32().await.unwrap() as usize;
                    assert!(len < 100);
                    let mut text = vec![0; len];
                    io.read_exact(&mut text).await.unwrap();
                    events.send(text).unwrap();
                    continue;
                }
                let mut buf = vec![
                    0;
                    match msg {
                        0 => 20,
                        3 => 10,
                        4 => 8,
                        5 => 6,
                        _ => panic!("unknown message"),
                    }
                ];
                buf[0] = msg;
                io.read_exact(&mut buf[1..]).await.unwrap();
                match msg {
                    0 => {
                        bpp = buf[4];
                        assert!(matches!(bpp, 8 | 16 | 32));
                    }
                    3 => {
                        assert_eq!(&buf[2..], &[0, 0, 0, 0, 0, 100, 0, 50]);
                        if buf[1] == 1 {
                            tokio::time::sleep(Duration::from_millis(25)).await;
                            if io.write_all(&[0, 0, 0, 0]).await.is_err() {
                                break;
                            }
                        } else {
                            io.write_all(&[0, 0, 0, 1, 0, 0, 0, 0, 0, 100, 0, 50, 0, 0, 0, 0])
                                .await
                                .unwrap();
                            io.write_all(&vec![255; 5000 * (bpp as usize / 8)])
                                .await
                                .unwrap();
                        }
                    }
                    _ => {
                        if buf == [4, 1, 0, 0, 0, 0, 0, b'c'] {
                            tokio::time::sleep(Duration::from_millis(35)).await;
                            io.write_all(b"\x03\0\0\0\0\0\0\x04caf\xe9").await.unwrap();
                        }
                        events.send(buf).unwrap();
                    }
                }
            }
            let _ = events.send(vec![]);
        });
        Ok(())
    }
}

#[test]
fn ssh_desktop_tab_handles_login_scaled_pointer_keys_and_close() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless(window.clone()))).unwrap();
    let app = AppWindow::new().unwrap();
    app.show().unwrap();
    window.set_size(PhysicalSize::new(1000, 672));
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (tx, rx) = mpsc::channel();
    let socket = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let port = socket.local_addr().unwrap().port();
    rt.spawn(async move {
        let mut config = server::Config::default();
        config
            .keys
            .push(PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap());
        let (stream, _) = socket.accept().await.unwrap();
        let _ = server::run_stream(Arc::new(config), stream, Host(tx))
            .await
            .unwrap()
            .await;
    });
    let mut ctrl = AppController::new(Arc::new(Mutex::new(Store::open_in_memory().unwrap())), rt);
    let pid = ctrl.open_ssh_pane(
        None,
        SshConnectConfig {
            hostname: "127.0.0.1".into(),
            port,
            host_label: "demo".into(),
            username: "test".into(),
            password: Some("test".into()),
            identity_file: None,
            key_passphrase: None,
            proxy: ProxyConfig::None,
            keepalive_secs: 0,
            cols: 80,
            rows: 24,
        },
        "server".into(),
        EnvTag::None,
        None,
    );
    let original = ctrl.active_tab_id().unwrap();
    let shell = app.global::<Shell>();
    let tools = app.global::<HostTools>();
    let ui = app.global::<RemoteDesktop>();
    let wait = |ctrl: &mut AppController, done: &dyn Fn(&AppController) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(6);
        while !done(ctrl) {
            ctrl.tick(&app);
            if let Some((_, tx)) = ctrl.panes.get_mut(&pid).unwrap().pending_host_key.take() {
                tx.send(true).unwrap();
            }
            assert!(
                Instant::now() < deadline,
                "tools={} desktop={} clipboard={} quality={} depth={}",
                tools.get_error(),
                ui.get_error(),
                ui.get_clipboard_notice(),
                ui.get_quality(),
                ui.get_depth()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    ctrl.open_tool_panel(&app, 3);
    assert_eq!(shell.get_overlay(), 0);
    wait(&mut ctrl, &|_| tools.get_rows().row_count() == 1);
    assert_eq!(tools.get_host_id().as_str(), pid.to_string());
    // The panel follows a tab change, clears stale results and restores the
    // original host. Refreshing the list also keeps the terminal selected.
    let home = ctrl.open_hosts_tab();
    ctrl.sync_ui(&app);
    assert!(tools.get_host_id().is_empty());
    assert_eq!(tools.get_rows().row_count(), 0);
    ctrl.select_tab(original);
    ctrl.sync_ui(&app);
    wait(&mut ctrl, &|_| tools.get_rows().row_count() == 1);
    ctrl.reload_ports(&app);
    assert_eq!(tools.get_rows().row_count(), 1);
    wait(&mut ctrl, &|_| !tools.get_loading());
    ctrl.close_tab(home);
    assert_eq!(ctrl.active_tab_id(), Some(original));
    // In tall windows the form and the desktop toolbar must stay at the
    // top. Locate each control by changing its text between renders.
    let render_top = |rows: usize| {
        let mut pixels = vec![slint::Rgb8Pixel::default(); 1000 * 960];
        slint::platform::update_timers_and_animations();
        window.request_redraw();
        window.draw_if_needed(|r| {
            r.render(&mut pixels, 1000);
        });
        pixels.truncate(1000 * rows);
        pixels
    };
    window.set_size(PhysicalSize::new(1000, 960));
    ctrl.open_tool_panel(&app, 5);
    let form = render_top(300);
    tools.set_vnc_port("5999".into());
    assert!(
        form != render_top(300),
        "VNC port field moved down the panel"
    );
    tools.set_vnc_port("5900".into());
    ctrl.open_embedded_vnc(&app, -1);
    let failed = ctrl.active_tab_id().unwrap();
    wait(&mut ctrl, &|_| !ui.get_error().is_empty());
    assert!(ui.get_error().contains("address and port"));
    assert!(!ui.get_error().contains("ConnectFailed"));
    assert!(ui.get_target().contains("127.0.0.1:5900"));
    let header = render_top(100);
    let title = ui.get_target();
    ui.set_target("".into());
    assert!(
        header != render_top(100),
        "VNC toolbar moved off the top edge"
    );
    ui.set_target(title);
    window.set_size(PhysicalSize::new(1000, 672));
    tools.set_destination("192.0.2.77".into());
    tools.set_vnc_port("5999".into());
    ctrl.change_desktop_destination(&app);
    assert_eq!(shell.get_host_panel(), 5);
    assert_eq!(tools.get_host_id().as_str(), pid.to_string());
    assert_eq!(tools.get_destination(), "127.0.0.1");
    assert_eq!(tools.get_vnc_port(), "5900");
    assert_eq!(tools.get_vnc_history().row_count(), 0);
    assert!(!ctrl.save_vnc(&app, " "));
    assert!(ctrl.save_vnc(&app, "Local desktop"));
    assert_eq!(tools.get_vnc_saved().row_count(), 1);
    ctrl.close_tab(failed);
    ctrl.sync_ui(&app);
    tools.set_destination("192.0.2.5".into());
    tools.set_vnc_port("5901".into());
    ctrl.open_embedded_vnc(&app, -1);
    let tab = ctrl.active_tab_id().unwrap();
    assert_ne!(tab, original);
    assert_eq!(ctrl.tabs.last().unwrap().kind, TabKind::Vnc);
    assert_eq!(shell.get_host_panel(), 0);
    assert_eq!(app.global::<Workspace>().get_tab_kind(), 3);
    wait(&mut ctrl, &|_| ui.get_login());
    ctrl.desktop_password("test");
    wait(&mut ctrl, &|_| ui.get_frame().size().width == 100);
    assert_eq!(ui.get_quality(), 0);
    assert_eq!(ui.get_depth(), 3);
    let copied = Rc::new(RefCell::new(String::new()));
    let local = copied.clone();
    ui.on_write_clipboard(move |text| {
        *local.borrow_mut() = text.to_string();
        true
    });
    ui.on_read_clipboard(|| "café\r\nnext".into());
    let ctrl = Rc::new(RefCell::new(ctrl));
    let c = ctrl.clone();
    let weak = app.as_weak();
    ui.on_clipboard(move |action, shift| {
        c.borrow_mut()
            .desktop_clipboard(&weak.unwrap(), &action, shift)
    });
    let c = ctrl.clone();
    ui.on_pointer(move |kind, x, y| c.borrow_mut().desktop_pointer(kind, x, y));
    let c = ctrl.clone();
    ui.on_key(move |text, down| c.borrow_mut().desktop_key(&text, down));
    slint::platform::update_timers_and_animations();
    let mut rgb = vec![slint::Rgb8Pixel::default(); 1000 * 672];
    window.draw_if_needed(|r| {
        r.render(&mut rgb, 1000);
    });
    assert_eq!(rgb[372 * 1000 + 502], slint::Rgb8Pixel::new(12, 70, 130));
    let position = LogicalPosition::new(502.0, 374.0);
    let button = PointerEventButton::Left;
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
    window.dispatch_event(WindowEvent::KeyPressed { text: "x".into() });
    window.dispatch_event(WindowEvent::KeyReleased { text: "x".into() });
    let recv = || rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(recv(), [5, 0, 0, 50, 0, 25]);
    assert_eq!(recv(), [5, 1, 0, 50, 0, 25]);
    assert_eq!(recv(), [5, 0, 0, 50, 0, 25]);
    // Slint may refresh hover at the same pixel after releasing the pointer grab.
    let mut key = recv();
    if key == [5, 0, 0, 50, 0, 25] {
        key = recv();
    }
    assert_eq!(key, [4, 1, 0, 0, 0, 0, 0, 120]);
    assert_eq!(recv(), [4, 0, 0, 0, 0, 0, 0, 120]);
    assert!(copied.borrow().is_empty());
    let shortcut = |letter: &str| {
        window.dispatch_event(WindowEvent::KeyPressed {
            text: "\x11".into(),
        });
        window.dispatch_event(WindowEvent::KeyPressed {
            text: letter.into(),
        });
        window.dispatch_event(WindowEvent::KeyReleased {
            text: letter.into(),
        });
        window.dispatch_event(WindowEvent::KeyReleased {
            text: "\x11".into(),
        });
    };
    shortcut("v");
    assert_eq!(recv(), [4, 1, 0, 0, 0, 0, 0xff, 0xe3]);
    assert_eq!(recv(), b"caf\xe9\nnext");
    assert_eq!(recv(), [4, 1, 0, 0, 0, 0, 0, b'v']);
    assert_eq!(recv(), [4, 0, 0, 0, 0, 0, 0, b'v']);
    assert_eq!(recv(), [4, 0, 0, 0, 0, 0, 0xff, 0xe3]);
    shortcut("c");
    assert_eq!(recv(), [4, 1, 0, 0, 0, 0, 0xff, 0xe3]);
    let mut ctrl = ctrl.borrow_mut();
    ctrl.tick(&app);
    assert_eq!(recv(), [4, 1, 0, 0, 0, 0, 0, b'c']);
    assert_eq!(recv(), [4, 0, 0, 0, 0, 0, 0, b'c']);
    assert_eq!(recv(), [4, 0, 0, 0, 0, 0, 0xff, 0xe3]);
    wait(&mut ctrl, &|_| *copied.borrow() == "café");
    copied.borrow_mut().clear();
    ctrl.desktop_clipboard(&app, "get", false);
    assert_eq!(copied.borrow().as_str(), "café");
    ctrl.desktop_mac_keys(&app, true);
    ctrl.desktop_clipboard(&app, "v", false);
    assert_eq!(recv(), b"caf\xe9\nnext");
    assert_eq!(recv(), [4, 1, 0, 0, 0, 0, 0xff, 0xeb]);
    assert_eq!(recv(), [4, 1, 0, 0, 0, 0, 0, b'v']);
    assert_eq!(recv(), [4, 0, 0, 0, 0, 0, 0, b'v']);
    assert_eq!(recv(), [4, 0, 0, 0, 0, 0, 0xff, 0xeb]);
    for depth in [1, 2, 3] {
        ctrl.desktop_quality(&app, depth);
        wait(&mut ctrl, &|_| ui.get_depth() == depth);
        let size = ui.get_frame().size();
        assert_eq!((size.width, size.height), (100, 50));
    }
    ctrl.desktop_quality(&app, 0);
    ctrl.desktop_key("y", true);
    ctrl.select_tab(original);
    ctrl.sync_ui(&app);
    assert_eq!(recv(), [4, 1, 0, 0, 0, 0, 0, 121]);
    assert_eq!(recv(), [4, 0, 0, 0, 0, 0, 0, 121]);
    assert_eq!(ui.get_frame().size().width, 0);
    ctrl.select_tab(tab);
    ctrl.sync_ui(&app);
    assert_eq!(ui.get_frame().size().width, 100);
    ctrl.close_tab(tab);
    ctrl.sync_ui(&app);
    assert!(recv().is_empty());
    assert_eq!(ctrl.active_tab_id(), Some(original));
    assert!(ctrl.panes[&pid].conn_state == PaneConnState::Connected);
    assert_eq!(ui.get_frame().size().width, 0);
    ctrl.open_tool_panel(&app, 5);
    assert_eq!(tools.get_vnc_history().row_count(), 1);
    let recent = tools.get_vnc_history().row_data(0).unwrap();
    assert_eq!(recent.endpoint, "192.0.2.5:5901");
    assert_eq!(
        tools.get_vnc_saved().row_data(0).unwrap().name,
        "Local desktop"
    );
    ctrl.choose_tool_host(&app, "");
    assert_eq!(tools.get_vnc_saved().row_count(), 0);
    assert_eq!(tools.get_vnc_history().row_count(), 0);
    ctrl.choose_tool_host(&app, &pid.to_string());
    ctrl.clear_vnc_history(&app);
    assert_eq!(tools.get_vnc_history().row_count(), 0);
    let saved = tools.get_vnc_saved().row_data(0).unwrap();
    assert_eq!(saved.endpoint, "127.0.0.1:5900");
    ctrl.remove_vnc(&app, &saved);
    assert_eq!(tools.get_vnc_saved().row_count(), 0);
    let host = termledge_core::ssh_config::import_ssh_config(
        "Host saved\n HostName lab.local\n User me\n",
        "ws-personal",
    )
    .remove(0);
    let id = host.id.clone();
    ctrl.persist_host(host).unwrap();
    ctrl.panes.get_mut(&pid).unwrap().host_id = Some(id.clone());
    ctrl.refresh_host_panel(&app);
    assert!(ctrl.save_vnc(&app, "To delete"));
    assert_eq!(tools.get_vnc_saved().row_count(), 1);
    ctrl.delete_host(&id).unwrap();
    ctrl.tick(&app);
    assert_eq!(tools.get_vnc_saved().row_count(), 0);
    assert!(!ctrl.save_vnc(&app, "Deleted"));
    assert!(tools.get_error().contains("deleted"));
    assert!(ctrl.panes[&pid].conn_state == PaneConnState::Connected);
    app.hide().unwrap();
}
