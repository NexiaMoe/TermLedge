use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use base64::{Engine as _, engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD}};
use chrono::{TimeZone, Utc};
use sha2::{Digest, Sha256};
use termledge_core::model::{EnvTag, Host, Protocol, ProxyConfig, Snippet, TunnelConfig, TunnelKind};
use termledge_sync::{
    ENVELOPE_VERSION, EncryptedEnvelope, KDF_ARGON2ID, KDF_RAW, SYNC_BUNDLE_VERSION, SyncBundle,
    SyncError, SyncKeyMaterial, SyncTargetConfig, decrypt_bundle, drive_file_name, encrypt_bundle,
    merge_bundles, run_loopback_pkce_flow, sign_s3_request, sync_workspace,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use zeroize::Zeroizing;

fn sample_host(id: &str, name: &str, hostname: &str, updated_at: i64) -> Host {
    Host {
        id: id.to_string(),
        workspace_id: "ws-work".to_string(),
        folder: Some("prod".to_string()),
        name: name.to_string(),
        protocol: Protocol::Ssh,
        hostname: hostname.to_string(),
        port: 22,
        username: "deploy".to_string(),
        identity_file: Some("~/.ssh/id_ed25519".to_string()),
        password: None,
        proxy: ProxyConfig::None,
        keepalive_secs: 30,
        serial: None,
        env_tag: EnvTag::Prod,
        os_id: Some("ubuntu".to_string()),
        os_pretty_name: Some("Ubuntu 24.04".to_string()),
        icon_override: None,
        last_remote_dir: None,
        last_local_dir: None,
        created_at: 1_700_000_000,
        updated_at,
    }
}

fn sample_tunnel(id: &str, host_id: &str, bind_port: u16) -> TunnelConfig {
    TunnelConfig {
        updated_at_us: 0,
        id: id.to_string(),
        host_id: host_id.to_string(),
        kind: TunnelKind::Local,
        bind_addr: "127.0.0.1".to_string(),
        bind_port,
        target_host: "127.0.0.1".to_string(),
        target_port: 5432,
        enabled: true,
    }
}

fn sample_snippet(id: &str, name: &str, body: &str) -> Snippet {
    Snippet {
        updated_at_us: 0,
        id: id.to_string(),
        workspace_id: Some("ws-work".to_string()),
        name: name.to_string(),
        body: body.to_string(),
    }
}

fn sample_bundle(updated_at: i64, hosts: Vec<Host>) -> SyncBundle {
    SyncBundle {
        version: SYNC_BUNDLE_VERSION,
        workspace_id: "ws-work".to_string(),
        updated_at,
        hosts,
        tunnels: Vec::new(),
        snippets: Vec::new(),
        deleted_host_ids: HashMap::new(),
        deleted_tunnel_ids: HashMap::new(),
        deleted_snippet_ids: HashMap::new(),
    }
}

// ---------------------------------------------------------------------------
// Minimal real HTTP/1.1 test server helper built on tokio::net::TcpListener
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct HttpRequest {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct HttpResponse {
    status: u16,
    reason: &'static str,
    content_type: &'static str,
    body: Vec<u8>,
}

impl HttpResponse {
    fn ok_json(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            reason: "OK",
            content_type: "application/json",
            body: body.into(),
        }
    }

    fn created_empty() -> Self {
        Self {
            status: 201,
            reason: "Created",
            content_type: "text/plain",
            body: Vec::new(),
        }
    }

    fn not_found() -> Self {
        Self {
            status: 404,
            reason: "Not Found",
            content_type: "text/plain",
            body: b"not found".to_vec(),
        }
    }

    fn unauthorized() -> Self {
        Self {
            status: 401,
            reason: "Unauthorized",
            content_type: "text/plain",
            body: b"unauthorized".to_vec(),
        }
    }

    fn bad_request(msg: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 400,
            reason: "Bad Request",
            content_type: "text/plain",
            body: msg.into(),
        }
    }
}

async fn read_http_request(stream: &mut TcpStream) -> Option<HttpRequest> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };

    let header_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = header_str.split("\r\n");
    let request_line = lines.next()?;
    let mut rl_parts = request_line.split_whitespace();
    let method = rl_parts.next()?.to_string();
    let target = rl_parts.next()?.to_string();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    let body_start = header_end + 4;
    let mut body = buf[body_start..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);

    Some(HttpRequest {
        method,
        target,
        headers,
        body,
    })
}

