//! Pure adapter instructions for checking an extension before publication.
use crate::{BuildIdentity, KernelKind};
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

/// Build facts never imply that the target profile has passed self-check.
pub struct ProbeSpec {
    pub version_args: &'static [&'static str],
    pub check_args: &'static [&'static str],
    /// Fixed extension arguments, relative to the checked working directory.
    pub run_args: &'static [&'static str],
    pub filename: &'static str,
    pub minimal: &'static [u8],
    pub parse: fn(&str, &BuildIdentity, &str) -> Option<BuildFeatures>,
}

impl KernelKind {
    /// The bundled kernel uses its own update path.
    #[must_use]
    pub const fn extension_probe(self) -> Option<&'static ProbeSpec> {
        match self {
            Self::Mihomo => None,
            Self::SingBox => Some(&crate::singbox::PROBE),
            Self::Xray => Some(&crate::xray::PROBE),
        }
    }
}
