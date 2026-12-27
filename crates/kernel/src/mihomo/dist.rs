//! Mihomo release naming and CPU-specific artifact selection.
use super::DESCRIPTOR;
use crate::dist::{ArchiveKind, Channel, DistError, GithubAsset, GithubRelease, InstallPlan};
use crate::manifest::{Manifest, ManifestError, Sha256Hex};
use crate::{KernelKind, KernelVersion, Mihomo, Platform};
use url::Url;

#[must_use]
pub fn release_api() -> String {
    format!(
        "https://api.github.com/repos/{}/releases/latest",
        DESCRIPTOR.source_repo
    )
}

#[must_use]
pub fn atom_feed() -> String {
    format!(
        "https://github.com/{}/releases.atom",
        DESCRIPTOR.source_repo
    )
}

#[must_use]
pub fn build_asset_download_url(version: &str, asset_name: &str) -> String {
    format!(
        "https://github.com/{}/releases/download/{version}/{asset_name}",
        DESCRIPTOR.source_repo
    )
}

/// Resolve the data file and its verification sidecar as a pair.
///
/// # Errors
/// Reject a missing, unlisted or unsupported geodata source or file.
pub fn geodata_urls(file: &str) -> Result<(String, String), ManifestError> {
    let spec = Manifest::embedded()?
        .kernels
        .get(&KernelKind::Mihomo)
        .and_then(|entry| entry.geodata.as_ref())
        .ok_or(ManifestError)?;
    if spec.source != "MetaCubeX/meta-rules-dat"
        || !matches!(file, "geoip.dat" | "geosite.dat" | "Country.mmdb")
        || !spec.files.iter().any(|name| name == file)
    {
        return Err(ManifestError);
    }
    let asset = format!(
        "https://github.com/{}/releases/latest/download/{file}",
        spec.source
    );
    let checksum = format!("{asset}.sha256sum");
    Ok((asset, checksum))
}

#[must_use]
pub fn validate_version_format(version: &str) -> bool {
    version.len() <= 64
        && version
            .strip_prefix('v')
            .is_some_and(|v| semver::Version::parse(v).is_ok())
}

/// Parse only canonical official URLs. Install additionally checks the complete
/// URL against the selected build, so the caller cannot choose a different CPU.
#[must_use]
pub fn parse_github_release_info(url: &str) -> Option<(&str, &str)> {
    let prefix = format!(
        "https://github.com/{}/releases/download/",
        DESCRIPTOR.source_repo
    );
    let (version, name) = url.strip_prefix(&prefix)?.split_once('/')?;
    (validate_version_format(version)
        && name.starts_with("mihomo-")
        && (name.ends_with(".zip") || name.ends_with(".gz"))
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_+".contains(&b)))
    .then_some((version, name))
}

fn asset_names(os: &str, arch: &str, v3: bool, tag: &str) -> impl Iterator<Item = String> {
    let extension = if os == "windows" { "zip" } else { "gz" };
    let prefix = format!("mihomo-{os}-{arch}");
    let suffix = format!("-{tag}.{extension}");
    let amd64 = arch == "amd64";
    [
        (amd64 && v3).then_some("-v3"),
        amd64.then_some("-compatible"),
        Some(""),
    ]
    .into_iter()
    .flatten()
    .map(move |variant| format!("{prefix}{variant}{suffix}"))
}

/// The Atom feed gives us a version for display. No such synthesized asset
/// is installable until a real release supplies its size and SHA-256.
pub fn construct_release_from_tag(tag: &str) -> Result<GithubRelease, String> {
    if !validate_version_format(tag) {
        return Err(DistError::InvalidRelease.to_string());
    }
    let (os, arch) = current_platform_tags()?;
    let assets = asset_names(os, arch, true, tag)
        .map(|name| GithubAsset {
            name,
            digest: None,
            size: None,
        })
        .collect();
    Ok(GithubRelease {
        tag_name: tag.to_owned(),
        assets,
        body: None,
    })
}

fn select_release_asset_inner<'a>(
    assets: &'a [GithubAsset],
    os: &str,
    arch: &str,
    v3: bool,
    tag: &str,
) -> Result<&'a GithubAsset, DistError> {
    for name in asset_names(os, arch, v3, tag) {
        let mut matching = assets.iter().filter(|asset| asset.name == name);
        if let Some(asset) = matching.next() {
            if matching.next().is_some() {
                return Err(DistError::MissingAsset);
            }
            return Ok(asset);
        }
    }
    Err(DistError::MissingAsset)
}

