use crate::dialer::{DialError, dial_tcp, parse_user_host_port};
use crate::known_hosts::{KnownHostCheck, PendingHostKeyPrompt, check_known_host};
use crate::os_detect::{OS_PROBE_COMMAND, parse_os_release};
use chrono::Utc;
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, load_secret_key};
use russh::{ChannelMsg, client};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use termledge_core::model::{KnownHostEntry, ProxyConfig};
use termledge_core::store::Store;
use termledge_core::transport::{SessionEvent, SessionTransport, TransportError};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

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

#[derive(Debug, Clone)]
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

enum SshCommand {
    Input(Vec<u8>),
    Resize(u16, u16),
    Close,
}

pub struct SshSession {
    cmd_tx: mpsc::UnboundedSender<SshCommand>,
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

struct ClientHandler {
    host_port: String,
    host_label: String,
    store: Arc<Mutex<Store>>,
    prompt_tx: mpsc::UnboundedSender<PendingHostKeyPrompt>,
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
}

impl SshSession {
    pub async fn connect(
        cfg: SshConnectConfig,
        store: Arc<Mutex<Store>>,
        prompt_tx: mpsc::UnboundedSender<PendingHostKeyPrompt>,
        event_tx: mpsc::UnboundedSender<SessionEvent>,
    ) -> Result<Self, SshError> {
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
        };

        let mut session = if let ProxyConfig::JumpHost { ref target } = cfg.proxy {
            let (jump_user, jump_host, jump_port) = parse_user_host_port(target, &cfg.username);
            let jump_stream = dial_tcp(&jump_host, jump_port, &ProxyConfig::None).await?;
            let jump_handler = ClientHandler {
                host_port: format!("{jump_host}:{jump_port}"),
                host_label: jump_host.clone(),
                store: store.clone(),
                prompt_tx: prompt_tx.clone(),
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

        // Best-effort silent OS probe so host icon metadata caches automatically.
        if let Ok(mut probe) = session.channel_open_session().await {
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

        let mut channel = session.channel_open_session().await?;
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

        tokio::spawn(async move {
            let _keep_session = session;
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

        Ok(Self { cmd_tx })
    }
}

async fn authenticate(
    session: &mut client::Handle<ClientHandler>,
    username: &str,
    identity_file: Option<&str>,
    passphrase: Option<&str>,
    password: Option<&str>,
) -> Result<(), SshError> {
    let mut candidate_keys: Vec<PathBuf> = Vec::new();
    if let Some(p) = identity_file
        && !p.is_empty()
    {
        candidate_keys.push(expand_tilde(p));
    } else if let Ok(home) = std::env::var("HOME") {
        for name in ["id_ed25519", "id_ecdsa", "id_rsa"] {
            let path = PathBuf::from(&home).join(".ssh").join(name);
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

    if let Some(pw) = password
        && !pw.is_empty()
    {
        let res = session.authenticate_password(username, pw).await?;
        if res.success() {
            return Ok(());
        }
    }

    Err(SshError::AuthFailed(username.to_string()))
}

fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}
