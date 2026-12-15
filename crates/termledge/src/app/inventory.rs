use std::net::IpAddr;
use termledge_ssh::inventory::Inventory;
use termledge_ui::HostRow;

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Listener {
    pub port: u16,
    pub address: String,
    pub process: String,
}

impl Listener {
    pub fn target(&self) -> String {
        match self.address.as_str() {
            "*" | "0.0.0.0" | "::ffff:0.0.0.0" => "127.0.0.1".into(),
            "::" => "::1".into(),
            addr => addr.into(),
        }
    }

    pub fn row(&self) -> HostRow {
        HostRow {
            name: self.port.to_string().into(),
            detail: self.address.clone().into(),
            state: self.process.clone().into(),
            running: false,
        }
    }
}

pub(super) fn listeners(text: &str) -> Vec<Listener> {
    let mut result = Vec::new();
    for line in text.lines() {
        let parts: Vec<_> = line.split_whitespace().collect();
        // Linux ss, macOS/BSD lsof and numeric netstat respectively.
        let (endpoint, process) = match parts.as_slice() {
            ["LISTEN", _, _, addr, ..] | ["tcp", "LISTEN", _, _, addr, ..] => (
                *addr,
                line.split_once("users:((\"")
                    .and_then(|(_, p)| p.split_once('"'))
                    .map(|(p, _)| p)
                    .unwrap_or("—"),
            ),
            [cmd, .., "TCP", addr, "(LISTEN)"] => (*addr, *cmd),
            [
                "tcp" | "tcp4" | "tcp6" | "tcp46",
                _,
                _,
                addr,
                _,
                "LISTEN",
                ..,
            ] => (*addr, "—"),
            _ => continue,
        };
        let Some((addr, port)) = endpoint
            .rsplit_once(':')
            .filter(|(_, p)| !p.contains('.'))
            .or_else(|| endpoint.rsplit_once('.'))
        else {
            continue;
        };
        let addr = addr
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(addr);
        let Ok(port) = port.parse::<u16>() else {
            continue;
        };
        if port == 0 {
            continue;
        }
        // Both lsof and BSD netstat call wildcard binds "*", even for
        // IPv6-only sockets. Keep the families distinct when deduplicating.
        let addr = match addr {
            "*" if parts[0] == "tcp6" || parts.contains(&"IPv6") => "::",
            "*" => "0.0.0.0",
            addr => {
                // ss may include a bound device (127.0.0.53%lo:53). A zone is
                // needed for IPv6 link-local destinations, but not for IPv4.
                let (ip, zone) = addr.split_once('%').unwrap_or((addr, ""));
                match ip.parse::<IpAddr>() {
                    Ok(IpAddr::V4(_)) => ip,
                    Ok(IpAddr::V6(v6)) if v6.is_unicast_link_local() && !zone.is_empty() => addr,
                    Ok(IpAddr::V6(_)) => ip,
                    Err(_) => continue,
                }
            }
        };
        result.push(Listener {
            port,
            address: addr.to_owned(),
            process: process.to_owned(),
        });
    }
    result.sort();
    result.dedup_by(|a, b| a.port == b.port && a.address == b.address);
    result
}

pub(super) fn instances(engine: Inventory, text: &str) -> Vec<HostRow> {
    let separator = if engine == Inventory::Incus { ',' } else { '|' };
    text.lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, separator);
            let name = fields.next()?.trim();
            let state = fields.next()?.trim();
            let detail = fields.next()?.trim();
            if name.is_empty() || state.is_empty() {
                return None;
            }
            let status = state.split_whitespace().next()?.to_ascii_lowercase();
            Some(HostRow {
                name: name.into(),
                detail: detail.into(),
                state: state.into(),
                running: matches!(status.as_str(), "up" | "running") && !state.contains("(Paused)"),
            })
        })
        .collect()
}

