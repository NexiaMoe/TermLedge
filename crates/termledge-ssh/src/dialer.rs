use base64::Engine as _;
use termledge_core::model::ProxyConfig;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_socks::tcp::Socks5Stream;

#[derive(Debug, Error)]
pub enum DialError {
    #[error("tcp connect failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("socks5 proxy failed: {0}")]
    Socks5(#[from] tokio_socks::Error),
    #[error("http proxy rejected CONNECT: {0}")]
    HttpProxy(String),
}

/// Dials a target `host:port` directly or through an HTTP CONNECT / SOCKS5 proxy.
pub async fn dial_tcp(
    target_host: &str,
    target_port: u16,
    proxy: &ProxyConfig,
) -> Result<TcpStream, DialError> {
    match proxy {
        ProxyConfig::None | ProxyConfig::JumpHost { .. } => {
            Ok(TcpStream::connect((target_host, target_port)).await?)
        }
        ProxyConfig::Socks5 {
            host,
            port,
            username,
            password,
        } => {
            let stream = match (username.as_deref(), password.as_deref()) {
                (Some(u), Some(p)) if !u.is_empty() => {
                    Socks5Stream::connect_with_password(
                        (host.as_str(), *port),
                        (target_host, target_port),
                        u,
                        p,
                    )
                    .await?
                }
                _ => Socks5Stream::connect((host.as_str(), *port), (target_host, target_port))
                    .await?,
            };
            Ok(stream.into_inner())
        }
        ProxyConfig::Http {
            host,
            port,
            username,
            password,
        } => {
            let mut stream = TcpStream::connect((host.as_str(), *port)).await?;
            let mut req = format!(
                "CONNECT {target_host}:{target_port} HTTP/1.1\r\nHost: {target_host}:{target_port}\r\n"
            );
            if let (Some(u), Some(p)) = (username.as_deref(), password.as_deref())
                && !u.is_empty()
            {
                let token = base64::engine::general_purpose::STANDARD
                    .encode(format!("{u}:{p}"));
                req.push_str(&format!("Proxy-Authorization: Basic {token}\r\n"));
            }
            req.push_str("\r\n");
            stream.write_all(req.as_bytes()).await?;

            let mut reader = BufReader::new(stream);
            let mut status_line = String::new();
            reader.read_line(&mut status_line).await?;
            if !status_line.contains(" 200 ") {
                return Err(DialError::HttpProxy(status_line.trim().to_string()));
            }
            // Drain response headers until empty line.
            loop {
                let mut header = String::new();
                let n = reader.read_line(&mut header).await?;
                if n == 0 || header == "\r\n" || header == "\n" {
                    break;
                }
            }
            Ok(reader.into_inner())
        }
    }
}

/// Parses a `user@host:port` quick-connect or ProxyJump spec.
pub fn parse_user_host_port(spec: &str, default_user: &str) -> (String, String, u16) {
    let trimmed = spec.trim();
    let (user, rest) = match trimmed.split_once('@') {
        Some((u, r)) => (u.to_string(), r),
        None => (default_user.to_string(), trimmed),
    };
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) => match p.parse::<u16>() {
            Ok(port) => (h.to_string(), port),
            Err(_) => (rest.to_string(), 22),
        },
        None => (rest.to_string(), 22),
    };
    (user, host, port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_jump_and_quick_connect_specs() {
        assert_eq!(
            parse_user_host_port("deploy@10.0.4.12:2222", "root"),
            ("deploy".into(), "10.0.4.12".into(), 2222)
        );
        assert_eq!(
            parse_user_host_port("bastion.internal", "nexia"),
            ("nexia".into(), "bastion.internal".into(), 22)
        );
    }
}
