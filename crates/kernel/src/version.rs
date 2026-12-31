//! Versions reported by kernels.

use serde::{Deserialize, Serialize};

use crate::error::VersionError;

/// A kernel version, as far as Zephyr needs to reason about it.
///
/// mihomo prints `Mihomo Meta v1.19.35 linux arm64 ...`; sing-box prints
/// `sing-box version 1.14.10`. Only `major.minor.patch` take part in
/// capability decisions; the pre-release part is kept for display.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KernelVersion {
    /// Parsed components. Build metadata is display-only for update decisions.
    pub version: semver::Version,
    /// The version token exactly as the kernel printed it (`v1.19.35`).
    pub raw: String,
}

impl KernelVersion {
    /// The release line, `(major, minor)`.
    #[must_use]
    pub const fn line(&self) -> (u64, u64) {
        (self.version.major, self.version.minor)
    }

    /// Parse one version token such as `v1.19.35`, `1.14.10` or
    /// `v1.18.0-alpha.1`. A missing patch component reads as 0.
    pub fn parse_token(token: &str) -> Result<Self, VersionError> {
        let raw = token.trim();
        let bare = raw
            .strip_prefix('v')
            .or_else(|| raw.strip_prefix('V'))
            .unwrap_or(raw);
        let end = bare.find(['-', '+']).unwrap_or(bare.len());
        let (numbers, suffix) = bare.split_at(end);
        let normalized;
        let token = if numbers.split('.').count() == 2 {
            normalized = format!("{numbers}.0{suffix}");
            &normalized
        } else {
            bare
        };
        let version = semver::Version::parse(token)
            .map_err(|_invalid_version| VersionError::Unrecognized(raw.to_owned()))?;
        Ok(Self {
            version,
            raw: raw.to_owned(),
        })
    }

    /// Compare update precedence independently of spelling and build metadata.
    #[must_use]
    pub fn cmp_precedence(&self, other: &Self) -> std::cmp::Ordering {
        self.version.cmp_precedence(&other.version)
    }
}

impl std::fmt::Display for KernelVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_release_and_prerelease_tokens() {
        let parsed = KernelVersion::parse_token("v1.19.35");
        assert_eq!(
            parsed
                .map(|v| (v.line(), v.version.patch, v.version.pre.is_empty()))
                .ok(),
            Some(((1, 19), 35, true))
        );
        let alpha = KernelVersion::parse_token("v1.18.0-alpha.1");
        assert_eq!(
            alpha.as_ref().map(|v| v.version.pre.as_str()).ok(),
            Some("alpha.1")
        );
        assert_eq!(
            KernelVersion::parse_token("1.14")
                .map(|v| v.version.patch)
                .ok(),
            Some(0)
        );
        assert_eq!(
            KernelVersion::parse_token("1.14.10")
                .map(|v| v.to_string())
                .ok(),
            Some("1.14.10".to_owned())
        );
    }

    #[test]
    fn rejects_garbage() {
        for bad in ["", "v", "alpha", "1", "1.x.3", "1.2.3.4"] {
            assert!(KernelVersion::parse_token(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn compares_release_precedence() -> Result<(), VersionError> {
        use std::cmp::Ordering::{Equal, Greater};
        for (left, right, expected) in [
            ("v1.19.35", "1.19.4", Greater),
            ("1.20.0", "1.19.35", Greater),
            ("1.2.3", "v1.2.3-rc.1", Greater),
            ("1.2.3-rc.10", "1.2.3-rc.2", Greater),
            ("v1.2+build", "1.2.0+other", Equal),
        ] {
            let a = KernelVersion::parse_token(left)?;
            let b = KernelVersion::parse_token(right)?;
            assert_eq!(a.cmp_precedence(&b), expected);
        }
        Ok(())
    }
}
