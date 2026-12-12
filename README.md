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
- **Smart Auto-Sync on `cd`:** Automatically follows your terminal's working directory via authoritative **OSC 7 / 9;9 / 1337** sequences plus a smart standalone-`cd` filter for minimal shells (ignoring compound commands like `cd /tmp && make`).
- **Dual-Panel File Transfer (Commander Style):** Side-by-side Local ↔ Remote file browser usable either as a **Modal** or a native **Tab** inside the main window, backed by a non-blocking background transfer queue (speed, ETA, pause/resume/cancel) and live **Remote File Editing** (opens in your local editor and auto-uploads on save).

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
