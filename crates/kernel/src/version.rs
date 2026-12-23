//! Versions reported by kernels.

use serde::Serialize;

use crate::error::VersionError;

/// A kernel version, as far as Zephyr needs to reason about it.
///
/// mihomo prints `Mihomo Meta v1.19.35 linux arm64 ...`; sing-box prints
/// `sing-box version 1.14.10`. Only `major.minor.patch` take part in
/// capability decisions; the pre-release part is kept for display.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct KernelVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
    /// `alpha-xxxx`, `beta.4` and the like.
    pub pre: Option<String>,
    /// The version token exactly as the kernel printed it (`v1.19.35`).
    pub raw: String,
}

impl KernelVersion {
    /// The release line, `(major, minor)`.
    #[must_use]
    pub const fn line(&self) -> (u32, u32) {
        (self.major, self.minor)
    }

    /// Parse one version token such as `v1.19.35`, `1.14.10` or
    /// `v1.18.0-alpha.1`. A missing patch component reads as 0.
    pub fn parse_token(token: &str) -> Result<Self, VersionError> {
        let raw = token.trim();
        let bare = raw
            .strip_prefix('v')
            .or_else(|| raw.strip_prefix('V'))
            .unwrap_or(raw);
        let (numbers, pre) = match bare.split_once(['-', '+']) {
            Some((numbers, pre)) => (numbers, Some(pre.to_owned())),
            None => (bare, None),
        };
        let mut parts = numbers.split('.');
        let mut next = |required: bool| -> Result<u32, VersionError> {
            match parts.next() {
                Some(part) => part
                    .parse()
                    .ok()
                    .ok_or_else(|| VersionError::Unrecognized(raw.to_owned())),
                None if required => Err(VersionError::Unrecognized(raw.to_owned())),
                None => Ok(0),
            }
        };
        let major = next(true)?;
        let minor = next(true)?;
        let patch = next(false)?;
        if parts.next().is_some() {
            return Err(VersionError::Unrecognized(raw.to_owned()));
        }
        Ok(Self {
            major,
            minor,
            patch,
            pre: pre.filter(|p| !p.is_empty()),
            raw: raw.to_owned(),
        })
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
            parsed.map(|v| (v.line(), v.patch, v.pre)).ok(),
            Some(((1, 19), 35, None))
        );
        let alpha = KernelVersion::parse_token("v1.18.0-alpha.1");
        assert_eq!(
            alpha.as_ref().map(|v| v.pre.clone()).ok(),
            Some(Some("alpha.1".to_owned()))
        );
        assert_eq!(
            KernelVersion::parse_token("1.14").map(|v| v.patch).ok(),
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
    fn orders_by_numbers() {
        let parse = |token| KernelVersion::parse_token(token).ok();
        assert!(parse("v1.19.35") > parse("v1.19.4"));
        assert!(parse("v1.20.0") > parse("v1.19.35"));
    }
}
