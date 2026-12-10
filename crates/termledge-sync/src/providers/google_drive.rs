use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::Rng;
use reqwest::StatusCode;
use reqwest::header::CONTENT_TYPE;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

use crate::envelope::EncryptedEnvelope;
use crate::error::SyncError;
use crate::providers::{build_http_client, validate_http_url};

/// Restricted Google Drive scope that only accesses TermLedge's hidden app data folder.
pub const GOOGLE_DRIVE_APPDATA_SCOPE: &str = "https://www.googleapis.com/auth/drive.appdata";

/// Default Google OAuth2 authorization endpoint.
pub const DEFAULT_GOOGLE_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";

/// Default Google OAuth2 token exchange endpoint.
pub const DEFAULT_GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// Default Google Drive REST API base URL.
pub const DEFAULT_GOOGLE_API_BASE_URL: &str = "https://www.googleapis.com";

const LOOPBACK_TIMEOUT: Duration = Duration::from_secs(300);

/// OAuth 2.0 PKCE challenge/verifier pair and anti-CSRF `state` token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PkceChallenge {
    pub verifier: String,
    pub challenge: String,
    pub state: String,
}

impl PkceChallenge {
    /// Generates a cryptographically random PKCE S256 challenge and state token.
    #[must_use]
    pub fn generate() -> Self {
        let mut verifier_bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut verifier_bytes);
        let verifier = URL_SAFE_NO_PAD.encode(verifier_bytes);

        let challenge_digest = Sha256::digest(verifier.as_bytes());
        let challenge = URL_SAFE_NO_PAD.encode(challenge_digest);

        let mut state_bytes = [0u8; 24];
        rand::rng().fill_bytes(&mut state_bytes);
        let state = URL_SAFE_NO_PAD.encode(state_bytes);

        Self {
            verifier,
            challenge,
            state,
        }
    }
}

/// OAuth 2.0 token response returned by Google's token endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthTokens {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_in: Option<u64>,
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let unreserved =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Ok(hi), Ok(lo)) = (
                    hex_nibble(bytes[i + 1]),
                    hex_nibble(bytes[i + 2]),
                ) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Result<u8, ()> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(()),
    }
}

fn parse_query_params(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(pair), String::new()),
        };
        map.insert(k, v);
    }
    map
}

fn encode_form_urlencoded(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Builds the Google OAuth 2.0 PKCE authorization URL requesting the `drive.appdata` scope.
#[must_use]
pub fn build_google_auth_url(
    client_id: &str,
    redirect_uri: &str,
    pkce: &PkceChallenge,
    auth_base_url: Option<&str>,
) -> String {
    let base = auth_base_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_GOOGLE_AUTH_URL);
    let separator = if base.contains('?') { '&' } else { '?' };
    let query = encode_form_urlencoded(&[
        ("client_id", client_id),
        ("redirect_uri", redirect_uri),
        ("response_type", "code"),
        ("scope", GOOGLE_DRIVE_APPDATA_SCOPE),
        ("code_challenge", &pkce.challenge),
        ("code_challenge_method", "S256"),
        ("state", &pkce.state),
        ("access_type", "offline"),
        ("prompt", "consent"),
    ]);
    format!("{base}{separator}{query}")
}

/// Starts a loopback OAuth 2.0 PKCE flow on `127.0.0.1:0`.
///
/// Immediately returns `(auth_url, completion_handle)`:
/// - `auth_url` can be displayed or opened in the user's browser (automatically opened via
///   `open::that_detached` when `open_browser` is `true`).
/// - `completion_handle` waits for the single `GET /callback?code=...&state=...` redirect,
///   validates `state`, replies with an HTML confirmation page, and exchanges `code` +
///   `code_verifier` for [`OAuthTokens`] at `token_endpoint`.
pub async fn run_loopback_pkce_flow(
    client_id: &str,
    open_browser: bool,
    auth_base_url: Option<&str>,
    token_endpoint: Option<&str>,
) -> Result<(String, tokio::task::JoinHandle<Result<OAuthTokens, SyncError>>), SyncError> {
    let client_id = client_id.trim();
    if client_id.is_empty() {
        return Err(SyncError::InvalidConfig(
            "Google OAuth client_id cannot be empty".into(),
        ));
    }

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let pkce = PkceChallenge::generate();
    let auth_url = build_google_auth_url(client_id, &redirect_uri, &pkce, auth_base_url);

    if open_browser {
        open::that_detached(&auth_url)?;
    }

    let client_id_owned = client_id.to_string();
    let token_url = token_endpoint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_GOOGLE_TOKEN_URL)
        .to_string();

    let handle = tokio::spawn(async move {
        let code = tokio::time::timeout(
            LOOPBACK_TIMEOUT,
            accept_oauth_callback(listener, &pkce.state),
        )
        .await
        .map_err(|_| SyncError::Auth("timed out waiting for OAuth callback".into()))??;

        exchange_code_for_tokens(
            &token_url,
            &client_id_owned,
            &code,
            &pkce.verifier,
            &redirect_uri,
        )
        .await
    });

    Ok((auth_url, handle))
}

