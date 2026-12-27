//! Version-line limits for managed rendering. Native configurations use the
//! candidate's own checker and never pass through this renderer.
use crate::{dist::DistError, manifest::Manifest, KernelKind, KernelVersion};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum Compatibility {
    Supported,
    TooOld { minimum: (u64, u64) },
    TooNew { maximum: (u64, u64) },
}

const MINIMUM: (u64, u64) = (1, 12);
const MAXIMUM: (u64, u64) = (1, 14);

/// Matching a release line is necessary but cannot replace profile preflight.
#[must_use]
pub fn renderer_supports(kind: KernelKind, version: &KernelVersion) -> Compatibility {
    let (minimum, maximum) = match kind {
        KernelKind::Mihomo => return Compatibility::Supported,
        KernelKind::SingBox => (MINIMUM, MAXIMUM),
        KernelKind::Xray => ((26, 12), (26, 12)),
    };
    if version.line() < minimum {
        Compatibility::TooOld { minimum }
    } else if version.line() > maximum {
        Compatibility::TooNew { maximum }
    } else {
        Compatibility::Supported
    }
}

/// Discovery only. This is neither a download plan nor evidence that a build
/// was verified. The user can see an unsupported release without installing it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseHint {
    pub tag: String,
    pub compatibility: Compatibility,
    pub newer_than_pin: bool,
}

pub fn discovery_url(kind: KernelKind) -> Result<String, DistError> {
    let entry = Manifest::embedded()?
        .kernels
        .get(&kind)
        .ok_or(DistError::MissingAsset)?;
    Ok(format!("https://github.com/{}/releases/latest", entry.repo))
}

/// Accept a single canonical release location from the configured repository.
/// A shortened version, pre-release or a tag carrying build metadata is not a
/// stable release tag for either supported project.
pub fn discover(kind: KernelKind, location: &str) -> Result<ReleaseHint, DistError> {
    let entry = Manifest::embedded()?
        .kernels
        .get(&kind)
        .ok_or(DistError::MissingAsset)?;
    let prefix = format!("https://github.com/{}/releases/tag/", entry.repo);
    let tag = location
        .strip_prefix(&prefix)
        .filter(|tag| tag.len() <= 64)
        .ok_or(DistError::InvalidRelease)?;
    let version = KernelVersion::parse_token(tag).map_err(|_error| DistError::InvalidRelease)?;
    if !version.version.pre.is_empty()
        || !version.version.build.is_empty()
        || tag != format!("v{}", version.version)
    {
        return Err(DistError::InvalidRelease);
    }
    let pinned =
        KernelVersion::parse_token(&entry.version).map_err(|_error| DistError::InvalidRelease)?;
    Ok(ReleaseHint {
        tag: tag.to_owned(),
        compatibility: renderer_supports(kind, &version),
        newer_than_pin: version.cmp_precedence(&pinned).is_gt(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_lines_do_not_limit_identity() -> Result<(), crate::VersionError> {
        for (token, expected) in [
            ("1.11.99", Compatibility::TooOld { minimum: (1, 12) }),
            ("v1.12.0", Compatibility::Supported),
            ("1.14.10", Compatibility::Supported),
            ("1.15.0", Compatibility::TooNew { maximum: (1, 14) }),
            ("2.0.0", Compatibility::TooNew { maximum: (1, 14) }),
        ] {
            let version = KernelVersion::parse_token(token)?;
            assert_eq!(renderer_supports(KernelKind::SingBox, &version), expected);
            assert_eq!(
                renderer_supports(KernelKind::Mihomo, &version),
                Compatibility::Supported
            );
        }
        Ok(())
    }
    #[test]
    fn latest_is_display_only_and_strictly_scoped() -> Result<(), DistError> {
        let kind = KernelKind::SingBox;
        let base = "https://github.com/SagerNet/sing-box/releases/tag";
        assert_eq!(
            discovery_url(kind)?,
            "https://github.com/SagerNet/sing-box/releases/latest"
        );
        let future = discover(kind, &format!("{base}/v1.15.0"))?;
        assert!(future.newer_than_pin);
        assert_eq!(
            future.compatibility,
            Compatibility::TooNew { maximum: (1, 14) }
        );
        assert!(!discover(kind, &format!("{base}/v1.14.9"))?.newer_than_pin);
        assert!(discover(kind, &format!("{base}/v1.14.11"))?.newer_than_pin);
        for tag in [
            "1.14.0",
            "v1.14",
            "v1.14.0-rc.1",
            "v1.14.0+build",
            "v1.14.0 ",
            "v1.14.0/x",
            "v1.14.0?x",
            "v1.14.0#x",
            "v1.14.0%2Fz",
        ] {
            assert_eq!(
                discover(kind, &format!("{base}/{tag}")),
                Err(DistError::InvalidRelease)
            );
        }
        for wrong in [
            "http://github.com/SagerNet/sing-box",
            "https://example.org/SagerNet/sing-box",
            "https://github.com/SagerNet/other",
            "https://github.com/MetaCubeX/mihomo",
            "https://github.com@elsewhere.test/SagerNet/sing-box",
        ] {
            assert!(discover(kind, &format!("{wrong}/releases/tag/v1.14.11")).is_err());
        }
        Ok(())
    }
}
