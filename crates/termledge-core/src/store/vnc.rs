use super::{Result, Store, StoreError};
use rusqlite::params;

/// This data is local to the device and excluded from workspace sync.
pub struct VncScope {
    workspace: String,
    host_id: Option<String>,
    key: String,
}

impl VncScope {
    pub fn saved(workspace: &str, id: &str) -> Self {
        Self {
            workspace: workspace.into(),
            host_id: Some(id.into()),
            key: format!("host:{id}"),
        }
    }

    pub fn quick(workspace: &str, user: &str, host: &str, port: u16) -> Self {
        // Encode the username length so an @ in the username is unambiguous.
        Self {
            workspace: workspace.into(),
            host_id: None,
            key: format!(
                "quick:{}:{user}@{}:{port}",
                user.len(),
                host.to_ascii_lowercase()
            ),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct VncDestination {
    pub address: String,
    pub port: u16,
    pub name: String,
}

impl Store {
    pub fn vnc_destinations(&self, scope: &VncScope) -> Result<Vec<VncDestination>> {
        let mut stmt = self.conn.prepare(
            "SELECT address, port, name FROM vnc_destinations
             WHERE workspace_id = ?1 AND ssh_key = ?2
             ORDER BY name = '', name COLLATE NOCASE, last_used DESC, address, port LIMIT 110",
        )?;
        let rows = stmt.query_map(params![scope.workspace, scope.key], |r| {
            Ok(VncDestination {
                address: r.get(0)?,
                port: r.get(1)?,
                name: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// A named destination is a shortcut. Reconnecting must never erase its name.
    pub fn remember_vnc(
        &self,
        scope: &VncScope,
        address: &str,
        port: u16,
        name: Option<&str>,
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        // SSH sessions can outlive their saved host. Keep deleted history
        // deleted, including when a desktop's first frame arrives late.
        if let Some(id) = &scope.host_id
            && !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM hosts WHERE id = ?1 AND workspace_id = ?2)",
                params![id, scope.workspace],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Err(StoreError::MissingVncHost);
        }
        if let Some(name) = name {
            if name.chars().any(char::is_control) {
                return Err(StoreError::InvalidShortcutName);
            }
            let name = name.trim();
            if name.is_empty() || name.chars().count() > 64 {
                return Err(StoreError::InvalidShortcutName);
            }
            tx.execute(
                "INSERT INTO vnc_destinations (workspace_id, ssh_key, host_id, address, port, name)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(workspace_id, ssh_key, address, port) DO UPDATE SET name = excluded.name",
                params![scope.workspace, scope.key, scope.host_id, address, port, name],
            )?;
            let count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM vnc_destinations WHERE workspace_id = ?1 AND ssh_key = ?2 AND name != ''",
                params![scope.workspace, scope.key], |r| r.get(0))?;
            if count > 100 {
                return Err(StoreError::ShortcutLimit);
            }
        } else {
            // A per-host sequence keeps the most recent connection first even if
            // the system clock changes or two sessions connect in the same tick.
            tx.execute(
                "INSERT INTO vnc_destinations (workspace_id, ssh_key, host_id, address, port, last_used)
                 VALUES (?1, ?2, ?3, ?4, ?5,
                    (SELECT COALESCE(MAX(last_used), 0) + 1 FROM vnc_destinations WHERE workspace_id = ?1 AND ssh_key = ?2))
                 ON CONFLICT(workspace_id, ssh_key, address, port) DO UPDATE SET last_used = excluded.last_used",
                params![scope.workspace, scope.key, scope.host_id, address, port],
            )?;
            tx.execute(
                "DELETE FROM vnc_destinations WHERE rowid IN (
                    SELECT rowid FROM vnc_destinations WHERE workspace_id = ?1 AND ssh_key = ?2 AND name = ''
                    ORDER BY last_used DESC LIMIT -1 OFFSET 10
                 )", params![scope.workspace, scope.key],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn remove_vnc(&self, scope: &VncScope, address: &str, port: u16) -> Result<()> {
        self.conn.execute("DELETE FROM vnc_destinations WHERE workspace_id = ?1 AND ssh_key = ?2 AND address = ?3 AND port = ?4",
            params![scope.workspace, scope.key, address, port])?;
        Ok(())
    }

    pub fn clear_vnc_history(&self, scope: &VncScope) -> Result<()> {
        self.conn.execute(
            "DELETE FROM vnc_destinations WHERE workspace_id = ?1 AND ssh_key = ?2 AND name = ''",
            params![scope.workspace, scope.key],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scoped_recent_list_is_bounded_and_preserves_shortcuts() {
        let db = Store::open_in_memory().unwrap();
        let scope = VncScope::quick("ws-personal", "me", "Lab", 22);
        let other = VncScope::quick("ws-personal", "me", "lab", 2222);
        db.remember_vnc(&scope, "::1", 5900, Some("Mac")).unwrap();
        db.remember_vnc(&scope, "::1", 5900, Some(" Studio "))
            .unwrap();
        db.remember_vnc(&scope, "::1", 5900, None).unwrap();
        db.remember_vnc(&other, "desk", 5901, None).unwrap();
        for port in 5900..5913 {
            db.remember_vnc(&scope, "desk", port, None).unwrap();
        }
        db.remember_vnc(&scope, "desk", 5904, None).unwrap();
        let rows = db
            .vnc_destinations(&VncScope::quick("ws-personal", "me", "lab", 22))
            .unwrap();
        assert_eq!(rows.len(), 11);
        assert_eq!(rows[0].name, "Studio");
        assert_eq!(rows[1].port, 5904);
        assert_eq!(rows[2].port, 5912);
        assert_eq!(rows[10].port, 5903);
        db.remember_vnc(&scope, "desk", 5904, Some("Office"))
            .unwrap();
        db.clear_vnc_history(&scope).unwrap();
        assert_eq!(db.vnc_destinations(&scope).unwrap().len(), 2);
        db.remove_vnc(&scope, "desk", 5904).unwrap();
        assert_eq!(db.vnc_destinations(&scope).unwrap().len(), 1);
        assert_eq!(db.vnc_destinations(&other).unwrap().len(), 1);
        assert!(db.remember_vnc(&scope, "desk", 5901, Some("  ")).is_err());
    }

    #[test]
    fn shortcut_limits_roll_back_without_losing_history_or_blocking_renames() {
        let db = Store::open_in_memory().unwrap();
        let scope = VncScope::quick("ws-personal", "me", "lab", 22);
        for port in 5900..6000 {
            db.remember_vnc(&scope, "desktop", port, Some(&format!("Desk {port}")))
                .unwrap();
        }
        db.remember_vnc(&scope, "other", 6000, None).unwrap();
        let before = db.vnc_destinations(&scope).unwrap();
        assert!(matches!(
            db.remember_vnc(&scope, "other", 6000, Some("Extra")),
            Err(StoreError::ShortcutLimit)
        ));
        assert_eq!(db.vnc_destinations(&scope).unwrap(), before);
        let name = "界".repeat(64);
        db.remember_vnc(&scope, "desktop", 5900, Some(&name))
            .unwrap();
        for bad in ["x\ny", "x\0y", "x\n", "\tname", &"界".repeat(65)] {
            assert!(matches!(
                db.remember_vnc(&scope, "desktop", 5900, Some(bad)),
                Err(StoreError::InvalidShortcutName)
            ));
        }
        let after = db.vnc_destinations(&scope).unwrap();
        assert_eq!(after.len(), 101);
        assert!(after.iter().any(|r| r.name == name && r.port == 5900));
    }
}
