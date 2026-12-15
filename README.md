<p align="center">
  <img src="assets/icons/termledge-icon.svg" alt="TermLedge" width="64" height="64" />
</p>

<h1 align="center">TermLedge</h1>

<p align="center">
  A fast, native, cross-platform SSH, Serial, Local Terminal, and SFTP desktop manager built with <strong>Rust</strong>, <strong>Tokio</strong>, and <strong>Slint</strong>.
</p>

---

## Highlights

### Multi-Protocol Terminal Engine
- **SSH (`russh`):** Full support for ProxyJump / Bastion hosts, HTTP and SOCKS5 proxies (with optional auth), keep-alive intervals, custom ports, and automatic OS detection for host icons.
- **Serial (`serialport`):** Configurable baud rate, data bits, stop bits, parity, and flow control.
- **Local Terminal (`portable-pty`):** Native shell integration (`zsh`, `bash`, `PowerShell`) with configurable default shell and scrollback.
- **Host Key Verification (TOFU & MITM Guard):** Interactive in-pane verification sheet on first connection and high-visibility warning whenever a server's host key fingerprint changes.
- **Auto-Reconnect:** Exponential backoff reconnection on dropped SSH connections with a non-intrusive inline banner and one-click **Reconnect now**.
- **GPU-Accelerated Rendering with CPU Fallback:** Renders via Slint's native **WGPU** backend (**Metal** on macOS, **DirectX 12 / Vulkan** on Windows, **Vulkan** on Linux) with automatic fallback to OpenGL and CPU software rendering (`SLINT_BACKEND=winit-software` to force CPU). Terminal grids rasterize incrementally row-by-row off the UI thread via `alacritty_terminal` + `cosmic-text`.

### Hosts Launcher & Workspaces
- **Workspaces:** Isolated environments (e.g. `Personal`, custom work profiles) with per-workspace hosts, tunnels, snippets, themes, and sync targets.
- **New Tab Hosts Launcher:** Search by name, address, user, folder or environment in List or Grid view. Use the arrow keys to select a host, Enter to connect, or `Cmd/Ctrl`+Enter or `Cmd/Ctrl`-click to keep the launcher open and connect in a new tab. Escape clears the search.
- **OpenSSH Config Import:** One-click import from `~/.ssh/config`.

### File Explorer Sidebar & Dual-Panel SFTP
- **Single-Pane File Explorer Sidebar (`⌘B` / `Ctrl+Shift+B`):** Live remote SFTP browser on SSH tabs and local filesystem browser on local tabs, with right-click context actions (**Open / Edit file**, **Go to this directory**, **Download**, **Upload here**, **New folder**, **Copy path**, **Duplicate**, **Rename**, **Delete**).
- With **Follow terminal** enabled, **Go to this directory** also updates the sidebar. On a file, it opens the containing folder. The action is disabled while a full-screen program is open or the shell reports a running command. Browsing in the sidebar leaves the shell’s `cd -` history alone.
- **Smart Auto-Sync on `cd`:** Automatically follows your terminal's working directory via authoritative **OSC 7 / 9;9 / 1337** sequences plus a smart standalone-`cd` filter for minimal shells (ignoring compound commands like `cd /tmp && make`).
- **Dual-Panel File Transfer (Commander Style):** Side-by-side Local ↔ Remote file browser usable either as a **Modal** or a native **Tab** inside the main window, backed by a non-blocking background transfer queue (speed, ETA, pause/resume/cancel) and live **Remote File Editing** (opens in your local editor and auto-uploads on save).

**Paste a screenshot into a terminal** with ⌘V on macOS or Ctrl+Shift+V on Windows and Linux. If the clipboard contains text, TermLedge pastes the text. For an image, it creates a temporary PNG on the computer running the shell and inserts the path into the focused split only. This works with Codex CLI and Claude Code, which can recognize the pasted path as an attachment. Other programs may show the path as text. Press Enter yourself to submit. Right-click and middle-click paste text only.

In an SSH pane, the shortcut uploads the image over SFTP to a private folder under `/tmp` on that host. Use it only when you want that host to receive the image. Press Esc to cancel while the upload is pending. The remote shell and SFTP session need access to the same folder. Images are limited to 32 megapixels and 32 MiB per PNG. TermLedge removes the files after an hour or when you close the pane, whichever comes first. An interrupted connection or a forced quit may leave temporary files behind.

Scroll over a terminal pane to read earlier output. Apps such as Codex CLI can handle the wheel and trackpad directly. Hold Shift to use the terminal’s own scrollback when it’s available. Scrolling affects only the pane under the pointer.

