//! Preference writes owned by an active profile handoff. The host binds the
//! profile and run separately, and seals this value in the private snapshot.
use super::{Intent, Profile, Resolution, Session};
use crate::{KernelKind, KernelSelection};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Preferences {
    pub default: KernelSelection,
    pub family: Option<KernelKind>,
}

impl Preferences {
    #[must_use]
    pub fn effective(self) -> KernelSelection {
        self.default.for_profile(self.family)
    }
}

/// One field per user intent. Activation is separate and must never rewrite
/// the global default or either profile's override.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum PreferenceEdit {
    Default {
        before: KernelSelection,
        after: KernelSelection,
    },
    Override {
        before: Option<KernelKind>,
        after: Option<KernelKind>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Write {
    Unchanged,
    Default(KernelSelection),
    Override(Option<KernelKind>),
    Conflict,
}

impl PreferenceEdit {
    /// Only the active profile's resolved request can author a handoff edit.
    #[must_use]
    pub fn prepare<'a>(
        intent: Intent<'a>,
        default: KernelSelection,
        active: Profile<'a>,
    ) -> Option<(Self, KernelSelection)> {
        let Resolution::Prepare { target, .. } =
            intent.resolve(default, Session::Running(Some(active)))
        else {
            return None;
        };
        let edit = match intent {
            Intent::SetDefault(after) => Self::Default {
                before: default,
                after,
            },
            Intent::SetOverride { family, .. } => Self::Override {
                before: active.family,
                after: family,
            },
            Intent::Activate(_) => return None,
        };
        Some((edit, target))
    }

    #[must_use]
    pub const fn reverse(self) -> Self {
        match self {
            Self::Default { before, after } => Self::Default {
                before: after,
                after: before,
            },
            Self::Override { before, after } => Self::Override {
                before: after,
                after: before,
            },
        }
    }

    /// Check both field ownership and resolved build. An override independent
    /// of the default permits unrelated preference changes. Clearing one must
    /// still lead to the exact build the host verified. Replaying a write
    /// after an interrupted journal update never repeats a successful save.
    #[must_use]
    pub fn reconcile(self, current: Preferences, verified: KernelSelection) -> Write {
        match self {
            Self::Default { before, after } => {
                if current.family.is_some() || verified != after {
                    Write::Conflict
                } else if current.default == after {
                    Write::Unchanged
                } else if current.default == before {
                    Write::Default(after)
                } else {
                    Write::Conflict
                }
            }
            Self::Override { before, after } => {
                let desired = Preferences {
                    family: after,
                    ..current
                };
                if desired.effective() != verified {
                    Write::Conflict
                } else if current.family == after {
                    Write::Unchanged
                } else if current.family == before {
                    Write::Override(after)
                } else {
                    Write::Conflict
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Flavor;
    use KernelKind::{Mihomo, SingBox};

    const MAIN: KernelSelection = KernelSelection::MIHOMO;
    const BOX: KernelSelection = KernelSelection {
        kind: SingBox,
        flavor: Flavor::Release,
    };
    const FOLLOW: Profile<'static> = Profile {
        name: "work.yaml",
        family: None,
    };
    const INITIAL: Preferences = Preferences {
        default: MAIN,
        family: None,
    };

    #[test]
    fn default_is_conditional_and_idempotent() -> Result<(), Box<dyn std::error::Error>> {
        let intent = Intent::SetDefault(BOX);
        let (edit, target) = PreferenceEdit::prepare(intent, MAIN, FOLLOW).ok_or("missing edit")?;
        let saved = Preferences {
            default: BOX,
            ..INITIAL
        };
        let restored: PreferenceEdit = serde_json::from_slice(&serde_json::to_vec(&edit)?)?;
        assert_eq!(restored.reconcile(INITIAL, target), Write::Default(BOX));
        assert_eq!(restored.reconcile(saved, target), Write::Unchanged);
        assert_eq!(
            restored.reverse().reconcile(saved, MAIN),
            Write::Default(MAIN)
        );
        assert_eq!(
            restored.reverse().reconcile(INITIAL, MAIN),
            Write::Unchanged
        );
        let newer = Preferences {
            default: KernelSelection {
                flavor: Flavor::Alpha,
                ..MAIN
            },
            ..INITIAL
        };
        assert_eq!(restored.reverse().reconcile(newer, MAIN), Write::Conflict);
        for family in [Some(Mihomo), Some(SingBox)] {
            assert!(PreferenceEdit::prepare(intent, MAIN, Profile { family, ..FOLLOW }).is_none());
            assert_eq!(
                edit.reconcile(Preferences { family, ..INITIAL }, BOX),
                Write::Conflict
            );
        }
        Ok(())
    }

    #[test]
    fn override_preserves_unrelated_defaults() -> Result<(), Box<dyn std::error::Error>> {
        let request = |profile| Intent::SetOverride {
            profile,
            family: Some(SingBox),
        };
        assert!(PreferenceEdit::prepare(request("other.yaml"), MAIN, FOLLOW).is_none());
        assert!(PreferenceEdit::prepare(Intent::Activate(FOLLOW), MAIN, FOLLOW).is_none());
        let (edit, target) =
            PreferenceEdit::prepare(request(FOLLOW.name), MAIN, FOLLOW).ok_or("missing edit")?;
        assert_eq!(
            edit.reconcile(INITIAL, target),
            Write::Override(Some(SingBox))
        );
        let saved = Preferences {
            family: Some(SingBox),
            ..INITIAL
        };
        assert_eq!(edit.reconcile(saved, target), Write::Unchanged);
        assert_eq!(edit.reverse().reconcile(saved, MAIN), Write::Override(None));
        let other_default = Preferences {
            default: BOX,
            ..saved
        };
        assert_eq!(edit.reconcile(other_default, target), Write::Unchanged);
        assert_eq!(
            edit.reverse().reconcile(other_default, MAIN),
            Write::Conflict
        );
        let changed = Preferences {
            family: Some(Mihomo),
            ..INITIAL
        };
        assert_eq!(edit.reconcile(changed, target), Write::Conflict);
        assert_eq!(edit.reverse().reconcile(changed, MAIN), Write::Conflict);
        Ok(())
    }
}
