//! Resolve a user's requested change against backend-owned profile facts.
//! A target describes work to prepare. It never authorizes a write or a launch.
use crate::{KernelKind, KernelSelection};
mod edit;
pub use edit::{PreferenceEdit, Preferences, Write};

/// Canonical profile name and its stored family, both read by the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Profile<'a> {
    pub name: &'a str,
    pub family: Option<KernelKind>,
}

/// A running primary may use the built-in configuration without a profile.
/// An unconfirmed process must be reconciled before constructing this value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Session<'a> {
    Stopped,
    /// An isolated native attachment keeps its own fixed family.
    Native,
    Running(Option<Profile<'a>>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intent<'a> {
    SetDefault(KernelSelection),
    SetOverride {
        profile: &'a str,
        family: Option<KernelKind>,
    },
    Activate(Profile<'a>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution<'a> {
    /// No lifecycle work, even if the default would select a different build.
    PreferenceOnly,
    /// Revalidate the source and selections even for a same-family activation.
    /// Only a confirmed handoff or verified unchanged delivery may commit it.
    Prepare {
        profile: Option<&'a str>,
        target: KernelSelection,
    },
}

impl<'a> Intent<'a> {
    #[must_use]
    pub fn resolve(self, default: KernelSelection, session: Session<'a>) -> Resolution<'a> {
        match (self, session) {
            (Self::Activate(profile), _) => Resolution::Prepare {
                profile: Some(profile.name),
                target: default.for_profile(profile.family),
            },
            (Self::SetDefault(target), Session::Running(active))
                if active.is_none_or(|profile| profile.family.is_none()) =>
            {
                Resolution::Prepare {
                    profile: active.map(|profile| profile.name),
                    target,
                }
            }
            (Self::SetOverride { profile, family }, Session::Running(Some(active)))
                if active.name == profile =>
            {
                Resolution::Prepare {
                    profile: Some(profile),
                    target: default.for_profile(family),
                }
            }
            (Self::SetDefault(_) | Self::SetOverride { .. }, _) => Resolution::PreferenceOnly,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Flavor;
    use KernelKind::{Mihomo, SingBox};

    const BOX: KernelSelection = KernelSelection {
        kind: SingBox,
        flavor: Flavor::Release,
    };
    const MAIN: KernelSelection = KernelSelection::MIHOMO;
    const WORK: Profile<'static> = Profile {
        name: "work.yaml",
        family: Some(SingBox),
    };
    const FOLLOW: Profile<'static> = Profile {
        name: "home.yaml",
        family: None,
    };

    #[test]
    fn default_change_cannot_replace_an_overridden_run_even_for_a_flavor_change() {
        let alpha = KernelSelection {
            kind: Mihomo,
            flavor: Flavor::Alpha,
        };
        for family in KernelKind::ALL {
            let live = Session::Running(Some(Profile {
                family: Some(family),
                ..WORK
            }));
            for target in [MAIN, BOX, alpha] {
                assert_eq!(
                    Intent::SetDefault(target).resolve(MAIN, live),
                    Resolution::PreferenceOnly
                );
            }
        }
        assert_eq!(
            Intent::SetDefault(BOX).resolve(MAIN, Session::Native),
            Resolution::PreferenceOnly
        );
        for active in [Some(FOLLOW), None] {
            assert_eq!(
                Intent::SetDefault(BOX).resolve(MAIN, Session::Running(active)),
                Resolution::Prepare {
                    profile: active.map(|p| p.name),
                    target: BOX
                }
            );
        }
    }

    #[test]
    fn inactive_edits_and_stopped_settings_never_start_a_kernel() {
        let edit = Intent::SetOverride {
            profile: WORK.name,
            family: Some(Mihomo),
        };
        for session in [
            Session::Stopped,
            Session::Native,
            Session::Running(None),
            Session::Running(Some(FOLLOW)),
        ] {
            assert_eq!(edit.resolve(BOX, session), Resolution::PreferenceOnly);
        }
        assert_eq!(
            Intent::SetDefault(BOX).resolve(MAIN, Session::Stopped),
            Resolution::PreferenceOnly
        );
    }

    #[test]
    fn clearing_an_active_override_resolves_again_and_activation_always_checks_the_source() {
        let session = Session::Running(Some(WORK));
        for (family, target) in [(Some(SingBox), BOX), (Some(Mihomo), MAIN), (None, MAIN)] {
            let edit = Intent::SetOverride {
                profile: WORK.name,
                family,
            };
            assert_eq!(
                edit.resolve(MAIN, session),
                Resolution::Prepare {
                    profile: Some(WORK.name),
                    target
                }
            );
        }
        for live in [session, Session::Stopped] {
            for profile in [WORK, FOLLOW] {
                assert_eq!(
                    Intent::Activate(profile).resolve(BOX, live),
                    Resolution::Prepare {
                        profile: Some(profile.name),
                        target: BOX
                    }
                );
            }
        }
    }
}