Drag a file or directory from the sidebar to a terminal split to insert its quoted path. This sends the path only to that pane, even during broadcast. TermLedge leaves the command line ready for editing. Typing or pasting returns the terminal to the bottom of its scrollback. Opening File Transfer selects the focused SSH connection.

### Host tools

Use the right-panel button, **Tools** menu, or command palette to show the resizable panel. Its host selector follows the focused SSH session. You can also choose a different session until you switch tabs or splits.

- **Ports** lists the server’s listening TCP sockets using `ss`, `lsof` or `netstat` over SSH. The server needs a Unix-like shell. Some processes may be hidden by its permissions. Click a row to open HTTP, HTTPS (443 or 8443), or a VNC tab (5900–5999). Right-click or use **…** to choose a protocol, copy the server address, or **Forward to local**. Leave the local port empty for automatic assignment. Enable **5s refresh** to update the list while the panel is open.
- **VNC** connects to a desktop through the selected SSH host. Use `127.0.0.1` and the VNC port on that host, or enter an address reachable from it. **Open VNC tab** displays the desktop in a new workspace tab over the existing SSH connection. Click the desktop to send keyboard and mouse input. Closing the tab leaves SSH connected. The embedded viewer supports RFB 3.3, 3.7 and 3.8 with classic VNC password authentication or no authentication. The viewer does not save your password. For other server authentication modes, try **External viewer** (Screen Sharing on macOS) or **Forward only**.
- **Containers** lists running and stopped instances. Select **This computer** or a connected SSH session, choose Docker, Podman or Incus, and refresh to reload. TermLedge runs the selected CLI with the current user’s permissions and configured context. The CLI must be installed on the selected machine and able to reach its service.

Temporary forwards listen on `127.0.0.1`. They stay open when the panel closes. Click **×** beside a forward in Ports or VNC to close one, or disconnect the SSH session to close its temporary forwards. The SSH server must allow TCP forwarding. For a separate destination, the SSH tunnel ends at the SSH host.

#### Embedded VNC controls

- **Save…** creates a named shortcut from the address and port. Select a row under **Saved** or **History** to open it in one click. Use **…** to fill the form, rename a shortcut, save a recent destination or remove it.
- Each SSH host has up to 100 shortcuts and 10 recent unsaved destinations. History records successful embedded desktops after the first frame. Clearing history keeps saved shortcuts. Deleting a saved SSH host removes its shortcuts and history, even if its session stays open. These lists stay on this device and contain no VNC passwords. Quick Connect uses the workspace, SSH username, host and port to identify the connection.

- If the connection fails, choose **Reconnect** to try the same destination or **Change destination** to reopen the VNC form with the address and port filled in. **Open VNC tab** starts a new session.
- **Picture quality** defaults to **Auto**. TermLedge measures incoming image data and chooses Low (8-bit), Medium (16-bit) or High (24-bit) color. Choose a preset in the desktop toolbar to override Auto for this tab. The toolbar displays the current color depth. Changes apply at a frame boundary, so a static desktop may need to update first. These settings leave the host resolution and display settings unchanged.
- **Text clipboard** uses ⌘C, ⌘X and ⌘V on the Mac and Ctrl+C, Ctrl+X and Ctrl+V elsewhere. Click the desktop first. Add Shift for remote applications that need Ctrl+Shift+C or Ctrl+Shift+V. For a remote Mac, choose **Remote Mac shortcuts** in the clipboard menu.
- Use **Send local clipboard** to transfer text without pressing Paste on the remote machine. After copying through a remote application's own menu, choose **Get remote clipboard** to bring its latest text to this computer. Local text is sent only on request. Clipboard updates from background sessions stay in those tabs.
- Clipboard transfer requires server support. TermLedge supports up to 1 MiB of plain text, with Unicode on servers that negotiate the extended clipboard and Latin-1 on classic VNC. Files and images use separate transfer tools.

### Smart Terminal Progress & Attention Alerts
- **Top Progress Bar & Tab Shimmer:** Tracks command progress via standard **OSC 9;4**, smart inline percentage scraping (`apt update`, `apt install`, `rsync --progress`, `scp`, `wget`, `curl -#`, `pip`/`tqdm`, `git`), and prompt-aware busy detection (smooth bouncing indicator on the pane + shimmer on the tab).
- **Question & Error Alerts:** A keyboard icon marks prompts waiting for input. An error icon marks failed commands. Choose **Settings → Terminal → Alert motion → Still** to keep the indicators without pulsing. Set the duration to `0` to keep alerts until your next input.

