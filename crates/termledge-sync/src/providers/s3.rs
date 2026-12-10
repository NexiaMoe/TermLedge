use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use reqwest::StatusCode;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HOST};
use sha2::{Digest, Sha256};

use crate::envelope::EncryptedEnvelope;
use crate::error::SyncError;
use crate::providers::{build_http_client, validate_http_url};

type HmacSha256 = Hmac<Sha256>;

/// Computed AWS Signature Version 4 headers for an S3 object request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedS3Headers {
    pub authorization: String,
    pub amz_date: String,
    pub payload_sha256: String,
    pub host: String,
    pub canonical_uri: String,
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC-SHA256 accepts any key length");
    mac.update(data);
    let result = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&result);
    out
}

/// Percent-encodes a URI path per AWS SigV4 rules (RFC 3986 unreserved kept, `/` preserved, uppercase hex).
fn aws_uri_encode_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for byte in path.bytes() {
        let is_unreserved = byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/');
        if is_unreserved {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Computes path-style AWS Signature V4 authentication headers for an S3 request (`GET` / `PUT`).
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn sign_s3_request(
    method: &str,
    host: &str,
    bucket: &str,
    object_key: &str,
    region: &str,
    access_key: &str,
    secret_key: &str,
    payload: &[u8],
    timestamp: DateTime<Utc>,
) -> SignedS3Headers {
    let payload_sha256 = hex::encode(Sha256::digest(payload));
    let amz_date = timestamp.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = timestamp.format("%Y%m%d").to_string();

    let clean_bucket = bucket.trim_matches('/');
    let clean_key = object_key.trim_start_matches('/');
    let raw_uri = format!("/{clean_bucket}/{clean_key}");
    let canonical_uri = aws_uri_encode_path(&raw_uri);

    let host_trimmed = host.trim();
    let canonical_headers = format!(
        "host:{host_trimmed}\nx-amz-content-sha256:{payload_sha256}\nx-amz-date:{amz_date}\n"
    );
    let signed_headers = "host;x-amz-content-sha256;x-amz-date";

    let canonical_request = format!(
        "{method}\n{canonical_uri}\n\n{canonical_headers}\n{signed_headers}\n{payload_sha256}"
    );
    let canonical_request_hash = hex::encode(Sha256::digest(canonical_request.as_bytes()));

    let credential_scope = format!("{date_stamp}/{region}/s3/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{canonical_request_hash}"
    );

    let mut k_secret = Vec::with_capacity(4 + secret_key.len());
    k_secret.extend_from_slice(b"AWS4");
    k_secret.extend_from_slice(secret_key.as_bytes());

    let k_date = hmac_sha256(&k_secret, date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, b"s3");
    let k_signing = hmac_sha256(&k_service, b"aws4_request");

    let signature = hex::encode(hmac_sha256(&k_signing, string_to_sign.as_bytes()));
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={access_key}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}"
    );

    SignedS3Headers {
        authorization,
        amz_date,
        payload_sha256,
        host: host_trimmed.to_string(),
        canonical_uri,
    }
}

fn extract_host_header(endpoint: &str) -> Result<String, SyncError> {
    let (default_port, rest) = if let Some(r) = endpoint.strip_prefix("https://") {
        (Some("443"), r)
    } else if let Some(r) = endpoint.strip_prefix("http://") {
        (Some("80"), r)
    } else {
        return Err(SyncError::InvalidConfig(
            "S3 endpoint must start with http:// or https://".into(),
        ));
    };

    let authority = rest.split('/').next().unwrap_or("").trim();
    if authority.is_empty() {
        return Err(SyncError::InvalidConfig(
            "S3 endpoint is missing a host".into(),
        ));
    }

    if let Some(def) = default_port {
        let suffix = format!(":{def}");
        if let Some(stripped) = authority.strip_suffix(&suffix) {
            return Ok(stripped.to_string());
        }
    }
    Ok(authority.to_string())
}

