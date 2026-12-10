/// Shell command run over a silent SSH `exec` channel to detect the remote OS.
pub const OS_PROBE_COMMAND: &str =
    "if command -v pveversion >/dev/null 2>&1; then echo 'TERMLEDGE_PROXMOX=1'; fi; cat /etc/os-release 2>/dev/null || uname -s";

/// Parses `/etc/os-release` / `uname -s` output into `(os_id, pretty_name)` matching
/// TermLedge's 21 monochrome OS icons.
pub fn parse_os_release(output: &str) -> Option<(String, Option<String>)> {
    let mut is_proxmox = false;
    let mut id: Option<String> = None;
    let mut id_like: Option<String> = None;
    let mut pretty_name: Option<String> = None;

    for raw in output.lines() {
        let line = raw.trim();
        if line == "TERMLEDGE_PROXMOX=1" {
            is_proxmox = true;
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let val = v.trim().trim_matches('"').trim_matches('\'');
            match k.trim() {
                "ID" => id = Some(val.to_ascii_lowercase()),
                "ID_LIKE" => id_like = Some(val.to_ascii_lowercase()),
                "PRETTY_NAME" => pretty_name = Some(val.to_string()),
                _ => {}
            }
        }
    }

    if is_proxmox {
        return Some((
            "proxmox".to_string(),
            pretty_name.or_else(|| Some("Proxmox VE".to_string())),
        ));
    }

    if let Some(ref raw_id) = id {
        let mapped = map_distro_id(raw_id)
            .or_else(|| {
                id_like
                    .as_deref()
                    .and_then(|likes| likes.split_whitespace().find_map(map_distro_id))
            })
            .unwrap_or("linux");
        return Some((mapped.to_string(), pretty_name));
    }

    let first = output.lines().map(str::trim).find(|l| !l.is_empty())?;
    let lower = first.to_ascii_lowercase();
    if lower.contains("darwin") {
        Some(("macos".to_string(), Some("macOS".to_string())))
    } else if lower.contains("freebsd") {
        Some(("freebsd".to_string(), Some("FreeBSD".to_string())))
    } else if lower.contains("mingw") || lower.contains("msys") || lower.contains("windows") {
        Some(("windows".to_string(), Some("Windows".to_string())))
    } else if lower.contains("linux") {
        Some(("linux".to_string(), Some("Linux".to_string())))
    } else {
        None
    }
}

fn map_distro_id(id: &str) -> Option<&'static str> {
    match id {
        "ubuntu" => Some("ubuntu"),
        "debian" => Some("debian"),
        "fedora" => Some("fedora"),
        "arch" | "endeavouros" => Some("arch"),
        "centos" => Some("centos"),
        "rhel" => Some("rhel"),
        "rocky" => Some("rocky"),
        "almalinux" => Some("almalinux"),
        "alpine" => Some("alpine"),
        "linuxmint" => Some("mint"),
        "manjaro" => Some("manjaro"),
        "gentoo" => Some("gentoo"),
        "nixos" => Some("nixos"),
        "raspbian" => Some("raspbian"),
        s if s.starts_with("opensuse") || s == "sles" => Some("opensuse"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_ubuntu_proxmox_and_freebsd() {
        let ubuntu = "ID=ubuntu\nPRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\n";
        assert_eq!(
            parse_os_release(ubuntu),
            Some(("ubuntu".into(), Some("Ubuntu 24.04.1 LTS".into())))
        );

        let pve = "TERMLEDGE_PROXMOX=1\nID=debian\nPRETTY_NAME=\"Debian GNU/Linux 12\"\n";
        assert_eq!(
            parse_os_release(pve),
            Some(("proxmox".into(), Some("Debian GNU/Linux 12".into())))
        );

        assert_eq!(
            parse_os_release("FreeBSD\n"),
            Some(("freebsd".into(), Some("FreeBSD".into())))
        );
    }
}
