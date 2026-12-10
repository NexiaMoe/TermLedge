use serde::Deserialize;
use std::time::Duration;

/// GitHub repository checked for new TermLedge releases.
pub const GITHUB_REPO: &str = "NexiaMoe/TermLedge";
/// Default GitHub Releases API endpoint for latest release metadata.
pub const GITHUB_LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/NexiaMoe/TermLedge/releases/latest";
/// Allowed release page URL prefix so external browser opens can never be redirected elsewhere.
pub const GITHUB_RELEASES_URL_PREFIX: &str = "https://github.com/NexiaMoe/TermLedge/releases/";
/// Fallback releases page URL if the API response omits `html_url`.
pub const GITHUB_RELEASES_URL: &str = "https://github.com/NexiaMoe/TermLedge/releases";
/// Compiled application version from `Cargo.toml`.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub release_url: String,
    pub update_available: bool,
}

#[derive(Debug, Deserialize)]
struct GithubReleaseResponse {
    tag_name: String,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

/// Parses a SemVer string like `"v0.2.1"` or `"0.2.1-beta.1"` into
/// `(major, minor, patch, is_prerelease)`.
#[must_use]
pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64, bool)> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    if trimmed.is_empty() {
        return None;
    }
    let without_build = trimmed.split('+').next().unwrap_or(trimmed);
    let (core, is_prerelease) = match without_build.split_once('-') {
        Some((c, _)) => (c, true),
        None => (without_build, false),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = match parts.next() {
        Some(p) => p.parse::<u64>().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, is_prerelease))
}

/// Returns `true` when `candidate` is strictly newer than `current`.
#[must_use]
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    let Some((c_maj, c_min, c_pat, c_pre)) = parse_semver(current) else {
        return false;
    };
    let Some((n_maj, n_min, n_pat, n_pre)) = parse_semver(candidate) else {
        return false;
    };
    match (n_maj, n_min, n_pat).cmp(&(c_maj, c_min, c_pat)) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        // Stable release (`false`) is newer than a pre-release (`true`) of the same version.
        std::cmp::Ordering::Equal => c_pre && !n_pre,
    }
}

/// Validates that a release URL points strictly to TermLedge's GitHub Releases over HTTPS.
#[must_use]
pub fn validate_release_url(url: Option<&str>) -> String {
    match url.map(str::trim) {
        Some(u) if u.starts_with(GITHUB_RELEASES_URL_PREFIX) => u.to_string(),
        _ => GITHUB_RELEASES_URL.to_string(),
    }
}

/// Queries GitHub's latest release API (or `api_url_override` in tests) and compares it against
/// [`CURRENT_VERSION`].
pub async fn check_github_release(api_url_override: Option<&str>) -> Result<UpdateInfo, String> {
    let url = api_url_override.unwrap_or(GITHUB_LATEST_RELEASE_API);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .user_agent(format!("TermLedge/{CURRENT_VERSION}"))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    let resp = client
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("Could not reach GitHub: {e}"))?;

    let status = resp.status();
    if status.as_u16() == 404 {
        // Repo has no published releases yet: treat cleanly as up to date.
        return Ok(UpdateInfo {
            current_version: CURRENT_VERSION.to_string(),
            latest_version: CURRENT_VERSION.to_string(),
            release_url: GITHUB_RELEASES_URL.to_string(),
            update_available: false,
        });
    }
    if !status.is_success() {
        return Err(format!("GitHub API returned HTTP {}", status.as_u16()));
    }

    let release: GithubReleaseResponse = resp
        .json()
        .await
        .map_err(|e| format!("Invalid GitHub release payload: {e}"))?;

    if release.draft || release.prerelease {
        return Ok(UpdateInfo {
            current_version: CURRENT_VERSION.to_string(),
            latest_version: CURRENT_VERSION.to_string(),
            release_url: GITHUB_RELEASES_URL.to_string(),
            update_available: false,
        });
    }

    let latest_clean = release
        .tag_name
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_string();
    if parse_semver(&latest_clean).is_none() {
        return Err(format!("Unrecognized release tag: {}", release.tag_name));
    }

    let update_available = is_newer_version(CURRENT_VERSION, &latest_clean);
    let release_url = validate_release_url(release.html_url.as_deref());

    Ok(UpdateInfo {
        current_version: CURRENT_VERSION.to_string(),
        latest_version: latest_clean,
        release_url,
        update_available,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn semver_parsing_and_comparison() {
        assert_eq!(parse_semver("0.1.0"), Some((0, 1, 0, false)));
        assert_eq!(parse_semver("v1.2.3"), Some((1, 2, 3, false)));
        assert_eq!(parse_semver("v0.2.0-rc.1"), Some((0, 2, 0, true)));
        assert_eq!(parse_semver("not-a-version"), None);

        assert!(is_newer_version("0.1.0", "0.1.1"));
        assert!(is_newer_version("0.1.0", "v0.2.0"));
        assert!(is_newer_version("0.1.0", "1.0.0"));
        assert!(is_newer_version("0.1.0-rc.1", "0.1.0"));
        assert!(!is_newer_version("0.1.0", "0.1.0"));
        assert!(!is_newer_version("0.2.0", "0.1.9"));
        assert!(!is_newer_version("0.1.0", "0.1.0-rc.1"));
    }

    #[test]
    fn release_url_validation_blocks_untrusted_redirects() {
        assert_eq!(
            validate_release_url(Some(
                "https://github.com/NexiaMoe/TermLedge/releases/tag/v0.2.0"
            )),
            "https://github.com/NexiaMoe/TermLedge/releases/tag/v0.2.0"
        );
        assert_eq!(
            validate_release_url(Some("https://evil.example.com/phish")),
            GITHUB_RELEASES_URL
        );
        assert_eq!(
            validate_release_url(Some("file:///etc/passwd")),
            GITHUB_RELEASES_URL
        );
        assert_eq!(validate_release_url(None), GITHUB_RELEASES_URL);
    }

    #[tokio::test]
    async fn github_release_checker_parses_mock_latest_release() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 2048];
            let _ = sock.read(&mut req_buf).await;
            let body = r#"{"tag_name":"v9.9.9","html_url":"https://github.com/NexiaMoe/TermLedge/releases/tag/v9.9.9","draft":false,"prerelease":false}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let info = check_github_release(Some(&format!("http://{addr}/releases/latest")))
            .await
            .unwrap();
        server.await.unwrap();

        assert!(info.update_available);
        assert_eq!(info.latest_version, "9.9.9");
        assert_eq!(
            info.release_url,
            "https://github.com/NexiaMoe/TermLedge/releases/tag/v9.9.9"
        );
    }
}
