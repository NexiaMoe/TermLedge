use crate::dialer::{DialError, dial_tcp, parse_user_host_port};
use crate::known_hosts::{KnownHostCheck, PendingHostKeyPrompt, check_known_host};
use crate::os_detect::{OS_PROBE_COMMAND, parse_os_release};
use chrono::Utc;
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, load_secret_key};
use russh::{Channel, ChannelMsg, ChannelOpenFailure, client};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use termledge_core::model::{KnownHostEntry, ProxyConfig};
use termledge_core::store::Store;
use termledge_core::transport::{SessionEvent, SessionTransport, TransportError};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

/// Maps remote forwarded `(bind_addr, bind_port)` (or `("", bind_port)`) to local
/// `(target_host, target_port)` for `-R` remote port forwarding channels.
pub type RemoteForwardRegistry = Arc<Mutex<HashMap<(String, u16), (String, u16)>>>;

pub fn new_remote_forward_registry() -> RemoteForwardRegistry {
    Arc::new(Mutex::new(HashMap::new()))
}

#[derive(Debug, Error)]
pub enum SshError {
    #[error("dial failed: {0}")]
    Dial(#[from] DialError),
    #[error("ssh protocol error: {0}")]
    Russh(#[from] russh::Error),
    #[error("key error: {0}")]
    Key(String),
    #[error("authentication failed for {0}")]
    AuthFailed(String),
    #[error("host key rejected by user")]
    HostKeyRejected,
}

#[derive(Clone)]
pub struct SshConnectConfig {
    pub host_label: String,
    pub hostname: String,
    pub port: u16,
    pub username: String,
    pub password: Option<String>,
    pub identity_file: Option<String>,
    pub key_passphrase: Option<String>,
    pub proxy: ProxyConfig,
    pub keepalive_secs: u16,
    pub cols: u16,
    pub rows: u16,
}

impl std::fmt::Debug for SshConnectConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshConnectConfig")
            .field("host_label", &self.host_label)
            .field("hostname", &self.hostname)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("identity_file", &self.identity_file)
            .field(
                "key_passphrase",
                &self.key_passphrase.as_ref().map(|_| "[REDACTED]"),
            )
            .field("proxy", &self.proxy)
            .field("keepalive_secs", &self.keepalive_secs)
            .field("cols", &self.cols)
            .field("rows", &self.rows)
            .finish()
    }
}

enum SshCommand {
    Input(Vec<u8>),
    Resize(u16, u16),
    Close,
}

pub struct SshSession {
    cmd_tx: mpsc::UnboundedSender<SshCommand>,
    handle: Arc<client::Handle<ClientHandler>>,
    remote_forwards: RemoteForwardRegistry,
}

