use crate::client::{ClientHandler, RemoteForwardRegistry};
use russh::client;
use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use termledge_core::model::{TunnelConfig, TunnelKind};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

#[derive(Debug, Error)]
pub enum TunnelError {
    #[error("failed to bind {addr}: {source}")]
    Bind {
        addr: String,
        #[source]
        source: std::io::Error,
    },
    #[error("ssh tunnel error: {0}")]
    Ssh(#[from] russh::Error),
    #[error("invalid tunnel configuration: {0}")]
    InvalidConfig(String),
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum Socks5Error {
    #[error("unexpected EOF while parsing SOCKS5 address")]
    Truncated,
    #[error("unsupported SOCKS5 address type: 0x{0:02x}")]
    UnsupportedAddressType(u8),
    #[error("invalid UTF-8 in SOCKS5 domain name")]
    InvalidDomain,
    #[error("empty SOCKS5 domain name")]
    EmptyDomain,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelStatus {
    pub id: String,
    pub host_id: String,
    pub active: bool,
    pub active_connections: usize,
    pub last_error: Option<String>,
}

enum TunnelRuntime {
    Listener {
        local_addr: Option<SocketAddr>,
        shutdown_tx: Option<oneshot::Sender<()>>,
        task: JoinHandle<()>,
    },
    Remote {
        bind_addr: String,
        bind_port: u16,
        handle: Arc<client::Handle<ClientHandler>>,
        remote_forwards: RemoteForwardRegistry,
    },
}

struct ActiveTunnel {
    id: String,
    host_id: String,
    active_connections: Arc<AtomicUsize>,
    last_error: Arc<Mutex<Option<String>>>,
    runtime: TunnelRuntime,
}

#[derive(Debug, Clone)]
struct FailedTunnel {
    host_id: String,
    last_error: String,
}

#[derive(Default)]
struct TunnelState {
    active: HashMap<String, ActiveTunnel>,
    failed: HashMap<String, FailedTunnel>,
}

#[derive(Clone, Default)]
pub struct TunnelManager {
    state: Arc<Mutex<TunnelState>>,
}

struct ConnectionGuard(Arc<AtomicUsize>);

impl ConnectionGuard {
    fn new(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self(counter)
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl TunnelManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start a single `-L`, `-R`, or `-D` tunnel on an existing authenticated SSH handle.
    ///
    /// If a tunnel with the same `tunnel.id` is already running, it is stopped first.
    pub async fn start_tunnel(
        &self,
        tunnel: &TunnelConfig,
        handle: Arc<client::Handle<ClientHandler>>,
        remote_forwards: RemoteForwardRegistry,
    ) -> Result<(), TunnelError> {
        self.stop_tunnel(&tunnel.id).await;

        let result = match tunnel.kind {
            TunnelKind::Local => Self::start_local_tunnel(tunnel, handle).await,
            TunnelKind::Remote => self.start_remote_tunnel(tunnel, handle, remote_forwards).await,
            TunnelKind::Dynamic => self.start_dynamic_tunnel(tunnel, handle).await,
        };

        match result {
            Ok(active) => {
                if let Ok(mut guard) = self.state.lock() {
                    guard.failed.remove(&tunnel.id);
                    guard.active.insert(tunnel.id.clone(), active);
                }
                Ok(())
            }
            Err(err) => {
                if let Ok(mut guard) = self.state.lock() {
                    guard.failed.insert(
                        tunnel.id.clone(),
                        FailedTunnel {
                            host_id: tunnel.host_id.clone(),
                            last_error: err.to_string(),
                        },
                    );
                }
                Err(err)
            }
        }
    }

    async fn start_local_tunnel(
        tunnel: &TunnelConfig,
        handle: Arc<client::Handle<ClientHandler>>,
    ) -> Result<ActiveTunnel, TunnelError> {
        if tunnel.target_host.trim().is_empty() || tunnel.target_port == 0 {
            return Err(TunnelError::InvalidConfig(
                "local forward requires non-empty target_host and non-zero target_port".into(),
            ));
        }

        let bind_addr = if tunnel.bind_addr.trim().is_empty() {
            "127.0.0.1"
        } else {
            tunnel.bind_addr.trim()
        };
        let bind_display = format!("{bind_addr}:{}", tunnel.bind_port);
        let listener = TcpListener::bind((bind_addr, tunnel.bind_port))
            .await
            .map_err(|source| TunnelError::Bind {
                addr: bind_display,
                source,
            })?;
        let local_addr = listener.local_addr().ok();

        let active_connections = Arc::new(AtomicUsize::new(0));
        let last_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        let target_host = tunnel.target_host.clone();
        let target_port = tunnel.target_port;
        let conn_counter = active_connections.clone();
        let err_slot = last_error.clone();

        let task = tokio::spawn(async move {
            // Dropping the listener must also end its established SSH channels.
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    Some(_) = connections.join_next(), if !connections.is_empty() => {}
                    _ = &mut shutdown_rx => {
                        break;
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((mut tcp_stream, peer_addr)) => {
                                let handle = handle.clone();
                                let target_host = target_host.clone();
                                let conn_counter = conn_counter.clone();
                                let err_slot = err_slot.clone();
                                connections.spawn(async move {
                                    let _guard = ConnectionGuard::new(conn_counter);
                                    let peer_ip = peer_addr.ip().to_string();
                                    let peer_port = u32::from(peer_addr.port());
                                    match handle
                                        .channel_open_direct_tcpip(
                                            &target_host,
                                            u32::from(target_port),
                                            peer_ip,
                                            peer_port,
                                        )
                                        .await
                                    {
                                        Ok(channel) => {
                                            if let Ok(mut e) = err_slot.lock() {
                                                *e = None;
                                            }
                                            let mut ssh_stream = channel.into_stream();
                                            let _ = tokio::io::copy_bidirectional(
                                                &mut tcp_stream,
                                                &mut ssh_stream,
                                            )
                                            .await;
                                        }
                                        Err(err) => {
                                            if let Ok(mut e) = err_slot.lock() {
                                                *e = Some(err.to_string());
                                            }
                                        }
                                    }
                                });
                            }
                            Err(err) => {
                                if let Ok(mut e) = err_slot.lock() {
                                    *e = Some(err.to_string());
                                }
                                break;
                            }
                        }
                    }
                }
            }
        });

        Ok(ActiveTunnel {
            id: tunnel.id.clone(),
            host_id: tunnel.host_id.clone(),
            active_connections,
            last_error,
            runtime: TunnelRuntime::Listener {
                local_addr,
                shutdown_tx: Some(shutdown_tx),
                task,
            },
        })
    }

    async fn start_remote_tunnel(
        &self,
        tunnel: &TunnelConfig,
        handle: Arc<client::Handle<ClientHandler>>,
        remote_forwards: RemoteForwardRegistry,
    ) -> Result<ActiveTunnel, TunnelError> {
        if tunnel.target_host.trim().is_empty() || tunnel.target_port == 0 {
            return Err(TunnelError::InvalidConfig(
                "remote forward requires non-empty target_host and non-zero target_port".into(),
            ));
        }

        let bind_addr = tunnel.bind_addr.clone();
        let target = (tunnel.target_host.clone(), tunnel.target_port);

        if tunnel.bind_port != 0
            && let Ok(mut map) = remote_forwards.lock()
        {
            map.insert((bind_addr.clone(), tunnel.bind_port), target.clone());
        }

        let assigned = match handle
            .tcpip_forward(&bind_addr, u32::from(tunnel.bind_port))
            .await
        {
            Ok(port) => port,
            Err(err) => {
                if tunnel.bind_port != 0
                    && let Ok(mut map) = remote_forwards.lock()
                {
                    map.remove(&(bind_addr, tunnel.bind_port));
                }
                return Err(TunnelError::Ssh(err));
            }
        };

        let actual_port = if assigned > 0 && assigned <= u32::from(u16::MAX) {
            assigned as u16
        } else {
            tunnel.bind_port
        };

        if let Ok(mut map) = remote_forwards.lock() {
            if tunnel.bind_port != 0 && actual_port != tunnel.bind_port {
                map.remove(&(bind_addr.clone(), tunnel.bind_port));
            }
            map.insert((bind_addr.clone(), actual_port), target);
        }

        Ok(ActiveTunnel {
            id: tunnel.id.clone(),
            host_id: tunnel.host_id.clone(),
            active_connections: Arc::new(AtomicUsize::new(0)),
            last_error: Arc::new(Mutex::new(None)),
            runtime: TunnelRuntime::Remote {
                bind_addr,
                bind_port: actual_port,
                handle,
                remote_forwards,
            },
        })
    }

    async fn start_dynamic_tunnel(
        &self,
        tunnel: &TunnelConfig,
        handle: Arc<client::Handle<ClientHandler>>,
    ) -> Result<ActiveTunnel, TunnelError> {
        let bind_addr = if tunnel.bind_addr.trim().is_empty() {
            "127.0.0.1"
        } else {
            tunnel.bind_addr.trim()
        };
        let bind_display = format!("{bind_addr}:{}", tunnel.bind_port);
        let listener = TcpListener::bind((bind_addr, tunnel.bind_port))
            .await
            .map_err(|source| TunnelError::Bind {
                addr: bind_display,
                source,
            })?;
        let local_addr = listener.local_addr().ok();

        let active_connections = Arc::new(AtomicUsize::new(0));
        let last_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        let conn_counter = active_connections.clone();
        let err_slot = last_error.clone();

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => {
                        break;
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((tcp_stream, peer_addr)) => {
                                let handle = handle.clone();
                                let conn_counter = conn_counter.clone();
                                let err_slot = err_slot.clone();
                                tokio::spawn(async move {
                                    let _guard = ConnectionGuard::new(conn_counter);
                                    handle_socks5_connection(
                                        tcp_stream,
                                        peer_addr,
                                        handle,
                                        err_slot,
                                    )
                                    .await;
                                });
                            }
                            Err(err) => {
                                if let Ok(mut e) = err_slot.lock() {
                                    *e = Some(err.to_string());
                                }
                                break;
                            }
                        }
                    }
                }
            }
        });

        Ok(ActiveTunnel {
            id: tunnel.id.clone(),
            host_id: tunnel.host_id.clone(),
            active_connections,
            last_error,
            runtime: TunnelRuntime::Listener {
                local_addr,
                shutdown_tx: Some(shutdown_tx),
                task,
            },
        })
    }

    pub async fn stop_tunnel(&self, tunnel_id: &str) {
        let removed = if let Ok(mut guard) = self.state.lock() {
            guard.failed.remove(tunnel_id);
            guard.active.remove(tunnel_id)
        } else {
            None
        };

        if let Some(active) = removed {
            stop_active_tunnel(active).await;
        }
    }

    pub async fn stop_host_tunnels(&self, host_id: &str) {
        let removed: Vec<ActiveTunnel> = if let Ok(mut guard) = self.state.lock() {
            guard.failed.retain(|_, f| f.host_id != host_id);
            let ids: Vec<String> = guard
                .active
                .iter()
                .filter(|(_, t)| t.host_id == host_id)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| guard.active.remove(&id))
                .collect()
        } else {
            Vec::new()
        };

        for active in removed {
            stop_active_tunnel(active).await;
        }
    }

    /// Starts all enabled tunnels in `tunnels`, returning `(tunnel.id, Result)` for each enabled tunnel.
    pub async fn start_host_tunnels(
        &self,
        tunnels: &[TunnelConfig],
        handle: Arc<client::Handle<ClientHandler>>,
        remote_forwards: RemoteForwardRegistry,
    ) -> Vec<(String, Result<(), TunnelError>)> {
        let mut results = Vec::new();
        for tunnel in tunnels.iter().filter(|t| t.enabled) {
            let res = self
                .start_tunnel(tunnel, handle.clone(), remote_forwards.clone())
                .await;
            results.push((tunnel.id.clone(), res));
        }
        results
    }

    pub fn status(&self, tunnel_id: &str) -> TunnelStatus {
        if let Ok(guard) = self.state.lock() {
            if let Some(active) = guard.active.get(tunnel_id) {
                let last_error = active.last_error.lock().ok().and_then(|e| e.clone());
                return TunnelStatus {
                    id: active.id.clone(),
                    host_id: active.host_id.clone(),
                    active: true,
                    active_connections: active.active_connections.load(Ordering::Relaxed),
                    last_error,
                };
            }
            if let Some(failed) = guard.failed.get(tunnel_id) {
                return TunnelStatus {
                    id: tunnel_id.to_string(),
                    host_id: failed.host_id.clone(),
                    active: false,
                    active_connections: 0,
                    last_error: Some(failed.last_error.clone()),
                };
            }
        }
        TunnelStatus {
            id: tunnel_id.to_string(),
            host_id: String::new(),
            active: false,
            active_connections: 0,
            last_error: None,
        }
    }

    pub fn all_statuses(&self) -> Vec<TunnelStatus> {
        let Ok(guard) = self.state.lock() else {
            return Vec::new();
        };
        let mut statuses = Vec::with_capacity(guard.active.len() + guard.failed.len());
        for active in guard.active.values() {
            let last_error = active.last_error.lock().ok().and_then(|e| e.clone());
            statuses.push(TunnelStatus {
                id: active.id.clone(),
                host_id: active.host_id.clone(),
                active: true,
                active_connections: active.active_connections.load(Ordering::Relaxed),
                last_error,
            });
        }
        for (id, failed) in &guard.failed {
            if !guard.active.contains_key(id) {
                statuses.push(TunnelStatus {
                    id: id.clone(),
                    host_id: failed.host_id.clone(),
                    active: false,
                    active_connections: 0,
                    last_error: Some(failed.last_error.clone()),
                });
            }
        }
        statuses.sort_by(|a, b| a.id.cmp(&b.id));
        statuses
    }

    pub fn active_count(&self) -> usize {
        self.state.lock().map(|g| g.active.len()).unwrap_or(0)
    }

    /// Returns the actual bound local socket address for an active `-L` or `-D` tunnel
    /// (particularly useful when configured with `bind_port == 0`).
    pub fn local_addr(&self, tunnel_id: &str) -> Option<SocketAddr> {
        let guard = self.state.lock().ok()?;
        let active = guard.active.get(tunnel_id)?;
        match &active.runtime {
            TunnelRuntime::Listener { local_addr, .. } => *local_addr,
            TunnelRuntime::Remote { .. } => None,
        }
    }

    /// Returns the actual bound remote port for an active `-R` tunnel
    /// (particularly useful when configured with `bind_port == 0`).
    pub fn remote_port(&self, tunnel_id: &str) -> Option<u16> {
        let guard = self.state.lock().ok()?;
        let active = guard.active.get(tunnel_id)?;
        match &active.runtime {
            TunnelRuntime::Remote { bind_port, .. } => Some(*bind_port),
            TunnelRuntime::Listener { .. } => None,
        }
    }
}