async fn spawn_http_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
where
    F: Fn(HttpRequest) -> HttpResponse + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let handler = Arc::new(handler);

    let join = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let h = Arc::clone(&handler);
            tokio::spawn(async move {
                if let Some(req) = read_http_request(&mut stream).await {
                    let resp = h(req);
                    let head = format!(
                        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp.status,
                        resp.reason,
                        resp.content_type,
                        resp.body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&resp.body).await;
                    let _ = stream.flush().await;
                    let _ = stream.shutdown().await;
                }
            });
        }
    });

    (format!("http://127.0.0.1:{}", addr.port()), join)
}

fn parse_query(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (url_decode(k), url_decode(v))
        })
        .collect()
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(val) = u8::from_str_radix(hex_str, 16)
            {
                out.push(val);
                i += 3;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// 1. Crypto + E2EE + LWW Merge Tests
// ---------------------------------------------------------------------------

#[test]
fn e2ee_passphrase_and_raw_key_roundtrip_and_tamper_detection() {
    let bundle = sample_bundle(
        1_700_000_500,
        vec![sample_host(
            "h-1",
            "Primary DB",
            "prod-db-secret.internal",
            1_700_000_500,
        )],
    );

    // Passphrase roundtrip (Argon2id + AES-256-GCM)
    let pass_key = SyncKeyMaterial::Passphrase(Zeroizing::new("correct-horse-battery".into()));
    let env1 = encrypt_bundle(&bundle, &pass_key).expect("encrypt with passphrase");
    let env2 = encrypt_bundle(&bundle, &pass_key).expect("encrypt again");
    assert_eq!(env1.version, ENVELOPE_VERSION);
    assert_eq!(env1.kdf, KDF_ARGON2ID);
    assert!(!env1.salt_b64.is_empty());
    assert_ne!(env1.nonce_b64, env2.nonce_b64);
    assert_ne!(env1.ciphertext_b64, env2.ciphertext_b64);

    let env_json = serde_json::to_string(&env1).unwrap();
    assert!(!env_json.contains("prod-db-secret"));
    assert!(!env_json.contains("Primary DB"));

    let decrypted = decrypt_bundle(&env1, &pass_key).expect("decrypt with passphrase");
    assert_eq!(decrypted.workspace_id, "ws-work");
    assert_eq!(decrypted.hosts.len(), 1);
    assert_eq!(decrypted.hosts[0].hostname, "prod-db-secret.internal");

    // Wrong passphrase fails authentication
    let wrong_pass = SyncKeyMaterial::Passphrase(Zeroizing::new("wrong-passphrase".into()));
    assert!(matches!(
        decrypt_bundle(&env1, &wrong_pass),
        Err(SyncError::Crypto(_))
    ));

    // Tampered ciphertext fails AES-GCM authentication
    let mut tampered = env1.clone();
    let mut ct_bytes = STANDARD.decode(&tampered.ciphertext_b64).unwrap();
    ct_bytes[0] ^= 0xFF;
    tampered.ciphertext_b64 = STANDARD.encode(ct_bytes);
    assert!(matches!(
        decrypt_bundle(&tampered, &pass_key),
        Err(SyncError::Crypto(_))
    ));

    // Raw 32-byte key roundtrip
    let raw_key = SyncKeyMaterial::RawKey(Zeroizing::new([0x5Au8; 32]));
    let raw_env = encrypt_bundle(&bundle, &raw_key).expect("encrypt with raw key");
    assert_eq!(raw_env.kdf, KDF_RAW);
    assert!(raw_env.salt_b64.is_empty());
    let raw_decrypted = decrypt_bundle(&raw_env, &raw_key).expect("decrypt with raw key");
    assert_eq!(raw_decrypted.hosts[0].id, "h-1");

    // Key material / KDF mismatch rejected
    assert!(matches!(
        decrypt_bundle(&raw_env, &pass_key),
        Err(SyncError::Crypto(_))
    ));
}

#[test]
fn legacy_bundles_without_edit_times_are_readable() {
    let mut bundle = sample_bundle(100, vec![sample_host("h", "host", "test", 90)]);
    bundle.tunnels.push(sample_tunnel("t", "h", 5432));
    bundle.snippets.push(sample_snippet("s", "name", "old"));
    let mut json = serde_json::to_value(&bundle).unwrap();
    for key in ["snippets", "tunnels"] {
        json[key][0]
            .as_object_mut()
            .unwrap()
            .remove("updated_at_us");
    }
    let old: SyncBundle = serde_json::from_value(json).unwrap();
    assert_eq!(old.snippets[0].updated_at_us, 0);
    assert_eq!(old.tunnels[0].updated_at_us, 0);
    bundle.snippets[0].updated_at_us = 1;
    bundle.snippets[0].body = "new".into();
    assert_eq!(merge_bundles(&bundle, &old).snippets[0].body, "new");
    assert_eq!(merge_bundles(&old, &bundle).snippets[0].body, "new");
}

#[test]
fn lww_and_tombstone_conflict_merge_is_deterministic() {
    let mut local = SyncBundle {
        version: SYNC_BUNDLE_VERSION,
        workspace_id: "ws-work".into(),
        updated_at: 200,
        hosts: vec![
            sample_host("h-shared", "Local Old Name", "old.local", 150),
            sample_host("h-local-only", "Local Box", "local.box", 180),
            sample_host("h-deleted-remote", "Stale Host", "stale.box", 120),
            sample_host("h-recreated", "Recreated Host", "new.box", 300),
        ],
        tunnels: vec![
            sample_tunnel("t-keep", "h-local-only", 15432),
            sample_tunnel("t-del", "h-local-only", 15433),
        ],
        snippets: vec![
            sample_snippet("s-local", "Disk Usage", "df -h"),
            sample_snippet("s-del", "Old Cmd", "uptime"),
        ],
        deleted_host_ids: HashMap::from([("h-tomb".into(), 100)]),
        deleted_tunnel_ids: HashMap::new(),
        deleted_snippet_ids: HashMap::new(),
    };
    local.deleted_host_ids.insert("h-recreated".into(), 250);

    let remote = SyncBundle {
        version: SYNC_BUNDLE_VERSION,
        workspace_id: "ws-work".into(),
        updated_at: 220,
        hosts: vec![
            sample_host("h-shared", "Remote Newer Name", "new.remote", 210),
            sample_host("h-remote-only", "Remote Box", "remote.box", 190),
        ],
        tunnels: vec![sample_tunnel("t-remote", "h-remote-only", 16432)],
        snippets: vec![sample_snippet("s-remote", "Tail Logs", "tail -f /var/log/syslog")],
        deleted_host_ids: HashMap::from([
            ("h-deleted-remote".into(), 200),
            ("h-tomb".into(), 175),
        ]),
        deleted_tunnel_ids: HashMap::from([("t-del".into(), 210)]),
        deleted_snippet_ids: HashMap::from([("s-del".into(), 215)]),
    };

    let merged = merge_bundles(&local, &remote);
    assert_eq!(merged.updated_at, 220);

    let host_ids: Vec<&str> = merged.hosts.iter().map(|h| h.id.as_str()).collect();
    assert_eq!(
        host_ids,
        vec!["h-local-only", "h-recreated", "h-remote-only", "h-shared"]
    );
    let shared = merged.hosts.iter().find(|h| h.id == "h-shared").unwrap();
    assert_eq!(shared.name, "Remote Newer Name");
    assert_eq!(shared.hostname, "new.remote");

    // Tombstone kept latest timestamp (175 > 100)
    assert_eq!(merged.deleted_host_ids.get("h-tomb"), Some(&175));
    assert_eq!(merged.deleted_host_ids.get("h-deleted-remote"), Some(&200));

    // Tunnels & snippets suppressed by tombstones
    let tunnel_ids: Vec<&str> = merged.tunnels.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(tunnel_ids, vec!["t-keep", "t-remote"]);

    let snippet_ids: Vec<&str> = merged.snippets.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(snippet_ids, vec!["s-local", "s-remote"]);
}

// ---------------------------------------------------------------------------
// 2. AWS SigV4 Deterministic Signing Unit Test
// ---------------------------------------------------------------------------

#[test]
fn aws_sigv4_signing_is_deterministic_and_matches_spec() {
    let ts = Utc.with_ymd_and_hms(2025, 1, 15, 12, 30, 0).unwrap();
    let payload = br#"{"version":1}"#;

    let signed_a = sign_s3_request(
        "PUT",
        "s3.us-east-1.amazonaws.com",
        "termledge-bucket",
        "workspaces/ws-work.enc.json",
        "us-east-1",
        "AKIAIOSFODNN7EXAMPLE",
        "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        payload,
        ts,
    );
    let signed_b = sign_s3_request(
        "PUT",
        "s3.us-east-1.amazonaws.com",
        "termledge-bucket",
        "workspaces/ws-work.enc.json",
        "us-east-1",
        "AKIAIOSFODNN7EXAMPLE",
        "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        payload,
        ts,
    );

    assert_eq!(signed_a, signed_b);
    assert_eq!(signed_a.amz_date, "20250115T123000Z");
    assert_eq!(signed_a.canonical_uri, "/termledge-bucket/workspaces/ws-work.enc.json");
    assert_eq!(signed_a.payload_sha256, hex::encode(Sha256::digest(payload)));
    assert!(signed_a.authorization.starts_with(
        "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20250115/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="
    ));

    let sig_hex = signed_a
        .authorization
        .rsplit("Signature=")
        .next()
        .unwrap();
    assert_eq!(sig_hex.len(), 64);
    assert!(sig_hex.chars().all(|c| c.is_ascii_hexdigit()));

    // Changing payload or secret key changes signature
    let signed_other_payload = sign_s3_request(
        "PUT",
        "s3.us-east-1.amazonaws.com",
        "termledge-bucket",
        "workspaces/ws-work.enc.json",
        "us-east-1",
        "AKIAIOSFODNN7EXAMPLE",
        "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        b"different",
        ts,
    );
    assert_ne!(signed_a.authorization, signed_other_payload.authorization);
}

// ---------------------------------------------------------------------------
// 3. Real Local HTTP Server Integration Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn webdav_e2ee_sync_never_exposes_plaintext_to_server() {
    let storage: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
    let expected_auth = format!("Basic {}", STANDARD.encode("alice:dav-secret"));

    let storage_srv = Arc::clone(&storage);
    let auth_srv = expected_auth.clone();
    let (base_url, server_handle) = spawn_http_server(move |req| {
        if req.headers.get("authorization").map(String::as_str) != Some(auth_srv.as_str()) {
            return HttpResponse::unauthorized();
        }
        match (req.method.as_str(), req.target.as_str()) {
            ("GET", "/dav/ws-work.enc.json") => match storage_srv.lock().unwrap().clone() {
                Some(bytes) => HttpResponse::ok_json(bytes),
                None => HttpResponse::not_found(),
            },
            ("PUT", "/dav/ws-work.enc.json") => {
                *storage_srv.lock().unwrap() = Some(req.body);
                HttpResponse::created_empty()
            }
            _ => HttpResponse::not_found(),
        }
    })
    .await;

    let config = SyncTargetConfig::WebDav {
        url: format!("{base_url}/dav/ws-work.enc.json"),
        username: "alice".into(),
        password: "dav-secret".into(),
    };
    let key = SyncKeyMaterial::passphrase("webdav-e2ee-passphrase");

    let local = sample_bundle(
        1000,
        vec![sample_host(
            "h-db",
            "Secret Prod DB",
            "prod-db-secret.corp.local",
            1000,
        )],
    );

    let outcome = sync_workspace(&local, &config, &key)
        .await
        .expect("webdav initial sync");
    assert!(!outcome.had_remote);
    assert_eq!(outcome.merged.hosts.len(), 1);

    // Inspect raw bytes stored on server: MUST be encrypted and contain no plaintext hostname!
    let raw_bytes = storage
        .lock()
        .unwrap()
        .clone()
        .expect("server stored envelope");
    let raw_text = String::from_utf8_lossy(&raw_bytes);
    assert!(
        !raw_text.contains("prod-db-secret"),
        "server body leaked plaintext hostname!"
    );
    assert!(
        !raw_text.contains("Secret Prod DB"),
        "server body leaked plaintext host name!"
    );
    let env: EncryptedEnvelope = serde_json::from_slice(&raw_bytes).expect("valid envelope json");
    assert_eq!(env.kdf, KDF_ARGON2ID);

    // Second device syncs and receives the host from Device 1
    let device2_local = sample_bundle(
        1050,
        vec![sample_host("h-bastion", "Bastion", "bastion.corp.local", 1050)],
    );
    let outcome2 = sync_workspace(&device2_local, &config, &key)
        .await
        .expect("webdav second device sync");
    assert!(outcome2.had_remote);
    assert_eq!(outcome2.merged.hosts.len(), 2);

    server_handle.abort();
}

