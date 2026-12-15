//! Read-only inventory for the selected host. No terminal input or PTY is involved.
use crate::client::SshSession;
use russh::ChannelMsg;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;

const LIMIT: usize = 2 * 1024 * 1024;
// A CLI tab writer may turn tabs into padding. Keep the separator literal
// so names, statuses containing spaces and image references stay distinct.
const FORMAT: &str = "{{.Names}}|{{.Status}}|{{.Image}}";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Inventory {
    Listeners,
    Docker,
    Podman,
    Incus,
}

impl Inventory {
    fn command(self) -> (&'static str, &'static [&'static str]) {
        match self {
            Self::Docker => ("docker", &["ps", "-a", "--format", FORMAT]),
            Self::Podman => ("podman", &["ps", "-a", "--format", FORMAT]),
            Self::Incus => ("incus", &["list", "--format=csv", "-c", "nst"]),
            Self::Listeners => ("ss", &["-H", "-ltnp"]),
        }
    }

    fn remote_command(self) -> String {
        // Commands and arguments are fixed at compile time. Do not interpolate UI values.
        if self == Self::Listeners {
            // Older ss versions lack -H. lsof can return 1 when this user
            // cannot see any processes, even if netstat can list the sockets.
            return "sh -c 'PATH=\"${PATH:-/usr/bin:/bin}:/usr/sbin:/sbin:/usr/local/sbin\"; \
                if command -v ss >/dev/null 2>&1; then ss -H -ltnp || ss -ltn; \
                elif command -v lsof >/dev/null 2>&1; then lsof -nP -iTCP -sTCP:LISTEN || netstat -an; \
                else netstat -an; fi'"
                .into();
        }
        let (program, args) = self.command();
        // The fixed arguments contain no shell expansions. Double quotes also
        // preserve the literal format separators on Windows OpenSSH.
        format!("{program} \"{}\"", args.join("\" \""))
    }

    pub async fn fetch(self, session: Option<&SshSession>) -> Result<String, String> {
        tokio::time::timeout(Duration::from_secs(15), async {
            match session {
                Some(ssh) => self.remote(ssh).await,
                None if self != Self::Listeners => self.local().await,
                None => Err("Choose an SSH session to list server ports.".into()),
            }
        })
        .await
        .map_err(|_| "The host took too long to respond. Try refreshing.".to_string())?
    }

    async fn remote(self, ssh: &SshSession) -> Result<String, String> {
        let mut channel = ssh
            .handle()
            .channel_open_session()
            .await
            .map_err(|e| e.to_string())?;
        channel
            .exec(true, self.remote_command())
            .await
            .map_err(|e| e.to_string())?;
        // A fast exec may already have closed. Drain its output and exit status.
        let _ = channel.eof().await;
        let mut bytes = Vec::new();
        let mut status = None;
        while let Some(message) = channel.wait().await {
            match message {
                ChannelMsg::Data { data } => {
                    if bytes.len() + data.len() > LIMIT {
                        let _ = channel.close().await;
                        return Err("The host returned too many results.".into());
                    }
                    bytes.extend_from_slice(&data);
                }
                ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
                ChannelMsg::Failure | ChannelMsg::ExitSignal { .. } => {
                    return Err(self.error(false));
                }
                ChannelMsg::Close => break,
                _ => {}
            }
        }
        if status != Some(0) {
            return Err(self.error(status == Some(127)));
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn local(self) -> Result<String, String> {
        let (program, args) = self.command();
        let mut cmd = tokio::process::Command::new(program);
        // Finder-launched apps may not inherit the user's Homebrew PATH.
        #[cfg(target_os = "macos")]
        {
            let path = std::env::var_os("PATH").unwrap_or_default();
            let extra = [
                "/opt/homebrew/bin",
                "/usr/local/bin",
                "/Applications/Docker.app/Contents/Resources/bin",
                "/opt/podman/bin",
            ];
            if let Ok(path) = std::env::join_paths(
                std::env::split_paths(&path)
                    .filter(|p| !p.as_os_str().is_empty())
                    .chain(extra.map(Into::into)),
            ) {
                cmd.env("PATH", path);
            }
        }
        #[cfg(windows)]
        cmd.creation_flags(0x08000000);
        let mut child = cmd
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| self.error(e.kind() == std::io::ErrorKind::NotFound))?;
        let mut bytes = Vec::new();
        child
            .stdout
            .take()
            .ok_or_else(|| self.error(false))?
            .take(LIMIT as u64 + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|e| e.to_string())?;
        if bytes.len() > LIMIT {
            return Err("Too many results to display.".into());
        }
        if !child.wait().await.map_err(|e| e.to_string())?.success() {
            return Err(self.error(false));
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn error(self, missing: bool) -> String {
        if self == Self::Listeners {
            "Could not list TCP listeners. Check access to ss, lsof or netstat on the server."
                .into()
        } else if missing {
            format!("{self:?} was not found on this host. Check the CLI installation and PATH.")
        } else {
            format!("Could not list {self:?} instances. Check the service and your permissions.")
        }
    }
}