impl SessionTransport for SshSession {
    fn write(&self, data: &[u8]) -> Result<(), TransportError> {
        self.cmd_tx
            .send(SshCommand::Input(data.to_vec()))
            .map_err(|_| TransportError::Closed)
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<(), TransportError> {
        self.cmd_tx
            .send(SshCommand::Resize(cols.max(2), rows.max(2)))
            .map_err(|_| TransportError::Closed)
    }

    fn close(&self) {
        let _ = self.cmd_tx.send(SshCommand::Close);
    }
}

pub struct ClientHandler {
    host_port: String,
    host_label: String,
    store: Arc<Mutex<Store>>,
    prompt_tx: mpsc::UnboundedSender<PendingHostKeyPrompt>,
    remote_forwards: RemoteForwardRegistry,
}

pub(crate) fn lookup_remote_forward(
    registry: &RemoteForwardRegistry,
    connected_address: &str,
    connected_port: u16,
) -> Option<(String, u16)> {
    let map = registry.lock().ok()?;
    if let Some(target) = map.get(&(connected_address.to_string(), connected_port)) {
        return Some(target.clone());
    }
    for fallback in ["", "127.0.0.1", "0.0.0.0", "localhost", "::"] {
        if fallback != connected_address
            && let Some(target) = map.get(&(fallback.to_string(), connected_port))
        {
            return Some(target.clone());
        }
    }
    None
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let pubkey = server_public_key.public_key();
        let key_type = pubkey.algorithm().as_str().to_string();
        let fingerprint = pubkey.fingerprint(HashAlg::Sha256).to_string();

        let existing = self
            .store
            .lock()
            .ok()
            .and_then(|s| s.get_known_host(&self.host_port).ok().flatten());

        match check_known_host(
            existing.as_ref(),
            &self.host_port,
            &self.host_label,
            &key_type,
            &fingerprint,
        ) {
            KnownHostCheck::Trusted => Ok(true),
            KnownHostCheck::NeedsApproval(request) => {
                let (tx, rx) = oneshot::channel();
                if self
                    .prompt_tx
                    .send(PendingHostKeyPrompt {
                        request,
                        responder: tx,
                    })
                    .is_err()
                {
                    return Ok(false);
                }
                let accepted = rx.await.unwrap_or(false);
                if accepted
                    && let Ok(store) = self.store.lock()
                {
                    let _ = store.upsert_known_host(&KnownHostEntry {
                        host_port: self.host_port.clone(),
                        key_type,
                        fingerprint,
                        first_seen_at: Utc::now().timestamp(),
                    });
                }
                Ok(accepted)
            }
        }
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: Channel<client::Msg>,
        connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        let Ok(port) = u16::try_from(connected_port) else {
            reply
                .reject(ChannelOpenFailure::AdministrativelyProhibited)
                .await;
            return Ok(());
        };

        let Some((target_host, target_port)) =
            lookup_remote_forward(&self.remote_forwards, connected_address, port)
        else {
            reply
                .reject(ChannelOpenFailure::AdministrativelyProhibited)
                .await;
            return Ok(());
        };

        tokio::spawn(async move {
            match tokio::net::TcpStream::connect((target_host.as_str(), target_port)).await {
                Ok(mut local_stream) => {
                    reply.accept().await;
                    let mut ssh_stream = channel.into_stream();
                    let _ =
                        tokio::io::copy_bidirectional(&mut ssh_stream, &mut local_stream).await;
                }
                Err(_) => {
                    reply.reject(ChannelOpenFailure::ConnectFailed).await;
                }
            }
        });

        Ok(())
    }
}

/// Dial, perform TOFU host-key verification, and authenticate a multiplexed SSH handle.
///
/// The returned `client::Handle<ClientHandler>` can be shared via `Arc` to open PTY shells,
/// SFTP subsystems (`open_sftp_stream`), and port-forwarding tunnels (`TunnelManager`) over a
/// single authenticated SSH connection.
pub async fn connect_ssh_handle(
    cfg: &SshConnectConfig,
    store: Arc<Mutex<Store>>,
    prompt_tx: mpsc::UnboundedSender<PendingHostKeyPrompt>,
    remote_forwards: RemoteForwardRegistry,
) -> Result<client::Handle<ClientHandler>, SshError> {
    let ssh_cfg = Arc::new(client::Config {
        keepalive_interval: (cfg.keepalive_secs > 0)
            .then(|| Duration::from_secs(u64::from(cfg.keepalive_secs))),
        keepalive_max: 3,
        ..Default::default()
    });

    let handler = ClientHandler {
        host_port: format!("{}:{}", cfg.hostname, cfg.port),
        host_label: cfg.host_label.clone(),
        store: store.clone(),
        prompt_tx: prompt_tx.clone(),
        remote_forwards,
    };

    let mut session = if let ProxyConfig::JumpHost { ref target } = cfg.proxy {
        let (jump_user, jump_host, jump_port) = parse_user_host_port(target, &cfg.username);
        let jump_stream = dial_tcp(&jump_host, jump_port, &ProxyConfig::None).await?;
        let jump_handler = ClientHandler {
            host_port: format!("{jump_host}:{jump_port}"),
            host_label: jump_host.clone(),
            store: store.clone(),
            prompt_tx: prompt_tx.clone(),
            remote_forwards: new_remote_forward_registry(),
        };
        let mut jump_session =
            client::connect_stream(ssh_cfg.clone(), jump_stream, jump_handler).await?;
        authenticate(
            &mut jump_session,
            &jump_user,
            cfg.identity_file.as_deref(),
            cfg.key_passphrase.as_deref(),
            cfg.password.as_deref(),
        )
        .await?;

        let direct = jump_session
            .channel_open_direct_tcpip(&cfg.hostname, u32::from(cfg.port), "127.0.0.1", 0)
            .await?;
        client::connect_stream(ssh_cfg, direct.into_stream(), handler).await?
    } else {
        let stream = dial_tcp(&cfg.hostname, cfg.port, &cfg.proxy).await?;
        client::connect_stream(ssh_cfg, stream, handler).await?
    };

    authenticate(
        &mut session,
        &cfg.username,
        cfg.identity_file.as_deref(),
        cfg.key_passphrase.as_deref(),
        cfg.password.as_deref(),
    )
    .await?;

    Ok(session)
}