/// S3-compatible sync provider (AWS S3, Cloudflare R2, MinIO, Backblaze B2) using AWS Signature V4.
#[derive(Clone)]
pub struct S3Provider {
    endpoint: String,
    host_header: String,
    bucket: String,
    region: String,
    access_key: String,
    secret_key: String,
    object_key: String,
    client: reqwest::Client,
}

impl S3Provider {
    pub fn new(
        endpoint: String,
        bucket: String,
        region: String,
        access_key: String,
        secret_key: String,
        object_key: String,
    ) -> Result<Self, SyncError> {
        let endpoint = validate_http_url(&endpoint, "S3 endpoint")?
            .trim_end_matches('/')
            .to_string();
        let host_header = extract_host_header(&endpoint)?;

        if bucket.trim().is_empty() {
            return Err(SyncError::InvalidConfig("S3 bucket cannot be empty".into()));
        }
        if region.trim().is_empty() {
            return Err(SyncError::InvalidConfig("S3 region cannot be empty".into()));
        }
        if access_key.trim().is_empty() || secret_key.trim().is_empty() {
            return Err(SyncError::InvalidConfig(
                "S3 access_key and secret_key are required".into(),
            ));
        }
        if object_key.trim().is_empty() {
            return Err(SyncError::InvalidConfig(
                "S3 object_key cannot be empty".into(),
            ));
        }

        let client = build_http_client()?;
        Ok(Self {
            endpoint,
            host_header,
            bucket: bucket.trim().to_string(),
            region: region.trim().to_string(),
            access_key,
            secret_key,
            object_key: object_key.trim().to_string(),
            client,
        })
    }

    /// Fetches the remote encrypted envelope via signed S3 `GET`. Returns `Ok(None)` on HTTP 404.
    pub async fn pull(&self) -> Result<Option<EncryptedEnvelope>, SyncError> {
        let signed = sign_s3_request(
            "GET",
            &self.host_header,
            &self.bucket,
            &self.object_key,
            &self.region,
            &self.access_key,
            &self.secret_key,
            b"",
            Utc::now(),
        );
        let url = format!("{}{}", self.endpoint, signed.canonical_uri);

        let resp = self
            .client
            .get(&url)
            .header(HOST, &signed.host)
            .header("x-amz-date", &signed.amz_date)
            .header("x-amz-content-sha256", &signed.payload_sha256)
            .header(AUTHORIZATION, &signed.authorization)
            .send()
            .await?;

        let status = resp.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            let body = resp.text().await.unwrap_or_default();
            return Err(SyncError::Auth(format!(
                "S3 GET rejected with HTTP {status}: {body}"
            )));
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(SyncError::Http(format!(
                "S3 GET failed with HTTP {status}: {body}"
            )));
        }

        let bytes = resp.bytes().await?;
        if bytes.is_empty() {
            return Ok(None);
        }
        let envelope: EncryptedEnvelope = serde_json::from_slice(&bytes)?;
        Ok(Some(envelope))
    }

    /// Uploads the encrypted envelope via signed S3 `PUT`.
    pub async fn push(&self, env: &EncryptedEnvelope) -> Result<(), SyncError> {
        let body = serde_json::to_vec(env)?;
        let signed = sign_s3_request(
            "PUT",
            &self.host_header,
            &self.bucket,
            &self.object_key,
            &self.region,
            &self.access_key,
            &self.secret_key,
            &body,
            Utc::now(),
        );
        let url = format!("{}{}", self.endpoint, signed.canonical_uri);

        let resp = self
            .client
            .put(&url)
            .header(HOST, &signed.host)
            .header(CONTENT_TYPE, "application/json")
            .header("x-amz-date", &signed.amz_date)
            .header("x-amz-content-sha256", &signed.payload_sha256)
            .header(AUTHORIZATION, &signed.authorization)
            .body(body)
            .send()
            .await?;

        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            let text = resp.text().await.unwrap_or_default();
            return Err(SyncError::Auth(format!(
                "S3 PUT rejected with HTTP {status}: {text}"
            )));
        }
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(SyncError::Http(format!(
                "S3 PUT failed with HTTP {status}: {text}"
            )));
        }

        Ok(())
    }
}
