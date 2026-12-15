mod vnc;
pub use vnc::{VncDestination, VncScope};
use crate::model::{
    AppSettings, EnvTag, Host, KnownHostEntry, Protocol, ProxyConfig, SerialConfig, Snippet,
    TunnelConfig, TunnelKind, WindowTint, WorkspaceProfile,
};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("Use a shortcut name of 1 to 64 characters.")]
    InvalidShortcutName,
    #[error("This host has 100 VNC shortcuts. Remove one to save another.")]
    ShortcutLimit,
    #[error("This SSH host was deleted. Connect to a saved host or use Quick Connect to save shortcuts.")]
    MissingVncHost,
    #[error("sqlite error: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, StoreError>;

#[derive(Default)]
pub struct SyncDeletions {
    pub hosts: HashMap<String, i64>,
    pub tunnels: HashMap<String, i64>,
    pub snippets: HashMap<String, i64>,
}

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        let store = Self { conn };
        store.init()?;
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Self { conn };
        store.init()?;
        Ok(store)
    }

    fn init(&self) -> Result<()> {
        self.conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA synchronous = NORMAL;

             CREATE TABLE IF NOT EXISTS workspaces (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 badge_color TEXT NOT NULL,
                 window_tint TEXT NOT NULL,
                 theme_override TEXT,
                 bg_image_override TEXT,
                 sync_target TEXT,
                 sort_order INTEGER NOT NULL DEFAULT 0
             );

             CREATE TABLE IF NOT EXISTS hosts (
                 id TEXT PRIMARY KEY,
                 workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
                 folder TEXT,
                 name TEXT NOT NULL,
                 protocol TEXT NOT NULL,
                 hostname TEXT NOT NULL,
                 port INTEGER NOT NULL DEFAULT 22,
                 username TEXT NOT NULL DEFAULT '',
                 identity_file TEXT,
                 password TEXT,
                 proxy_json TEXT NOT NULL,
                 keepalive_secs INTEGER NOT NULL DEFAULT 30,
                 serial_json TEXT,
                 env_tag_json TEXT NOT NULL,
                 os_id TEXT,
                 os_pretty_name TEXT,
                 icon_override TEXT,
                 last_remote_dir TEXT,
                 last_local_dir TEXT,
                 created_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_hosts_workspace ON hosts(workspace_id);

             CREATE TABLE IF NOT EXISTS vnc_destinations (
                 workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
                 ssh_key TEXT NOT NULL,
                 host_id TEXT REFERENCES hosts(id) ON DELETE CASCADE,
                 address TEXT NOT NULL,
                 port INTEGER NOT NULL CHECK(port BETWEEN 1 AND 65535),
                 name TEXT NOT NULL DEFAULT '',
                 last_used INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY(workspace_id, ssh_key, address, port)
             );

             CREATE TABLE IF NOT EXISTS tunnels (
                 id TEXT PRIMARY KEY,
                 host_id TEXT NOT NULL REFERENCES hosts(id) ON DELETE CASCADE,
                 kind TEXT NOT NULL,
                 bind_addr TEXT NOT NULL,
                 bind_port INTEGER NOT NULL,
                 target_host TEXT NOT NULL,
                 target_port INTEGER NOT NULL,
                 enabled INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS idx_tunnels_host ON tunnels(host_id);

             CREATE TABLE IF NOT EXISTS snippets (
                 id TEXT PRIMARY KEY,
                 workspace_id TEXT REFERENCES workspaces(id) ON DELETE CASCADE,
                 name TEXT NOT NULL,
                 body TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS sync_deletions (
                 workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
                 kind TEXT NOT NULL,
                 item_id TEXT NOT NULL,
                 deleted_at INTEGER NOT NULL,
                 PRIMARY KEY (workspace_id, kind, item_id)
             );

             CREATE TABLE IF NOT EXISTS known_hosts (
                 host_port TEXT PRIMARY KEY,
                 key_type TEXT NOT NULL,
                 fingerprint TEXT NOT NULL,
                 first_seen_at INTEGER NOT NULL
             );

             CREATE TABLE IF NOT EXISTS kv_settings (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );",
        )?;

        self.ensure_hosts_password_column()?;
        for table in ["tunnels", "snippets"] {
            let migrated: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = 'updated_at_us')",
                [table],
                |row| row.get(0),
            )?;
            if !migrated {
                self.conn.execute(
                    &format!(
                        "ALTER TABLE {table} ADD COLUMN updated_at_us INTEGER NOT NULL DEFAULT 0"
                    ),
                    [],
                )?;
            }
        }
        self.seed_defaults_if_empty()?;
        Ok(())
    }

    fn ensure_hosts_password_column(&self) -> Result<()> {
        let mut stmt = self.conn.prepare("PRAGMA table_info(hosts)")?;
        let mut has_password = false;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let col_name: String = row.get(1)?;
            if col_name == "password" {
                has_password = true;
                break;
            }
        }
        drop(rows);
        drop(stmt);
        if !has_password {
            self.conn
                .execute("ALTER TABLE hosts ADD COLUMN password TEXT", [])?;
        }
        Ok(())
    }

    fn seed_defaults_if_empty(&self) -> Result<()> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM workspaces", [], |r| r.get(0))?;
        if count > 0 {
            return Ok(());
        }

        self.upsert_workspace(&WorkspaceProfile {
            id: "ws-personal".to_string(),
            name: "Personal".to_string(),
            badge_color: "#5B9BF8".to_string(),
            window_tint: WindowTint::Slate,
            theme_override: None,
            bg_image_override: None,
            sync_target: None,
            sort_order: 0,
        })?;

        Ok(())
    }

    pub fn list_workspaces(&self) -> Result<Vec<WorkspaceProfile>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, badge_color, window_tint, theme_override, bg_image_override, sync_target, sort_order
             FROM workspaces ORDER BY sort_order ASC, name ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let tint_str: String = r.get(3)?;
            let tint = serde_json::from_str(&format!("\"{}\"", tint_str)).unwrap_or_default();
            Ok(WorkspaceProfile {
                id: r.get(0)?,
                name: r.get(1)?,
                badge_color: r.get(2)?,
                window_tint: tint,
                theme_override: r.get(4)?,
                bg_image_override: r.get(5)?,
                sync_target: r.get(6)?,
                sort_order: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn upsert_workspace(&self, ws: &WorkspaceProfile) -> Result<()> {
        let tint_str = serde_json::to_string(&ws.window_tint)?;
        let tint_clean = tint_str.trim_matches('"');
        self.conn.execute(
            "INSERT INTO workspaces (id, name, badge_color, window_tint, theme_override, bg_image_override, sync_target, sort_order)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
                 name = excluded.name,
                 badge_color = excluded.badge_color,
                 window_tint = excluded.window_tint,
                 theme_override = excluded.theme_override,
                 bg_image_override = excluded.bg_image_override,
                 sync_target = excluded.sync_target,
                 sort_order = excluded.sort_order",
            params![
                ws.id,
                ws.name,
                ws.badge_color,
                tint_clean,
                ws.theme_override,
                ws.bg_image_override,
                ws.sync_target,
                ws.sort_order,
            ],
        )?;
        Ok(())
    }

    pub fn delete_workspace(&self, workspace_id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM workspaces WHERE id = ?1", params![workspace_id])?;
        Ok(())
    }

    pub fn list_hosts(&self, workspace_id: &str) -> Result<Vec<Host>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, workspace_id, folder, name, protocol, hostname, port, username,
                    identity_file, password, proxy_json, keepalive_secs, serial_json, env_tag_json,
                    os_id, os_pretty_name, icon_override, last_remote_dir, last_local_dir,
                    created_at, updated_at
             FROM hosts
             WHERE workspace_id = ?1
             ORDER BY COALESCE(folder, ''), name ASC",
        )?;
        let rows = stmt.query_map(params![workspace_id], |r| {
            let proto_s: String = r.get(4)?;
            let proxy_s: String = r.get(10)?;
            let serial_s: Option<String> = r.get(12)?;
            let env_s: String = r.get(13)?;
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                proto_s,
                r.get::<_, String>(5)?,
                r.get::<_, u16>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, Option<String>>(9)?,
                proxy_s,
                r.get::<_, u16>(11)?,
                serial_s,
                env_s,
                r.get::<_, Option<String>>(14)?,
                r.get::<_, Option<String>>(15)?,
                r.get::<_, Option<String>>(16)?,
                r.get::<_, Option<String>>(17)?,
                r.get::<_, Option<String>>(18)?,
                r.get::<_, i64>(19)?,
                r.get::<_, i64>(20)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let t = row?;
            let protocol: Protocol = serde_json::from_str(&format!("\"{}\"", t.4))?;
            let proxy: ProxyConfig = serde_json::from_str(&t.10)?;
            let serial: Option<SerialConfig> = match t.12 {
                Some(s) => Some(serde_json::from_str(&s)?),
                None => None,
            };
            let env_tag: EnvTag = serde_json::from_str(&t.13)?;
            out.push(Host {
                id: t.0,
                workspace_id: t.1,
                folder: t.2,
                name: t.3,
                protocol,
                hostname: t.5,
                port: t.6,
                username: t.7,
                identity_file: t.8,
                password: t.9,
                proxy,
                keepalive_secs: t.11,
                serial,
                env_tag,
                os_id: t.14,
                os_pretty_name: t.15,
                icon_override: t.16,
                last_remote_dir: t.17,
                last_local_dir: t.18,
                created_at: t.19,
                updated_at: t.20,
            });
        }
        Ok(out)
    }

    pub fn upsert_host(&self, host: &Host) -> Result<()> {
        let proto = serde_json::to_string(&host.protocol)?;
        let proto = proto.trim_matches('"');
        let proxy_json = serde_json::to_string(&host.proxy)?;
        let serial_json = host
            .serial
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let env_tag_json = serde_json::to_string(&host.env_tag)?;
        self.conn.execute(
            "INSERT INTO hosts (
                 id, workspace_id, folder, name, protocol, hostname, port, username,
                 identity_file, password, proxy_json, keepalive_secs, serial_json, env_tag_json,
                 os_id, os_pretty_name, icon_override, last_remote_dir, last_local_dir,
                 created_at, updated_at
             ) VALUES (
                 ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                 ?9, ?10, ?11, ?12, ?13, ?14,
                 ?15, ?16, ?17, ?18, ?19,
                 ?20, ?21
             )
             ON CONFLICT(id) DO UPDATE SET
                 workspace_id = excluded.workspace_id,
                 folder = excluded.folder,
                 name = excluded.name,
                 protocol = excluded.protocol,
                 hostname = excluded.hostname,
                 port = excluded.port,
                 username = excluded.username,
                 identity_file = excluded.identity_file,
                 password = excluded.password,
                 proxy_json = excluded.proxy_json,
                 keepalive_secs = excluded.keepalive_secs,
                 serial_json = excluded.serial_json,
                 env_tag_json = excluded.env_tag_json,
                 os_id = excluded.os_id,
                 os_pretty_name = excluded.os_pretty_name,
                 icon_override = excluded.icon_override,
                 last_remote_dir = excluded.last_remote_dir,
                 last_local_dir = excluded.last_local_dir,
                 updated_at = excluded.updated_at",
            params![
                host.id,
                host.workspace_id,
                host.folder,
                host.name,
                proto,
                host.hostname,
                host.port,
                host.username,
                host.identity_file,
                host.password,
                proxy_json,
                host.keepalive_secs,
                serial_json,
                env_tag_json,
                host.os_id,
                host.os_pretty_name,
                host.icon_override,
                host.last_remote_dir,
                host.last_local_dir,
                host.created_at,
                host.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn update_host_os(
        &self,
        host_id: &str,
        os_id: &str,
        os_pretty_name: Option<&str>,
    ) -> Result<()> {
        let now = Utc::now().timestamp();
        self.conn.execute(
            "UPDATE hosts SET os_id = ?1, os_pretty_name = ?2, updated_at = ?3 WHERE id = ?4",
            params![os_id, os_pretty_name, now, host_id],
        )?;
        Ok(())
    }

    pub fn update_host_last_dirs(
        &self,
        host_id: &str,
        remote_dir: Option<&str>,
        local_dir: Option<&str>,
    ) -> Result<()> {
        let now = Utc::now().timestamp();
        self.conn.execute(
            "UPDATE hosts SET
                 last_remote_dir = COALESCE(?1, last_remote_dir),
                 last_local_dir = COALESCE(?2, last_local_dir),
                 updated_at = ?3
             WHERE id = ?4",
            params![remote_dir, local_dir, now, host_id],
        )?;
        Ok(())
    }

    pub fn delete_host(&self, host_id: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO sync_deletions
             SELECT workspace_id, 'host', id, MAX(updated_at, ?2) FROM hosts WHERE id = ?1",
            params![host_id, Utc::now().timestamp()],
        )?;
        // Capture tunnels before SQLite cascades the host deletion.
        tx.execute(
            "INSERT OR REPLACE INTO sync_deletions
             SELECT h.workspace_id, 'tunnel', t.id, MAX(t.updated_at_us, ?2)
             FROM tunnels t JOIN hosts h ON h.id = t.host_id WHERE h.id = ?1",
            params![host_id, Utc::now().timestamp_micros()],
        )?;
        tx.execute("DELETE FROM hosts WHERE id = ?1", [host_id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_tunnels_for_workspace(&self, workspace_id: &str) -> Result<Vec<TunnelConfig>> {
        let mut stmt = self.conn.prepare(
            "SELECT t.id, t.host_id, t.kind, t.bind_addr, t.bind_port, t.target_host, t.target_port, t.enabled, t.updated_at_us
             FROM tunnels t
             JOIN hosts h ON h.id = t.host_id
             WHERE h.workspace_id = ?1
             ORDER BY h.name ASC, t.bind_port ASC",
        )?;
        let rows = stmt.query_map(params![workspace_id], |r| {
            let kind_s: String = r.get(2)?;
            let enabled: i64 = r.get(7)?;
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                kind_s,
                r.get::<_, String>(3)?,
                r.get::<_, u16>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, u16>(6)?,
                enabled != 0,
                r.get::<_, i64>(8)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let t = row?;
            let kind: TunnelKind = serde_json::from_str(&format!("\"{}\"", t.2))?;
            out.push(TunnelConfig {
                id: t.0,
                host_id: t.1,
                kind,
                bind_addr: t.3,
                bind_port: t.4,
                target_host: t.5,
                target_port: t.6,
                enabled: t.7,
                updated_at_us: t.8,
            });
        }
        Ok(out)
    }

    pub fn upsert_tunnel(&self, tunnel: &TunnelConfig) -> Result<()> {
        self.put_tunnel(tunnel, Utc::now().timestamp_micros())
    }

    fn put_tunnel(&self, tunnel: &TunnelConfig, updated_at_us: i64) -> Result<()> {
        let kind = serde_json::to_string(&tunnel.kind)?;
        let kind = kind.trim_matches('"');
        self.conn.execute(
            "INSERT INTO tunnels (id, host_id, kind, bind_addr, bind_port, target_host, target_port, enabled, updated_at_us)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET
                 host_id = excluded.host_id,
                 kind = excluded.kind,
                 bind_addr = excluded.bind_addr,
                 bind_port = excluded.bind_port,
                 target_host = excluded.target_host,
                 target_port = excluded.target_port,
                 enabled = excluded.enabled,
                 updated_at_us = excluded.updated_at_us",
            params![
                tunnel.id,
                tunnel.host_id,
                kind,
                tunnel.bind_addr,
                tunnel.bind_port,
                tunnel.target_host,
                tunnel.target_port,
                i64::from(tunnel.enabled),
                updated_at_us,
            ],
        )?;
        Ok(())
    }

    pub fn delete_tunnel(&self, tunnel_id: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO sync_deletions
             SELECT h.workspace_id, 'tunnel', t.id, MAX(t.updated_at_us, ?2)
             FROM tunnels t JOIN hosts h ON h.id = t.host_id WHERE t.id = ?1",
            params![tunnel_id, Utc::now().timestamp_micros()],
        )?;
        tx.execute("DELETE FROM tunnels WHERE id = ?1", [tunnel_id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn update_host_dirs(
        &self,
        host_id: &str,
        last_local_dir: Option<&str>,
        last_remote_dir: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE hosts SET last_local_dir = COALESCE(?2, last_local_dir),
                              last_remote_dir = COALESCE(?3, last_remote_dir),
                              updated_at = ?4
             WHERE id = ?1",
            params![host_id, last_local_dir, last_remote_dir, Utc::now().timestamp()],
        )?;
        Ok(())
    }

    pub fn list_snippets(&self, workspace_id: &str) -> Result<Vec<Snippet>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, workspace_id, name, body, updated_at_us
             FROM snippets
             WHERE workspace_id IS NULL OR workspace_id = ?1
             ORDER BY name ASC",
        )?;
        let rows = stmt.query_map(params![workspace_id], |r| {
            Ok(Snippet {
                id: r.get(0)?,
                workspace_id: r.get(1)?,
                name: r.get(2)?,
                body: r.get(3)?,
                updated_at_us: r.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn upsert_snippet(&self, snippet: &Snippet) -> Result<()> {
        self.put_snippet(snippet, Utc::now().timestamp_micros())
    }

    fn put_snippet(&self, snippet: &Snippet, updated_at_us: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO snippets (id, workspace_id, name, body, updated_at_us)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
                 workspace_id = excluded.workspace_id,
                 name = excluded.name,
                 body = excluded.body,
                 updated_at_us = excluded.updated_at_us",
            params![
                snippet.id,
                snippet.workspace_id,
                snippet.name,
                snippet.body,
                updated_at_us
            ],
        )?;
        Ok(())
    }

    pub fn delete_snippet(&self, snippet_id: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO sync_deletions
             SELECT w.id, 'snippet', s.id, MAX(s.updated_at_us, ?2)
             FROM snippets s JOIN workspaces w ON s.workspace_id IS NULL OR s.workspace_id = w.id
             WHERE s.id = ?1",
            params![snippet_id, Utc::now().timestamp_micros()],
        )?;
        tx.execute("DELETE FROM snippets WHERE id = ?1", [snippet_id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn sync_deletions(&self, workspace_id: &str) -> Result<SyncDeletions> {
        let mut deleted = SyncDeletions::default();
        let mut query = self.conn.prepare(
            "SELECT kind, item_id, deleted_at FROM sync_deletions WHERE workspace_id = ?1",
        )?;
        let mut rows = query.query([workspace_id])?;
        while let Some(row) = rows.next()? {
            let map = match row.get::<_, String>(0)?.as_str() {
                "host" => &mut deleted.hosts,
                "tunnel" => &mut deleted.tunnels,
                "snippet" => &mut deleted.snippets,
                _ => continue,
            };
            map.insert(row.get(1)?, row.get(2)?);
        }
        Ok(deleted)
    }

    /// Import the merged snapshot without assigning new edit times to unchanged records.
    pub fn apply_sync(
        &self,
        workspace: &WorkspaceProfile,
        hosts: &[Host],
        tunnels: &[TunnelConfig],
        snippets: &[Snippet],
        deleted: &SyncDeletions,
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        self.upsert_workspace(workspace)?;
        for (kind, records) in [
            ("host", &deleted.hosts),
            ("tunnel", &deleted.tunnels),
            ("snippet", &deleted.snippets),
        ] {
            for (id, ts) in records {
                tx.execute(
                    "INSERT OR REPLACE INTO sync_deletions VALUES (?1, ?2, ?3, ?4)",
                    params![workspace.id, kind, id, ts],
                )?;
            }
        }
        // Delete only rows covered by the tombstone. Recreated records may share the old ID.
        tx.execute(
            "DELETE FROM tunnels WHERE host_id IN (SELECT id FROM hosts WHERE workspace_id = ?1)
             AND EXISTS (SELECT 1 FROM sync_deletions WHERE workspace_id = ?1 AND kind = 'tunnel'
                         AND item_id = tunnels.id AND deleted_at >= tunnels.updated_at_us)",
            [&workspace.id],
        )?;
        tx.execute(
            "DELETE FROM hosts WHERE workspace_id = ?1 AND EXISTS (
                SELECT 1 FROM sync_deletions WHERE workspace_id = ?1 AND kind = 'host'
                AND item_id = hosts.id AND deleted_at >= hosts.updated_at)",
            [&workspace.id],
        )?;
        tx.execute(
            "DELETE FROM snippets WHERE (workspace_id IS NULL OR workspace_id = ?1) AND EXISTS (
                SELECT 1 FROM sync_deletions WHERE workspace_id = ?1 AND kind = 'snippet'
                AND item_id = snippets.id AND deleted_at >= snippets.updated_at_us)",
            [&workspace.id],
        )?;
        for host in hosts {
            self.upsert_host(host)?;
        }
        for tunnel in tunnels {
            self.put_tunnel(tunnel, tunnel.updated_at_us)?;
        }
        for snippet in snippets {
            self.put_snippet(snippet, snippet.updated_at_us)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_known_host(&self, host_port: &str) -> Result<Option<KnownHostEntry>> {
        let row = self
            .conn
            .query_row(
                "SELECT host_port, key_type, fingerprint, first_seen_at
                 FROM known_hosts WHERE host_port = ?1",
                params![host_port],
                |r| {
                    Ok(KnownHostEntry {
                        host_port: r.get(0)?,
                        key_type: r.get(1)?,
                        fingerprint: r.get(2)?,
                        first_seen_at: r.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn upsert_known_host(&self, entry: &KnownHostEntry) -> Result<()> {
        self.conn.execute(
            "INSERT INTO known_hosts (host_port, key_type, fingerprint, first_seen_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(host_port) DO UPDATE SET
                 key_type = excluded.key_type,
                 fingerprint = excluded.fingerprint,
                 first_seen_at = excluded.first_seen_at",
            params![
                entry.host_port,
                entry.key_type,
                entry.fingerprint,
                entry.first_seen_at,
            ],
        )?;
        Ok(())
    }

    pub fn load_settings(&self) -> Result<AppSettings> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM kv_settings WHERE key = 'app_settings'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(serde_json::from_str(&s)?),
            None => Ok(AppSettings::default()),
        }
    }

    pub fn save_settings(&self, settings: &AppSettings) -> Result<()> {
        let raw = serde_json::to_string(settings)?;
        self.conn.execute(
            "INSERT INTO kv_settings (key, value) VALUES ('app_settings', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![raw],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeds_workspaces_and_persists_hosts_and_known_hosts() {
        let store = Store::open_in_memory().unwrap();
        let workspaces = store.list_workspaces().unwrap();
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].id, "ws-personal");
        assert_eq!(workspaces[0].name, "Personal");

        let personal_hosts = store.list_hosts("ws-personal").unwrap();
        assert!(personal_hosts.is_empty());

        let now = Utc::now().timestamp();
        store
            .upsert_host(&Host {
                id: "host-prod-1".to_string(),
                workspace_id: "ws-personal".to_string(),
                folder: None,
                name: "prod-1".to_string(),
                protocol: Protocol::Ssh,
                hostname: "10.0.4.12".to_string(),
                port: 22,
                username: "deploy".to_string(),
                identity_file: None,
                password: Some("#Dtest123!".to_string()),
                proxy: ProxyConfig::None,
                keepalive_secs: 30,
                serial: None,
                env_tag: EnvTag::Prod,
                os_id: None,
                os_pretty_name: None,
                icon_override: None,
                last_remote_dir: None,
                last_local_dir: None,
                created_at: now,
                updated_at: now,
            })
            .unwrap();

        let personal_hosts = store.list_hosts("ws-personal").unwrap();
        assert_eq!(personal_hosts.len(), 1);
        assert_eq!(personal_hosts[0].protocol, Protocol::Ssh);
        assert_eq!(personal_hosts[0].password.as_deref(), Some("#Dtest123!"));

        store
            .update_host_os(&personal_hosts[0].id, "ubuntu", Some("Ubuntu 24.04 LTS"))
            .unwrap();
        let updated = store.list_hosts("ws-personal").unwrap();
        assert_eq!(updated[0].os_id.as_deref(), Some("ubuntu"));

        let kh = KnownHostEntry {
            host_port: "10.0.4.12:22".to_string(),
            key_type: "ssh-ed25519".to_string(),
            fingerprint: "SHA256:abc123".to_string(),
            first_seen_at: 1_700_000_000,
        };
        store.upsert_known_host(&kh).unwrap();
        let fetched = store.get_known_host("10.0.4.12:22").unwrap().unwrap();
        assert_eq!(fetched.fingerprint, "SHA256:abc123");

        let mut settings = store.load_settings().unwrap();
        settings.font_size = 15;
        store.save_settings(&settings).unwrap();
        assert_eq!(store.load_settings().unwrap().font_size, 15);
    }

    #[test]
    fn migrates_existing_snippets_and_tunnels_without_marking_them_edited() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE snippets (id TEXT PRIMARY KEY, workspace_id TEXT, name TEXT, body TEXT);
             INSERT INTO snippets VALUES ('s', NULL, 'Test', 'date');
             CREATE TABLE tunnels (id TEXT PRIMARY KEY, host_id TEXT, kind TEXT, bind_addr TEXT,
                 bind_port INTEGER, target_host TEXT, target_port INTEGER, enabled INTEGER);
             INSERT INTO tunnels VALUES ('t', 'h', 'local', 'localhost', 80, 'localhost', 80, 0);",
        )
        .unwrap();
        let store = Store { conn };
        store.init().unwrap();
        store.init().unwrap();
        let snippets = store.list_snippets("ws-personal").unwrap();
        assert_eq!(snippets[0].body, "date");
        assert_eq!(snippets[0].updated_at_us, 0);
        let time: i64 = store
            .conn
            .query_row(
                "SELECT updated_at_us FROM tunnels WHERE id = 't'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(time, 0);
    }

    #[test]
    fn migrates_legacy_hosts_table_missing_password_column() {
        let dir = std::env::temp_dir().join(format!("termledge-migrate-{}", uuid::Uuid::new_v4()));
        let db_path = dir.join("termledge.db");
        std::fs::create_dir_all(&dir).unwrap();
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE workspaces (
                     id TEXT PRIMARY KEY,
                     name TEXT NOT NULL,
                     badge_color TEXT NOT NULL,
                     window_tint TEXT NOT NULL,
                     theme_override TEXT,
                     bg_image_override TEXT,
                     sync_target TEXT,
                     sort_order INTEGER NOT NULL DEFAULT 0
                 );
                 INSERT INTO workspaces (id, name, badge_color, window_tint, sort_order)
                     VALUES ('ws-personal', 'Personal', '#5B9BF8', 'slate', 0);
                 CREATE TABLE hosts (
                     id TEXT PRIMARY KEY,
                     workspace_id TEXT NOT NULL,
                     folder TEXT,
                     name TEXT NOT NULL,
                     protocol TEXT NOT NULL,
                     hostname TEXT NOT NULL,
                     port INTEGER NOT NULL DEFAULT 22,
                     username TEXT NOT NULL DEFAULT '',
                     identity_file TEXT,
                     proxy_json TEXT NOT NULL,
                     keepalive_secs INTEGER NOT NULL DEFAULT 30,
                     serial_json TEXT,
                     env_tag_json TEXT NOT NULL,
                     os_id TEXT,
                     os_pretty_name TEXT,
                     icon_override TEXT,
                     last_remote_dir TEXT,
                     last_local_dir TEXT,
                     created_at INTEGER NOT NULL,
                     updated_at INTEGER NOT NULL
                 );",
            )
            .unwrap();
        }

        let store = Store::open(&db_path).unwrap();
        let now = Utc::now().timestamp();
        store
            .upsert_host(&Host {
                id: "host-pw-1".to_string(),
                workspace_id: "ws-personal".to_string(),
                folder: None,
                name: "pw-box".to_string(),
                protocol: Protocol::Ssh,
                hostname: "10.0.0.5".to_string(),
                port: 22,
                username: "root".to_string(),
                identity_file: None,
                password: Some("#Dsecret!".to_string()),
                proxy: ProxyConfig::None,
                keepalive_secs: 30,
                serial: None,
                env_tag: EnvTag::None,
                os_id: None,
                os_pretty_name: None,
                icon_override: None,
                last_remote_dir: None,
                last_local_dir: None,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        let hosts = store.list_hosts("ws-personal").unwrap();
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].password.as_deref(), Some("#Dsecret!"));
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