/// Open an SFTP subsystem channel on an existing authenticated SSH handle.
pub async fn open_sftp_stream(
    handle: &client::Handle<ClientHandler>,
) -> Result<russh::ChannelStream<client::Msg>, SshError> {
    let channel = handle.channel_open_session().await?;
    channel.request_subsystem(true, "sftp").await?;
    Ok(channel.into_stream())
}

impl SshSession {
    pub async fn connect(
        cfg: SshConnectConfig,
        store: Arc<Mutex<Store>>,
        prompt_tx: mpsc::UnboundedSender<PendingHostKeyPrompt>,
        event_tx: mpsc::UnboundedSender<SessionEvent>,
    ) -> Result<Self, SshError> {
        let remote_forwards = new_remote_forward_registry();
        let session =
            connect_ssh_handle(&cfg, store, prompt_tx, remote_forwards.clone()).await?;
        let handle = Arc::new(session);

        // Best-effort silent OS probe so host icon metadata caches automatically.
        if let Ok(mut probe) = handle.channel_open_session().await {
            let probe_tx = event_tx.clone();
            tokio::spawn(async move {
                if probe.exec(true, OS_PROBE_COMMAND).await.is_ok() {
                    let mut buf = Vec::new();
                    while let Some(msg) = probe.wait().await {
                        match msg {
                            ChannelMsg::Data { data } => buf.extend_from_slice(&data),
                            ChannelMsg::Eof | ChannelMsg::Close => break,
                            _ => {}
                        }
                    }
                    let text = String::from_utf8_lossy(&buf);
                    if let Some((os_id, pretty_name)) = parse_os_release(&text) {
                        let _ = probe_tx.send(SessionEvent::OsDetected { os_id, pretty_name });
                    }
                }
            });
        }

        let mut channel = handle.channel_open_session().await?;
        channel
            .request_pty(
                false,
                "xterm-256color",
                u32::from(cfg.cols.max(2)),
                u32::from(cfg.rows.max(2)),
                0,
                0,
                &[],
            )
            .await?;
        channel.request_shell(false).await?;

        let _ = event_tx.send(SessionEvent::Connected);
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SshCommand>();
        let keep_handle = handle.clone();

        tokio::spawn(async move {
            let _keep_session = keep_handle;
            loop {
                tokio::select! {
                    Some(cmd) = cmd_rx.recv() => {
                        match cmd {
                            SshCommand::Input(bytes) => {
                                if channel.data(&bytes[..]).await.is_err() {
                                    let _ = event_tx.send(SessionEvent::Disconnected(Some("write failed".into())));
                                    break;
                                }
                            }
                            SshCommand::Resize(c, r) => {
                                let _ = channel.window_change(u32::from(c), u32::from(r), 0, 0).await;
                            }
                            SshCommand::Close => {
                                let _ = channel.eof().await;
                                let _ = channel.close().await;
                                break;
                            }
                        }
                    }
                    msg = channel.wait() => {
                        match msg {
                            Some(ChannelMsg::Data { data }) => {
                                if event_tx.send(SessionEvent::Output(data.to_vec())).is_err() {
                                    break;
                                }
                            }
                            Some(ChannelMsg::ExtendedData { data, .. }) => {
                                if event_tx.send(SessionEvent::Output(data.to_vec())).is_err() {
                                    break;
                                }
                            }
                            Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => {
                                let _ = event_tx.send(SessionEvent::Disconnected(None));
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            }
        });

        Ok(Self {
            cmd_tx,
            handle,
            remote_forwards,
        })
    }

    /// Returns the shared SSH client handle for multiplexing SFTP channels and tunnels.
    pub fn handle(&self) -> Arc<client::Handle<ClientHandler>> {
        self.handle.clone()
    }

    /// Returns the `-R` remote forward registry bound to this SSH session's handler.
    pub fn remote_forwards(&self) -> RemoteForwardRegistry {
        self.remote_forwards.clone()
    }
}

async fn authenticate(
    session: &mut client::Handle<ClientHandler>,
    username: &str,
    identity_file: Option<&str>,
    passphrase: Option<&str>,
    password: Option<&str>,
) -> Result<(), SshError> {
    let explicit_key = identity_file.filter(|p| !p.trim().is_empty());
    let explicit_password = password.filter(|pw| !pw.is_empty());

    // When the user explicitly chose Password authentication (password set, no identity file),
    // try password + keyboard-interactive directly without burning server `MaxAuthTries` on
    // unrelated local `~/.ssh/id_*` keys first.
    if explicit_key.is_none()
        && let Some(pw) = explicit_password
    {
        if authenticate_with_password_or_kbd(session, username, pw).await? {
            return Ok(());
        }
        return Err(SshError::AuthFailed(username.to_string()));
    }

    let mut candidate_keys: Vec<PathBuf> = Vec::new();
    if let Some(p) = explicit_key {
        candidate_keys.push(expand_tilde(p));
    } else if let Some(home) = user_home_dir() {
        for name in ["id_ed25519", "id_ecdsa", "id_rsa"] {
            let path = home.join(".ssh").join(name);
            if path.exists() {
                candidate_keys.push(path);
            }
        }
    }

    let best_rsa = session.best_supported_rsa_hash().await.ok().flatten();
    for key_path in candidate_keys {
        if let Ok(secret) = load_secret_key(&key_path, passphrase) {
            let hash_alg = best_rsa.flatten();
            let key_with_hash = PrivateKeyWithHashAlg::new(Arc::new(secret), hash_alg);
            if let Ok(res) = session.authenticate_publickey(username, key_with_hash).await
                && res.success()
            {
                return Ok(());
            }
        }
    }

    if let Some(pw) = explicit_password
        && authenticate_with_password_or_kbd(session, username, pw).await?
    {
        return Ok(());
    }

    Err(SshError::AuthFailed(username.to_string()))
}

async fn authenticate_with_password_or_kbd(
    session: &mut client::Handle<ClientHandler>,
    username: &str,
    password: &str,
) -> Result<bool, SshError> {
    if let Ok(res) = session.authenticate_password(username, password).await
        && res.success()
    {
        return Ok(true);
    }

    // Many OpenSSH servers (Ubuntu/Debian/Proxmox/macOS with PAM or
    // KbdInteractiveAuthentication) reject `password` and expect `keyboard-interactive`.
    let mut resp = match session
        .authenticate_keyboard_interactive_start(username, None)
        .await
    {
        Ok(r) => r,
        Err(_) => return Ok(false),
    };
    for _ in 0..8 {
        match resp {
            client::KeyboardInteractiveAuthResponse::Success => return Ok(true),
            client::KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
            client::KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                let answers = prompts
                    .iter()
                    .map(|p| {
                        if p.prompt.is_empty() {
                            String::new()
                        } else {
                            password.to_string()
                        }
                    })
                    .collect();
                resp = match session
                    .authenticate_keyboard_interactive_respond(answers)
                    .await
                {
                    Ok(r) => r,
                    Err(_) => return Ok(false),
                };
            }
        }
    }
    Ok(false)
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path
        .strip_prefix("~/")
        .or_else(|| path.strip_prefix("~\\"))
        && let Some(home) = user_home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_remote_forward_checks_exact_then_fallbacks() {
        let reg = new_remote_forward_registry();
        {
            let mut m = reg.lock().unwrap();
            m.insert(("".into(), 8080), ("127.0.0.1".into(), 3000));
            m.insert(("10.0.0.5".into(), 8080), ("127.0.0.1".into(), 4000));
            m.insert(("127.0.0.1".into(), 9090), ("localhost".into(), 5000));
            m.insert(("0.0.0.0".into(), 7070), ("localhost".into(), 6000));
        }

        assert_eq!(
            lookup_remote_forward(&reg, "10.0.0.5", 8080),
            Some(("127.0.0.1".into(), 4000))
        );
        assert_eq!(
            lookup_remote_forward(&reg, "192.168.1.2", 8080),
            Some(("127.0.0.1".into(), 3000))
        );
        assert_eq!(
            lookup_remote_forward(&reg, "localhost", 9090),
            Some(("localhost".into(), 5000))
        );
        assert_eq!(
            lookup_remote_forward(&reg, "127.0.0.1", 7070),
            Some(("localhost".into(), 6000))
        );
        assert_eq!(lookup_remote_forward(&reg, "127.0.0.1", 9999), None);
    }
}