async fn write_http_html(
    stream: &mut tokio::net::TcpStream,
    status_line: &str,
    body: &str,
) -> Result<(), SyncError> {
    let response = format!(
        "HTTP/1.1 {status_line}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await?;
    let _ = stream.shutdown().await;
    Ok(())
}

async fn accept_oauth_callback(
    listener: TcpListener,
    expected_state: &str,
) -> Result<String, SyncError> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let mut buf = Vec::with_capacity(4096);
        let mut chunk = [0u8; 1024];

        loop {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= 16 * 1024 {
                break;
            }
        }

        let request = String::from_utf8_lossy(&buf);
        let first_line = request.lines().next().unwrap_or("");
        let mut parts = first_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("");

        let (path, query) = match target.split_once('?') {
            Some((p, q)) => (p, q),
            None => (target, ""),
        };

        if method != "GET" || path != "/callback" {
            let _ = write_http_html(
                &mut stream,
                "404 Not Found",
                "<!DOCTYPE html><html><body>Not found</body></html>",
            )
            .await;
            continue;
        }

        let params = parse_query_params(query);

        if let Some(err) = params.get("error") {
            let desc = params
                .get("error_description")
                .map(String::as_str)
                .unwrap_or("");
            let _ = write_http_html(
                &mut stream,
                "400 Bad Request",
                "<!DOCTYPE html><html><body><h2>TermLedge authorization failed</h2><p>You can close this tab.</p></body></html>",
            )
            .await;
            return Err(SyncError::Auth(format!(
                "Google OAuth returned error '{err}': {desc}"
            )));
        }

        let received_state = params.get("state").map(String::as_str).unwrap_or("");
        if received_state != expected_state {
            let _ = write_http_html(
                &mut stream,
                "400 Bad Request",
                "<!DOCTYPE html><html><body><h2>Invalid OAuth state</h2><p>Please retry from TermLedge.</p></body></html>",
            )
            .await;
            return Err(SyncError::Auth("OAuth state mismatch".into()));
        }

        let Some(code) = params.get("code").filter(|c| !c.is_empty()) else {
            let _ = write_http_html(
                &mut stream,
                "400 Bad Request",
                "<!DOCTYPE html><html><body><h2>Missing authorization code</h2></body></html>",
            )
            .await;
            return Err(SyncError::Auth(
                "missing OAuth authorization code in callback".into(),
            ));
        };

        write_http_html(
            &mut stream,
            "200 OK",
            "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>TermLedge</title></head><body><h2>TermLedge connected — you can close this tab</h2></body></html>",
        )
        .await?;

        return Ok(code.clone());
    }
}

async fn exchange_code_for_tokens(
    token_url: &str,
    client_id: &str,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
) -> Result<OAuthTokens, SyncError> {
    let client = build_http_client()?;
    let body = encode_form_urlencoded(&[
        ("client_id", client_id),
        ("code", code),
        ("code_verifier", code_verifier),
        ("grant_type", "authorization_code"),
        ("redirect_uri", redirect_uri),
    ]);

    let resp = client
        .post(token_url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await?;

    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        return Err(SyncError::Auth(format!(
            "OAuth token exchange failed with HTTP {status}: {text}"
        )));
    }

    let tokens: OAuthTokens = resp.json().await?;
    Ok(tokens)
}

/// Refreshes an expired Google OAuth access token using a stored refresh token.
pub async fn refresh_google_token(
    client_id: &str,
    refresh_token: &str,
    token_endpoint: Option<&str>,
) -> Result<OAuthTokens, SyncError> {
    let token_url = token_endpoint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_GOOGLE_TOKEN_URL);
    let client = build_http_client()?;
    let body = encode_form_urlencoded(&[
        ("client_id", client_id),
        ("refresh_token", refresh_token),
        ("grant_type", "refresh_token"),
    ]);

    let resp = client
        .post(token_url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await?;

    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        return Err(SyncError::Auth(format!(
            "OAuth token refresh failed with HTTP {status}: {text}"
        )));
    }

    let mut tokens: OAuthTokens = resp.json().await?;
    if tokens.refresh_token.is_none() {
        tokens.refresh_token = Some(refresh_token.to_string());
    }
    Ok(tokens)
}

