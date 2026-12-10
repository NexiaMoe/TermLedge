use serde::{Deserialize, Serialize};

/// Per-workspace sync backend configuration stored as JSON in `WorkspaceProfile.sync_target`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SyncTargetConfig {
    #[default]
    Off,
    GoogleDrive {
        client_id: String,
        #[serde(default)]
        access_token: Option<String>,
        #[serde(default)]
        refresh_token: Option<String>,
        #[serde(default)]
        file_id: Option<String>,
        #[serde(default)]
        api_base_url: Option<String>,
        #[serde(default)]
        token_endpoint: Option<String>,
    },
    WebDav {
        url: String,
        username: String,
        password: String,
    },
    S3 {
        endpoint: String,
        bucket: String,
        region: String,
        access_key: String,
        secret_key: String,
        object_key: String,
    },
    Rest {
        url: String,
        bearer_token: String,
    },
}

impl SyncTargetConfig {
    /// Parses an optional JSON string (as stored in SQLite) into a [`SyncTargetConfig`],
    /// falling back to [`SyncTargetConfig::Off`] when missing, empty, or malformed.
    #[must_use]
    pub fn from_json_opt(s: Option<&str>) -> Self {
        let Some(raw) = s.map(str::trim).filter(|v| !v.is_empty()) else {
            return Self::Off;
        };
        serde_json::from_str(raw).unwrap_or(Self::Off)
    }

    /// Serializes this config to an optional JSON string (`None` when [`SyncTargetConfig::Off`]).
    #[must_use]
    pub fn to_json_opt(&self) -> Option<String> {
        match self {
            Self::Off => None,
            _ => serde_json::to_string(self).ok(),
        }
    }

    /// Returns `true` if sync is configured to a backend other than [`SyncTargetConfig::Off`].
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        !matches!(self, Self::Off)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_roundtrips_to_none() {
        assert_eq!(SyncTargetConfig::Off.to_json_opt(), None);
        assert_eq!(SyncTargetConfig::from_json_opt(None), SyncTargetConfig::Off);
        assert_eq!(
            SyncTargetConfig::from_json_opt(Some("   ")),
            SyncTargetConfig::Off
        );
        assert_eq!(
            SyncTargetConfig::from_json_opt(Some("{invalid")),
            SyncTargetConfig::Off
        );
    }

    #[test]
    fn variants_serialize_with_snake_case_kind_tag() {
        let cfg = SyncTargetConfig::WebDav {
            url: "https://dav.example.com/termledge.enc.json".into(),
            username: "alice".into(),
            password: "secret".into(),
        };
        let json = cfg.to_json_opt().expect("enabled config produces json");
        assert!(json.contains(r#""kind":"web_dav""#));
        assert_eq!(SyncTargetConfig::from_json_opt(Some(&json)), cfg);

        let gdrive = SyncTargetConfig::GoogleDrive {
            client_id: "cid-123".into(),
            access_token: Some("tok".into()),
            refresh_token: None,
            file_id: None,
            api_base_url: None,
            token_endpoint: None,
        };
        let gjson = gdrive.to_json_opt().expect("gdrive json");
        assert!(gjson.contains(r#""kind":"google_drive""#));
        assert_eq!(SyncTargetConfig::from_json_opt(Some(&gjson)), gdrive);
    }
}
