use chrono::{DateTime, Utc};
use termledge_core::model::KnownHostEntry;
use tokio::sync::oneshot;

#[derive(Debug, Clone)]
pub struct HostKeyVerificationRequest {
    pub host_port: String,
    pub host_label: String,
    pub changed: bool,
    pub key_type: String,
    pub fingerprint: String,
    pub saved_key_type: Option<String>,
    pub saved_fingerprint: Option<String>,
    pub saved_on: Option<String>,
}

pub struct PendingHostKeyPrompt {
    pub request: HostKeyVerificationRequest,
    pub responder: oneshot::Sender<bool>,
}

pub enum KnownHostCheck {
    Trusted,
    NeedsApproval(HostKeyVerificationRequest),
}

pub fn check_known_host(
    existing: Option<&KnownHostEntry>,
    host_port: &str,
    host_label: &str,
    key_type: &str,
    fingerprint: &str,
) -> KnownHostCheck {
    match existing {
        Some(saved) if saved.fingerprint == fingerprint && saved.key_type == key_type => {
            KnownHostCheck::Trusted
        }
        Some(saved) => {
            let saved_on = DateTime::<Utc>::from_timestamp(saved.first_seen_at, 0)
                .map(|dt| dt.format("%b %-d, %Y").to_string());
            KnownHostCheck::NeedsApproval(HostKeyVerificationRequest {
                host_port: host_port.to_string(),
                host_label: host_label.to_string(),
                changed: true,
                key_type: key_type.to_string(),
                fingerprint: fingerprint.to_string(),
                saved_key_type: Some(saved.key_type.clone()),
                saved_fingerprint: Some(saved.fingerprint.clone()),
                saved_on,
            })
        }
        None => KnownHostCheck::NeedsApproval(HostKeyVerificationRequest {
            host_port: host_port.to_string(),
            host_label: host_label.to_string(),
            changed: false,
            key_type: key_type.to_string(),
            fingerprint: fingerprint.to_string(),
            saved_key_type: None,
            saved_fingerprint: None,
            saved_on: None,
        }),
    }
}