#[tokio::test]
async fn rest_provider_verifies_bearer_auth_and_two_device_merge() {
    let storage: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
    let storage_srv = Arc::clone(&storage);
    let (base_url, server_handle) = spawn_http_server(move |req| {
        if req.headers.get("authorization").map(String::as_str) != Some("Bearer tok-super-secret") {
            return HttpResponse::unauthorized();
        }
        match (req.method.as_str(), req.target.as_str()) {
            ("GET", "/v1/sync/ws-work") => match storage_srv.lock().unwrap().clone() {
                Some(bytes) => HttpResponse::ok_json(bytes),
                None => HttpResponse::not_found(),
            },
            ("PUT", "/v1/sync/ws-work") => {
                *storage_srv.lock().unwrap() = Some(req.body);
                HttpResponse::ok_json(br#"{"ok":true}"#)
            }
            _ => HttpResponse::not_found(),
        }
    })
    .await;

    let key = SyncKeyMaterial::raw_key([0x33u8; 32]);

    // Wrong bearer token yields SyncError::Auth
    let bad_config = SyncTargetConfig::Rest {
        url: format!("{base_url}/v1/sync/ws-work"),
        bearer_token: "wrong-token".into(),
    };
    let dev_a = sample_bundle(
        100,
        vec![sample_host("h-a", "App A", "prod-db-secret.a.internal", 100)],
    );
    assert!(matches!(
        sync_workspace(&dev_a, &bad_config, &key).await,
        Err(SyncError::Auth(_))
    ));

    let config = SyncTargetConfig::Rest {
        url: format!("{base_url}/v1/sync/ws-work"),
        bearer_token: "tok-super-secret".into(),
    };

    // Device A initial push
    let mut dev_a = dev_a;
    dev_a
        .snippets
        .push(sample_snippet("s-a", "Restart", "systemctl restart app"));
    let out_a1 = sync_workspace(&dev_a, &config, &key)
        .await
        .expect("dev A push");
    assert!(!out_a1.had_remote);

    let saved = storage.lock().unwrap().clone();
    let mut divergent = dev_a.clone();
    divergent.snippets[0].body = "old local edit".into();
    assert!(matches!(
        sync_workspace(&divergent, &config, &key).await,
        Err(SyncError::Conflict(_))
    ));
    assert_eq!(*storage.lock().unwrap(), saved);

    // Device B has its own host + newer version of h-a + its own snippet
    let mut dev_b = sample_bundle(
        200,
        vec![
            sample_host("h-a", "App A Renamed", "app-a-v2.internal", 200),
            sample_host("h-b", "App B", "app-b.internal", 190),
        ],
    );
    dev_b
        .snippets
        .push(sample_snippet("s-b", "Journal", "journalctl -u app -f"));
    let out_b = sync_workspace(&dev_b, &config, &key)
        .await
        .expect("dev B merge");
    assert!(out_b.had_remote);
    assert_eq!(out_b.merged.hosts.len(), 2);
    assert_eq!(out_b.merged.snippets.len(), 2);
    assert_eq!(
        out_b.merged.hosts.iter().find(|h| h.id == "h-a").unwrap().name,
        "App A Renamed"
    );

    // Device A syncs again and gets Device B's updates
    let out_a2 = sync_workspace(&dev_a, &config, &key)
        .await
        .expect("dev A second sync");
    assert!(out_a2.had_remote);
    assert_eq!(out_a2.merged.hosts.len(), 2);
    assert_eq!(out_a2.merged.snippets.len(), 2);
    assert_eq!(
        out_a2
            .merged
            .hosts
            .iter()
            .find(|h| h.id == "h-a")
            .unwrap()
            .name,
        "App A Renamed"
    );

    server_handle.abort();
}

#[tokio::test]
async fn s3_provider_signs_requests_with_valid_sigv4_and_syncs_e2ee() {
    let storage: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
    let verified_requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let access_key = "TESTACCESSKEY";
    let secret_key = "TESTSECRETKEY/123456789";
    let region = "us-west-2";
    let bucket = "termledge-sync-bucket";
    let object_key = "vault/ws-work.enc.json";

    let storage_srv = Arc::clone(&storage);
    let verified_srv = Arc::clone(&verified_requests);

    let (base_url, server_handle) = spawn_http_server(move |req| {
        if req.target != format!("/{bucket}/{object_key}") {
            return HttpResponse::not_found();
        }
        let Some(host) = req.headers.get("host").cloned() else {
            return HttpResponse::bad_request("missing host");
        };
        let Some(amz_date) = req.headers.get("x-amz-date").cloned() else {
            return HttpResponse::bad_request("missing x-amz-date");
        };
        let Some(content_sha) = req.headers.get("x-amz-content-sha256").cloned() else {
            return HttpResponse::bad_request("missing x-amz-content-sha256");
        };
        let Some(auth) = req.headers.get("authorization").cloned() else {
            return HttpResponse::unauthorized();
        };

        // Verify payload SHA-256 digest
        let actual_sha = hex::encode(Sha256::digest(&req.body));
        if actual_sha != content_sha {
            return HttpResponse::bad_request("payload sha256 mismatch");
        }

        // Parse x-amz-date and independently verify AWS4-HMAC-SHA256 signature
        let naive = chrono::NaiveDateTime::parse_from_str(&amz_date, "%Y%m%dT%H%M%SZ")
            .expect("valid x-amz-date");
        let ts = Utc.from_utc_datetime(&naive);
        let expected = sign_s3_request(
            &req.method,
            &host,
            bucket,
            object_key,
            region,
            access_key,
            secret_key,
            &req.body,
            ts,
        );
        if auth != expected.authorization {
            return HttpResponse::unauthorized();
        }

        verified_srv.lock().unwrap().push(req.method.clone());

        match req.method.as_str() {
            "GET" => match storage_srv.lock().unwrap().clone() {
                Some(bytes) => HttpResponse::ok_json(bytes),
                None => HttpResponse::not_found(),
            },
            "PUT" => {
                *storage_srv.lock().unwrap() = Some(req.body);
                HttpResponse::ok_json(Vec::new())
            }
            _ => HttpResponse::bad_request("unsupported method"),
        }
    })
    .await;

    let config = SyncTargetConfig::S3 {
        endpoint: base_url.clone(),
        bucket: bucket.into(),
        region: region.into(),
        access_key: access_key.into(),
        secret_key: secret_key.into(),
        object_key: object_key.into(),
    };
    let key = SyncKeyMaterial::passphrase("s3-sync-pass");

    let local = sample_bundle(
        500,
        vec![sample_host("h-s3", "S3 Box", "prod-db-secret.s3.local", 500)],
    );
    let outcome = sync_workspace(&local, &config, &key)
        .await
        .expect("s3 sync");
    assert!(!outcome.had_remote);

    let stored = storage.lock().unwrap().clone().expect("s3 object stored");
    assert!(!String::from_utf8_lossy(&stored).contains("prod-db-secret"));

    // Second sync pulls and verifies GET + PUT signatures again
    let outcome2 = sync_workspace(&local, &config, &key)
        .await
        .expect("s3 second sync");
    assert!(outcome2.had_remote);
    assert_eq!(
        verified_requests.lock().unwrap().as_slice(),
        &["GET", "PUT", "GET", "PUT"]
    );

    server_handle.abort();
}

#[tokio::test]
async fn google_drive_pkce_loopback_and_encrypted_appdata_sync() {
    #[derive(Default)]
    struct MockDriveState {
        expected_challenge: Option<String>,
        file_id: Option<String>,
        file_name: Option<String>,
        file_content: Option<Vec<u8>>,
        created_via_post: usize,
        updated_via_patch: usize,
    }

    let state = Arc::new(Mutex::new(MockDriveState::default()));
    let state_srv = Arc::clone(&state);

    let (mock_base, server_handle) = spawn_http_server(move |req| {
        let (path, query) = req
            .target
            .split_once('?')
            .unwrap_or((req.target.as_str(), ""));

        // 1) OAuth2 Token Exchange endpoint
        if req.method == "POST" && path == "/oauth/token" {
            let form = parse_query(&String::from_utf8_lossy(&req.body));
            if form.get("grant_type").map(String::as_str) != Some("authorization_code")
                || form.get("code").map(String::as_str) != Some("auth-code-42")
                || form.get("client_id").map(String::as_str) != Some("termledge-desktop-client")
            {
                return HttpResponse::bad_request("invalid token exchange params");
            }
            let verifier = form.get("code_verifier").cloned().unwrap_or_default();
            let computed_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
            let st = state_srv.lock().unwrap();
            if st.expected_challenge.as_deref() != Some(computed_challenge.as_str()) {
                return HttpResponse::bad_request("PKCE code_verifier mismatch");
            }
            return HttpResponse::ok_json(
                serde_json::json!({
                    "access_token": "ya29.mock-access-token",
                    "refresh_token": "1//mock-refresh-token",
                    "expires_in": 3600
                })
                .to_string(),
            );
        }

        // All Drive endpoints require Bearer token
        if req.headers.get("authorization").map(String::as_str)
            != Some("Bearer ya29.mock-access-token")
        {
            return HttpResponse::unauthorized();
        }

        // 2) List appDataFolder files
        if req.method == "GET" && path == "/drive/v3/files" {
            let params = parse_query(query);
            if params.get("spaces").map(String::as_str) != Some("appDataFolder") {
                return HttpResponse::bad_request("expected appDataFolder space");
            }
            let st = state_srv.lock().unwrap();
            let files = match (&st.file_id, &st.file_name) {
                (Some(id), Some(name)) => serde_json::json!([{ "id": id, "name": name }]),
                _ => serde_json::json!([]),
            };
            return HttpResponse::ok_json(serde_json::json!({ "files": files }).to_string());
        }

        // 3) Download file media
        if req.method == "GET" && path.starts_with("/drive/v3/files/") {
            let file_id = path.trim_start_matches("/drive/v3/files/");
            let params = parse_query(query);
            if params.get("alt").map(String::as_str) != Some("media") {
                return HttpResponse::bad_request("expected alt=media");
            }
            let st = state_srv.lock().unwrap();
            if st.file_id.as_deref() == Some(file_id)
                && let Some(ref content) = st.file_content
            {
                return HttpResponse::ok_json(content.clone());
            }
            return HttpResponse::not_found();
        }

        // 4) Multipart create or patch
        if (req.method == "POST" && path == "/upload/drive/v3/files")
            || (req.method == "PATCH" && path.starts_with("/upload/drive/v3/files/"))
        {
            let ct = req.headers.get("content-type").cloned().unwrap_or_default();
            let boundary = ct
                .split("boundary=")
                .nth(1)
                .unwrap_or("")
                .trim()
                .to_string();
            if boundary.is_empty() {
                return HttpResponse::bad_request("missing multipart boundary");
            }

            let raw = String::from_utf8_lossy(&req.body);
            let delimiter = format!("--{boundary}");
            let parts: Vec<&str> = raw
                .split(&delimiter)
                .filter(|p| !p.trim().is_empty() && !p.trim_start().starts_with("--"))
                .collect();
            if parts.len() < 2 {
                return HttpResponse::bad_request("expected 2 multipart sections");
            }
            let meta_body = parts[0]
                .split_once("\r\n\r\n")
                .map(|(_, b)| b.trim())
                .unwrap_or("");
            let media_body = parts[1]
                .split_once("\r\n\r\n")
                .map(|(_, b)| b.trim())
                .unwrap_or("");

            let meta: serde_json::Value =
                serde_json::from_str(meta_body).unwrap_or(serde_json::Value::Null);
            let file_name = meta["name"].as_str().unwrap_or("").to_string();

            let mut st = state_srv.lock().unwrap();
            let id = if req.method == "POST" {
                st.created_via_post += 1;
                let new_id = "gdrive-file-001".to_string();
                st.file_id = Some(new_id.clone());
                st.file_name = Some(file_name);
                new_id
            } else {
                st.updated_via_patch += 1;
                path.trim_start_matches("/upload/drive/v3/files/").to_string()
            };
            st.file_content = Some(media_body.as_bytes().to_vec());

            return HttpResponse::ok_json(serde_json::json!({ "id": id }).to_string());
        }

        HttpResponse::not_found()
    })
    .await;

    // Step A: Run full OAuth2 PKCE loopback flow
    let token_endpoint = format!("{mock_base}/oauth/token");
    let (auth_url, pkce_handle) = run_loopback_pkce_flow(
        "termledge-desktop-client",
        false,
        None,
        Some(&token_endpoint),
    )
    .await
    .expect("start loopback pkce flow");

    let (_, auth_query) = auth_url.split_once('?').expect("auth_url has query");
    let auth_params = parse_query(auth_query);
    let redirect_uri = auth_params.get("redirect_uri").expect("redirect_uri");
    let oauth_state = auth_params.get("state").expect("state");
    let code_challenge = auth_params.get("code_challenge").expect("code_challenge");
    assert_eq!(
        auth_params.get("scope").map(String::as_str),
        Some("https://www.googleapis.com/auth/drive.appdata")
    );
    assert_eq!(
        auth_params.get("code_challenge_method").map(String::as_str),
        Some("S256")
    );

    // Record expected PKCE challenge on mock token server
    state.lock().unwrap().expected_challenge = Some(code_challenge.clone());

    // Simulate browser hitting the loopback callback URL
    let callback_url = format!("{redirect_uri}?code=auth-code-42&state={oauth_state}");
    let cb_resp = reqwest::get(&callback_url)
        .await
        .expect("hit loopback callback");
    assert_eq!(cb_resp.status(), reqwest::StatusCode::OK);
    let cb_html = cb_resp.text().await.expect("callback html");
    assert!(cb_html.contains("TermLedge connected — you can close this tab"));

    let tokens = pkce_handle
        .await
        .expect("pkce task join")
        .expect("pkce token exchange");
    assert_eq!(tokens.access_token, "ya29.mock-access-token");
    assert_eq!(
        tokens.refresh_token.as_deref(),
        Some("1//mock-refresh-token")
    );

    // Step B: Device 1 syncs encrypted workspace to appDataFolder
    let config_dev1 = SyncTargetConfig::GoogleDrive {
        client_id: "termledge-desktop-client".into(),
        access_token: Some(tokens.access_token.clone()),
        refresh_token: tokens.refresh_token.clone(),
        file_id: None,
        api_base_url: Some(mock_base.clone()),
        token_endpoint: Some(token_endpoint.clone()),
    };
    let key = SyncKeyMaterial::passphrase("gdrive-e2ee-secret");

    let dev1 = sample_bundle(
        300,
        vec![sample_host(
            "h-gd-1",
            "GDrive Prod",
            "prod-db-secret.gdrive.internal",
            300,
        )],
    );
    let out1 = sync_workspace(&dev1, &config_dev1, &key)
        .await
        .expect("gdrive device 1 sync");
    assert!(!out1.had_remote);

    match &out1.updated_config {
        SyncTargetConfig::GoogleDrive { file_id, .. } => {
            assert_eq!(file_id.as_deref(), Some("gdrive-file-001"));
        }
        other => panic!("expected GoogleDrive updated_config, got {other:?}"),
    }

    // Verify encrypted payload & filename on mock Drive server
    {
        let st = state.lock().unwrap();
        assert_eq!(st.created_via_post, 1);
        assert_eq!(st.updated_via_patch, 0);
        assert_eq!(
            st.file_name.as_deref(),
            Some(drive_file_name("ws-work").as_str())
        );
        let stored = st.file_content.as_ref().expect("stored encrypted envelope");
        assert!(!String::from_utf8_lossy(stored).contains("prod-db-secret"));
    }

    // Step C: Device 2 (no cached file_id) discovers file in appDataFolder, pulls, merges, patches
    let config_dev2 = SyncTargetConfig::GoogleDrive {
        client_id: "termledge-desktop-client".into(),
        access_token: Some(tokens.access_token),
        refresh_token: tokens.refresh_token,
        file_id: None,
        api_base_url: Some(mock_base),
        token_endpoint: Some(token_endpoint),
    };
    let dev2 = sample_bundle(
        400,
        vec![sample_host(
            "h-gd-2",
            "GDrive Staging",
            "staging.gdrive.internal",
            400,
        )],
    );
    let out2 = sync_workspace(&dev2, &config_dev2, &key)
        .await
        .expect("gdrive device 2 sync");
    assert!(out2.had_remote);
    assert_eq!(out2.merged.hosts.len(), 2);
    assert_eq!(state.lock().unwrap().updated_via_patch, 1);

    server_handle.abort();
}
