use std::cmp::Ordering;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

use crate::error::SftpError;

/// Metadata for a single file or directory entry in either the local or remote panel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntryInfo {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified_ts: i64,
    pub permissions: String,
}

/// Formats UNIX permission bits (lowest 9 bits) into an `rwxr-xr-x` string.
pub fn format_permissions(mode: u32) -> String {
    let bits = [
        (0o400, 'r'),
        (0o200, 'w'),
        (0o100, 'x'),
        (0o040, 'r'),
        (0o020, 'w'),
        (0o010, 'x'),
        (0o004, 'r'),
        (0o002, 'w'),
        (0o001, 'x'),
    ];
    let mut out = String::with_capacity(9);
    for (mask, ch) in bits {
        if mode & mask != 0 {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    out
}

/// Sorts entries directories-first, then alphabetically (case-insensitive with exact tiebreak).
pub fn sort_entries(entries: &mut [FileEntryInfo]) {
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| Ordering::Equal)
    });
}

/// Normalizes a POSIX remote path (collapses redundant slashes, `.` and `..`).
pub fn normalize_remote_path(path: &str) -> String {
    if path.is_empty() || path == "/" {
        return "/".to_string();
    }

    let is_abs = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if !parts.is_empty() && parts.last() != Some(&"..") {
                    parts.pop();
                } else if !is_abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }

    if is_abs {
        if parts.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", parts.join("/"))
        }
    } else if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

/// Joins a POSIX remote directory path with a child name.
pub fn join_remote_path(dir: &str, name: &str) -> String {
    let clean_name = name.trim_matches('/');
    if clean_name.is_empty() {
        return normalize_remote_path(dir);
    }
    let norm_dir = normalize_remote_path(dir);
    if norm_dir == "/" {
        format!("/{clean_name}")
    } else if norm_dir == "." {
        clean_name.to_string()
    } else {
        format!("{norm_dir}/{clean_name}")
    }
}

/// Returns the parent directory of a POSIX remote path, or `None` if already at `/`.
pub fn parent_remote_path(path: &str) -> Option<String> {
    let norm = normalize_remote_path(path);
    if norm == "/" || norm == "." {
        return None;
    }
    match norm.rfind('/') {
        Some(0) => Some("/".to_string()),
        Some(idx) => Some(norm[..idx].to_string()),
        None => Some(".".to_string()),
    }
}

/// Returns a synthetic `..` entry for navigating up from a remote directory, if not at root.
pub fn parent_entry_remote(path: &str) -> Option<FileEntryInfo> {
    parent_remote_path(path).map(|parent| FileEntryInfo {
        name: "..".to_string(),
        path: parent,
        is_dir: true,
        size: 0,
        modified_ts: 0,
        permissions: "-".to_string(),
    })
}

/// Normalizes a local filesystem path lexically (resolving `.` and `..` without requiring existence).
pub fn normalize_local_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Returns a synthetic `..` entry for navigating up from a local directory, if a parent exists.
pub fn parent_entry_local(path: &Path) -> Option<FileEntryInfo> {
    let clean = normalize_local_path(path);
    clean.parent().map(|parent| FileEntryInfo {
        name: "..".to_string(),
        path: parent.to_string_lossy().into_owned(),
        is_dir: true,
        size: 0,
        modified_ts: 0,
        permissions: "-".to_string(),
    })
}

/// Strips the Windows extended-length verbatim path prefix (`\\?\` or `\\?\UNC\`)
/// returned by `std::fs::canonicalize` on Windows so paths display cleanly (`C:\Users\...`)
/// and work with shells like `cmd.exe` and PowerShell.
pub fn clean_local_path(path: PathBuf) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(stripped);
    }
    path
}

/// Lists entries in a local directory, sorted directories-first then alphabetically.
pub fn list_local_dir(path: &Path) -> Result<Vec<FileEntryInfo>, SftpError> {
    let base = clean_local_path(
        std::fs::canonicalize(path).unwrap_or_else(|_| normalize_local_path(path)),
    );
    let read_dir = std::fs::read_dir(&base)?;
    let mut entries = Vec::new();

    for entry_res in read_dir {
        let entry = match entry_res {
            Ok(e) => e,
            Err(_) => continue,
        };
        let entry_path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();

        // Follow symlinks when possible so symlinked directories can be navigated; fall back to symlink metadata.
        let metadata = match std::fs::metadata(&entry_path).or_else(|_| entry.metadata()) {
            Ok(m) => m,
            Err(_) => continue,
        };

        let is_dir = metadata.is_dir();
        let size = if is_dir { 0 } else { metadata.len() };
        let modified_ts = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        let permissions = local_permissions_string(&metadata);

        entries.push(FileEntryInfo {
            name,
            path: entry_path.to_string_lossy().into_owned(),
            is_dir,
            size,
            modified_ts,
            permissions,
        });
    }

    sort_entries(&mut entries);
    Ok(entries)
}