/// A loopback-only local forward owned by a single terminal session. Dropping
/// the last sender in the listener runtime signals shutdown, including on cancellation.
pub struct SessionForward {
    active: ActiveTunnel,
    pub local_port: u16,
}

impl SessionForward {
    pub async fn start(
        session: &crate::client::SshSession,
        host: &str,
        port: u16,
        local_port: u16,
    ) -> Result<Self, TunnelError> {
        let config = TunnelConfig {
            id: String::new(),
            host_id: String::new(),
            kind: TunnelKind::Local,
            bind_addr: "127.0.0.1".into(),
            bind_port: local_port,
            target_host: host.into(),
            target_port: port,
            enabled: true,
            updated_at_us: 0,
        };
        let active = TunnelManager::start_local_tunnel(&config, session.handle()).await?;
        let TunnelRuntime::Listener {
            local_addr: Some(addr),
            ..
        } = &active.runtime
        else {
            return Err(TunnelError::InvalidConfig(
                "Cannot determine local port".into(),
            ));
        };
        Ok(Self {
            local_port: addr.port(),
            active,
        })
    }

    pub fn last_error(&self) -> Option<String> {
        self.active.last_error.lock().ok()?.clone()
    }
}

async fn stop_active_tunnel(active: ActiveTunnel) {
    match active.runtime {
        TunnelRuntime::Listener {
            mut shutdown_tx,
            task,
            ..
        } => {
            if let Some(tx) = shutdown_tx.take() {
                let _ = tx.send(());
            }
            let _ = task.await;
        }
        TunnelRuntime::Remote {
            bind_addr,
            bind_port,
            handle,
            remote_forwards,
        } => {
            if let Ok(mut map) = remote_forwards.lock() {
                map.remove(&(bind_addr.clone(), bind_port));
            }
            let _ = handle
                .cancel_tcpip_forward(&bind_addr, u32::from(bind_port))
                .await;
        }
    }
}

