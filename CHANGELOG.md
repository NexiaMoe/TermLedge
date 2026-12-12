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
