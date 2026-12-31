//! Updater pure functions and types — migrated from `src-tauri/src/updater.rs`.
//!
//! Only pure validation/selection functions and data types are migrated.
//! Network I/O (reqwest, download, extract) remains in src-tauri.

use crate::error::AppError;
use serde::{Deserialize, Serialize};

/// Trusted hosts for core updates - GitHub only for security
const TRUSTED_HOSTS: [&str; 3] = [
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
];

// ── Data types ────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct GithubRelease {
    pub tag_name: String,
    pub assets: Vec<GithubAsset>,
    pub body: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct GithubAsset {
    pub name: String,
    pub digest: Option<String>,
}

#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
#[derive(Serialize)]
pub struct ClientVersions {
    pub verge: String,
    pub mihomo_party: String,
    pub flclash: String,
}

#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
#[derive(Debug, Serialize)]
pub struct ClientUpdateInfo {
    pub version: String,
    pub download_url: String,
    pub release_notes: String,
    pub download_digest: Option<String>,
}

// ── Pure functions ────────────────────────────────────────────────────────

/// Strip a leading 'v' or 'V' prefix from a version tag.
#[must_use]
#[cfg_attr(feature = "uniffi", uniffi::export)]
pub fn strip_version_prefix(tag: &str) -> String {
    tag.strip_prefix('v')
        .or_else(|| tag.strip_prefix('V'))
        .unwrap_or(tag)
        .to_owned()
}

/// Check if a URL points to a trusted update host over HTTPS.
#[cfg_attr(feature = "uniffi", uniffi::export)]
#[must_use]
pub fn is_trusted_update_url(url: &str) -> bool {
    if let Ok(parsed) = url::Url::parse(url) {
        // Enforce HTTPS scheme to prevent MITM attacks on update downloads.
        if parsed.scheme() != "https" {
            return false;
        }
        if let Some(host) = parsed.host_str() {
            return TRUSTED_HOSTS.iter().any(|&h| {
                host == h
                    || host
                        .strip_suffix(h)
                        .is_some_and(|prefix| prefix.ends_with('.'))
            });
        }
    }
    false
}

/// Determine the expected asset extension for the current platform.
#[cfg_attr(feature = "uniffi", uniffi::export)]
#[must_use]
pub fn platform_asset_extensions() -> Vec<String> {
    if cfg!(target_os = "windows") {
        vec![".exe".to_owned(), ".msi".to_owned()]
    } else if cfg!(target_os = "macos") {
        vec![".dmg".to_owned()]
    } else {
        vec![".AppImage".to_owned(), ".deb".to_owned()]
    }
}

/// Select the best installer asset from a GitHub release for the current platform.
pub fn select_client_asset(assets: &[GithubAsset]) -> Result<&GithubAsset, AppError> {
    let extensions = platform_asset_extensions();
    let target_triple = format!(
        "{}-{}",
        if std::env::consts::OS == "macos" {
            "darwin"
        } else {
            std::env::consts::OS
        },
        if std::env::consts::ARCH == "x86_64" {
            "x86_64"
        } else if std::env::consts::ARCH == "aarch64" {
            "aarch64"
        } else {
            std::env::consts::ARCH
        }
    );

    // First pass: try to find an asset matching the target triple
    for asset in assets {
        let lower = asset.name.to_lowercase();
        if extensions.iter().any(|ext| lower.ends_with(ext)) && lower.contains(&target_triple) {
            return Ok(asset);
        }
    }

    // Second pass: any asset with a matching extension
    for asset in assets {
        let lower = asset.name.to_lowercase();
        if extensions.iter().any(|ext| lower.ends_with(ext)) {
            return Ok(asset);
        }
    }

    Err(AppError::ConfigError(
        "No suitable installer asset found for this platform".to_owned(),
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_lowercase_v() {
        assert_eq!(strip_version_prefix("v1.18.0"), "1.18.0");
    }

    #[test]
    fn test_strip_uppercase_v() {
        assert_eq!(strip_version_prefix("V1.18.0"), "1.18.0");
    }

    #[test]
    fn test_no_prefix() {
        assert_eq!(strip_version_prefix("1.18.0"), "1.18.0");
    }

    #[test]
    fn test_empty() {
        assert_eq!(strip_version_prefix(""), "");
    }

    #[test]
    fn test_only_v() {
        assert_eq!(strip_version_prefix("v"), "");
    }

    #[test]
    fn test_only_uppercase_v() {
        assert_eq!(strip_version_prefix("V"), "");
    }

    #[test]
    fn test_lowercase_v_priority_over_uppercase() {
        assert_eq!(strip_version_prefix("vV1.0"), "V1.0");
    }

    #[test]
    fn test_is_trusted_update_url_github() {
        assert!(is_trusted_update_url(
            "https://github.com/MetaCubeX/mihomo/releases/download/v1.18.0/mihomo-linux-amd64.gz"
        ));
        assert!(is_trusted_update_url(
            "https://api.github.com/repos/MetaCubeX/mihomo/releases/latest"
        ));
        assert!(is_trusted_update_url(
            "https://objects.githubusercontent.com/asset.zip"
        ));
        assert!(is_trusted_update_url("https://sub.github.com/test"));
    }

    #[test]
    fn test_is_trusted_update_url_rejects_insecure_or_spoofed() {
        // Enforce HTTPS: plaintext HTTP must be rejected
        assert!(!is_trusted_update_url("http://github.com/release.zip"));
        assert!(!is_trusted_update_url("http://api.github.com/test"));
        // Domain suffix attacks: must not match attacker domains ending with github.com
        assert!(!is_trusted_update_url("https://evilgithub.com/malware"));
        assert!(!is_trusted_update_url("https://not-github.com/malware"));
        assert!(!is_trusted_update_url(
            "https://fakegithubusercontent.com/x"
        ));
        // Untrusted hosts and invalid schemes
        assert!(!is_trusted_update_url("https://evil.com/malware"));
        assert!(!is_trusted_update_url("ftp://github.com/release.zip"));
        assert!(!is_trusted_update_url("file:///etc/passwd"));
        assert!(!is_trusted_update_url("javascript:alert(1)"));
    }
}
