//! Phase 2: Dual-panel File Transfer client, background transfer queue,
//! auto-reconnect with last-directory restore, and remote file editing.

pub mod client;
mod clipboard;
pub use clipboard::{ImageSession, RemoteImage};
pub mod entries;
pub mod error;
pub mod queue;
pub mod remote_edit;

pub use client::{Destination, SftpClient, TRANSFER_CHUNK_SIZE};
pub use entries::{
    FileEntryInfo, clean_local_path, duplicate_name, format_permissions, format_size, format_speed,
    format_timestamp, join_remote_path, list_local_dir, local_delete, local_duplicate, local_mkdir,
    local_rename, normalize_local_path, normalize_remote_path, parent_entry_local,
    parent_entry_remote, parent_remote_path, shell_quote_single, sort_entries,
};
pub use error::SftpError;
pub use queue::{TransferDirection, TransferQueue, TransferRequest, TransferStatus, TransferTaskSnapshot};
pub use remote_edit::{RemoteEditEvent, RemoteEditManager};