pub fn release_asset(release: &GithubRelease) -> Result<&GithubAsset, DistError> {
    let (os, arch) = current_platform_tags().map_err(|_error| DistError::MissingAsset)?;
    if !validate_version_format(&release.tag_name) {
        return Err(DistError::InvalidRelease);
    }
    select_release_asset_inner(&release.assets, os, arch, supports_v3(), &release.tag_name)
}

#[cfg(not(target_arch = "x86_64"))]
const fn supports_v3() -> bool {
    false
}

impl Mihomo {
    /// The full desktop bundle uses the baseline build even on v3 CPUs.
    /// A pinned upgrade may have replaced it with the optimized build.
    pub fn installed_plan(digest: &str) -> Result<InstallPlan, DistError> {
        let (os, arch) = current_platform_tags().map_err(|_error| DistError::MissingAsset)?;
        for v3 in [false, true] {
            if v3 && !supports_v3() {
                break;
            }
            let candidate = plan(Channel::Pinned, os, arch, v3)?;
            if candidate
                .files
                .get(candidate.install_name)
                .is_some_and(|pin| pin.as_str() == digest)
            {
                return Ok(candidate);
            }
        }
        Err(DistError::MissingAsset)
    }

    pub fn plan_install(channel: Channel<'_>) -> Result<InstallPlan, DistError> {
        let (os, arch) = current_platform_tags().map_err(|_error| DistError::MissingAsset)?;
        plan(channel, os, arch, supports_v3())
    }
}

fn plan(channel: Channel<'_>, os: &str, arch: &str, v3: bool) -> Result<InstallPlan, DistError> {
    let (tag, name, sha, size, member, files) = match channel {
        Channel::Pinned => {
            let entry = Manifest::embedded()?
                .kernels
                .get(&KernelKind::Mihomo)
                .ok_or(ManifestError)?;
            if entry.repo != DESCRIPTOR.source_repo {
                return Err(ManifestError.into());
            }
            let system = if os == "darwin" { "macos" } else { os };
            let cpu = match arch {
                "amd64" if v3 => "x86_64-v3",
                "amd64" => "x86_64",
                "arm64" => "aarch64",
                _ => return Err(DistError::MissingAsset),
            };
            let asset = entry
                .assets
                .get(&format!("{system}-{cpu}"))
                .ok_or(DistError::MissingAsset)?;
            let name = asset.name.replace("{ver}", &entry.version);
            if !asset_names(os, arch, v3, &entry.version).any(|candidate| candidate == name)
                || !asset.extra.is_empty()
            {
                return Err(ManifestError.into());
            }
            (
                entry.version.as_str(),
                name,
                Some(asset.sha256.clone()),
                asset.size,
                asset.member.clone(),
                asset.files.clone(),
            )
        }
        Channel::Latest(release) => {
            let tag = release.tag_name.as_str();
            let asset = select_release_asset_inner(&release.assets, os, arch, v3, tag)?;
            let sha = asset.digest.as_deref().and_then(Sha256Hex::from_digest);
            let member = asset
                .name
                .strip_suffix(&format!("-{tag}.zip"))
                .map(|stem| format!("{stem}.exe"));
            (
                tag,
                asset.name.clone(),
                sha,
                asset.size,
                member,
                std::collections::BTreeMap::new(),
            )
        }
    };
    if !validate_version_format(tag) {
        return Err(DistError::InvalidRelease);
    }
    let (platform, archive) = match os {
        "windows" => {
            if member
                .as_ref()
                .and_then(|m| m.strip_suffix(".exe"))
                .is_none_or(|stem| name != format!("{stem}-{tag}.zip"))
            {
                return Err(DistError::InvalidRelease);
            }
            (Platform::Windows, ArchiveKind::Zip)
        }
        "darwin" => (Platform::MacOs, ArchiveKind::Gz),
        _ => (Platform::Linux, ArchiveKind::Gz),
    };
    let install_name = DESCRIPTOR.primary_binary_name(platform);
    if matches!(channel, Channel::Pinned) && (files.len() != 1 || !files.contains_key(install_name))
    {
        return Err(ManifestError.into());
    }
    Ok(InstallPlan {
        kind: KernelKind::Mihomo,
        version: KernelVersion::parse_token(tag).map_err(|_error| DistError::InvalidRelease)?,
        url: Url::parse(&build_asset_download_url(tag, &name))
            .map_err(|_error| DistError::InvalidRelease)?,
        expected_sha256: sha.ok_or(DistError::MissingIntegrity)?,
        size: size.filter(|&n| n > 0).ok_or(DistError::MissingIntegrity)?,
        archive,
        member,
        extra: Vec::new(),
        companions: Vec::new(),
        files,
        install_name,
    })
}

