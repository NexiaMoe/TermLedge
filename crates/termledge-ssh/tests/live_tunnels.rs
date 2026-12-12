use std::sync::{Arc, Mutex};
use std::time::Duration;
use termledge_core::model::{ProxyConfig, TunnelConfig, TunnelKind};
use termledge_core::store::Store;
use termledge_core::transport::SessionTransport;
use termledge_ssh::client::{SshConnectConfig, SshSession, open_sftp_stream};
use termledge_ssh::dialer::parse_user_host_port;
use termledge_ssh::known_hosts::PendingHostKeyPrompt;
use termledge_ssh::tunnels::TunnelManager;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

#[tokio::test]
#[ignore = "requires live SSH target via TERMLEDGE_TEST_SSH=user@host:port"]
async fn live_local_and_socks5_tunnels_and_sftp_multiplex() {
    let target = std::env::var("TERMLEDGE_TEST_SSH").expect("set TERMLEDGE_TEST_SSH=user@host");
    let default_user = std::env::var("USER").unwrap_or_else(|_| "root".into());
    let (user, host, port) = parse_user_host_port(&target, &default_user);

    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let cfg = SshConnectConfig {
        host_label: host.clone(),
        hostname: host.clone(),
        port,
        username: user,
        password: None,
        identity_file: None,
        key_passphrase: None,
        proxy: ProxyConfig::None,
        keepalive_secs: 15,
        cols: 80,
        rows: 24,
    };

    let (prompt_tx, mut prompt_rx) = mpsc::unbounded_channel::<PendingHostKeyPrompt>();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let prompt_task = tokio::spawn(async move {
        if let Some(p) = prompt_rx.recv().await {
            let _ = p.responder.send(true);
        }
    });

    let session = SshSession::connect(cfg, store, prompt_tx, event_tx)
        .await
        .expect("SSH connect should succeed");
    let _ = tokio::time::timeout(Duration::from_secs(5), prompt_task).await;

    let handle = session.handle();
    let remote_forwards = session.remote_forwards();

    // Verify SFTP subsystem opens on the existing multiplexed SSH handle.
    let sftp_stream = open_sftp_stream(&handle)
        .await
        .expect("open_sftp_stream should succeed on active session handle");
    drop(sftp_stream);

    let manager = TunnelManager::new();

    // 1. Local port forward (-L): local ephemeral port -> remote 127.0.0.1:<port>
    let local_cfg = TunnelConfig {
        updated_at_us: 0,
        id: "live-local-ssh".into(),
        host_id: "live-host".into(),
        kind: TunnelKind::Local,
        bind_addr: "127.0.0.1".into(),
        bind_port: 0,
        target_host: "127.0.0.1".into(),
        target_port: port,
        enabled: true,
    };

    manager
        .start_tunnel(&local_cfg, handle.clone(), remote_forwards.clone())
        .await
        .expect("start local tunnel should succeed");
    assert_eq!(manager.active_count(), 1);
    assert!(manager.status(&local_cfg.id).active);

    let local_addr = manager
        .local_addr(&local_cfg.id)
        .expect("local tunnel should expose bound address");

    let mut local_conn = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(local_addr))
        .await
        .expect("connect to local tunnel timed out")
        .expect("connect to local tunnel failed");

    let mut banner = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(5), local_conn.read(&mut banner))
        .await
        .expect("reading SSH banner via -L timed out")
        .expect("reading SSH banner via -L failed");
    let banner_str = String::from_utf8_lossy(&banner[..n]);
    println!("-L forwarded banner: {}", banner_str.trim());
    assert!(
        banner_str.starts_with("SSH-2.0-"),
        "expected SSH-2.0- banner via -L tunnel, got: {banner_str:?}"
    );
    drop(local_conn);

    // 2. Dynamic SOCKS5 forward (-D): dial 127.0.0.1:<port> through SOCKS5
    let dynamic_cfg = TunnelConfig {
        updated_at_us: 0,
        id: "live-socks5".into(),
        host_id: "live-host".into(),
        kind: TunnelKind::Dynamic,
        bind_addr: "127.0.0.1".into(),
        bind_port: 0,
        target_host: String::new(),
        target_port: 0,
        enabled: true,
    };

    manager
        .start_tunnel(&dynamic_cfg, handle.clone(), remote_forwards.clone())
        .await
        .expect("start dynamic SOCKS5 tunnel should succeed");
    assert_eq!(manager.active_count(), 2);

    let socks_addr = manager
        .local_addr(&dynamic_cfg.id)
        .expect("dynamic tunnel should expose bound address");

    let mut socks_conn =
        tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(socks_addr))
            .await
            .expect("connect to SOCKS5 timed out")
            .expect("connect to SOCKS5 failed");

    // RFC 1928 greeting: VER=5, NMETHODS=1, METHOD=0x00 (no auth)
    socks_conn.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut method_reply = [0u8; 2];
    tokio::time::timeout(Duration::from_secs(5), socks_conn.read_exact(&mut method_reply))
        .await
        .expect("SOCKS5 method reply timed out")
        .expect("SOCKS5 method reply failed");
    assert_eq!(method_reply, [0x05, 0x00]);

    // RFC 1928 CONNECT request: IPv4 127.0.0.1:<port>
    let port_bytes = port.to_be_bytes();
    socks_conn
        .write_all(&[0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1, port_bytes[0], port_bytes[1]])
        .await
        .unwrap();
    let mut connect_reply = [0u8; 10];
    tokio::time::timeout(
        Duration::from_secs(5),
        socks_conn.read_exact(&mut connect_reply),
    )
    .await
    .expect("SOCKS5 CONNECT reply timed out")
    .expect("SOCKS5 CONNECT reply failed");
    assert_eq!(connect_reply[0], 0x05);
    assert_eq!(connect_reply[1], 0x00, "SOCKS5 CONNECT should succeed");

    let mut socks_banner = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(5), socks_conn.read(&mut socks_banner))
        .await
        .expect("reading SSH banner via -D SOCKS5 timed out")
        .expect("reading SSH banner via -D SOCKS5 failed");
    let socks_banner_str = String::from_utf8_lossy(&socks_banner[..n]);
    println!("-D SOCKS5 forwarded banner: {}", socks_banner_str.trim());
    assert!(
        socks_banner_str.starts_with("SSH-2.0-"),
        "expected SSH-2.0- banner via -D SOCKS5 tunnel, got: {socks_banner_str:?}"
    );
    drop(socks_conn);

    // 3. Remote port forward (-R): remote ephemeral port -> local test listener
    let local_sink = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let local_sink_port = local_sink.local_addr().unwrap().port();
    let sink_task = tokio::spawn(async move {
        if let Ok((mut stream, _)) = local_sink.accept().await {
            let _ = stream.write_all(b"TERMLEDGE_REMOTE_FWD_OK\n").await;
            let _ = stream.shutdown().await;
        }
    });

    let remote_cfg = TunnelConfig {
        updated_at_us: 0,
        id: "live-remote-fwd".into(),
        host_id: "live-host".into(),
        kind: TunnelKind::Remote,
        bind_addr: "127.0.0.1".into(),
        bind_port: 0,
        target_host: "127.0.0.1".into(),
        target_port: local_sink_port,
        enabled: true,
    };

    manager
        .start_tunnel(&remote_cfg, handle.clone(), remote_forwards.clone())
        .await
        .expect("start remote tunnel should succeed");
    assert_eq!(manager.active_count(), 3);

    let assigned_remote_port = manager
        .remote_port(&remote_cfg.id)
        .expect("remote tunnel should expose assigned port");
    assert_ne!(assigned_remote_port, 0);

    // Connect to the remote forwarded port via direct-tcpip on the SSH server to trigger -R callback.
    let probe_ch = handle
        .channel_open_direct_tcpip("127.0.0.1", u32::from(assigned_remote_port), "127.0.0.1", 0)
        .await
        .expect("direct-tcpip to remote forwarded port should succeed");
    let mut probe_stream = probe_ch.into_stream();
    let mut remote_buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), probe_stream.read_to_end(&mut remote_buf))
        .await
        .expect("reading from -R forwarded stream timed out")
        .expect("reading from -R forwarded stream failed");
    let remote_str = String::from_utf8_lossy(&remote_buf);
    println!("-R forwarded payload (port {assigned_remote_port}): {}", remote_str.trim());
    assert_eq!(remote_str.trim(), "TERMLEDGE_REMOTE_FWD_OK");
    let _ = tokio::time::timeout(Duration::from_secs(5), sink_task).await;

    // Clean shutdown
    manager.stop_host_tunnels("live-host").await;
    assert_eq!(manager.active_count(), 0);
    assert!(
        remote_forwards.lock().unwrap().is_empty(),
        "remote forward registry should be empty after stop_host_tunnels"
    );
    session.close();
}
