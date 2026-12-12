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
