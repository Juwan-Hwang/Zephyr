//! Which kernel, and which build of it.

use serde::{Deserialize, Serialize};

/// A kernel family: one configuration language and one control API.
///
/// Serialized in kebab-case (`"mihomo"`, `"sing-box"`), the spelling used in
/// settings, profile metadata, `kernels.toml` and IPC.
///
/// Deliberately not `#[non_exhaustive]`: every `match` in the workspace must
/// list each kernel (the workspace denies `wildcard_enum_match_arm`), so adding
/// a kernel makes the compiler list every place that has to handle it.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum KernelKind {
    #[default]
    Mihomo,
    SingBox,
    Xray,
}

impl KernelKind {
    /// Every kernel kind, in a stable order.
    pub const ALL: [Self; 3] = [Self::Mihomo, Self::SingBox, Self::Xray];

    /// The kebab-case identifier used in files and IPC.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Mihomo => "mihomo",
            Self::SingBox => "sing-box",
            Self::Xray => "xray",
        }
    }
}

/// A build variant within one kernel family. mihomo's alpha builds run node
/// types (such as `naive`) the release builds do not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Flavor {
    #[default]
    Release,
    Alpha,
}

/// The kernel the user selected: a family plus a build variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct KernelSelection {
    #[serde(default)]
    pub kind: KernelKind,
    #[serde(default)]
    pub flavor: Flavor,
}

impl KernelSelection {
    /// The selection every existing installation runs: mihomo, release build.
    pub const MIHOMO: Self = Self {
        kind: KernelKind::Mihomo,
        flavor: Flavor::Release,
    };

    /// The selection that applies to one profile: the profile's own kernel
    /// when it names one, otherwise the global selection.
    ///
    /// A profile override names only a family; it keeps the global flavor when
    /// the families match and the default flavor otherwise.
    #[must_use]
    pub fn for_profile(self, profile_override: Option<KernelKind>) -> Self {
        match profile_override {
            Some(kind) if kind != self.kind => Self {
                kind,
                flavor: Flavor::default(),
            },
            Some(_) | None => self,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_serialize_in_kebab_case() {
        assert_eq!(
            serde_json::to_string(&KernelKind::SingBox).ok().as_deref(),
            Some("\"sing-box\"")
        );
        assert_eq!(
            serde_json::to_string(&KernelKind::Mihomo).ok().as_deref(),
            Some("\"mihomo\"")
        );
        for kind in KernelKind::ALL {
            assert_eq!(
                serde_json::to_string(&kind).ok(),
                Some(format!("\"{}\"", kind.id()))
            );
        }
    }

    #[test]
    fn selection_defaults_to_mihomo_release() {
        assert_eq!(KernelSelection::default(), KernelSelection::MIHOMO);
        let empty: KernelSelection = serde_json::from_str("{}").unwrap_or_default();
        assert_eq!(empty, KernelSelection::MIHOMO);
        let partial: Result<KernelSelection, _> = serde_json::from_str(r#"{"kind":"sing-box"}"#);
        assert_eq!(
            partial.ok(),
            Some(KernelSelection {
                kind: KernelKind::SingBox,
                flavor: Flavor::Release
            })
        );
    }

    #[test]
    fn profile_override_wins_over_global_selection() {
        let alpha = KernelSelection {
            kind: KernelKind::Mihomo,
            flavor: Flavor::Alpha,
        };
        assert_eq!(alpha.for_profile(None), alpha);
        assert_eq!(alpha.for_profile(Some(KernelKind::Mihomo)), alpha);
        assert_eq!(
            alpha.for_profile(Some(KernelKind::SingBox)),
            KernelSelection {
                kind: KernelKind::SingBox,
                flavor: Flavor::Release
            }
        );
    }
}