#[cfg(unix)]
fn local_permissions_string(metadata: &std::fs::Metadata) -> String {
    use std::os::unix::fs::PermissionsExt;
    format_permissions(metadata.permissions().mode())
}

#[cfg(not(unix))]
fn local_permissions_string(_metadata: &std::fs::Metadata) -> String {
    "-".to_string()
}

/// Creates a new local directory.
pub fn local_mkdir(path: &Path) -> Result<(), SftpError> {
    std::fs::create_dir(path)?;
    Ok(())
}

/// Renames or moves a local file or directory.
pub fn local_rename(from: &Path, to: &Path) -> Result<(), SftpError> {
    std::fs::rename(from, to)?;
    Ok(())
}

/// Deletes a local file or directory (recursively if it is a directory).
pub fn local_delete(path: &Path) -> Result<(), SftpError> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.is_dir() {
        std::fs::remove_dir_all(path)?;
    } else {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

/// Safely POSIX-quotes `path` using single quotes (escaping embedded `'` as `'\''`).
pub fn shell_quote_single(path: &str) -> String {
    format!("'{}'", path.replace('\'', "'\\''"))
}

fn split_name_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(idx) if idx > 0 && idx < name.len() - 1 => (&name[..idx], &name[idx..]),
        _ => (name, ""),
    }
}

pub(crate) fn duplicate_name_indexed(name: &str, index: usize) -> String {
    let (stem, ext) = split_name_ext(name);
    if index <= 1 {
        format!("{stem} copy{ext}")
    } else {
        format!("{stem} copy {index}{ext}")
    }
}

/// Computes a clean copy filename (e.g. `"nginx.conf"` -> `"nginx copy.conf"`,
/// `"Makefile"` -> `"Makefile copy"`, `"archive.tar.gz"` -> `"archive.tar copy.gz"`).
pub fn duplicate_name(name: &str) -> String {
    duplicate_name_indexed(name, 1)
}

/// Copies a local file (or recursively copies a directory) to a unique non-colliding sibling
/// (`foo copy.ext`, `foo copy 2.ext`, ...).
pub fn local_duplicate(path: &Path) -> Result<PathBuf, SftpError> {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| SftpError::InvalidPath(path.display().to_string()))?;
    let parent = path
        .parent()
        .ok_or_else(|| SftpError::InvalidPath(path.display().to_string()))?;

    let meta = std::fs::metadata(path)?;

    let mut index = 1usize;
    let dest = loop {
        let candidate_name = duplicate_name_indexed(file_name, index);
        let candidate = parent.join(&candidate_name);
        if std::fs::symlink_metadata(&candidate).is_err() {
            break candidate;
        }
        index += 1;
    };

    if meta.is_dir() {
        copy_dir_recursive(path, &dest)?;
    } else {
        std::fs::copy(path, &dest)?;
    }

    Ok(dest)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), SftpError> {
    std::fs::create_dir(dst)?;
    for entry_res in std::fs::read_dir(src)? {
        let entry = entry_res?;
        let file_type = entry.file_type()?;
        let src_child = entry.path();
        let dst_child = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&src_child, &dst_child)?;
        } else if file_type.is_file() {
            std::fs::copy(&src_child, &dst_child)?;
        } else if file_type.is_symlink()
            && let Ok(meta) = std::fs::metadata(&src_child)
            && meta.is_file()
        {
            std::fs::copy(&src_child, &dst_child)?;
        }
    }
    if let Ok(meta) = std::fs::metadata(src) {
        let _ = std::fs::set_permissions(dst, meta.permissions());
    }
    Ok(())
}

/// Formats a byte count into a human-readable string (e.g., `512 B`, `1.5 KB`, `2.3 MB`).
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit_idx = 0usize;
    while value >= 1024.0 && unit_idx + 1 < UNITS.len() {
        value /= 1024.0;
        unit_idx += 1;
    }
    format!("{value:.1} {}", UNITS[unit_idx])
}

