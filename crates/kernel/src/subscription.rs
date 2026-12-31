//! Immutable per-subscription request policy. The host supplies the original
//! User-Agent and performs all I/O, including redirects and address checks.
use crate::{KernelKind, KernelSelection, KernelVersion};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum FetchAs {
    #[default]
    Auto,
    ClashOnly,
    ClashAndSingBox,
}

/// Caller-supplied header values may be private. Never serialize this plan.
pub struct FetchPlan {
    first: Option<String>,
    second: Option<Sfm>,
    federated_primary: Option<crate::Mihomo>,
}

pub struct Sfm {
    pub user_agent: String,
    pub installed: bool,
}

impl FetchPlan {
    /// Resolve the effective family once. An explicit mode takes precedence
    /// over both the selected family and helper authorization. A single-UA
    /// request performs no installation lookup.
    #[must_use]
    pub fn new(
        first: Option<String>,
        mode: FetchAs,
        default: KernelSelection,
        family: Option<KernelKind>,
        federation: bool,
        installed: impl FnOnce() -> Option<KernelVersion>,
    ) -> Self {
        let effective = default.for_profile(family);
        let federated_primary =
            (federation && effective.kind == KernelKind::Mihomo).then_some(crate::Mihomo {
                flavor: effective.flavor,
            });
        let enabled = match mode {
            // The global default does not authorize an extra request for a
            // profile whose primary has no federation implementation.
            FetchAs::Auto => federated_primary.is_some() || effective.kind == KernelKind::SingBox,
            FetchAs::ClashOnly => false,
            FetchAs::ClashAndSingBox => true,
        };
        let second = if enabled { sfm(installed()) } else { None };
        Self {
            first,
            second,
            federated_primary,
        }
    }

    /// Captured with the request policy. Never consult live settings between answers.
    #[must_use]
    pub const fn federated_primary(&self) -> Option<crate::Mihomo> {
        self.federated_primary
    }

    #[must_use]
    pub fn first(&self) -> Option<&str> {
        self.first.as_deref()
    }

    #[must_use]
    pub const fn second(&self) -> Option<&Sfm> {
        self.second.as_ref()
    }
}

fn sfm(installed: Option<KernelVersion>) -> Option<Sfm> {
    let format = submorph::user_agents::client("sfm")?.user_agent;
    let (_, suffix) = format.strip_prefix("SFM (sing-box ")?.split_once(';')?;
    let confirmed = installed.is_some();
    let version = installed.or_else(|| {
        let spec = crate::manifest::Manifest::embedded()
            .ok()?
            .kernels
            .get(&KernelKind::SingBox)?;
        KernelVersion::parse_token(&spec.version).ok()
    })?;
    // Never insert the raw process output or local build metadata in a header.
    let mut public = version.version;
    public.build = semver::BuildMetadata::EMPTY;
    Some(Sfm {
        user_agent: format!("SFM (sing-box {public};{suffix}"),
        installed: confirmed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::KernelKind::{Mihomo, SingBox, Xray};

    #[test]
    fn plans_use_effective_family_and_federation_without_rewriting_first_header(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mihomo = KernelSelection::MIHOMO;
        let sing_box = mihomo.for_profile(Some(SingBox));
        let xray = mihomo.for_profile(Some(Xray));
        for (default, family, federation, expected) in [
            (mihomo, None, false, false),
            (mihomo, None, true, true),
            (mihomo, Some(SingBox), false, true),
            (sing_box, Some(Mihomo), false, false),
            (sing_box, Some(Mihomo), true, true),
            (sing_box, None, false, true),
            (mihomo, Some(Xray), true, false),
            (sing_box, Some(Xray), true, false),
            (xray, None, true, false),
            (xray, Some(Mihomo), true, true),
            (xray, Some(SingBox), false, true),
        ] {
            for (mode, second) in [
                (FetchAs::Auto, expected),
                (FetchAs::ClashOnly, false),
                (FetchAs::ClashAndSingBox, true),
            ] {
                let first = "  Profile UA/1.2  ";
                let plan = FetchPlan::new(
                    Some(first.into()),
                    mode,
                    default,
                    family,
                    federation,
                    || {
                        assert!(second);
                        None
                    },
                );
                assert_eq!(plan.first(), Some(first));
                assert_eq!(
                    plan.federated_primary().is_some(),
                    federation && default.for_profile(family).kind == Mihomo
                );
                assert_eq!(plan.second().is_some(), second);
                if let Some(sfm) = plan.second() {
                    assert!(!sfm.installed);
                    let pin = crate::manifest::Manifest::embedded()?
                        .kernels
                        .get(&SingBox)
                        .ok_or("missing pin")?;
                    let version = KernelVersion::parse_token(&pin.version)?.version;
                    assert_eq!(
                        sfm.user_agent,
                        format!("SFM (sing-box {version}; language en_US)")
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn verified_install_replaces_template_version_without_exposing_build_metadata(
    ) -> Result<(), &'static str> {
        let plan = FetchPlan::new(
            None,
            FetchAs::ClashAndSingBox,
            KernelSelection::MIHOMO,
            None,
            false,
            || KernelVersion::parse_token("v1.14.11+local.42").ok(),
        );
        assert!(plan.first().is_none());
        let agent = plan.second().ok_or("missing agent")?;
        assert!(agent.installed);
        assert_eq!(agent.user_agent, "SFM (sing-box 1.14.11; language en_US)");
        Ok(())
    }
}
