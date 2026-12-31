//! Build and profile evidence kept separate from installation state.
use crate::{KernelKind, KernelVersion, Platform};
use serde::{Deserialize, Serialize};

/// Platform authorization is separate from installation and profile validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum AuthorizationEvidence {
    Unknown,
    NotRequired,
    Granted {
        platform: Platform,
        executable_sha256: String,
        checked_at_unix_ms: u64,
    },
}

impl AuthorizationEvidence {
    #[must_use]
    pub fn matches_build(&self, build: &BuildIdentity) -> bool {
        match self {
            Self::Unknown => false,
            Self::NotRequired => true,
            Self::Granted {
                platform,
                executable_sha256,
                ..
            } => {
                *platform == build.platform
                    && executable_sha256.eq_ignore_ascii_case(&build.executable_sha256)
                    && valid_sha256(executable_sha256)
            }
        }
    }
}

/// Identity of the complete build whose capabilities were measured.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BuildIdentity {
    pub kind: KernelKind,
    pub version: KernelVersion,
    pub platform: Platform,
    /// Lowercase SHA-256 of the installed executable bytes.
    pub executable_sha256: String,
    /// Trusted archive digest. A companion-only update invalidates the build.
    pub archive_sha256: String,
}

/// One non-executable file that belongs to an installed kernel build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompanionFile {
    /// Relative path inside the build directory, using `/` separators.
    pub path: String,
    pub sha256: String,
}

/// Evidence that a complete build is present on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledBuild {
    pub identity: BuildIdentity,
    /// Companion paths declared by the verified install plan.
    pub expected_companions: Vec<String>,
    /// Companion files found and hashed after installation.
    pub companions: Vec<CompanionFile>,
    pub installed_at_unix_ms: u64,
}

impl InstalledBuild {
    #[must_use]
    pub fn has_valid_file_set(&self) -> bool {
        let expected: std::collections::BTreeSet<_> = self.expected_companions.iter().collect();
        let mut observed = std::collections::BTreeSet::new();
        self.identity.valid()
            && self
                .expected_companions
                .iter()
                .all(|path| safe_relative_path(path))
            && expected.len() == self.expected_companions.len()
            && self.companions.iter().all(|file| {
                safe_relative_path(&file.path)
                    && valid_sha256(&file.sha256)
                    && observed.insert(&file.path)
            })
            && observed.len() == self.companions.len()
            && observed == expected
    }
}

impl BuildIdentity {
    pub(crate) fn valid(&self) -> bool {
        valid_sha256(&self.executable_sha256) && valid_sha256(&self.archive_sha256)
    }

    /// Reject malformed digests instead of allowing an unbound capability fact.
    pub fn new(
        kind: KernelKind,
        version: KernelVersion,
        platform: Platform,
        executable_sha256: impl Into<String>,
        archive_sha256: impl Into<String>,
    ) -> Option<Self> {
        let identity = Self {
            kind,
            version,
            platform,
            executable_sha256: executable_sha256.into().to_ascii_lowercase(),
            archive_sha256: archive_sha256.into().to_ascii_lowercase(),
        };
        identity.valid().then_some(identity)
    }
}

/// Evidence from checking one canonical profile against one exact build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileValidation {
    pub build: BuildIdentity,
    pub profile_id: String,
    /// SHA-256 of the canonical source bytes validated for this profile.
    pub source_sha256: String,
    /// SHA-256 of the final rendered bytes accepted by the target's checker.
    pub rendered_sha256: String,
    /// Digest of the scoped, ordered dependency manifest for those bytes.
    pub dependencies_sha256: String,
    pub validated_at_unix_ms: u64,
}

impl ProfileValidation {
    #[must_use]
    pub fn matches_source(
        &self,
        build: &BuildIdentity,
        profile_id: &str,
        source_sha256: &str,
    ) -> bool {
        &self.build == build
            && self.build.valid()
            && valid_sha256(&self.source_sha256)
            && valid_sha256(source_sha256)
            && self.profile_id == profile_id
            && self.source_sha256.eq_ignore_ascii_case(source_sha256)
            && valid_sha256(&self.rendered_sha256)
            && valid_sha256(&self.dependencies_sha256)
    }

    /// Source equality alone never establishes that this delivery was checked.
    #[must_use]
    pub fn matches_delivery(
        &self,
        build: &BuildIdentity,
        profile_id: &str,
        source_sha256: &str,
        rendered_sha256: &str,
        dependencies_sha256: &str,
    ) -> bool {
        self.matches_source(build, profile_id, source_sha256)
            && self.rendered_sha256.eq_ignore_ascii_case(rendered_sha256)
            && self
                .dependencies_sha256
                .eq_ignore_ascii_case(dependencies_sha256)
    }
}