fn current_platform_tags() -> Result<(&'static str, &'static str), String> {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let os_tag = match os {
        "windows" => "windows",
        "macos" => "darwin",
        "linux" => "linux",
        "freebsd" => "freebsd",
        "openbsd" => "openbsd",
        "netbsd" => "netbsd",
        "dragonfly" => "dragonfly",
        _ => return Err(format!("Unsupported OS: {os}")),
    };
    let arch_tag = match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        "arm" => "armv7",
        "mips" => "mips-softfloat",
        "mips64" => "mips64",
        "mips64el" => "mips64le",
        "mipsel" => "mipsle-hardfloat",
        "riscv64" => "riscv64",
        "s390x" => "s390x",
        "loongarch64" => "loongarch64",
        _ => return Err(format!("Unsupported ARCH: {arch}")),
    };
    Ok((os_tag, arch_tag))
}

/// Detect x86_64-v3 microarchitecture-level support at runtime.
///
/// The v3 feature set requires: AVX, AVX2, BMI1, BMI2, F16C, FMA,
/// LZCNT, MOVBE, OSXSAVE.  `is_x86_feature_detected!` checks both
/// CPUID flags *and* OS/hypervisor XSAVE enablement, so a bare-metal
/// CPU that supports AVX but runs under an OS that hasn't enabled
/// XSAVE will correctly return `false`.
#[cfg(target_arch = "x86_64")]
fn supports_v3() -> bool {
    std::is_x86_feature_detected!("avx")
        && std::is_x86_feature_detected!("avx2")
        && std::is_x86_feature_detected!("bmi1")
        && std::is_x86_feature_detected!("bmi2")
        && std::is_x86_feature_detected!("f16c")
        && std::is_x86_feature_detected!("fma")
        && std::is_x86_feature_detected!("lzcnt")
        && std::is_x86_feature_detected!("movbe")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn geodata_and_digest_share_one_declared_release() -> Result<(), ManifestError> {
        for file in ["geoip.dat", "geosite.dat", "Country.mmdb"] {
            let (asset, checksum) = geodata_urls(file)?;
            assert_eq!(
                asset,
                format!(
                    "https://github.com/MetaCubeX/meta-rules-dat/releases/latest/download/{file}"
                )
            );
            assert_eq!(checksum, format!("{asset}.sha256sum"));
        }
        for name in ["../geoip.dat", "geoip.dat?x", "", "geoip.dat.sha256sum"] {
            assert!(geodata_urls(name).is_err());
        }
        Ok(())
    }

    #[test]
    fn every_plan_has_a_matching_platform_and_archive() -> Result<(), DistError> {
        for os in ["darwin", "linux", "windows"] {
            for (arch, v3) in [("amd64", true), ("amd64", false), ("arm64", false)] {
                let p = plan(Channel::Pinned, os, arch, v3)?;
                let (tag, asset) =
                    parse_github_release_info(p.url.as_str()).ok_or(DistError::InvalidRelease)?;
                assert_eq!(tag, p.version.raw);
                assert!(asset.contains(&format!("-{os}-{arch}-")));
                assert_eq!(asset.contains("-v3-"), v3);
                assert_eq!(p.member.is_some(), os == "windows");
                assert!(p.size > 0);
                assert_eq!(p.files.len(), 1);
                assert!(p
                    .files
                    .get(p.install_name)
                    .is_some_and(|pin| pin != &p.expected_sha256));
            }
        }
        Ok(())
    }
    #[test]
    fn an_atom_hint_cannot_authorize_installation() -> Result<(), String> {
        let mut release = construct_release_from_tag("v1.19.35")?;
        assert_eq!(
            Mihomo::plan_install(Channel::Latest(&release)),
            Err(DistError::MissingIntegrity)
        );
        for asset in &mut release.assets {
            asset.digest = Some(format!("sha256:{}", "A".repeat(64)));
            asset.size = Some(42);
        }
        let p = Mihomo::plan_install(Channel::Latest(&release)).map_err(|e| e.to_string())?;
        assert_eq!(p.expected_sha256.as_str(), "a".repeat(64));
        assert_eq!(p.size, 42);
        assert!(p.files.is_empty());
        release.tag_name = "v1.19.36".into();
        assert_eq!(
            Mihomo::plan_install(Channel::Latest(&release)),
            Err(DistError::MissingAsset)
        );
        Ok(())
    }
    #[test]
    fn rejects_extra_path_segments_and_untrusted_origins() {
        let valid = build_asset_download_url("v1.2.3", "mihomo-linux-arm64-v1.2.3.gz");
        for bad in [
            format!("{valid}/payload.gz"),
            format!("{valid}?q=.gz"),
            valid.replace("github.com", "user@github.com"),
            valid.replace("linux", "%2e%2e"),
        ] {
            assert_eq!(parse_github_release_info(&bad), None);
        }
    }
    fn make_asset(name: &str) -> GithubAsset {
        GithubAsset {
            name: name.to_owned(),
            digest: None,
            size: None,
        }
    }

    /// Path 1: v3-capable CPU + v3 asset present → selects v3.
    #[test]
    fn test_select_asset_v3_on_v3_cpu() {
        let assets = vec![
            make_asset("mihomo-windows-amd64-v1.19.28.zip"),
            make_asset("mihomo-windows-amd64-compatible-v1.19.28.zip"),
            make_asset("mihomo-windows-amd64-v3-v1.19.28.zip"),
            make_asset("mihomo-windows-amd64-v3-go120-v1.19.28.zip"),
        ];
        let sel =
            select_release_asset_inner(&assets, "windows", "amd64", true, "v1.19.28").unwrap();
        assert_eq!(sel.name, "mihomo-windows-amd64-v3-v1.19.28.zip");
    }

    /// Path 2: non-v3 CPU → selects compatible.
    #[test]
    fn test_select_asset_compatible_on_old_cpu() {
        let assets = vec![
            make_asset("mihomo-windows-amd64-v1.19.28.zip"),
            make_asset("mihomo-windows-amd64-compatible-v1.19.28.zip"),
            make_asset("mihomo-windows-amd64-v3-v1.19.28.zip"),
        ];
        let sel =
            select_release_asset_inner(&assets, "windows", "amd64", false, "v1.19.28").unwrap();
        assert_eq!(sel.name, "mihomo-windows-amd64-compatible-v1.19.28.zip");
    }

    /// Path 3: ARM64 → selects plain arm64 asset (no variant logic).
    #[test]
    fn test_select_asset_arm64() {
        let assets = vec![
            make_asset("mihomo-linux-arm64-v1.19.28.gz"),
            make_asset("mihomo-windows-arm64-v1.19.28.zip"),
        ];
        let sel =
            select_release_asset_inner(&assets, "windows", "arm64", false, "v1.19.28").unwrap();
        assert_eq!(sel.name, "mihomo-windows-arm64-v1.19.28.zip");
    }

    /// Path 4: v3 CPU but v3 asset missing → falls back to compatible.
    #[test]
    fn test_select_asset_v3_missing_fallback() {
        let assets = vec![
            make_asset("mihomo-linux-amd64-v1.19.28.gz"),
            make_asset("mihomo-linux-amd64-compatible-v1.19.28.gz"),
            // No -v3- asset!
        ];
        let sel = select_release_asset_inner(&assets, "linux", "amd64", true, "v1.19.28").unwrap();
        assert_eq!(sel.name, "mihomo-linux-amd64-compatible-v1.19.28.gz");
    }

    /// Go-version variants (go120, go121, …) must never be selected.
    #[test]
    fn test_select_asset_excludes_go_variants() {
        let assets = vec![
            make_asset("mihomo-windows-amd64-v3-go120-v1.19.28.zip"),
            make_asset("mihomo-windows-amd64-v3-go124-v1.19.28.zip"),
            make_asset("mihomo-windows-amd64-compatible-v1.19.28.zip"),
        ];
        // v3 is "supported" but only go-variants exist → should fall back to compatible.
        let sel =
            select_release_asset_inner(&assets, "windows", "amd64", true, "v1.19.28").unwrap();
        assert_eq!(sel.name, "mihomo-windows-amd64-compatible-v1.19.28.zip");
    }

    /// No matching asset at all → error.
    #[test]
    fn test_select_asset_not_found() {
        let assets = vec![make_asset("mihomo-darwin-arm64-v1.19.28.gz")];
        let result = select_release_asset_inner(&assets, "windows", "amd64", true, "v1.19.28");
        assert!(result.is_err());
    }

    /// Branch 3 safety: non-v3 CPU, no compatible asset, v3 asset present →
    /// must select the plain asset, never the v3 asset (would cause SIGILL).
    #[test]
    fn test_select_asset_branch3_never_v3_on_old_cpu() {
        let assets = vec![
            make_asset("mihomo-windows-amd64-v3-v1.19.28.zip"),
            make_asset("mihomo-windows-amd64-v1.19.28.zip"),
        ];
        let sel =
            select_release_asset_inner(&assets, "windows", "amd64", false, "v1.19.28").unwrap();
        assert_eq!(sel.name, "mihomo-windows-amd64-v1.19.28.zip");
    }

    /// Branch 3 safety: v3 CPU but no v3/compatible assets, only plain →
    /// should select the plain asset.
    #[test]
    fn test_select_asset_branch3_plain_only() {
        let assets = vec![make_asset("mihomo-linux-amd64-v1.19.28.gz")];
        let sel = select_release_asset_inner(&assets, "linux", "amd64", true, "v1.19.28").unwrap();
        assert_eq!(sel.name, "mihomo-linux-amd64-v1.19.28.gz");
    }

    // ── construct_release_from_tag tests ──

    /// Constructing from a tag produces assets that `select_release_asset_inner` can resolve.
    #[test]
    fn test_construct_release_amd64_v3() {
        let release = construct_release_from_tag("v1.19.28").unwrap();
        assert_eq!(release.tag_name, "v1.19.28");
        let (os_tag, arch_tag) = current_platform_tags().unwrap();
        // v3/compatible variants are generated for all amd64 platforms
        // (Linux, Windows, macOS — verified against actual releases).
        if arch_tag == "amd64" {
            assert!(release.assets.len() >= 3); // v3 + compatible + plain
            let sel =
                select_release_asset_inner(&release.assets, os_tag, arch_tag, true, "v1.19.28")
                    .unwrap();
            assert!(sel.name.contains("-v3-"));
        }
    }

    #[test]
    fn test_validate_version_format_valid() {
        assert!(validate_version_format("v1.18.0"));
        assert!(validate_version_format("v0.0.1"));
        assert!(validate_version_format("v10.20.30"));
    }

    #[test]
    fn test_validate_version_format_invalid() {
        assert!(!validate_version_format("1.18.0")); // no v prefix
        assert!(!validate_version_format("v1.18")); // only 2 parts
        assert!(!validate_version_format("v1.18.0/../../../etc/passwd")); // path traversal
        assert!(!validate_version_format("v1.18.0;rm -rf /")); // injection
    }

    #[test]
    fn test_parse_github_release_info_https_enforced() {
        let https_url =
            "https://github.com/MetaCubeX/mihomo/releases/download/v1.18.0/mihomo-linux-amd64.gz";
        let info = parse_github_release_info(https_url).unwrap();
        assert_eq!(info, ("v1.18.0", "mihomo-linux-amd64.gz"));

        // Reject plaintext HTTP
        let http_url =
            "http://github.com/MetaCubeX/mihomo/releases/download/v1.18.0/mihomo-linux-amd64.gz";
        assert_eq!(parse_github_release_info(http_url), None);

        // Reject spoofed domain
        let spoofed_url = "https://evilgithub.com/MetaCubeX/mihomo/releases/download/v1.18.0/mihomo-linux-amd64.gz";
        assert_eq!(parse_github_release_info(spoofed_url), None);
    }

    #[test]
    fn test_build_asset_download_url() {
        let url = build_asset_download_url("v1.18.0", "mihomo-linux-amd64.gz");
        assert_eq!(
            url,
            "https://github.com/MetaCubeX/mihomo/releases/download/v1.18.0/mihomo-linux-amd64.gz"
        );
    }

    // -- Snapshot tests ----------------------------------------------------

    #[test]
    fn snapshot_build_asset_url_linux() {
        insta::assert_snapshot!(build_asset_download_url(
            "v1.18.0",
            "mihomo-linux-amd64-v1.18.0.gz"
        ));
    }

    #[test]
    fn snapshot_build_asset_url_windows() {
        insta::assert_snapshot!(build_asset_download_url(
            "v1.19.28",
            "mihomo-windows-amd64-v3-v1.19.28.zip"
        ));
    }

    #[test]
    fn snapshot_build_asset_url_arm64() {
        insta::assert_snapshot!(build_asset_download_url(
            "v1.20.1",
            "mihomo-darwin-arm64-v1.20.1.gz"
        ));
    }
}
