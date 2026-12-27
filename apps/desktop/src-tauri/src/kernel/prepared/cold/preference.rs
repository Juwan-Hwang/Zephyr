//! The switch stamp authenticates the applied mihomo source. Compute a
//! second stamp from the host settings as they will look after the edit.
//! A plan needs both. In particular clearing an override may depend on an
//! otherwise unrelated default which the switch stamp deliberately omits.
use super::{fingerprint, switch_revision, KernelKind, Request, Settings, NATIVE};
use crate::kernel::providers::recovery::PreferenceCommit;
use zephyr_kernel::{
    selection::{PreferenceEdit, Preferences, Write},
    Flavor, KernelSelection,
};

const TARGET: KernelSelection = KernelSelection {
    kind: NATIVE,
    flavor: Flavor::Release,
};

fn project(
    settings: &Settings,
    profile: &str,
    family: Option<KernelKind>,
    edit: PreferenceEdit,
) -> Option<PreferenceCommit> {
    switch_revision(settings, profile, family)?;
    let current = Preferences {
        default: settings.kernel,
        family,
    };
    let after = match edit.reconcile(current, TARGET) {
        Write::Default(selection) => {
            let mut next = settings.clone();
            next.kernel = selection;
            fingerprint(&next, profile, family)?
        }
        Write::Override(choice) => fingerprint(settings, profile, choice)?,
        Write::Conflict | Write::Unchanged => return None,
    };
    Some(PreferenceCommit { edit, after })
}

pub(super) fn valid(settings: &Settings, request: &Request, family: Option<KernelKind>) -> bool {
    request.preference.is_none_or(|commit| {
        request.intent == super::super::managed::Intent::Activate
            && matches!(
                request.input.selections,
                super::super::providers::Selections::Bundled(_)
            )
            && project(settings, &request.profile, family, commit.edit) == Some(commit)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use KernelKind::Mihomo;

    #[test]
    fn profile_kernel_handoff_requires_distinct_source_and_commit_authority() {
        let name = "work.yaml";
        let mut settings = Settings {
            last_config: Some(name.to_owned()),
            ..Settings::default()
        };
        let global = PreferenceEdit::Default {
            before: KernelSelection::MIHOMO,
            after: TARGET,
        };
        let local = PreferenceEdit::Override {
            before: None,
            after: Some(NATIVE),
        };
        let clear = PreferenceEdit::Override {
            before: Some(Mihomo),
            after: None,
        };
        let default = project(&settings, name, None, global).unwrap();
        let profile = project(&settings, name, None, local).unwrap();
        assert_ne!(default.after, profile.after);
        assert_eq!(
            fingerprint(&settings, name, Some(NATIVE)),
            Some(profile.after)
        );
        assert!(project(&settings, name, Some(Mihomo), global).is_none());
        assert!(project(&settings, name, Some(Mihomo), clear).is_none());
        assert!(project(&settings, "other.yaml", None, local).is_none());
        settings.kernel = TARGET;
        assert_eq!(fingerprint(&settings, name, None), Some(default.after));
        let cleared = project(&settings, name, Some(Mihomo), clear).unwrap();
        assert_eq!(cleared.after, default.after);
        assert!(project(&settings, name, None, global).is_none());
        settings.webrtc_leak_protection = !settings.webrtc_leak_protection;
        assert_ne!(fingerprint(&settings, name, None), Some(default.after));
        assert_ne!(
            fingerprint(&settings, name, Some(NATIVE)),
            Some(profile.after)
        );
    }
}