### Power Tools & Security
- **Splits, Command Palette, Snippets & Broadcast:** Unlimited horizontal/vertical split panes, fuzzy **Command Palette** (`⌘K` / `Ctrl+Shift+K`), reusable **Snippets** with `{{var:default}}` prompts, in-pane **Find** (`⌘F`), **Session Logging**, and **Broadcast Input** (`⌘⇧I`) with a confirmation guardrail before broadcasting to `prod` hosts.
- **Port Forwarding & Dynamic Proxy:** Visual manager for Local (`-L`), Remote (`-R`), and Dynamic SOCKS5 (`-D`) tunnels with per-host toggles and live status.
- **Zero-Knowledge Local Vault:** Argon2id key derivation + AES-256-GCM encryption for passwords, SSH private keys (Ed25519/RSA keygen included), and passphrases, with optional OS keychain unlock (`keyring`) and auto-lock timer.
- **End-to-End Encrypted Sync:** Client-side encrypted sync to **Google Drive** (OAuth2 PKCE `appDataFolder`) or custom **WebDAV / S3 (SigV4) / REST** servers. Plaintext credentials never leave your device.
- **Native Matte Design:** 12 built-in full-UI + terminal themes (Dark Copper, Nord, Tokyo Night, Catppuccin, Gruvbox, One Dark, Kanagawa, Dracula, Light Copper, GitHub Light, Solarized Light, Catppuccin Latte), `System / Light / Dark` mode, `Flush / Islands` layouts, custom background images, and native OS frosted-glass **Window Blur & Opacity**.

---

## Keyboard Shortcuts

| Action | macOS | Windows / Linux |
| --- | --- | --- |
| Command Palette | `⌘K` | `Ctrl+Shift+K` |
| New Tab (Hosts Launcher) | `⌘T` | `Ctrl+Shift+T` |
| Previous / Next Tab | `⌘⇧[` / `⌘⇧]` | `Ctrl+Shift+←` / `Ctrl+Shift+→` |
| Close Pane / Tab | `⌘W` | `Ctrl+Shift+W` |
| Split Right / Down | `⌘D` / `⌘⇧D` | `Ctrl+Shift+D` / `Ctrl+Shift+E` |
| Toggle File Explorer Sidebar | `⌘B` | `Ctrl+Shift+B` |
| Find in Terminal | `⌘F` | `Ctrl+Shift+F` |
| Toggle Broadcast Input | `⌘⇧I` | `Ctrl+Shift+I` |
| Settings | `⌘,` | `Ctrl+Shift+,` |

---

## Workspace Architecture

| Crate | Responsibility |
| --- | --- |
| [`crates/termledge`](crates/termledge) | Desktop binary wiring the Tokio runtime, Slint event loop, incremental terminal pixel rasterizer, and native window effects. |
| [`crates/termledge-core`](crates/termledge-core) | Domain models, SQLite persistence, `alacritty_terminal` VT engine, OSC 7/9;4/133 scanner, smart `cd` & progress parsers, Local PTY, Serial transport, split-pane layout solver, themes, and `~/.ssh/config` import/export. |
| [`crates/termledge-ssh`](crates/termledge-ssh) | `russh` SSH client, ProxyJump / HTTP / SOCKS5 dialing, TOFU / MITM known-hosts verification, auto-reconnect supervisor, OS detection, and `-L` / `-R` / `-D` tunnel manager. |
| [`crates/termledge-sftp`](crates/termledge-sftp) | SFTP client, background streaming transfer queue, local/remote file operations, and `notify`-based remote file editing. |
| [`crates/termledge-vault`](crates/termledge-vault) | Local zero-knowledge credential vault (Argon2id + AES-256-GCM), OS keychain integration, and Ed25519 / RSA keypair generation. |
| [`crates/termledge-sync`](crates/termledge-sync) | Client-side E2EE sync bundle, LWW/tombstone conflict merge, Google Drive PKCE, WebDAV, S3 SigV4, and REST providers. |
| [`crates/termledge-ui`](crates/termledge-ui) | Slint UI components, themes, layout modes (`Flush` / `Islands`), modals, animations, and accessibility bindings. |

---

## Building & Testing

### Prerequisites
- Rust toolchain (Edition 2024 / recent stable `rustc` & `cargo`)

### Run
```sh
cargo run -p termledge
```

To force CPU software rendering (e.g. inside a VM or remote desktop without GPU acceleration):
```sh
SLINT_BACKEND=winit-software cargo run -p termledge
```

### Test & Lint
```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

Optional live SSH / SFTP / tunnel integration tests against a test host:
```sh
TERMLEDGE_TEST_SSH=user@host:22 cargo test --workspace -- --ignored
```
