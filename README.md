# TermLedge

Cross-platform SSH, Serial, Local Terminal, and File Transfer desktop manager built with Rust and Slint.

## Workspace Layout

- `crates/termledge` — Desktop application binary wiring the Tokio runtime and Slint UI loop.
- `crates/termledge-core` — Domain models, SQLite storage, `alacritty_terminal` engine, Local PTY, Serial transport, split-pane layout solver, and `~/.ssh/config` import/export.
- `crates/termledge-ssh` — `russh` SSH client, ProxyJump/HTTP/SOCKS5 dialing, host key verification, auto-reconnect supervisor, OS detection, and per-host tunnels.
- `crates/termledge-sftp` — Dual-panel File Transfer client, background transfer queue, auto-reconnect with directory restoration, and remote file editing.
- `crates/termledge-vault` — Local zero-knowledge encryption (Argon2id + AES-256-GCM), OS keychain integration, and SSH keypair management.
- `crates/termledge-sync` — Client-side end-to-end encrypted sync (Google Drive and custom WebDAV/S3/REST endpoints).
- `crates/termledge-ui` — Slint UI components, themes, layout modes (`Flush` / `Islands`), terminal pixel-buffer rasterizer, and platform window integration.

## Development

```sh
cargo run -p termledge
cargo test --workspace
```