/// Parses an RFC 1928 SOCKS5 address + port (`ATYP || DST.ADDR || DST.PORT`) from a byte slice.
///
/// Returns `(host, port, bytes_consumed)`.
pub fn parse_socks5_address(buf: &[u8]) -> Result<(String, u16, usize), Socks5Error> {
    let &atyp = buf.first().ok_or(Socks5Error::Truncated)?;
    match atyp {
        0x01 => {
            // IPv4: 1 (atyp) + 4 (addr) + 2 (port)
            if buf.len() < 7 {
                return Err(Socks5Error::Truncated);
            }
            let ip = Ipv4Addr::new(buf[1], buf[2], buf[3], buf[4]);
            let port = u16::from_be_bytes([buf[5], buf[6]]);
            Ok((ip.to_string(), port, 7))
        }
        0x03 => {
            // Domain: 1 (atyp) + 1 (len) + len (domain) + 2 (port)
            let &len = buf.get(1).ok_or(Socks5Error::Truncated)?;
            if len == 0 {
                return Err(Socks5Error::EmptyDomain);
            }
            let total = 2 + usize::from(len) + 2;
            if buf.len() < total {
                return Err(Socks5Error::Truncated);
            }
            let domain_bytes = &buf[2..2 + usize::from(len)];
            let domain = std::str::from_utf8(domain_bytes)
                .map_err(|_| Socks5Error::InvalidDomain)?
                .to_string();
            let port = u16::from_be_bytes([buf[total - 2], buf[total - 1]]);
            Ok((domain, port, total))
        }
        0x04 => {
            // IPv6: 1 (atyp) + 16 (addr) + 2 (port)
            if buf.len() < 19 {
                return Err(Socks5Error::Truncated);
            }
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&buf[1..17]);
            let ip = Ipv6Addr::from(octets);
            let port = u16::from_be_bytes([buf[17], buf[18]]);
            Ok((ip.to_string(), port, 19))
        }
        other => Err(Socks5Error::UnsupportedAddressType(other)),
    }
}

