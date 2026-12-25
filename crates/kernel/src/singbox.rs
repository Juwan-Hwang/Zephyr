//! Facts advertised by a particular sing-box binary. These are build features,
//! not observations of a running controller or validation of a user's profile.

use crate::{BuildIdentity, KernelKind, KernelVersion, Platform};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Feature {
    ClashApi,
    NaiveOutbound,
    Quic,
    WireGuard,
    Utls,
    Gvisor,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildFeatures {
    pub identity: BuildIdentity,
    /// Absence of a Tags line means unknown, distinct from an empty set.
    pub advertised: Option<Vec<Feature>>,
}

impl BuildFeatures {
    /// Require the exact release (including build metadata) and Go target.
    /// Never retain raw version output or unrecognised tags in diagnostics.
    #[must_use]
    pub fn parse(stdout: &str, expected: &BuildIdentity, arch: &str) -> Option<Self> {
        if expected.kind != KernelKind::SingBox {
            return None;
        }
        let mut lines = stdout.lines();
        let version = lines.next()?.strip_prefix("sing-box version ")?;
        if KernelVersion::parse_token(version).ok()?.version != expected.version.version {
            return None;
        }
        let os = match expected.platform {
            Platform::Linux => "linux",
            Platform::MacOs => "darwin",
            Platform::Windows => "windows",
        };
        let cpu = match arch {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            _ => return None,
        };
        let target = format!("{os}/{cpu}");
        let mut matched_target = false;
        let mut advertised = None;
        for line in lines {
            if let Some(env) = line.strip_prefix("Environment: ") {
                if matched_target || env.split_ascii_whitespace().last()? != target {
                    return None;
                }
                matched_target = true;
            } else if let Some(tags) = line.strip_prefix("Tags:") {
                if advertised.is_some() {
                    return None;
                }
                let known = [
                    ("with_clash_api", Feature::ClashApi),
                    ("with_naive_outbound", Feature::NaiveOutbound),
                    ("with_quic", Feature::Quic),
                    ("with_wireguard", Feature::WireGuard),
                    ("with_utls", Feature::Utls),
                    ("with_gvisor", Feature::Gvisor),
                ];
                advertised = Some(
                    known
                        .into_iter()
                        .filter_map(|(name, feature)| {
                            tags.split(',')
                                .any(|tag| tag.trim() == name)
                                .then_some(feature)
                        })
                        .collect(),
                );
            } else if line.starts_with("sing-box version ") {
                return None;
            }
        }
        matched_target.then(|| Self {
            identity: expected.clone(),
            advertised,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    const HEADER: &str = "sing-box version 1.14.10\n\nEnvironment: go1.26.12 linux/arm64\n";

    fn identity() -> Result<BuildIdentity, Box<dyn Error>> {
        BuildIdentity::new(
            KernelKind::SingBox,
            KernelVersion::parse_token("v1.14.10")?,
            Platform::Linux,
            "a".repeat(64),
            "b".repeat(64),
        )
        .ok_or_else(|| "invalid test digest".into())
    }

    #[test]
    fn version_features_are_exact_and_allowlisted() -> Result<(), Box<dyn Error>> {
        let pin = identity()?;
        let parse = |text: &str| BuildFeatures::parse(text, &pin, "aarch64");
        let observed = parse(&format!(
            "{HEADER}Tags: with_quic,with_naive_outbound,without_clash_api,secret\n"
        ))
        .ok_or("missing facts")?;
        assert_eq!(
            observed.advertised,
            Some(vec![Feature::NaiveOutbound, Feature::Quic])
        );
        assert!(!serde_json::to_string(&observed)?.contains("secret"));
        assert_eq!(parse(HEADER).ok_or("unknown tags")?.advertised, None);
        assert_eq!(
            parse(&format!("{HEADER}Tags:"))
                .ok_or("empty tags")?
                .advertised,
            Some(vec![])
        );
        Ok(())
    }

    #[test]
    fn rejects_ambiguous_or_mismatched_executables() -> Result<(), Box<dyn Error>> {
        let pin = identity()?;
        for output in [
            HEADER.replace("sing-box", "mihomo"),
            HEADER.replace("1.14.10", "1.14.10+other"),
            HEADER.replace("1.14.10", "1.14.9"),
            HEADER.replace("linux", "windows"),
            HEADER.replace("arm64", "amd64"),
            format!("{HEADER}Tags: with_quic\nTags: with_clash_api"),
            format!("{HEADER}{HEADER}"),
            "sing-box version 1.14.10".to_owned(),
        ] {
            assert!(BuildFeatures::parse(&output, &pin, "aarch64").is_none());
        }
        Ok(())
    }
}