/// Returns the encrypted appDataFolder file name for a workspace (`termledge-<ws>.enc.json`).
#[must_use]
pub fn drive_file_name(workspace_id: &str) -> String {
    let sanitized: String = workspace_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let suffix = if sanitized.is_empty() {
        "default"
    } else {
        sanitized.as_str()
    };
    format!("termledge-{suffix}.enc.json")
}

#[derive(Deserialize)]
struct DriveFileList {
    #[serde(default)]
    files: Vec<DriveFileRef>,
}

#[derive(Deserialize)]
struct DriveFileRef {
    id: String,
}

/// Sync provider storing encrypted envelopes in Google Drive's hidden `appDataFolder`.
pub struct GoogleDriveProvider {
    workspace_id: String,
    client_id: String,
    access_token: Mutex<Option<String>>,
    refresh_token: Option<String>,
    file_id: Mutex<Option<String>>,
    api_base_url: String,
    token_endpoint: String,
    client: reqwest::Client,
}

impl GoogleDriveProvider {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        workspace_id: String,
        client_id: String,
        access_token: Option<String>,
        refresh_token: Option<String>,
        file_id: Option<String>,
        api_base_url: Option<String>,
        token_endpoint: Option<String>,
    ) -> Result<Self, SyncError> {
        let api_base_raw = api_base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_GOOGLE_API_BASE_URL);
        let api_base_url = validate_http_url(api_base_raw, "Google Drive api_base_url")?
            .trim_end_matches('/')
            .to_string();

        let token_ep_raw = token_endpoint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_GOOGLE_TOKEN_URL);
        let token_endpoint = validate_http_url(token_ep_raw, "Google Drive token_endpoint")?;

        let client = build_http_client()?;
        Ok(Self {
            workspace_id,
            client_id,
            access_token: Mutex::new(access_token.filter(|t| !t.trim().is_empty())),
            refresh_token: refresh_token.filter(|t| !t.trim().is_empty()),
            file_id: Mutex::new(file_id.filter(|id| !id.trim().is_empty())),
            api_base_url,
            token_endpoint,
            client,
        })
    }

    /// Returns the currently known Google Drive `file_id`, if discovered or created.
    #[must_use]
    pub fn current_file_id(&self) -> Option<String> {
        self.file_id.lock().ok().and_then(|g| g.clone())
    }

    /// Returns the current OAuth access token (updated if refreshed during sync).
    #[must_use]
    pub fn current_access_token(&self) -> Option<String> {
        self.access_token.lock().ok().and_then(|g| g.clone())
    }

    fn set_file_id(&self, id: Option<String>) {
        if let Ok(mut guard) = self.file_id.lock() {
            *guard = id;
        }
    }

    fn set_access_token(&self, token: String) {
        if let Ok(mut guard) = self.access_token.lock() {
            *guard = Some(token);
        }
    }

    async fn ensure_access_token(&self) -> Result<String, SyncError> {
        if let Some(tok) = self.current_access_token() {
            return Ok(tok);
        }
        self.try_refresh_access_token().await
    }

    async fn try_refresh_access_token(&self) -> Result<String, SyncError> {
        let Some(ref refresh) = self.refresh_token else {
            return Err(SyncError::Auth(
                "Google Drive access token is missing and no refresh_token is configured".into(),
            ));
        };
        let tokens = refresh_google_token(
            &self.client_id,
            refresh,
            Some(self.token_endpoint.as_str()),
        )
        .await?;
        self.set_access_token(tokens.access_token.clone());
        Ok(tokens.access_token)
    }

    async fn find_file_id(&self, token: &str) -> Result<Option<String>, SyncError> {
        if let Some(existing) = self.current_file_id() {
            return Ok(Some(existing));
        }

        let file_name = drive_file_name(&self.workspace_id);
        let q = format!("name='{file_name}' and trashed=false");
        let query = encode_form_urlencoded(&[
            ("spaces", "appDataFolder"),
            ("q", &q),
            ("fields", "files(id,name)"),
        ]);
        let url = format!("{}/drive/v3/files?{query}", self.api_base_url);

        let resp = self.client.get(&url).bearer_auth(token).send().await?;
        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED {
            return Err(SyncError::Auth("Google Drive list returned 401".into()));
        }
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(SyncError::Provider(format!(
                "Google Drive list failed with HTTP {status}: {text}"
            )));
        }

        let list: DriveFileList = resp.json().await?;
        if let Some(first) = list.files.into_iter().next() {
            self.set_file_id(Some(first.id.clone()));
            Ok(Some(first.id))
        } else {
            Ok(None)
        }
    }

    async fn pull_with_token(&self, token: &str) -> Result<Option<EncryptedEnvelope>, SyncError> {
        let Some(file_id) = self.find_file_id(token).await? else {
            return Ok(None);
        };

        let url = format!(
            "{}/drive/v3/files/{}?alt=media",
            self.api_base_url,
            percent_encode(&file_id)
        );
        let resp = self.client.get(&url).bearer_auth(token).send().await?;
        let status = resp.status();
        if status == StatusCode::NOT_FOUND {
            self.set_file_id(None);
            return Ok(None);
        }
        if status == StatusCode::UNAUTHORIZED {
            return Err(SyncError::Auth("Google Drive download returned 401".into()));
        }
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(SyncError::Provider(format!(
                "Google Drive download failed with HTTP {status}: {text}"
            )));
        }

        let bytes = resp.bytes().await?;
        if bytes.is_empty() {
            return Ok(None);
        }
        let envelope: EncryptedEnvelope = serde_json::from_slice(&bytes)?;
        Ok(Some(envelope))
    }

    async fn push_with_token(
        &self,
        token: &str,
        env: &EncryptedEnvelope,
    ) -> Result<(), SyncError> {
        let existing_id = self.find_file_id(token).await?;
        let file_name = drive_file_name(&self.workspace_id);
        let payload_json = serde_json::to_string(env)?;

        let (metadata_json, method, url) = match existing_id {
            Some(ref id) => {
                let meta = serde_json::json!({ "name": file_name }).to_string();
                let url = format!(
                    "{}/upload/drive/v3/files/{}?uploadType=multipart&fields=id",
                    self.api_base_url,
                    percent_encode(id)
                );
                (meta, reqwest::Method::PATCH, url)
            }
            None => {
                let meta = serde_json::json!({
                    "name": file_name,
                    "parents": ["appDataFolder"],
                })
                .to_string();
                let url = format!(
                    "{}/upload/drive/v3/files?uploadType=multipart&fields=id",
                    self.api_base_url
                );
                (meta, reqwest::Method::POST, url)
            }
        };

        let boundary = format!("termledge_sync_{}", Uuid::new_v4().simple());
        let multipart_body = format!(
            "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata_json}\r\n--{boundary}\r\nContent-Type: application/json\r\n\r\n{payload_json}\r\n--{boundary}--\r\n"
        );

        let resp = self
            .client
            .request(method, &url)
            .bearer_auth(token)
            .header(
                CONTENT_TYPE,
                format!("multipart/related; boundary={boundary}"),
            )
            .body(multipart_body)
            .send()
            .await?;

        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED {
            return Err(SyncError::Auth("Google Drive upload returned 401".into()));
        }
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(SyncError::Provider(format!(
                "Google Drive upload failed with HTTP {status}: {text}"
            )));
        }

        if let Ok(file_ref) = resp.json::<DriveFileRef>().await
            && !file_ref.id.is_empty()
        {
            self.set_file_id(Some(file_ref.id));
        }
        Ok(())
    }

    /// Pulls the encrypted envelope from Google Drive's `appDataFolder`.
    pub async fn pull(&self) -> Result<Option<EncryptedEnvelope>, SyncError> {
        let token = self.ensure_access_token().await?;
        match self.pull_with_token(&token).await {
            Err(SyncError::Auth(_)) if self.refresh_token.is_some() => {
                let new_token = self.try_refresh_access_token().await?;
                self.pull_with_token(&new_token).await
            }
            other => other,
        }
    }

    /// Creates or updates the encrypted envelope in Google Drive's `appDataFolder`.
    pub async fn push(&self, env: &EncryptedEnvelope) -> Result<(), SyncError> {
        let token = self.ensure_access_token().await?;
        match self.push_with_token(&token, env).await {
            Err(SyncError::Auth(_)) if self.refresh_token.is_some() => {
                let new_token = self.try_refresh_access_token().await?;
                self.push_with_token(&new_token, env).await
            }
            other => other,
        }
    }
}