/// Formats a UNIX timestamp (seconds since epoch) into `YYYY-MM-DD HH:MM` in local time.
/// Returns `"-"` if the timestamp is `<= 0` or invalid.
pub fn format_timestamp(ts: i64) -> String {
    if ts <= 0 {
        return "-".to_string();
    }
    match DateTime::from_timestamp(ts, 0) {
        Some(utc) => utc.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string(),
        None => "-".to_string(),
    }
}

/// Formats a transfer speed in bytes per second into a human-readable string (e.g., `1.2 MB/s`).
pub fn format_speed(bytes_per_sec: f64) -> String {
    if !bytes_per_sec.is_finite() || bytes_per_sec <= 0.0 {
        return "0 B/s".to_string();
    }
    const UNITS: [&str; 5] = ["B/s", "KB/s", "MB/s", "GB/s", "TB/s"];
    if bytes_per_sec < 1024.0 {
        return format!("{} B/s", bytes_per_sec.round() as u64);
    }
    let mut value = bytes_per_sec;
    let mut unit_idx = 0usize;
    while value >= 1024.0 && unit_idx + 1 < UNITS.len() {
        value /= 1024.0;
        unit_idx += 1;
    }
    format!("{value:.1} {}", UNITS[unit_idx])
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_format_permissions() {
        assert_eq!(format_permissions(0o755), "rwxr-xr-x");
        assert_eq!(format_permissions(0o644), "rw-r--r--");
        assert_eq!(format_permissions(0o100600), "rw-------");
        assert_eq!(format_permissions(0o000), "---------");
        assert_eq!(format_permissions(0o777), "rwxrwxrwx");
    }

    #[test]
    fn test_format_size() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1024), "1.0 KB");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(1024 * 1024), "1.0 MB");
        assert_eq!(format_size(5 * 1024 * 1024 / 2), "2.5 MB");
        assert_eq!(format_size(1024 * 1024 * 1024), "1.0 GB");
    }

    #[test]
    fn test_format_speed() {
        assert_eq!(format_speed(0.0), "0 B/s");
        assert_eq!(format_speed(-10.0), "0 B/s");
        assert_eq!(format_speed(f64::NAN), "0 B/s");
        assert_eq!(format_speed(500.0), "500 B/s");
        assert_eq!(format_speed(1536.0), "1.5 KB/s");
        assert_eq!(format_speed(2.5 * 1024.0 * 1024.0), "2.5 MB/s");
    }

    #[test]
    fn test_format_timestamp() {
        assert_eq!(format_timestamp(0), "-");
        assert_eq!(format_timestamp(-5), "-");
        let formatted = format_timestamp(1_700_000_000);
        assert_eq!(formatted.len(), 16); // YYYY-MM-DD HH:MM
        assert!(formatted.contains('-'));
        assert!(formatted.contains(':'));
    }

    #[test]
    fn test_remote_path_helpers() {
        assert_eq!(normalize_remote_path("/"), "/");
        assert_eq!(normalize_remote_path("/report "), "/report ");
        assert_eq!(join_remote_path("/folder ", " file "), "/folder / file ");
        assert_eq!(normalize_remote_path("/var/log//nginx/../"), "/var/log");
        assert_eq!(join_remote_path("/", "etc"), "/etc");
        assert_eq!(join_remote_path("/var/log", "syslog"), "/var/log/syslog");
        assert_eq!(parent_remote_path("/var/log"), Some("/var".to_string()));
        assert_eq!(parent_remote_path("/var"), Some("/".to_string()));
        assert_eq!(parent_remote_path("/"), None);
        assert_eq!(parent_entry_remote("/var/log").unwrap().name, "..");
        assert_eq!(parent_entry_remote("/var/log").unwrap().path, "/var");
    }

    #[test]
    fn test_local_fs_operations_and_sorting() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        local_mkdir(&root.join("zeta_dir")).unwrap();
        local_mkdir(&root.join("Alpha_dir")).unwrap();
        std::fs::write(root.join("zebra.txt"), b"hello").unwrap();
        std::fs::write(root.join("apple.txt"), b"world!").unwrap();

        let entries = list_local_dir(root).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["Alpha_dir", "zeta_dir", "apple.txt", "zebra.txt"]);
        assert!(entries[0].is_dir);
        assert!(entries[1].is_dir);
        assert!(!entries[2].is_dir);
        assert_eq!(entries[2].size, 6);
        assert_eq!(entries[3].size, 5);

        #[cfg(unix)]
        assert_eq!(entries[2].permissions.len(), 9);

        // Rename file and directory
        local_rename(&root.join("zebra.txt"), &root.join("beta.txt")).unwrap();
        assert!(!root.join("zebra.txt").exists());
        assert!(root.join("beta.txt").exists());

        // Delete file and non-empty directory
        std::fs::write(root.join("zeta_dir").join("nested.txt"), b"x").unwrap();
        local_delete(&root.join("beta.txt")).unwrap();
        local_delete(&root.join("zeta_dir")).unwrap();

        let after = list_local_dir(root).unwrap();
        let after_names: Vec<&str> = after.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(after_names, vec!["Alpha_dir", "apple.txt"]);
    }

    #[test]
    fn test_shell_quote_single() {
        assert_eq!(shell_quote_single(""), "''");
        assert_eq!(shell_quote_single("/var/log/nginx"), "'/var/log/nginx'");
        assert_eq!(
            shell_quote_single("/home/user/my docs/app"),
            "'/home/user/my docs/app'"
        );
        assert_eq!(
            shell_quote_single("/tmp/it's a 'test'"),
            "'/tmp/it'\\''s a '\\''test'\\'''"
        );
        assert_eq!(
            shell_quote_single("/data/日本語/café résumé"),
            "'/data/日本語/café résumé'"
        );
    }

    #[test]
    fn test_duplicate_name() {
        assert_eq!(duplicate_name("nginx.conf"), "nginx copy.conf");
        assert_eq!(duplicate_name("Makefile"), "Makefile copy");
        assert_eq!(duplicate_name("archive.tar.gz"), "archive.tar copy.gz");
        assert_eq!(duplicate_name(".bashrc"), ".bashrc copy");
        assert_eq!(duplicate_name(".env.local"), ".env copy.local");
        assert_eq!(duplicate_name_indexed("nginx.conf", 2), "nginx copy 2.conf");
        assert_eq!(duplicate_name_indexed("Makefile", 3), "Makefile copy 3");
    }

    #[test]
    fn test_local_duplicate_file_dir_and_collisions() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        // File duplication + collision increment
        let orig_file = root.join("nginx.conf");
        std::fs::write(&orig_file, b"server { listen 80; }").unwrap();

        let dup1 = local_duplicate(&orig_file).unwrap();
        assert_eq!(dup1, root.join("nginx copy.conf"));
        assert_eq!(std::fs::read(&dup1).unwrap(), b"server { listen 80; }");

        let dup2 = local_duplicate(&orig_file).unwrap();
        assert_eq!(dup2, root.join("nginx copy 2.conf"));
        assert_eq!(std::fs::read(&dup2).unwrap(), b"server { listen 80; }");

        let dup3 = local_duplicate(&orig_file).unwrap();
        assert_eq!(dup3, root.join("nginx copy 3.conf"));

        // Recursive directory duplication + collision increment
        let orig_dir = root.join("configs");
        let nested_dir = orig_dir.join("sub");
        std::fs::create_dir_all(&nested_dir).unwrap();
        std::fs::write(orig_dir.join("root.txt"), b"root").unwrap();
        std::fs::write(nested_dir.join("deep.txt"), b"deep").unwrap();

        let dir_dup1 = local_duplicate(&orig_dir).unwrap();
        assert_eq!(dir_dup1, root.join("configs copy"));
        assert_eq!(std::fs::read(dir_dup1.join("root.txt")).unwrap(), b"root");
        assert_eq!(
            std::fs::read(dir_dup1.join("sub").join("deep.txt")).unwrap(),
            b"deep"
        );

        let dir_dup2 = local_duplicate(&orig_dir).unwrap();
        assert_eq!(dir_dup2, root.join("configs copy 2"));
        assert_eq!(
            std::fs::read(dir_dup2.join("sub").join("deep.txt")).unwrap(),
            b"deep"
        );
    }

    #[test]
    fn test_clean_local_path_strips_windows_verbatim_prefixes() {
        assert_eq!(
            clean_local_path(PathBuf::from(r"\\?\C:\Users\nexia")),
            PathBuf::from(r"C:\Users\nexia")
        );
        assert_eq!(
            clean_local_path(PathBuf::from(r"\\?\UNC\server\share\docs")),
            PathBuf::from(r"\\server\share\docs")
        );
        assert_eq!(
            clean_local_path(PathBuf::from("/Users/nexia/code")),
            PathBuf::from("/Users/nexia/code")
        );
    }
}
