use reqwest::StatusCode;
use reqwest::header::CONTENT_TYPE;

use crate::envelope::EncryptedEnvelope;
use crate::error::SyncError;
use crate::providers::{build_http_client, validate_http_url};

/// Sync provider that stores an [`EncryptedEnvelope`] as a single JSON resource on a WebDAV endpoint.
#[derive(Clone)]
pub struct WebDavProvider {
    url: String,
    username: String,
    password: String,
    client: reqwest::Client,
}

impl WebDavProvider {
    pub fn new(url: String, username: String, password: String) -> Result<Self, SyncError> {
        let url = validate_http_url(&url, "WebDAV url")?;
        let client = build_http_client()?;
        Ok(Self {
            url,
            username,
            password,
            client,
        })
    }

    /// Fetches the remote encrypted envelope via HTTP `GET`. Returns `Ok(None)` on HTTP 404.
    pub async fn pull(&self) -> Result<Option<EncryptedEnvelope>, SyncError> {
        let mut req = self.client.get(&self.url);
        if !self.username.is_empty() {
            req = req.basic_auth(&self.username, Some(&self.password));
        }

        let resp = req.send().await?;
        let status = resp.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(SyncError::Auth(format!(
                "WebDAV GET rejected with HTTP {status}"
            )));
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(SyncError::Http(format!(
                "WebDAV GET failed with HTTP {status}: {body}"
            )));
        }

        let bytes = resp.bytes().await?;
        if bytes.is_empty() {
            return Ok(None);
        }
        let envelope: EncryptedEnvelope = serde_json::from_slice(&bytes)?;
        Ok(Some(envelope))
    }

    /// Uploads the encrypted envelope via HTTP `PUT`.
    pub async fn push(&self, env: &EncryptedEnvelope) -> Result<(), SyncError> {
        let body = serde_json::to_vec(env)?;
        let mut req = self
            .client
            .put(&self.url)
            .header(CONTENT_TYPE, "application/json")
            .body(body);
        if !self.username.is_empty() {
            req = req.basic_auth(&self.username, Some(&self.password));
        }

        let resp = req.send().await?;
        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(SyncError::Auth(format!(
                "WebDAV PUT rejected with HTTP {status}"
            )));
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(SyncError::Http(format!(
                "WebDAV PUT failed with HTTP {status}: {body}"
            )));
        }

        Ok(())
    }
}
