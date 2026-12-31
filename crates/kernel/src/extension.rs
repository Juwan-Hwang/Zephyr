//! Pinned and upstream on-demand kernel extension installation plans.
mod latest;
pub use latest::{release_api, LatestPlan, LatestRelease};

use crate::{
    dist::{ArchiveKind, DistError, InstallPlan},
    manifest::Manifest,
    KernelKind, KernelVersion,
};
use url::Url;

/// Resolve a pinned extension artifact for an explicit desktop target.
/// Callers still need to download and verify the returned bytes before install.
pub fn pinned_plan_for(kind: KernelKind, os: &str, arch: &str) -> Result<InstallPlan, DistError> {
    let entry = Manifest::embedded()?
        .kernels
        .get(&kind)
        .ok_or(DistError::MissingAsset)?;
    if entry.bundled {
        return Err(DistError::InvalidRelease);
    }
    let target_os = match os {
        "darwin" => "macos",
        other => other,
    };
    let target = format!("{target_os}-{arch}");
    let asset = entry.assets.get(&target).ok_or(DistError::MissingAsset)?;
    let asset_version = entry.asset_version.as_deref().unwrap_or(&entry.version);
    let expanded = asset.expanded(asset_version)?;
    let name = expanded.name;
    let archive = if name.ends_with(".zip") {
        ArchiveKind::Zip
    } else if name.ends_with(".tar.gz") {
        ArchiveKind::TarGz
    } else {
        return Err(DistError::InvalidRelease);
    };
    let install_name = match (kind, target_os) {
        (KernelKind::SingBox, "windows") => "sing-box.exe",
        (KernelKind::SingBox, _) => "sing-box",
        (KernelKind::Xray, "windows") => "xray.exe",
        (KernelKind::Xray, _) => "xray",
        _ => return Err(DistError::MissingAsset),
    };
    let mut names = std::collections::BTreeSet::from([install_name]);
    for companion in &expanded.extra {
        let basename = companion
            .rsplit('/')
            .next()
            .ok_or(DistError::InvalidRelease)?;
        if !names.insert(basename) {
            return Err(DistError::InvalidRelease);
        }
    }
    if expanded.member.is_none()
        || !names
            .into_iter()
            .eq(expanded.files.keys().map(String::as_str))
    {
        return Err(DistError::MissingIntegrity);
    }
    let version = KernelVersion::parse_token(&entry.version)
        .map_err(|_invalid_version| DistError::InvalidRelease)?;
    let url = Url::parse(&format!(
        "https://github.com/{}/releases/download/{}/{}",
        entry.repo, entry.version, name
    ))
    .map_err(|_invalid_url| DistError::InvalidRelease)?;
    Ok(InstallPlan {
        kind,
        version,
        url,
        expected_sha256: expanded.sha256,
        size: asset.size.ok_or(DistError::MissingIntegrity)?,
        archive,
        member: expanded.member,
        extra: Vec::new(),
        companions: expanded.extra,
        files: expanded.files,
        install_name,
    })
}

/// Resolve a pinned extension for the current build target.
pub fn pinned_plan(kind: KernelKind) -> Result<InstallPlan, DistError> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        value => value,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        _ => return Err(DistError::MissingAsset),
    };
    pinned_plan_for(kind, os, arch)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sing_box_plan_is_manifest_bound_for_all_desktops() -> Result<(), DistError> {
        for (os, arch, archive) in [
            ("linux", "x86_64", ArchiveKind::TarGz),
            ("linux", "aarch64", ArchiveKind::TarGz),
            ("darwin", "x86_64", ArchiveKind::TarGz),
            ("darwin", "aarch64", ArchiveKind::TarGz),
            ("windows", "x86_64", ArchiveKind::Zip),
            ("windows", "aarch64", ArchiveKind::Zip),
        ] {
            let plan = pinned_plan_for(KernelKind::SingBox, os, arch)?;
            assert_eq!(plan.archive, archive);
            assert_eq!(plan.kind, KernelKind::SingBox);
            let (name, member, companion) = match (os, arch) {
                ("linux", "x86_64") => (
                    "sing-box-1.14.10-linux-amd64.tar.gz",
                    "sing-box-1.14.10-linux-amd64/sing-box",
                    Some("sing-box-1.14.10-linux-amd64/libcronet.so"),
                ),
                ("linux", "aarch64") => (
                    "sing-box-1.14.10-linux-arm64.tar.gz",
                    "sing-box-1.14.10-linux-arm64/sing-box",
                    Some("sing-box-1.14.10-linux-arm64/libcronet.so"),
                ),
                ("darwin", "x86_64") => (
                    "sing-box-1.14.10-darwin-amd64.tar.gz",
                    "sing-box-1.14.10-darwin-amd64/sing-box",
                    None,
                ),
                ("darwin", "aarch64") => (
                    "sing-box-1.14.10-darwin-arm64.tar.gz",
                    "sing-box-1.14.10-darwin-arm64/sing-box",
                    None,
                ),
                ("windows", "x86_64") => (
                    "sing-box-1.14.10-windows-amd64.zip",
                    "sing-box-1.14.10-windows-amd64/sing-box.exe",
                    Some("sing-box-1.14.10-windows-amd64/libcronet.dll"),
                ),
                ("windows", "aarch64") => (
                    "sing-box-1.14.10-windows-arm64.zip",
                    "sing-box-1.14.10-windows-arm64/sing-box.exe",
                    Some("sing-box-1.14.10-windows-arm64/libcronet.dll"),
                ),
                _ => unreachable!(),
            };
            assert_eq!(
                plan.url.as_str(),
                format!("https://github.com/SagerNet/sing-box/releases/download/v1.14.10/{name}")
            );
            assert_eq!(plan.member.as_deref(), Some(member));
            assert_eq!(plan.expected_sha256.as_str().len(), 64);
            assert_eq!(
                plan.companions.as_slice(),
                companion.into_iter().collect::<Vec<_>>()
            );
        }
        Ok(())
    }
    #[test]
    fn mihomo_is_not_resolved_as_an_extension() {
        assert!(matches!(
            pinned_plan_for(KernelKind::Mihomo, "linux", "x86_64"),
            Err(DistError::InvalidRelease)
        ));
    }
}
