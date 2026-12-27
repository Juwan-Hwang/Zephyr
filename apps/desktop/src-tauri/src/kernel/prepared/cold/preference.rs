//! The switch stamp authenticates the applied mihomo source. Compute a
//! second stamp from the host settings as they will look after the edit.
//! A plan needs both. In particular clearing an override may depend on an
//! otherwise unrelated default which the switch stamp deliberately omits.
use super::{
    denied, fingerprint, switch_revision, AppHandle, Binding, KernelKind, Request, Revision,
    Settings, NATIVE,
};
use crate::core_manager::core::kernel_preference;
use crate::kernel::providers::recovery::PreferenceCommit;
use std::io;
use tauri::Manager as _;
use zephyr_kernel::{
    selection::{PreferenceEdit, Preferences, Write},
    Flavor, KernelSelection,
};

const TARGET: KernelSelection = KernelSelection {
    kind: NATIVE,
    flavor: Flavor::Release,
};

pub(in crate::kernel::prepared) fn bind(
    app: &AppHandle,
    request: &mut Request,
    change: &kernel_preference::Change,
) -> Result<(), super::Issue> {
    use super::Issue;
    let paths = super::resolve_app_paths(app).map_err(|_paths| Issue::Unavailable)?;
    let name = request.profile.as_str();
    let family = kernel_preference::family(&paths, name).map_err(|_profile| Issue::Read)?;
    let state = app.state::<super::SettingsState>();
    let default = state.0.lock().map_err(|_lock| Issue::Unavailable)?.kernel;
    let profile = zephyr_kernel::selection::Profile { name, family };
    let (edit, target) = change
        .handoff(&paths, profile, default)
        .ok_or(Issue::Selection)?;
    if target != TARGET {
        return Err(Issue::Selection);
    }
    let settings = state.0.lock().map_err(|_lock| Issue::Unavailable)?;
    if request.host_revision != switch_revision(&settings, name, family) {
        return Err(Issue::Stale);
    }
    let commit = project(&settings, name, family, edit).ok_or(Issue::Stale)?;
    drop(settings);
    request.preference = Some(commit);
    Ok(())
}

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

pub(super) fn permitted(
    settings: &Settings,
    profile: &str,
    family: Option<KernelKind>,
    commit: PreferenceCommit,
    expected: Revision,
) -> bool {
    switch_revision(settings, profile, family) == Some(expected)
        && project(settings, profile, family, commit.edit) == Some(commit)
}

pub(super) fn commit(app: &AppHandle, binding: &Binding) -> io::Result<()> {
    let change = binding.preference.ok_or_else(denied)?;
    let expected = binding.host_revision.ok_or_else(denied)?;
    kernel_preference::publish(app, &binding.profile, |settings, family| {
        if !permitted(settings, &binding.profile, family, change, expected) {
            return Write::Conflict;
        }
        change.edit.reconcile(
            Preferences {
                default: settings.kernel,
                family,
            },
            TARGET,
        )
    })
    .map_err(|_save| denied())
}

fn reversal(
    settings: &Settings,
    profile: &str,
    family: Option<KernelKind>,
    change: PreferenceCommit,
    expected: Revision,
) -> Write {
    let current = Preferences {
        default: settings.kernel,
        family,
    };
    let action = change
        .edit
        .reverse()
        .reconcile(current, KernelSelection::MIHOMO);
    // Applying may have been interrupted on either side of the atomic save.
    // Only undo the exact committed version, or accept the intact predecessor.
    let original = match action {
        Write::Conflict => return Write::Conflict,
        Write::Unchanged => switch_revision(settings, profile, family),
        Write::Default(default) => {
            let mut next = settings.clone();
            next.kernel = default;
            switch_revision(&next, profile, family)
        }
        Write::Override(previous) => switch_revision(settings, profile, previous),
    };
    if original != Some(expected)
        || (action != Write::Unchanged
            && fingerprint(settings, profile, family) != Some(change.after))
    {
        return Write::Conflict;
    }
    action
}

pub(in crate::kernel::prepared) fn rollback(
    app: &AppHandle,
    lifecycle: &super::super::admission::Lifecycle,
    binding: &Binding,
) -> io::Result<()> {
    rollback_checked(app, lifecycle, binding, || Ok(()))
}

pub(in crate::kernel::prepared) fn recovery_source(
    app: &AppHandle,
    binding: &Binding,
    active: &dyn Fn() -> bool,
) -> io::Result<impl FnOnce() -> io::Result<()>> {
    let paths = super::resolve_app_paths(app).map_err(|_paths| denied())?;
    let file = super::source(
        &paths.profiles_dir,
        &binding.profile,
        binding.source_revision,
        active,
    )?;
    Ok(move || super::ProviderFile::confirm_batch(&[file], &paths.profiles_dir))
}

pub(in crate::kernel::prepared) fn rollback_checked(
    app: &AppHandle,
    lifecycle: &super::super::admission::Lifecycle,
    binding: &Binding,
    confirm: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let Some(change) = binding.preference else {
        return Ok(());
    };
    let expected = binding.host_revision.ok_or_else(denied)?;
    lifecycle
        .with_config(|| {
            confirm().map_err(|_changed| super::Issue::Stale)?;
            kernel_preference::publish(app, &binding.profile, |settings, family| {
                reversal(settings, &binding.profile, family, change, expected)
            })
            .map_err(|_save| super::Issue::Stale.into())
        })
        .map_err(|_save| denied())
}

#[cfg(test)]
mod tests {
    use super::*;
    use KernelKind::Mihomo;

    #[test]
    fn profile_kernel_interrupted_apply_reverts_only_its_own_write() {
        let name = "work.yaml";
        let mut settings = Settings {
            last_config: Some(name.to_owned()),
            ..Settings::default()
        };
        let before = switch_revision(&settings, name, None).unwrap();
        let global = project(
            &settings,
            name,
            None,
            PreferenceEdit::Default {
                before: KernelSelection::MIHOMO,
                after: TARGET,
            },
        )
        .unwrap();
        let local = project(
            &settings,
            name,
            None,
            PreferenceEdit::Override {
                before: None,
                after: Some(NATIVE),
            },
        )
        .unwrap();
        for change in [global, local] {
            assert!(permitted(&settings, name, None, change, before));
            assert_eq!(
                reversal(&settings, name, None, change, before),
                Write::Unchanged
            );
            assert_eq!(
                reversal(&settings, name, Some(Mihomo), change, before),
                Write::Conflict
            );
            assert_eq!(
                reversal(&settings, name, None, change, [0; 32]),
                Write::Conflict
            );
        }
        assert_eq!(
            reversal(&settings, name, Some(NATIVE), local, before),
            Write::Override(None)
        );
        settings.kernel = TARGET;
        assert_eq!(
            reversal(&settings, name, None, global, before),
            Write::Default(KernelSelection::MIHOMO)
        );
        assert_eq!(
            reversal(&settings, name, Some(NATIVE), local, before),
            Write::Conflict
        );
        assert!(!permitted(&settings, name, None, global, before));
        settings.tun_enabled = Some(true);
        assert_eq!(
            reversal(&settings, name, None, global, before),
            Write::Conflict
        );
    }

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
