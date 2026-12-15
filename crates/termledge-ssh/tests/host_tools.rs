//! A loopback SSH fixture with fixed command replies and a simulated VNC service.
//! No system commands are executed and no third-party host is contacted.
use russh::{
    Channel, ChannelId,
    keys::{PrivateKey, ssh_key::Algorithm},
    server,
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use termledge_core::{model::ProxyConfig, store::Store};
use termledge_ssh::{
    client::{SshConnectConfig, SshSession},
    inventory::Inventory,
    tunnels::SessionForward,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};

#[derive(Default)]
struct Host {
    docker_requests: usize,
}
impl server::Handler for Host {
    type Error = russh::Error;
    async fn auth_password(
        &mut self,
        user: &str,
        password: &str,
    ) -> Result<server::Auth, Self::Error> {
        assert_eq!((user, password), ("test", "test"));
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
        command: &[u8],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        let cmd = std::str::from_utf8(command).unwrap();
        if cmd.starts_with("docker ") {
            self.docker_requests += 1;
            match self.docker_requests {
                2 | 3 => {
                    session.channel_success(id)?;
                    session
                        .exit_status_request(id, if self.docker_requests == 2 { 127 } else { 1 })?;
                    return session.close(id);
                }
                4 => {
                    session.channel_failure(id)?;
                    return session.close(id);
                }
                5 => {
                    session.channel_success(id)?;
                    for _ in 0..129 {
                        session.data(id, vec![b'x'; 16384])?;
                    }
                    return session.close(id);
                }
                _ => {}
            }
        }
        let data = if cmd.starts_with("sh -c 'PATH=") {
            assert!(cmd.contains("/usr/sbin:/sbin:/usr/local/sbin"));
            assert!(cmd.contains("if command -v ss"));
            "LISTEN 0 10 127.0.0.1:3000 0.0.0.0:*\n"
        } else if cmd.starts_with("docker ") || cmd.starts_with("podman ") {
            assert!(cmd.ends_with(r#" "ps" "-a" "--format" "{{.Names}}|{{.Status}}|{{.Image}}""#));
            "web|Up 1 hour|image\n"
        } else if cmd.starts_with("incus ") {
            assert_eq!(cmd, r#"incus "list" "--format=csv" "-c" "nst""#);
            "web,RUNNING,CONTAINER\n"
        } else {
            "ID=linux\n"
        };
        session.channel_success(id)?;
        session.data(id, data.as_bytes())?;
        session.eof(id)?;
        session.exit_status_request(id, 0)?;
        session.close(id)?;
        Ok(())
    }
    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<server::Msg>,
        target: &str,
        port: u32,
        _: &str,
        _: u32,
        reply: server::ChannelOpenHandle,
        _: &mut server::Session,
    ) -> Result<(), Self::Error> {
        assert!(matches!(
            (target, port),
            ("192.0.2.45", 5901) | ("127.0.0.1", 3000)
        ));
        reply.accept().await;
        tokio::spawn(async move {
            let mut stream = channel.into_stream();
            if port == 3000 {
                let mut request = [0; 18];
                stream.read_exact(&mut request).await.unwrap();
                assert_eq!(&request, b"GET / HTTP/1.0\r\n\r\n");
                stream
                    .write_all(b"HTTP/1.0 204 No Content\r\n\r\n")
                    .await
                    .unwrap();
                stream.shutdown().await.unwrap();
                return;
            }
            stream.write_all(b"RFB 003.008\n").await.unwrap();
            let _ = stream.read_u8().await;
        });
        Ok(())
    }
}

#[tokio::test]
async fn inventory_and_temporary_forwards_share_the_session() {
    tokio::time::timeout(Duration::from_secs(12), async {
        let mut config = server::Config::default();
        config
            .keys
            .push(PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap());
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = socket.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (stream, _) = socket.accept().await.unwrap();
            server::run_stream(Arc::new(config), stream, Host::default())
                .await
                .unwrap()
                .await
                .unwrap();
        });
        let (tx, mut prompts) =
            mpsc::unbounded_channel::<termledge_ssh::known_hosts::PendingHostKeyPrompt>();
        tokio::spawn(async move {
            prompts.recv().await.unwrap().responder.send(true).unwrap();
        });
        let (events, _rx) = mpsc::unbounded_channel();
        let ssh = SshSession::connect(
            SshConnectConfig {
                hostname: "127.0.0.1".into(),
                port,
                host_label: "test".into(),
                username: "test".into(),
                password: Some("test".into()),
                identity_file: None,
                key_passphrase: None,
                proxy: ProxyConfig::None,
                keepalive_secs: 0,
                cols: 80,
                rows: 24,
            },
            Arc::new(Mutex::new(Store::open_in_memory().unwrap())),
            tx,
            events,
        )
        .await
        .unwrap();
        for (query, expected) in [
            (Inventory::Listeners, "3000"),
            (Inventory::Docker, "image"),
            (Inventory::Podman, "image"),
            (Inventory::Incus, "CONTAINER"),
        ] {
            assert!(query.fetch(Some(&ssh)).await.unwrap().contains(expected));
        }
        assert!(Inventory::Listeners.fetch(None).await.is_err());
        for expected in [
            "not found",
            "permissions",
            "permissions",
            "too many results",
        ] {
            let error = Inventory::Docker.fetch(Some(&ssh)).await.unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
        let forward = SessionForward::start(&ssh, "192.0.2.45", 5901, 0)
            .await
            .unwrap();
        let addr = ("127.0.0.1", forward.local_port);
        assert!(
            SessionForward::start(&ssh, "192.0.2.45", 5901, forward.local_port)
                .await
                .is_err()
        );
        let mut conn = TcpStream::connect(addr).await.unwrap();
        let mut data = [0; 12];
        conn.read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"RFB 003.008\n");
        drop(forward);
        assert_eq!(conn.read(&mut data).await.unwrap(), 0);
        assert!(TcpStream::connect(addr).await.is_err());

        // Reuse the released port explicitly, including client-to-server traffic.
        let http = SessionForward::start(&ssh, "127.0.0.1", 3000, addr.1)
            .await
            .unwrap();
        assert_eq!(http.local_port, addr.1);
        let mut conn = TcpStream::connect(addr).await.unwrap();
        conn.write_all(b"GET / HTTP/1.0\r\n\r\n").await.unwrap();
        let mut reply = String::new();
        conn.read_to_string(&mut reply).await.unwrap();
        assert_eq!(reply, "HTTP/1.0 204 No Content\r\n\r\n");
        drop(http);
        task.abort();
    })
    .await
    .unwrap();
}
