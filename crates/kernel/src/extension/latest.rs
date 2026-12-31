//! Metadata comes only from the official release API. Mirrors supply bytes.
use super::{pinned_plan_for, DistError, InstallPlan, KernelKind, KernelVersion, Manifest, Url};
use crate::{
    compat::{discover, Compatibility},
    dist::GithubAsset,
    manifest::Sha256Hex,
};
use serde::Deserialize;

const MAX_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;

/// Require explicit publication status. A tag or Atom entry is insufficient.
#[derive(Deserialize)]
pub struct LatestRelease {
    tag_name: String,
    prerelease: bool,
    draft: bool,
    assets: Vec<GithubAsset>,
}

/// Immutable plan for this host. Individual file digests must be derived from
/// the verified archive stream, never from the destination directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatestPlan(InstallPlan);

impl LatestPlan {
    #[must_use]
    pub const fn artifact(&self) -> &InstallPlan {
        &self.0
    }
}

pub fn release_api(kind: KernelKind) -> Result<String, DistError> {
    let entry = Manifest::embedded()?
        .kernels
        .get(&kind)
        .ok_or(DistError::MissingAsset)?;
    if entry.bundled {
        return Err(DistError::InvalidRelease);
    }
    Ok(format!(
        "https://api.github.com/repos/{}/releases/latest",
        entry.repo
    ))
}

impl LatestRelease {
    pub fn plan(&self, kind: KernelKind, observed_tag: &str) -> Result<LatestPlan, DistError> {
        self.for_target(
            kind,
            observed_tag,
            std::env::consts::OS,
            std::env::consts::ARCH,
        )
    }

    fn for_target(
        &self,
        kind: KernelKind,
        observed_tag: &str,
        os: &str,
        arch: &str,
    ) -> Result<LatestPlan, DistError> {
        let entry = Manifest::embedded()?
            .kernels
            .get(&kind)
            .ok_or(DistError::MissingAsset)?;
        if self.draft || self.prerelease || entry.bundled || self.tag_name != observed_tag {
            return Err(DistError::InvalidRelease);
        }
        let location = format!(
            "https://github.com/{}/releases/tag/{observed_tag}",
            entry.repo
        );
        let hint = discover(kind, &location)?;
        if !hint.newer_than_pin || hint.compatibility != Compatibility::Supported {
            return Err(DistError::InvalidRelease);
        }
        let mut plan = pinned_plan_for(kind, os, arch)?;
        let version =
            KernelVersion::parse_token(observed_tag).map_err(|_err| DistError::InvalidRelease)?;
        let template = entry
            .assets
            .get(&format!("{os}-{arch}"))
            .ok_or(DistError::MissingAsset)?;
        let expanded = template.expanded(&version.version.to_string())?;
        let mut candidates = self
            .assets
            .iter()
            .filter(|asset| asset.name == expanded.name);
        let asset = candidates.next().ok_or(DistError::MissingAsset)?;
        if candidates.next().is_some() {
            return Err(DistError::MissingAsset);
        }
        plan.expected_sha256 = asset
            .digest
            .as_deref()
            .and_then(Sha256Hex::from_digest)
            .ok_or(DistError::MissingIntegrity)?;
        plan.size = asset
            .size
            .filter(|n| (1..=MAX_ARCHIVE_BYTES).contains(n))
            .ok_or(DistError::MissingIntegrity)?;
        plan.url = Url::parse(&format!(
            "https://github.com/{}/releases/download/{observed_tag}/{}",
            entry.repo, expanded.name
        ))
        .map_err(|_err| DistError::InvalidRelease)?;
        plan.version = version;
        plan.member = expanded.member;
        plan.companions = expanded.extra;
        plan.files.clear();
        Ok(LatestPlan(plan))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const KIND: KernelKind = KernelKind::SingBox;
    const TAG: &str = "v1.14.11";

    fn release() -> LatestRelease {
        LatestRelease {
            tag_name: TAG.into(),
            draft: false,
            prerelease: false,
            assets: vec![GithubAsset {
                name: "sing-box-1.14.11-linux-arm64.tar.gz".into(),
                size: Some(42),
                digest: Some(format!("sha256:{}", "B".repeat(64))),
            }],
        }
    }

    fn plan(value: &LatestRelease) -> Result<LatestPlan, DistError> {
        value.for_target(KIND, TAG, "linux", "aarch64")
    }

    #[test]
    fn latest_uses_exact_host_template_and_upstream_digest() -> Result<(), DistError> {
        assert_eq!(
            release_api(KIND)?,
            "https://api.github.com/repos/SagerNet/sing-box/releases/latest"
        );
        let latest = plan(&release())?;
        let artifact = latest.artifact();
        assert_eq!(artifact.expected_sha256.as_str(), "b".repeat(64));
        assert_eq!(artifact.size, 42);
        assert_eq!(artifact.url.as_str(), "https://github.com/SagerNet/sing-box/releases/download/v1.14.11/sing-box-1.14.11-linux-arm64.tar.gz");
        assert_eq!(
            artifact.member.as_deref(),
            Some("sing-box-1.14.11-linux-arm64/sing-box")
        );
        assert_eq!(
            artifact.companions,
            ["sing-box-1.14.11-linux-arm64/libcronet.so"]
        );
        assert!(artifact.files.is_empty());
        Ok(())
    }

    #[test]
    fn refuses_stale_incompatible_or_unpublished_release() {
        assert!(plan(&LatestRelease {
            draft: true,
            ..release()
        })
        .is_err());
        assert!(plan(&LatestRelease {
            prerelease: true,
            ..release()
        })
        .is_err());
        for tag in [
            "v1.14.9",
            "v1.14.10",
            "v1.15.0",
            "v1.14.11-rc.1",
            "v1.14.11?x",
        ] {
            let other = LatestRelease {
                tag_name: tag.into(),
                ..release()
            };
            assert_eq!(
                other.for_target(KIND, tag, "linux", "aarch64"),
                Err(DistError::InvalidRelease)
            );
            assert_eq!(plan(&other), Err(DistError::InvalidRelease));
        }
    }

    #[test]
    fn refuses_ambiguous_asset_or_missing_integrity() -> Result<(), DistError> {
        let mut value = release();
        let mut asset = value.assets.pop().ok_or(DistError::MissingAsset)?;
        assert_eq!(plan(&value), Err(DistError::MissingAsset));
        value.assets = vec![asset.clone(), asset.clone()];
        assert_eq!(plan(&value), Err(DistError::MissingAsset));
        for size in [None, Some(0), Some(MAX_ARCHIVE_BYTES + 1)] {
            value.assets = vec![GithubAsset {
                size,
                ..asset.clone()
            }];
            assert_eq!(plan(&value), Err(DistError::MissingIntegrity));
        }
        asset.digest = None;
        value.assets = vec![asset];
        assert_eq!(plan(&value), Err(DistError::MissingIntegrity));
        Ok(())
    }
}
