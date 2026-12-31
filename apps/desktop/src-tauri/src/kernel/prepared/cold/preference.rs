//! The switch stamp authenticates the applied mihomo source. Compute a
//! second stamp from the host settings as they will look after the edit.
//! A plan needs both. In particular clearing an override may depend on an
//! otherwise unrelated default which the switch stamp deliberately omits.
use super::{
    denied, host_revision, switch_to, AppHandle, Binding, KernelKind, Request, Revision, Settings,
};
use crate::core_manager::core::kernel_preference;
use crate::kernel::providers::recovery::PreferenceCommit;
use std::io;
use tauri::Manager as _;
use zephyr_kernel::{
    selection::{PreferenceEdit, Preferences, Write},
    Flavor, KernelSelection,
};

const fn release(kind: KernelKind) -> KernelSelection {
    KernelSelection {
        kind,
        flavor: Flavor::Release,
    }
}

pub(in crate::kernel::prepared) fn resolve(
    app: &AppHandle,
    name: &str,
    change: &kernel_preference::Change,
) -> Result<(PreferenceCommit, KernelKind), super::Issue> {
    use super::Issue;
    let paths = super::resolve_app_paths(app).map_err(|_paths| Issue::Unavailable)?;
    let family =
        kernel_preference::canonical_family(&paths, name).map_err(|_profile| Issue::Read)?;
    let state = app.state::<super::SettingsState>();
    let default = state.0.lock().map_err(|_lock| Issue::Unavailable)?.kernel;
    let profile = zephyr_kernel::selection::Profile { name, family };
    let (edit, target) = change
        .handoff(&paths, profile, default)
        .ok_or(Issue::Selection)?;
    if target.flavor != Flavor::Release {
        return Err(Issue::Selection);
    }
    let settings = state.0.lock().map_err(|_lock| Issue::Unavailable)?;
    let commit = project(&settings, name, family, edit, target.kind).ok_or(Issue::Stale)?;
    drop(settings);
    Ok((commit, target.kind))
}

fn project(
    settings: &Settings,
    profile: &str,
    family: Option<KernelKind>,
    edit: PreferenceEdit,
    target: KernelKind,
) -> Option<PreferenceCommit> {
    switch_to(settings, profile, family, target)?;
    let current = Preferences {
        default: settings.kernel,
        family,
    };
    let after = match edit.reconcile(current, release(target)) {
        Write::Default(selection) => {
            let mut next = settings.clone();
            next.kernel = selection;
            host_revision(&next, profile, family, target)?
        }
        Write::Override(choice) => host_revision(settings, profile, choice, target)?,
        Write::Conflict | Write::Unchanged => return None,
    };
    Some(PreferenceCommit { edit, after })
}

pub(super) fn valid(settings: &Settings, request: &Request, family: Option<KernelKind>) -> bool {
    request.preference.is_none_or(|commit| {
        request.intent == super::super::managed::Intent::Activate
            && matches!(
                (&request.input.selections, request.target),
                (
                    super::super::providers::Selections::Bundled(_),
                    KernelKind::SingBox | KernelKind::Xray
                ) | (
                    super::super::providers::Selections::Profile(_),
                    KernelKind::Mihomo
                )
            )
            && project(
                settings,
                &request.profile,
                family,
                commit.edit,
                request.target,
            ) == Some(commit)
    })
}

pub(super) fn permitted(
    settings: &Settings,
    profile: &str,
    family: Option<KernelKind>,
    commit: PreferenceCommit,
    expected: Revision,
    target: KernelKind,
) -> bool {
    switch_to(settings, profile, family, target) == Some(expected)
        && project(settings, profile, family, commit.edit, target) == Some(commit)
}

