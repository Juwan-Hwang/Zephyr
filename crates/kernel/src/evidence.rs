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
            Self::Granted { platform, executable_sha256, .. } => {
                *platform == build.platform
                    && executable_sha256.eq_ignore_ascii_case(&build.executable_sha256)
                    && valid_sha256(executable_sha256)
            }
        }
    }
}

/// Identity of the exact executable whose capabilities were measured.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BuildIdentity {
    pub kind: KernelKind,
    pub version: KernelVersion,
    pub platform: Platform,
    /// Lowercase SHA-256 of the installed executable bytes.
    pub executable_sha256: String,
}

impl BuildIdentity {
    /// Reject malformed digests instead of allowing an unbound capability fact.
    pub fn new(
        kind: KernelKind,
        version: KernelVersion,
        platform: Platform,
        executable_sha256: impl Into<String>,
    ) -> Option<Self> {
        let normalized_digest = executable_sha256.into().to_ascii_lowercase();
        valid_sha256(&normalized_digest).then_some(Self {
            kind,
            version,
            platform,
            executable_sha256: normalized_digest,
        })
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
    pub validated_at_unix_ms: u64,
}

impl ProfileValidation {
    #[must_use]
    pub fn matches(&self, build: &BuildIdentity, profile_id: &str, source_sha256: &str) -> bool {
        &self.build == build
            && self.profile_id == profile_id
            && self.source_sha256.eq_ignore_ascii_case(source_sha256)
            && valid_sha256(&self.rendered_sha256)
    }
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
        )
        .ok_or_else(|| "valid digest rejected".into())
    }

    #[test]
    fn rejects_invalid_build_digest() -> Result<(), Box<dyn Error>> {
        let version = KernelVersion::parse_token("1.14.10")?;
        assert!(BuildIdentity::new(KernelKind::SingBox, version, Platform::Linux, "bad").is_none());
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
            validated_at_unix_ms: 42,
        };
        assert!(evidence.matches(&build, "profile-a", &"B".repeat(64)));
        assert!(!evidence.matches(&build, "profile-b", &"b".repeat(64)));
        assert!(!evidence.matches(&build, "profile-a", &"d".repeat(64)));
        let other_build = BuildIdentity::new(
            KernelKind::SingBox,
            KernelVersion::parse_token("1.14.10")?,
            Platform::Linux,
            "d".repeat(64),
        )
        .ok_or("valid digest rejected")?;
        assert!(!evidence.matches(&other_build, "profile-a", &"b".repeat(64)));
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