async fn read_socks5_address<R: AsyncRead + Unpin>(
    reader: &mut R,
    atyp: u8,
) -> Result<(String, u16), Socks5Error> {
    let mut raw = vec![atyp];
    match atyp {
        0x01 => {
            let mut rest = [0u8; 6];
            reader
                .read_exact(&mut rest)
                .await
                .map_err(|_| Socks5Error::Truncated)?;
            raw.extend_from_slice(&rest);
        }
        0x03 => {
            let mut len_buf = [0u8; 1];
            reader
                .read_exact(&mut len_buf)
                .await
                .map_err(|_| Socks5Error::Truncated)?;
            let len = len_buf[0];
            raw.push(len);
            if len == 0 {
                return Err(Socks5Error::EmptyDomain);
            }
            let mut rest = vec![0u8; usize::from(len) + 2];
            reader
                .read_exact(&mut rest)
                .await
                .map_err(|_| Socks5Error::Truncated)?;
            raw.extend_from_slice(&rest);
        }
        0x04 => {
            let mut rest = [0u8; 18];
            reader
                .read_exact(&mut rest)
                .await
                .map_err(|_| Socks5Error::Truncated)?;
            raw.extend_from_slice(&rest);
        }
        other => return Err(Socks5Error::UnsupportedAddressType(other)),
    }
    let (host, port, _) = parse_socks5_address(&raw)?;
    Ok((host, port))
}

