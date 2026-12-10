use crate::model::{
    AppSettings, EnvTag, Host, KnownHostEntry, Protocol, ProxyConfig, SerialConfig, Snippet,
    TunnelConfig, TunnelKind, WindowTint, WorkspaceProfile,
};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("sqlite error: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, StoreError>;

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
        self.conn
            .execute("DELETE FROM hosts WHERE id = ?1", params![host_id])?;
        Ok(())
    }

    pub fn list_tunnels_for_workspace(&self, workspace_id: &str) -> Result<Vec<TunnelConfig>> {
        let mut stmt = self.conn.prepare(
            "SELECT t.id, t.host_id, t.kind, t.bind_addr, t.bind_port, t.target_host, t.target_port, t.enabled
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
            });
        }
        Ok(out)
    }

    pub fn upsert_tunnel(&self, tunnel: &TunnelConfig) -> Result<()> {
        let kind = serde_json::to_string(&tunnel.kind)?;
        let kind = kind.trim_matches('"');
        self.conn.execute(
            "INSERT INTO tunnels (id, host_id, kind, bind_addr, bind_port, target_host, target_port, enabled)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
                 host_id = excluded.host_id,
                 kind = excluded.kind,
                 bind_addr = excluded.bind_addr,
                 bind_port = excluded.bind_port,
                 target_host = excluded.target_host,
                 target_port = excluded.target_port,
                 enabled = excluded.enabled",
            params![
                tunnel.id,
                tunnel.host_id,
                kind,
                tunnel.bind_addr,
                tunnel.bind_port,
                tunnel.target_host,
                tunnel.target_port,
                i64::from(tunnel.enabled),
            ],
        )?;
        Ok(())
    }

    pub fn delete_tunnel(&self, tunnel_id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM tunnels WHERE id = ?1", params![tunnel_id])?;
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
            "SELECT id, workspace_id, name, body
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
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn upsert_snippet(&self, snippet: &Snippet) -> Result<()> {
        self.conn.execute(
            "INSERT INTO snippets (id, workspace_id, name, body)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
                 workspace_id = excluded.workspace_id,
                 name = excluded.name,
                 body = excluded.body",
            params![snippet.id, snippet.workspace_id, snippet.name, snippet.body],
        )?;
        Ok(())
    }

    pub fn delete_snippet(&self, snippet_id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM snippets WHERE id = ?1", params![snippet_id])?;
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
