# TermLedge 0.1.3

## Terminal and file transfers

- Paste screenshots into local and SSH terminal apps with ⌘V or Ctrl+Shift+V. TermLedge saves a temporary PNG, uploads it over SFTP for SSH sessions and inserts the path only into the focused pane. Press Esc to cancel a pending paste.
- **Go to this directory** now updates the sidebar when **Follow terminal** is enabled. Browsing folders in the sidebar keeps the terminal’s `cd -` history intact. Older SFTP responses can no longer undo a more recent directory change.
- Drag a file or folder from the sidebar onto a terminal to insert its quoted path. The drop targets that split only, even when broadcast is on. Press Enter yourself to run the command.
- Fixed wheel and trackpad scrolling in Codex CLI and other full-screen terminal apps. Slow gestures now scroll reliably in regular shells too.
- Typing or pasting while reading scrollback returns you to the live prompt and preserves your history.
- Opening File Transfer from a connected SSH pane now selects that session. You can still switch sessions in File Transfer.
- Fixed a macOS crash when choosing Download from the sidebar. The Save and Upload dialogs now let terminal updates continue while you choose files.

## Host tools

- Save named VNC shortcuts and reconnect from the selected SSH host’s recent desktops in one click.
- Open Ports, Containers and VNC in a resizable right panel that follows the active SSH session.
- **Ports** lists TCP listeners on a connected SSH server. Click a port to connect, or right-click to choose a protocol, copy the address or forward to a local port. Optional refresh runs every five seconds.
- **VNC** opens an interactive remote desktop in a new tab. The system viewer and manual forwarding are also available. Connect to the SSH host itself or specify another IP address or hostname reachable from it.
- **Containers** lists Docker containers, Podman containers and Incus instances on this computer or a connected SSH host.
- Copy, cut and paste plain text between the focused VNC desktop and your computer. Use the clipboard menu for manual transfers and Mac shortcuts.
- VNC automatically adjusts color depth to the connection. Choose Low, Medium or High to override it without changing the remote screen resolution.

# TermLedge 0.1.2

## Interface and file transfers

- The title bar, active tab and pane edges stay clearer over bright backgrounds in translucent Islands windows.
- Hover over a theme in Appearance or Workspace settings to preview the window colors. Click to apply it.
- Find hosts by environment, select with the arrow keys and press Enter to connect. Import OpenSSH hosts directly from an empty workspace.
- Use **All tabs** when the tab strip fills up. **Tools** groups file transfers, tunnels and snippets, plus split and broadcast controls in narrow windows.
- Terminal copy and paste shortcuts now follow keyboard focus. Host save and delete failures keep the form open.
- File transfer asks before replacing an existing destination. Keep both files, replace the destination or cancel.
- Tab icons distinguish prompts from command errors. Select **Still** under **Alert motion** to disable pulsing.

# TermLedge 0.1.1

## Upgrading from 0.1.0

Update all devices before syncing. TermLedge migrates existing local databases on startup and reads 0.1.0 sync bundles. If two older copies of a snippet or tunnel differ and neither has an edit timestamp, sync pauses. Save the preferred copy on that device and sync again.

## Fixes

- SFTP uploads, downloads, and remote edits write to a temporary file before replacing the destination. If the server refuses to rename over an existing file, the transfer reports an error and leaves the original in place.
- File actions preserve spaces in filenames. Switching SFTP sessions clears the remote selection and dismisses pending remote file actions.
- Sync compares individual snippet and tunnel edits and remembers deletions across restarts. Local sync changes are applied in one database transaction.
- Closing a background terminal or split keeps the current pane focused.
- SSH honors the automatic reconnect setting and sends the current terminal dimensions after connecting or reconnecting.
- Closing a serial session stops its reader.
- Copying text preserves hard line breaks and joins soft wraps. Find matches adjacent wide characters and highlights their full width.