async fn send_socks5_reply(stream: &mut TcpStream, reply_code: u8) {
    let reply = [0x05, reply_code, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
    let _ = stream.write_all(&reply).await;
    let _ = stream.flush().await;
}

async fn handle_socks5_connection(
    mut tcp_stream: TcpStream,
    peer_addr: SocketAddr,
    handle: Arc<client::Handle<ClientHandler>>,
    err_slot: Arc<Mutex<Option<String>>>,
) {
    // 1. Method negotiation: VER(1) | NMETHODS(1) | METHODS(1..255)
    let mut header = [0u8; 2];
    if tcp_stream.read_exact(&mut header).await.is_err() || header[0] != 0x05 {
        return;
    }
    let nmethods = usize::from(header[1]);
    let mut methods = vec![0u8; nmethods];
    if tcp_stream.read_exact(&mut methods).await.is_err() {
        return;
    }
    if !methods.contains(&0x00) {
        let _ = tcp_stream.write_all(&[0x05, 0xFF]).await;
        return;
    }
    if tcp_stream.write_all(&[0x05, 0x00]).await.is_err() {
        return;
    }

    // 2. Request: VER(1) | CMD(1) | RSV(1) | ATYP(1) | DST.ADDR | DST.PORT(2)
    let mut req = [0u8; 4];
    if tcp_stream.read_exact(&mut req).await.is_err() || req[0] != 0x05 {
        return;
    }
    let cmd = req[1];
    let atyp = req[3];

    let (dest_host, dest_port) = match read_socks5_address(&mut tcp_stream, atyp).await {
        Ok(dest) => dest,
        Err(Socks5Error::UnsupportedAddressType(_)) => {
            send_socks5_reply(&mut tcp_stream, 0x08).await;
            return;
        }
        Err(_) => {
            send_socks5_reply(&mut tcp_stream, 0x01).await;
            return;
        }
    };

    if cmd != 0x01 {
        // Command not supported (only CONNECT 0x01 is supported).
        send_socks5_reply(&mut tcp_stream, 0x07).await;
        return;
    }

    // 3. Dial destination through the SSH direct-tcpip channel.
    let peer_ip = peer_addr.ip().to_string();
    let peer_port = u32::from(peer_addr.port());
    match handle
        .channel_open_direct_tcpip(&dest_host, u32::from(dest_port), peer_ip, peer_port)
        .await
    {
        Ok(channel) => {
            if let Ok(mut e) = err_slot.lock() {
                *e = None;
            }
            send_socks5_reply(&mut tcp_stream, 0x00).await;
            let mut ssh_stream = channel.into_stream();
            let _ = tokio::io::copy_bidirectional(&mut tcp_stream, &mut ssh_stream).await;
        }
        Err(err) => {
            if let Ok(mut e) = err_slot.lock() {
                *e = Some(err.to_string());
            }
            send_socks5_reply(&mut tcp_stream, 0x05).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_socks5_ipv4_address() {
        let buf = [0x01, 127, 0, 0, 1, 0x00, 0x16]; // 127.0.0.1:22
        let (host, port, consumed) = parse_socks5_address(&buf).unwrap();
        assert_eq!(host, "127.0.0.1");
        assert_eq!(port, 22);
        assert_eq!(consumed, 7);
    }

    #[test]
    fn parse_socks5_domain_address() {
        let mut buf = vec![0x03, 11];
        buf.extend_from_slice(b"example.com");
        buf.extend_from_slice(&443u16.to_be_bytes());
        let (host, port, consumed) = parse_socks5_address(&buf).unwrap();
        assert_eq!(host, "example.com");
        assert_eq!(port, 443);
        assert_eq!(consumed, 15);
    }

    #[test]
    fn parse_socks5_ipv6_address() {
        let mut buf = vec![0x04];
        buf.extend_from_slice(&Ipv6Addr::LOCALHOST.octets());
        buf.extend_from_slice(&8080u16.to_be_bytes());
        let (host, port, consumed) = parse_socks5_address(&buf).unwrap();
        assert_eq!(host, "::1");
        assert_eq!(port, 8080);
        assert_eq!(consumed, 19);
    }

    #[test]
    fn parse_socks5_errors() {
        assert_eq!(parse_socks5_address(&[]), Err(Socks5Error::Truncated));
        assert_eq!(
            parse_socks5_address(&[0x01, 127, 0, 0]),
            Err(Socks5Error::Truncated)
        );
        assert_eq!(
            parse_socks5_address(&[0x03, 0, 0, 80]),
            Err(Socks5Error::EmptyDomain)
        );
        assert_eq!(
            parse_socks5_address(&[0x03, 2, 0xFF, 0xFE, 0, 80]),
            Err(Socks5Error::InvalidDomain)
        );
        assert_eq!(
            parse_socks5_address(&[0x09, 1, 2, 3]),
            Err(Socks5Error::UnsupportedAddressType(0x09))
        );
    }

    #[tokio::test]
    async fn tunnel_manager_lifecycle_and_status() {
        let manager = TunnelManager::new();
        assert_eq!(manager.active_count(), 0);
        assert!(manager.all_statuses().is_empty());

        let unknown = manager.status("missing");
        assert_eq!(unknown.id, "missing");
        assert!(!unknown.active);
        assert_eq!(unknown.active_connections, 0);
        assert!(unknown.last_error.is_none());

        // Insert synthetic active listener tunnels to test lifecycle & cleanup without SSH.
        let listener1 = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr1 = listener1.local_addr().unwrap();
        let (tx1, rx1) = oneshot::channel::<()>();
        let task1 = tokio::spawn(async move {
            let _l = listener1;
            let _ = rx1.await;
        });

        let listener2 = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let (tx2, rx2) = oneshot::channel::<()>();
        let task2 = tokio::spawn(async move {
            let _l = listener2;
            let _ = rx2.await;
        });

        let conn_count = Arc::new(AtomicUsize::new(2));
        {
            let mut guard = manager.state.lock().unwrap();
            guard.active.insert(
                "tun-a".into(),
                ActiveTunnel {
                    id: "tun-a".into(),
                    host_id: "host-1".into(),
                    active_connections: conn_count.clone(),
                    last_error: Arc::new(Mutex::new(None)),
                    runtime: TunnelRuntime::Listener {
                        local_addr: Some(addr1),
                        shutdown_tx: Some(tx1),
                        task: task1,
                    },
                },
            );
            guard.active.insert(
                "tun-b".into(),
                ActiveTunnel {
                    id: "tun-b".into(),
                    host_id: "host-1".into(),
                    active_connections: Arc::new(AtomicUsize::new(0)),
                    last_error: Arc::new(Mutex::new(Some("transient".into()))),
                    runtime: TunnelRuntime::Listener {
                        local_addr: Some(addr2),
                        shutdown_tx: Some(tx2),
                        task: task2,
                    },
                },
            );
            guard.failed.insert(
                "tun-c".into(),
                FailedTunnel {
                    host_id: "host-2".into(),
                    last_error: "bind failed".into(),
                },
            );
        }

        assert_eq!(manager.active_count(), 2);
        assert_eq!(manager.local_addr("tun-a"), Some(addr1));

        let st_a = manager.status("tun-a");
        assert!(st_a.active);
        assert_eq!(st_a.host_id, "host-1");
        assert_eq!(st_a.active_connections, 2);
        assert_eq!(st_a.last_error, None);

        let st_c = manager.status("tun-c");
        assert!(!st_c.active);
        assert_eq!(st_c.host_id, "host-2");
        assert_eq!(st_c.last_error.as_deref(), Some("bind failed"));

        assert_eq!(manager.all_statuses().len(), 3);

        // Stop single tunnel.
        manager.stop_tunnel("tun-a").await;
        assert_eq!(manager.active_count(), 1);
        assert!(!manager.status("tun-a").active);
        // Listener port should be released after stop_tunnel.
        let rebound = TcpListener::bind(addr1).await;
        assert!(rebound.is_ok(), "stopped tunnel port should be released");

        // Stop remaining tunnels for host-1.
        manager.stop_host_tunnels("host-1").await;
        assert_eq!(manager.active_count(), 0);
        assert!(!manager.status("tun-b").active);

        // host-2 failed status remains until cleared.
        assert_eq!(manager.all_statuses().len(), 1);
        manager.stop_host_tunnels("host-2").await;
        assert!(manager.all_statuses().is_empty());
    }
}