pub(in crate::kernel::prepared) fn commit(app: &AppHandle, binding: &Binding) -> io::Result<()> {
    if binding.device.is_some() {
        return super::device::publish(app, binding, false);
    }
    if binding.activation.is_some() {
        return super::activation::publish(app, binding, false);
    }
    let change = binding.preference.ok_or_else(denied)?;
    let expected = binding.host_revision.ok_or_else(denied)?;
    kernel_preference::publish(app, &binding.profile, |settings, family| {
        if !permitted(
            settings,
            &binding.profile,
            family,
            change,
            expected,
            binding.build.kind,
        ) {
            return Write::Conflict;
        }
        change.edit.reconcile(
            Preferences {
                default: settings.kernel,
                family,
            },
            release(binding.build.kind),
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
    target: KernelKind,
) -> Write {
    let current = Preferences {
        default: settings.kernel,
        family,
    };
    let prior = match change.edit {
        PreferenceEdit::Default { before, .. } => before,
        PreferenceEdit::Override { before, .. } => current.default.for_profile(before),
    };
    let action = change.edit.reverse().reconcile(current, prior);
    // Applying may have been interrupted on either side of the atomic save.
    // Only undo the exact committed version, or accept the intact predecessor.
    let original = match action {
        Write::Conflict => return Write::Conflict,
        Write::Unchanged => switch_to(settings, profile, family, target),
        Write::Default(default) => {
            let mut next = settings.clone();
            next.kernel = default;
            switch_to(&next, profile, family, target)
        }
        Write::Override(previous) => switch_to(settings, profile, previous, target),
    };
    if original != Some(expected)
        || (action != Write::Unchanged
            && host_revision(settings, profile, family, target) != Some(change.after))
    {
        return Write::Conflict;
    }
    action
}

pub(super) fn validate_return(
    settings: &Settings,
    family: Option<KernelKind>,
    binding: &Binding,
    prior: &Binding,
) -> io::Result<()> {
    if binding.activation.is_some()
        || binding.profile != prior.profile
        || binding.source_revision != prior.source_revision
        || prior.build.kind == KernelKind::Mihomo
    {
        return Err(denied());
    }
    let mut previous = settings.clone();
    let mut choice = family;
    match reversal(
        settings,
        &binding.profile,
        family,
        binding.preference.ok_or_else(denied)?,
        binding.host_revision.ok_or_else(denied)?,
        binding.build.kind,
    ) {
        Write::Default(default) => previous.kernel = default,
        Write::Override(old) => choice = old,
        Write::Conflict | Write::Unchanged => return Err(denied()),
    }
    let host = super::committed_revision(
        &previous,
        &prior.profile,
        choice,
        prior.build.kind,
        prior.committed_host(),
    )
    .ok_or_else(denied)?;
    (prior.committed_host() == Some(host))
        .then_some(())
        .ok_or_else(denied)
}

/// Compute the exact host a reversal would restore, without performing it.
/// Only a still-owned edit may be projected. Launch requires the actual edit
/// to have been reversed and the original host to be authorized again.
pub(super) fn projected_host(
    settings: &Settings,
    profile: &str,
    family: Option<KernelKind>,
    undo: Option<&Binding>,
) -> Option<Revision> {
    let Some(binding) = undo else {
        return host_revision(settings, profile, family, KernelKind::Mihomo);
    };
    if let Some(device) = binding.device {
        if binding.profile != profile {
            return None;
        }
        super::device::published(settings, family, binding)?;
        return Some(device.previous_host);
    }
    if binding.activation.is_some() {
        return super::activation::previous_host(settings, profile, family, binding);
    }
    if binding.profile != profile {
        return None;
    }
    if binding.preference.is_none() {
        // A temporary switch has no setting to reverse. Authenticate both
        // host stamps against the same unchanged profile and preferences.
        binding.selection_revision?;
        if switch_to(settings, profile, family, binding.build.kind)? != binding.host_revision? {
            return None;
        }
        return host_revision(settings, profile, family, KernelKind::Mihomo);
    }
    let mut previous = settings.clone();
    let mut prior = family;
    match reversal(
        settings,
        profile,
        family,
        binding.preference?,
        binding.host_revision?,
        binding.build.kind,
    ) {
        Write::Default(default) => previous.kernel = default,
        Write::Override(choice) => prior = choice,
        Write::Unchanged | Write::Conflict => return None,
    }
    host_revision(&previous, profile, prior, KernelKind::Mihomo)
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
    if !binding.writes_settings() {
        return Ok(());
    }
    lifecycle
        .with_config(|| {
            confirm().map_err(|_changed| super::Issue::Stale)?;
            reverse(app, binding).map_err(|_save| super::Issue::Stale.into())
        })
        .map_err(|_save| denied())
}

pub(in crate::kernel::prepared) fn reverse(app: &AppHandle, binding: &Binding) -> io::Result<()> {
    if binding.device.is_some() {
        return super::device::publish(app, binding, true);
    }
    if binding.activation.is_some() {
        return super::activation::publish(app, binding, true);
    }
    let change = binding.preference.ok_or_else(denied)?;
    let expected = binding.host_revision.ok_or_else(denied)?;
    kernel_preference::publish(app, &binding.profile, |settings, family| {
        reversal(
            settings,
            &binding.profile,
            family,
            change,
            expected,
            binding.build.kind,
        )
    })
    .map_err(|_save| denied())
}

#[cfg(test)]
mod tests {
    use super::super::{fingerprint, switch_revision, NATIVE};
    use super::*;
    use KernelKind::Mihomo;
    const TARGET: KernelSelection = release(NATIVE);

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn managed_tun_saved_switch_binds_restart_and_refresh_to_the_same_profile_and_ports() {
        use super::super::{authorized, launch, running_revision};
        let name = "current.yaml";
        let settings = Settings {
            last_config: Some(name.into()),
            tun_enabled: Some(true),
            mixed_port: Some(7890),
            ..Settings::default()
        };
        if settings.to_global_prefs().tun_enabled != Some(false) {
            // An elevated desktop cannot use the suppressed ordinary predecessor.
            assert!(switch_revision(&settings, name, None).is_none());
            return;
        }
        for edit in [
            PreferenceEdit::Default {
                before: KernelSelection::MIHOMO,
                after: TARGET,
            },
            PreferenceEdit::Override {
                before: None,
                after: Some(NATIVE),
            },
        ] {
            let commit = project(&settings, name, None, edit, NATIVE).unwrap();
            let mut saved = settings.clone();
            let family = match edit {
                PreferenceEdit::Default { after, .. } => {
                    saved.kernel = after;
                    None
                }
                PreferenceEdit::Override { after, .. } => after,
            };
            assert!(launch(&saved, NATIVE).unwrap().elevated);
            assert_eq!(authorized(&saved, name, family), Ok((NATIVE, commit.after)));
            let refresh = |s: &Settings| {
                running_revision(s, name, family, NATIVE, Some([3; 32]), Some(commit.after))
            };
            assert_eq!(refresh(&saved), Some(commit.after));
            assert!(authorized(&saved, "other.yaml", family).is_err());
            saved.mixed_port = Some(7891);
            assert_ne!(refresh(&saved), Some(commit.after));
        }
    }

    #[test]
    fn managed_tun_temporary_undo_requires_both_original_host_stamps() {
        use zephyr_kernel::{BuildIdentity, KernelVersion, Platform};
        let name = "current.yaml";
        let mut settings = Settings {
            last_config: Some(name.into()),
            ..Settings::default()
        };
        if cfg!(any(windows, target_os = "macos"))
            && settings.to_global_prefs().tun_enabled == Some(false)
        {
            settings.tun_enabled = Some(true);
        }
        let mut saved = Binding {
            elevated: settings.tun_enabled == Some(true),
            profile: name.into(),
            build: Box::new(BuildIdentity {
                kind: NATIVE,
                version: KernelVersion::parse_token("1.0.0").unwrap(),
                platform: Platform::current(),
                executable_sha256: "a".repeat(64),
                archive_sha256: "b".repeat(64),
            }),
            host_revision: switch_revision(&settings, name, None),
            activation: None,
            device: None,
            preference: None,
            scope: [1; 32],
            source_revision: [2; 32],
            selection_revision: Some([3; 32]),
            intent_revision: 17,
        };
        let prior = host_revision(&settings, name, None, Mihomo).unwrap();
        assert_eq!(
            projected_host(&settings, name, None, Some(&saved)),
            Some(prior)
        );
        assert_eq!(
            projected_host(&settings, name, Some(Mihomo), Some(&saved)),
            None
        );
        saved.selection_revision = None;
        assert_eq!(projected_host(&settings, name, None, Some(&saved)), None);
        saved.selection_revision = Some([3; 32]);
        settings.webrtc_leak_protection = !settings.webrtc_leak_protection;
        assert_eq!(projected_host(&settings, name, None, Some(&saved)), None);
    }

    #[test]
    fn profile_kernel_clearing_an_override_binds_the_real_build_and_its_reversal() {
        let name = "work.yaml";
        for (target, other) in [(KernelKind::Xray, NATIVE), (NATIVE, KernelKind::Xray)] {
            let mut settings = Settings {
                last_config: Some(name.to_owned()),
                kernel: release(target),
                ..Settings::default()
            };
            let family = Some(Mihomo);
            let clear = PreferenceEdit::Override {
                before: family,
                after: None,
            };
            let before = switch_to(&settings, name, family, target).unwrap();
            let commit = project(&settings, name, family, clear, target).unwrap();
            assert!(permitted(&settings, name, family, commit, before, target));
            assert!(!permitted(&settings, name, family, commit, before, other));
            assert_eq!(
                reversal(&settings, name, None, commit, before, target),
                Write::Override(family)
            );
            assert_eq!(
                reversal(&settings, name, None, commit, before, other),
                Write::Conflict
            );
            settings.kernel = release(other);
            assert!(!permitted(&settings, name, family, commit, before, target));
            assert_eq!(
                reversal(&settings, name, None, commit, before, target),
                Write::Conflict
            );
        }
    }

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
            NATIVE,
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
            NATIVE,
        )
        .unwrap();
        for change in [global, local] {
            assert!(permitted(&settings, name, None, change, before, NATIVE));
            assert_eq!(
                reversal(&settings, name, None, change, before, NATIVE),
                Write::Unchanged
            );
            assert_eq!(
                reversal(&settings, name, Some(Mihomo), change, before, NATIVE),
                Write::Conflict
            );
            assert_eq!(
                reversal(&settings, name, None, change, [0; 32], NATIVE),
                Write::Conflict
            );
        }
        assert_eq!(
            reversal(&settings, name, Some(NATIVE), local, before, NATIVE),
            Write::Override(None)
        );
        settings.kernel = TARGET;
        assert_eq!(
            reversal(&settings, name, None, global, before, NATIVE),
            Write::Default(KernelSelection::MIHOMO)
        );
        assert_eq!(
            reversal(&settings, name, Some(NATIVE), local, before, NATIVE),
            Write::Conflict
        );
        assert!(!permitted(&settings, name, None, global, before, NATIVE));
        settings.tun_enabled = Some(true);
        assert_eq!(
            reversal(&settings, name, None, global, before, NATIVE),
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
        let default = project(&settings, name, None, global, NATIVE).unwrap();
        let profile = project(&settings, name, None, local, NATIVE).unwrap();
        assert_ne!(default.after, profile.after);
        assert_eq!(
            fingerprint(&settings, name, Some(NATIVE)),
            Some(profile.after)
        );
        assert!(project(&settings, name, Some(Mihomo), global, NATIVE).is_none());
        assert!(project(&settings, name, Some(Mihomo), clear, NATIVE).is_none());
        assert!(project(&settings, "other.yaml", None, local, NATIVE).is_none());
        settings.kernel = TARGET;
        assert_eq!(fingerprint(&settings, name, None), Some(default.after));
        let cleared = project(&settings, name, Some(Mihomo), clear, NATIVE).unwrap();
        assert_eq!(cleared.after, default.after);
        assert!(project(&settings, name, None, global, NATIVE).is_none());
        settings.webrtc_leak_protection = !settings.webrtc_leak_protection;
        assert_ne!(fingerprint(&settings, name, None), Some(default.after));
        assert_ne!(
            fingerprint(&settings, name, Some(NATIVE)),
            Some(profile.after)
        );
    }
}