fn safe_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\\', '\0', ':'])
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    fn identity() -> Result<BuildIdentity, Box<dyn Error>> {
        BuildIdentity::new(
            KernelKind::SingBox,
            KernelVersion::parse_token("1.14.10")?,
            Platform::Linux,
            "A".repeat(64),
            "e".repeat(64),
        )
        .ok_or_else(|| "valid digest rejected".into())
    }

    #[test]
    fn rejects_invalid_build_digest() -> Result<(), Box<dyn Error>> {
        let version = KernelVersion::parse_token("1.14.10")?;
        assert!(BuildIdentity::new(
            KernelKind::SingBox,
            version,
            Platform::Linux,
            "bad",
            "e".repeat(64)
        )
        .is_none());
        Ok(())
    }

    #[test]
    fn profile_evidence_is_bound_to_build_profile_and_source() -> Result<(), Box<dyn Error>> {
        let build = identity()?;
        let evidence = ProfileValidation {
            build: build.clone(),
            profile_id: "profile-a".to_owned(),
            source_sha256: "b".repeat(64),
            rendered_sha256: "c".repeat(64),
            dependencies_sha256: "f".repeat(64),
            validated_at_unix_ms: 42,
        };
        assert!(evidence.matches_source(&build, "profile-a", &"B".repeat(64)));
        assert!(!evidence.matches_source(&build, "profile-b", &"b".repeat(64)));
        assert!(!evidence.matches_source(&build, "profile-a", &"d".repeat(64)));
        let checked = |bytes: &str, deps: &str| {
            evidence.matches_delivery(&build, "profile-a", &"b".repeat(64), bytes, deps)
        };
        assert!(checked(&"C".repeat(64), &"F".repeat(64)));
        assert!(!checked(&"a".repeat(64), &"f".repeat(64)));
        assert!(!checked(&"c".repeat(64), &"a".repeat(64)));
        let other_build = BuildIdentity::new(
            KernelKind::SingBox,
            KernelVersion::parse_token("1.14.10")?,
            Platform::Linux,
            "d".repeat(64),
            "e".repeat(64),
        )
        .ok_or("valid digest rejected")?;
        assert!(!evidence.matches_source(&other_build, "profile-a", &"b".repeat(64)));
        Ok(())
    }

    #[test]
    fn installed_build_requires_a_complete_unambiguous_safe_file_set() -> Result<(), Box<dyn Error>>
    {
        let build = identity()?;
        let mut installed = InstalledBuild {
            identity: build,
            expected_companions: vec!["lib/libcronet.dll".to_owned()],
            companions: vec![CompanionFile {
                path: "lib/libcronet.dll".to_owned(),
                sha256: "b".repeat(64),
            }],
            installed_at_unix_ms: 44,
        };
        assert!(installed.has_valid_file_set());
        installed.companions.clear();
        assert!(!installed.has_valid_file_set());
        installed.companions.push(CompanionFile {
            path: "lib/libcronet.dll".to_owned(),
            sha256: "b".repeat(64),
        });
        installed.companions.push(CompanionFile {
            path: "../escape.dll".to_owned(),
            sha256: "c".repeat(64),
        });
        assert!(!installed.has_valid_file_set());
        installed.companions.pop();
        installed.companions.push(CompanionFile {
            path: "lib/libcronet.dll".to_owned(),
            sha256: "d".repeat(64),
        });
        assert!(!installed.has_valid_file_set());
        Ok(())
    }

    #[test]
    fn persisted_evidence_rejects_malformed_digests() -> Result<(), Box<dyn Error>> {
        let valid = identity()?;
        let mut installed = InstalledBuild {
            identity: valid.clone(),
            expected_companions: Vec::new(),
            companions: Vec::new(),
            installed_at_unix_ms: 1,
        };
        assert!(installed.has_valid_file_set());
        installed.identity.executable_sha256 = "not-a-digest".to_owned();
        assert!(!installed.has_valid_file_set());
        let validation: ProfileValidation = serde_json::from_value(serde_json::json!({
            "build": serde_json::to_value(&valid)?,
            "profile_id": "profile-a",
            "source_sha256": "b".repeat(64),
            "rendered_sha256": "c".repeat(64),
            "dependencies_sha256": "f".repeat(64),
            "validated_at_unix_ms": 2
        }))?;
        assert!(validation.matches_source(&valid, "profile-a", &"b".repeat(64)));
        assert!(!validation.matches_source(&valid, "profile-a", "not-a-digest"));
        let malformed = ProfileValidation {
            source_sha256: "not-a-digest".to_owned(),
            ..validation.clone()
        };
        assert!(!malformed.matches_source(&valid, "profile-a", "not-a-digest"));
        let malformed_build = ProfileValidation {
            build: BuildIdentity {
                executable_sha256: "bad".to_owned(),
                ..valid.clone()
            },
            ..validation.clone()
        };
        assert!(!malformed_build.matches_source(
            &malformed_build.build,
            "profile-a",
            &"b".repeat(64)
        ));
        let mut malformed_archive = validation.clone();
        malformed_archive.build.archive_sha256.clear();
        assert!(!malformed_archive.matches_source(
            &malformed_archive.build,
            "profile-a",
            &"b".repeat(64)
        ));
        let malformed_render = ProfileValidation {
            rendered_sha256: "bad".to_owned(),
            ..validation
        };
        assert!(!malformed_render.matches_source(&valid, "profile-a", &"b".repeat(64)));
        Ok(())
    }

    #[test]
    fn authorization_is_bound_to_platform_and_exact_executable() -> Result<(), Box<dyn Error>> {
        let build = identity()?;
        let granted = AuthorizationEvidence::Granted {
            platform: Platform::Linux,
            executable_sha256: build.executable_sha256.clone(),
            checked_at_unix_ms: 43,
        };
        assert!(granted.matches_build(&build));
        assert!(!granted.matches_build(&BuildIdentity {
            platform: Platform::MacOs,
            ..build.clone()
        }));
        assert!(!AuthorizationEvidence::Unknown.matches_build(&build));
        assert!(AuthorizationEvidence::NotRequired.matches_build(&build));
        Ok(())
    }
}
