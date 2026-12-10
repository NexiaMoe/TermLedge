use std::sync::{Arc, Mutex};
use std::time::Duration;
use termledge_core::model::{KnownHostEntry, ProxyConfig};
use termledge_core::store::Store;
use termledge_core::transport::{SessionEvent, SessionTransport};
use termledge_ssh::client::{SshConnectConfig, SshSession};
use termledge_ssh::dialer::parse_user_host_port;
use termledge_ssh::known_hosts::PendingHostKeyPrompt;
use tokio::sync::mpsc;

#[tokio::test]
#[ignore = "requires live SSH target via TERMLEDGE_TEST_SSH=user@host:port"]
async fn live_ssh_tofu_pty_and_os_detect() {
    let target = std::env::var("TERMLEDGE_TEST_SSH").expect("set TERMLEDGE_TEST_SSH=user@host");
    let default_user = std::env::var("USER").unwrap_or_else(|_| "root".into());
    let (user, host, port) = parse_user_host_port(&target, &default_user);

    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let cfg = SshConnectConfig {
        host_label: host.clone(),
        hostname: host.clone(),
        port,
        username: user,
        password: None,
        identity_file: None,
        key_passphrase: None,
        proxy: ProxyConfig::None,
        keepalive_secs: 15,
        cols: 80,
        rows: 24,
    };

    // First connection: must trigger TOFU host-key prompt.
    let (prompt_tx, mut prompt_rx) = mpsc::unbounded_channel::<PendingHostKeyPrompt>();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let prompt_task = tokio::spawn(async move {
        let p = prompt_rx.recv().await.expect("expected TOFU host key prompt");
        assert!(!p.request.changed, "first connect must not be flagged changed");
        assert!(p.request.fingerprint.starts_with("SHA256:"));
        let fp = p.request.fingerprint.clone();
        p.responder.send(true).unwrap();
        fp
    });

    let session = SshSession::connect(cfg.clone(), store.clone(), prompt_tx, event_tx)
        .await
        .expect("SSH connect should succeed");
    let fp = tokio::time::timeout(Duration::from_secs(5), prompt_task)
        .await
        .unwrap()
        .unwrap();
    println!("TOFU accepted fingerprint: {fp}");

    session.write(b"echo TERMLEDGE_LIVE_OK\r").unwrap();

    let mut saw_marker = false;
    let mut detected_os: Option<String> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < deadline && (!saw_marker || detected_os.is_none()) {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), event_rx.recv()).await
        {
            match ev {
                SessionEvent::Output(bytes) => {
                    if String::from_utf8_lossy(&bytes).contains("TERMLEDGE_LIVE_OK") {
                        saw_marker = true;
                    }
                }
                SessionEvent::OsDetected { os_id, pretty_name } => {
                    println!("Detected OS: {os_id} ({pretty_name:?})");
                    detected_os = Some(os_id);
                }
                _ => {}
            }
        }
    }
    session.close();
    assert!(saw_marker, "did not receive echoed PTY marker");
    assert!(detected_os.is_some(), "did not detect remote OS");

    // Second connection using the same Store: must trust without prompting.
    let (prompt_tx2, mut prompt_rx2) = mpsc::unbounded_channel();
    let (event_tx2, _event_rx2) = mpsc::unbounded_channel();
    let session2 = SshSession::connect(cfg.clone(), store.clone(), prompt_tx2, event_tx2)
        .await
        .expect("second SSH connect should trust cached host key");
    assert!(
        prompt_rx2.try_recv().is_err(),
        "second connect must not re-prompt for trusted host key"
    );
    session2.close();

    // Third connection after tampering stored fingerprint: must flag changed=true (MITM warning)
    // and abort connection when rejected.
    let bogus_fp = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    {
        let s = store.lock().unwrap();
        s.upsert_known_host(&KnownHostEntry {
            host_port: format!("{host}:{port}"),
            key_type: "ssh-ed25519".into(),
            fingerprint: bogus_fp.into(),
            first_seen_at: 1_700_000_000,
        })
        .unwrap();
    }
    let (prompt_tx3, mut prompt_rx3) = mpsc::unbounded_channel::<PendingHostKeyPrompt>();
    let (event_tx3, _event_rx3) = mpsc::unbounded_channel();
    let mitm_task = tokio::spawn(async move {
        let p = prompt_rx3
            .recv()
            .await
            .expect("expected MITM changed-key prompt");
        assert!(p.request.changed, "mismatched host key must set changed=true");
        assert_eq!(p.request.saved_fingerprint.as_deref(), Some(bogus_fp));
        p.responder.send(false).unwrap();
    });

    let rejected = SshSession::connect(cfg, store, prompt_tx3, event_tx3).await;
    assert!(
        rejected.is_err(),
        "rejecting a changed host key must abort the SSH connection"
    );
    tokio::time::timeout(Duration::from_secs(5), mitm_task)
        .await
        .unwrap()
        .unwrap();
}