pub(super) fn vnc_target(host: &str, port: &str) -> Result<(String, u16), String> {
    let host = host.trim();
    let ip = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .filter(|s| s.contains(':'))
        .unwrap_or(host)
        .parse::<IpAddr>();
    let name = host.strip_suffix('.').unwrap_or(host);
    // Avoid treating malformed IPv4 addresses as hostnames or numeric shorthands.
    let valid_domain = name.len() <= 253
        && name.bytes().any(|c| c.is_ascii_alphabetic())
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        });
    let target = match ip {
        Ok(ip) => ip.to_string(),
        Err(_) if valid_domain => host.to_ascii_lowercase(),
        Err(_) => return Err("Enter a destination IP address or hostname without a port.".into()),
    };
    let port = port.trim();
    let port = port
        .parse::<u16>()
        .ok()
        .filter(|p| *p > 0 && port.bytes().all(|c| c.is_ascii_digit()))
        .ok_or("Enter a VNC port from 1 to 65535.")?;
    Ok((target, port))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tcp_listeners_handle_linux_bsd_and_wildcards() {
        let rows = listeners(
            "LISTEN 0 256 0.0.0.0:8080 0.0.0.0:* users:((\"app\",pid=42,fd=8))\n\
            LISTEN 0 50 [::]:5900 [::]:*\n\
            LISTEN 0 50 [::]:5900 [::]:*\n\
            test 123 user 9u IPv4 99 0t0 TCP *:3000 (LISTEN)\n\
            tcp4 0 0 127.0.0.1.80 *.* LISTEN\n\
            tcp6 0 0 ::1.22 *.* LISTEN\n\
            tcp 0 0 192.0.2.3:5432 0.0.0.0:* LISTEN\n\
            tcp 0 0 127.0.0.1:80 127.0.0.1:22 ESTABLISHED\n\
            LISTEN 0 3 invalid:80 *:*",
        );
        assert_eq!(
            rows.iter().map(|r| r.port).collect::<Vec<_>>(),
            [22, 80, 3000, 5432, 5900, 8080]
        );
        assert_eq!(rows[2].target(), "127.0.0.1");
        assert_eq!(rows[3].target(), "192.0.2.3");
        assert_eq!(rows[4].target(), "::1");
        assert_eq!(rows[5].process, "app");
    }

    #[test]
    fn wildcard_families_and_interface_scopes_survive_listener_parsing() {
        let rows = listeners(
            "LISTEN 0 10 127.0.0.53%lo:53 0.0.0.0:*\n\
             LISTEN 0 10 [fe80::1%eth0]:80 [::]:*\n\
             tcp6 0 0 *.5900 *.* LISTEN\n\
             app 1 extra user 9u IPv6 99 0t0 TCP *:8000 (LISTEN)\n\
             LISTEN 0 10 [::ffff:0.0.0.0]:9000 [::]:*\n\
             app 2 user 8u IPv4 98 0t0 TCP *:8000 (LISTEN)\n\
             tcp 0 0 0.0.0.0:8000 0.0.0.0:* LISTEN\n\
             tcp 0 0 0.0.0.0:0 0.0.0.0:* LISTEN\n\
             tcp 0 0 [::1:1000 0.0.0.0:* LISTEN",
        );
        assert_eq!(rows.len(), 6);
        assert_eq!(rows[0].target(), "127.0.0.53");
        assert_eq!(rows[1].target(), "fe80::1%eth0");
        assert_eq!(rows[2].target(), "::1");
        assert_eq!(rows[3].target(), "127.0.0.1");
        assert_eq!(rows[4].target(), "::1");
        assert_eq!(rows[5].target(), "127.0.0.1");
    }

    #[test]
    fn parse_all_engines_and_ignore_noise() {
        for engine in [Inventory::Docker, Inventory::Podman] {
            let rows = instances(
                engine,
                "notice\ndb|Up 2 hours|postgres:16\nother|Exited (0)|app\nidle|Up 1 hour (Paused)|api",
            );
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[0].state, "Up 2 hours");
            assert_eq!(rows[0].detail, "postgres:16");
            assert!(rows[0].running);
            assert!(!rows[1].running);
            assert!(!rows[2].running);
        }
        let rows = instances(
            Inventory::Incus,
            "test,RUNNING,VIRTUAL-MACHINE\r\nweb,STOPPED,CONTAINER",
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].detail, "VIRTUAL-MACHINE");
        assert!(rows[0].running);
    }

    #[test]
    fn vnc_host_and_port_are_separate() {
        for (host, expected) in [
            ("127.0.0.1", "127.0.0.1"),
            (" Desktop.LAN ", "desktop.lan"),
            ("desktop.lan.", "desktop.lan."),
            ("192.0.2.42", "192.0.2.42"),
            ("[::1]", "::1"),
            ("2001:db8::01", "2001:db8::1"),
        ] {
            assert_eq!(vnc_target(host, "5901").unwrap(), (expected.into(), 5901));
        }
        for host in [
            "",
            "test:5900",
            "user@host",
            "vnc://host",
            "foo\nbar",
            "desktop..",
            "10.0.0.999",
            "127.1",
            "[127.0.0.1]",
            "[::1]:5900",
        ] {
            assert!(vnc_target(host, "5900").is_err());
        }
        for port in ["", "0", "65536", "+5900", "59.0"] {
            assert!(vnc_target("localhost", port).is_err());
        }
    }
}
