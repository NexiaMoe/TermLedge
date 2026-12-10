use reqwest::StatusCode;
use reqwest::header::CONTENT_TYPE;

use crate::envelope::EncryptedEnvelope;
use crate::error::SyncError;
use crate::providers::{build_http_client, validate_http_url};

/// Sync provider targeting a custom REST endpoint (`GET` / `PUT`) with optional Bearer authentication.
#[derive(Clone)]
pub struct RestProvider {
    url: String,
    bearer_token: String,
    client: reqwest::Client,
}

impl RestProvider {
    pub fn new(url: String, bearer_token: String) -> Result<Self, SyncError> {
        let url = validate_http_url(&url, "REST url")?;
        let client = build_http_client()?;
        Ok(Self {
            url,
            bearer_token,
            client,
        })
    }

    /// Fetches the remote encrypted envelope via HTTP `GET`. Returns `Ok(None)` on HTTP 404.
    pub async fn pull(&self) -> Result<Option<EncryptedEnvelope>, SyncError> {
        let mut req = self.client.get(&self.url);
        if !self.bearer_token.is_empty() {
            req = req.bearer_auth(&self.bearer_token);
        }

        let resp = req.send().await?;
        let status = resp.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(SyncError::Auth(format!(
                "REST GET rejected with HTTP {status}"
            )));
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(SyncError::Http(format!(
                "REST GET failed with HTTP {status}: {body}"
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
        if !self.bearer_token.is_empty() {
            req = req.bearer_auth(&self.bearer_token);
        }

        let resp = req.send().await?;
        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(SyncError::Auth(format!(
                "REST PUT rejected with HTTP {status}"
            )));
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(SyncError::Http(format!(
                "REST PUT failed with HTTP {status}: {body}"
            )));
        }

        Ok(())
    }
}
