use crate::model::{EnvTag, Host, Protocol, ProxyConfig};
use chrono::Utc;
use uuid::Uuid;

#[derive(Default, Clone)]
struct SshBlock {
    patterns: Vec<String>,
    hostname: Option<String>,
    user: Option<String>,
    port: Option<u16>,
    identity_file: Option<String>,
    proxy_jump: Option<String>,
    keepalive_secs: Option<u16>,
}

/// Parses an OpenSSH config file into `Host` entries belonging to `workspace_id`.
/// Applies `Host *` global defaults to concrete host blocks and skips wildcard-only blocks.
pub fn import_ssh_config(content: &str, workspace_id: &str) -> Vec<Host> {
    let mut blocks: Vec<SshBlock> = Vec::new();
    let mut current: Option<SshBlock> = None;

    for raw_line in content.lines() {
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        let (key, val) = match split_directive(line) {
            Some(pair) => pair,
            None => continue,
        };

        if key.eq_ignore_ascii_case("host") {
            if let Some(prev) = current.take() {
                blocks.push(prev);
            }
            let patterns = val
                .split_whitespace()
                .map(|s| s.trim_matches('"').to_string())
                .filter(|s| !s.is_empty())
                .collect();
            current = Some(SshBlock {
                patterns,
                ..Default::default()
            });
            continue;
        }

        let Some(block) = current.as_mut() else {
            continue;
        };

        let val = val.trim_matches('"');
        match key.to_ascii_lowercase().as_str() {
            "hostname" => block.hostname = Some(val.to_string()),
            "user" => block.user = Some(val.to_string()),
            "port" => {
                if let Ok(p) = val.parse::<u16>() {
                    block.port = Some(p);
                }
            }
            "identityfile" => block.identity_file = Some(val.to_string()),
            "proxyjump" => {
                if !val.eq_ignore_ascii_case("none") {
                    block.proxy_jump = Some(val.to_string());
                }
            }
            "serveraliveinterval" => {
                if let Ok(secs) = val.parse::<u16>() {
                    block.keepalive_secs = Some(secs);
                }
            }
            _ => {}
        }
    }
    if let Some(last) = current {
        blocks.push(last);
    }

    let defaults = blocks
        .iter()
        .find(|b| b.patterns.iter().any(|p| p == "*"))
        .cloned()
        .unwrap_or_default();

    let now = Utc::now().timestamp();
    let mut hosts = Vec::new();

    for block in blocks {
        for pat in &block.patterns {
            if pat.contains('*') || pat.contains('?') || pat.starts_with('!') {
                continue;
            }
            let hostname = block
                .hostname
                .clone()
                .or_else(|| defaults.hostname.clone())
                .unwrap_or_else(|| pat.clone());
            let username = block
                .user
                .clone()
                .or_else(|| defaults.user.clone())
                .unwrap_or_else(|| std::env::var("USER").unwrap_or_else(|_| "root".to_string()));
            let port = block.port.or(defaults.port).unwrap_or(22);
            let identity_file = block
                .identity_file
                .clone()
                .or_else(|| defaults.identity_file.clone());
            let proxy = match block
                .proxy_jump
                .clone()
                .or_else(|| defaults.proxy_jump.clone())
            {
                Some(target) => ProxyConfig::JumpHost { target },
                None => ProxyConfig::None,
            };
            let keepalive_secs = block
                .keepalive_secs
                .or(defaults.keepalive_secs)
                .unwrap_or(30);

            hosts.push(Host {
                id: Uuid::new_v4().to_string(),
                workspace_id: workspace_id.to_string(),
                folder: None,
                name: pat.clone(),
                protocol: Protocol::Ssh,
                hostname,
                port,
                username,
                identity_file,
                password: None,
                proxy,
                keepalive_secs,
                serial: None,
                env_tag: EnvTag::None,
                os_id: None,
                os_pretty_name: None,
                icon_override: None,
                last_remote_dir: None,
                last_local_dir: None,
                created_at: now,
                updated_at: now,
            });
        }
    }

    hosts
}

/// Serializes SSH hosts into standard OpenSSH `~/.ssh/config` syntax.
pub fn export_ssh_config(hosts: &[Host]) -> String {
    let mut out = String::new();
    for host in hosts {
        if host.protocol != Protocol::Ssh {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("Host {}\n", sanitize_alias(&host.name)));
        out.push_str(&format!("    HostName {}\n", host.hostname));
        if !host.username.is_empty() {
            out.push_str(&format!("    User {}\n", host.username));
        }
        if host.port != 22 {
            out.push_str(&format!("    Port {}\n", host.port));
        }
        if let Some(ref key) = host.identity_file
            && !key.is_empty()
        {
            out.push_str(&format!("    IdentityFile {}\n", key));
        }
        if let ProxyConfig::JumpHost { ref target } = host.proxy {
            out.push_str(&format!("    ProxyJump {}\n", target));
        }
        if host.keepalive_secs > 0 {
            out.push_str(&format!("    ServerAliveInterval {}\n", host.keepalive_secs));
        }
    }
    out
}

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn split_directive(line: &str) -> Option<(&str, &str)> {
    let sep_idx = line.find(|c: char| c.is_whitespace() || c == '=')?;
    let key = &line[..sep_idx];
    let rest = line[sep_idx..].trim_start_matches(|c: char| c.is_whitespace() || c == '=');
    if key.is_empty() || rest.is_empty() {
        return None;
    }
    Some((key, rest))
}

fn sanitize_alias(name: &str) -> String {
    name.trim()
        .chars()
        .map(|c| if c.is_whitespace() { '-' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_ssh_config() {
        let sample = r#"
# Global defaults
Host *
    ServerAliveInterval 45

Host prod-db-1
    HostName 10.0.4.12
    User postgres
    Port 2222
    IdentityFile ~/.ssh/id_ed25519
    ProxyJump bastion.internal

Host staging-api
    HostName staging-api.internal
    User deploy
"#;
        let hosts = import_ssh_config(sample, "ws-work");
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].name, "prod-db-1");
        assert_eq!(hosts[0].hostname, "10.0.4.12");
        assert_eq!(hosts[0].port, 2222);
        assert_eq!(hosts[0].keepalive_secs, 45);
        assert_eq!(
            hosts[0].proxy,
            ProxyConfig::JumpHost {
                target: "bastion.internal".to_string()
            }
        );

        let exported = export_ssh_config(&hosts);
        let reparsed = import_ssh_config(&exported, "ws-work");
        assert_eq!(reparsed.len(), 2);
        assert_eq!(reparsed[0].hostname, "10.0.4.12");
        assert_eq!(reparsed[0].port, 2222);
        assert_eq!(reparsed[1].username, "deploy");
    }
}
