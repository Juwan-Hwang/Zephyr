//! Compile-time distribution pins shared with the release workflows.
use crate::KernelKind;
use serde::Deserialize;
use std::{collections::BTreeMap, sync::OnceLock};

fn safe_component(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('.')
        && !value.ends_with('.')
        && !value.contains("..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'_' | b'-'))
}

fn safe_archive_path(path: &str) -> bool {
    path.split('/').all(safe_component)
}

fn safe_release_component(value: &str) -> bool {
    value.len() <= 64 && safe_component(value)
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct Sha256Hex(String);

impl TryFrom<String> for Sha256Hex {
    type Error = &'static str;
    fn try_from(mut value: String) -> Result<Self, Self::Error> {
        if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid SHA-256");
        }
        value.make_ascii_lowercase();
        Ok(Self(value))
    }
}

impl Sha256Hex {
    #[must_use]
    pub fn from_digest(digest: &str) -> Option<Self> {
        digest.strip_prefix("sha256:")?.to_owned().try_into().ok()
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssetSpec {
    pub name: String,
    pub sha256: Sha256Hex,
    pub size: Option<u64>,
    pub member: Option<String>,
    #[serde(default)]
    pub extra: Vec<String>,
    /// Installed basenames mapped to hashes of the uncompressed files.
    #[serde(default)]
    pub files: BTreeMap<String, Sha256Hex>,
}

impl AssetSpec {
    pub(crate) fn expanded(&self, version: &str) -> Result<Self, ManifestError> {
        let expand = |template: &str| template.replace("{ver}", version);
        let name = expand(&self.name);
        let member = self.member.as_deref().map(expand);
        let extra: Vec<_> = self.extra.iter().map(|path| expand(path)).collect();
        if !safe_component(&name)
            || !self.files.keys().all(|name| safe_component(name))
            || !member
                .iter()
                .chain(&extra)
                .all(|path| safe_archive_path(path))
        {
            return Err(ManifestError);
        }
        Ok(Self {
            name,
            member,
            extra,
            files: self.files.clone(),
            sha256: self.sha256.clone(),
            size: self.size,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeoSpec {
    pub source: String,
    pub files: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KernelEntry {
    pub version: String,
    /// Release tags may be prefixed while asset names omit that prefix.
    #[serde(default)]
    pub asset_version: Option<String>,
    pub repo: String,
    pub bundled: bool,
    pub assets: BTreeMap<String, AssetSpec>,
    pub geodata: Option<GeoSpec>,
}

#[derive(Debug, Deserialize)]
pub struct Manifest {
    pub schema: u32,
    #[serde(flatten)]
    pub kernels: BTreeMap<KernelKind, KernelEntry>,
}

#[derive(Debug, Clone, Copy, thiserror::Error, PartialEq, Eq)]
#[error("invalid embedded kernel manifest")]
pub struct ManifestError;

const PINS: &str = include_str!("../../../kernels.toml");

impl Manifest {
    fn parse(text: &str) -> Result<Self, ManifestError> {
        let manifest: Self = toml::from_str(text).map_err(|_error| ManifestError)?;
        let bundled = manifest
            .kernels
            .iter()
            .filter_map(|(&kind, entry)| entry.bundled.then_some(kind));
        if manifest.schema != 1 || !bundled.eq([KernelKind::Mihomo]) {
            return Err(ManifestError);
        }
        for (&kind, entry) in &manifest.kernels {
            if entry.repo.split_once('/').is_none_or(|(owner, repo)| {
                owner.is_empty()
                    || repo.is_empty()
                    || !owner
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                    || !repo
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            }) || !safe_release_component(&entry.version)
                || entry
                    .asset_version
                    .as_ref()
                    .is_some_and(|version| !safe_release_component(version))
                || entry.assets.is_empty()
                || entry.assets.values().any(|asset| {
                    // Xray puts the version only in the release URL. Existing
                    // families still require a versioned filename template.
                    (kind != KernelKind::Xray && !asset.name.contains("{ver}"))
                        || !matches!(asset.size, Some(1..))
                        || asset
                            .expanded(entry.asset_version.as_deref().unwrap_or(&entry.version))
                            .is_err()
                })
            {
                return Err(ManifestError);
            }
        }
        Ok(manifest)
    }

    pub fn embedded() -> Result<&'static Self, ManifestError> {
        static MANIFEST: OnceLock<Result<Manifest, ManifestError>> = OnceLock::new();
        MANIFEST
            .get_or_init(|| Self::parse(PINS))
            .as_ref()
            .map_err(|error| *error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_bundled_target_has_a_digest_and_size() -> Result<(), ManifestError> {
        let manifest = Manifest::embedded()?;
        let mihomo = manifest
            .kernels
            .get(&KernelKind::Mihomo)
            .ok_or(ManifestError)?;
        assert!(mihomo.bundled);
        for os in ["linux", "macos", "windows"] {
            for arch in ["x86_64", "x86_64-v3", "aarch64"] {
                let asset = mihomo
                    .assets
                    .get(&format!("{os}-{arch}"))
                    .ok_or(ManifestError)?;
                assert_eq!(asset.sha256.as_str().len(), 64);
                assert!(matches!(asset.size, Some(1..)));
                assert_eq!(asset.member.is_some(), os == "windows");
            }
        }
        Ok(())
    }

    #[test]
    fn rejects_incomplete_pins_or_extra_bundled_kernels() -> Result<(), ManifestError> {
        let (_, rest) = PINS.split_once("size = ").ok_or(ManifestError)?;
        let size = rest
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .ok_or(ManifestError)?;
        for broken in [
            PINS.replacen("sha256 = \"", "sha256 = \"x", 1),
            PINS.replacen(&format!("size = {size}"), "size = 0", 1),
            PINS.replacen(&format!(", size = {size}"), "", 1),
            PINS.replacen("bundled = true", "bundled = false", 1),
        ] {
            assert!(Manifest::parse(&broken).is_err());
        }
        let extra_bundled = PINS.replacen("bundled = false", "bundled = true", 1);
        assert!(toml::from_str::<toml::Value>(&extra_bundled).is_ok());
        assert!(Manifest::parse(&extra_bundled).is_err());
        Ok(())
    }

    #[test]
    fn accepts_verified_on_demand_extensions_and_rejects_unsafe_members() {
        assert!(Manifest::parse(PINS).is_ok());
        let extension = PINS.replace(
            "member = \"sing-box-{ver}-linux-arm64/sing-box\"",
            "member = \"sing-box/sing-box\"",
        );
        assert!(Manifest::parse(&extension).is_ok());
        let unsafe_member =
            extension.replace("member = \"sing-box/sing-box\"", "member = \"../sing-box\"");
        assert!(Manifest::parse(&unsafe_member).is_err());
    }

    #[test]
    fn release_versions_reject_url_delimiters() {
        for value in ["1.14.10#test", "1.14.10?test", "1.14:10", "../1.14.10"] {
            let invalid = PINS.replace(
                "asset_version = \"1.14.10\"",
                &format!("asset_version = \"{value}\""),
            );
            assert!(Manifest::parse(&invalid).is_err(), "accepted {value:?}");
        }
        let valid = PINS.replace("\"1.14.10\"", "\"1.14.10-rc.1+build_2\"");
        assert_ne!(valid, PINS);
        assert!(Manifest::parse(&valid).is_ok());
    }

    #[test]
    fn validates_expanded_filenames_and_members() {
        for (original, replacement) in [
            (
                "sing-box-{ver}-linux-arm64.tar.gz",
                "pkg-{ver}#fragment.tar.gz",
            ),
            ("linux-arm64/sing-box\"", "linux-arm64/{unknown}/sing-box\""),
            ("linux-arm64/libcronet.so", "linux-arm64/./libcronet.so"),
            ("asset_version = \"1.14.10\"", "asset_version = \"..\""),
        ] {
            let invalid = PINS.replacen(original, replacement, 1);
            assert_ne!(invalid, PINS);
            assert!(toml::from_str::<Manifest>(&invalid).is_ok());
            assert!(Manifest::parse(&invalid).is_err(), "accepted {replacement}");
        }
    }

    #[test]
    fn sing_box_pin_covers_supported_desktop_platforms_and_companions() -> Result<(), ManifestError>
    {
        let manifest = Manifest::embedded()?;
        let sing_box = manifest
            .kernels
            .get(&KernelKind::SingBox)
            .ok_or(ManifestError)?;
        assert_eq!(sing_box.version, "v1.14.10");
        assert_eq!(sing_box.asset_version.as_deref(), Some("1.14.10"));
        assert_eq!(sing_box.repo, "SagerNet/sing-box");
        assert!(!sing_box.bundled);
        for target in [
            "linux-x86_64",
            "linux-aarch64",
            "macos-x86_64",
            "macos-aarch64",
            "windows-x86_64",
            "windows-aarch64",
        ] {
            let asset = sing_box
                .assets
                .get(target)
                .ok_or(ManifestError)?
                .expanded("1.14.10")?;
            assert!(asset.size.is_some_and(|size| size > 0));
            assert_eq!(asset.sha256.as_str().len(), 64);
            assert!(asset
                .member
                .as_ref()
                .is_some_and(|member| safe_archive_path(member)));
            if target.starts_with("linux-") || target.starts_with("windows-") {
                assert_eq!(asset.extra.len(), 1);
                assert!(asset
                    .extra
                    .first()
                    .is_some_and(|path| safe_archive_path(path)));
                assert!(if target.starts_with("windows-") {
                    asset
                        .extra
                        .first()
                        .is_some_and(|path| path.ends_with("/libcronet.dll"))
                } else {
                    asset
                        .extra
                        .first()
                        .is_some_and(|path| path.ends_with("/libcronet.so"))
                });
            } else {
                assert!(asset.extra.is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn archive_paths_must_be_relative_normal_components() {
        for path in [
            "../kernel",
            "a/../kernel",
            "/kernel",
            "C:/kernel",
            "a\\kernel",
            "dir/file:stream",
            "dir/C:kernel",
            "",
        ] {
            assert!(!safe_archive_path(path), "accepted unsafe path {path:?}");
        }
        assert!(safe_archive_path("sing-box/sing-box"));
        assert!(safe_archive_path("share/geoip.db"));
    }
}
