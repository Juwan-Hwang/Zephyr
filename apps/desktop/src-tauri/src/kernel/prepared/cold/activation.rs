//! A profile activation owns only the saved profile name. Bind both hosts
//! without changing the current selection during preparation. Never restore
//! an unrelated default or a concurrently edited profile.
use super::{denied, family, host_revision, AppHandle, Binding, KernelKind, Revision, Settings};
use crate::{
    core_manager::{core::crypto::lock_metadata, resolve_app_paths},
    kernel::providers::recovery::ProfileEdit,
    SettingsState,
};
use std::io;
use tauri::Manager as _;
use zephyr_kernel::selection::{Intent, Profile, Resolution, Session};

pub(in crate::kernel::prepared) fn project(
    settings: &Settings,
    name: &str,
    choice: Option<KernelKind>,
    kind: KernelKind,
    previous_choice: Option<KernelKind>,
    edit: &ProfileEdit,
) -> Option<Revision> {
    let current = Session::Running(Some(Profile {
        name: &edit.previous,
        family: previous_choice,
    }));
    let intent = Intent::Activate(Profile {
        name,
        family: choice,
    });
    let Resolution::Prepare { target, .. } = intent.resolve(settings.kernel, current) else {
        return None;
    };
    if name == edit.previous
        || target.kind != kind
        || settings.last_config.as_deref() != Some(&edit.previous)
    {
        return None;
    }
    let previous = settings.kernel.for_profile(previous_choice).kind;
    // A suppressed TUN preference is not general authority to start another
    // ordinary profile. Only the explicit move off a hosted device qualifies.
    if settings.tun_enabled == Some(true)
        && kind == KernelKind::Mihomo
        && !super::launch(settings, previous)?.elevated
    {
        return None;
    }
    let old = super::committed_revision(
        settings,
        &edit.previous,
        previous_choice,
        previous,
        Some(edit.previous_host),
    )?;
    if old != edit.previous_host {
        return None;
    }
    let mut next = settings.clone();
    next.last_config = Some(name.to_owned());
    host_revision(&next, name, choice, kind)
}

pub(super) fn previous_host(
    settings: &Settings,
    name: &str,
    choice: Option<KernelKind>,
    binding: &Binding,
) -> Option<Revision> {
    let edit = binding.activation.as_ref()?;
    if binding.preference.is_some()
        || edit.previous != name
        || settings.last_config.as_deref() != Some(&binding.profile)
    {
        return None;
    }
    let mut previous = settings.clone();
    previous.last_config = Some(name.to_owned());
    let old = host_revision(&previous, name, choice, KernelKind::Mihomo)?;
    (old == edit.previous_host).then_some(old)
}

fn decide(
    settings: &Settings,
    binding: &Binding,
    previous_choice: Option<KernelKind>,
    choice: Option<KernelKind>,
    reverse: bool,
) -> io::Result<Option<Settings>> {
    let edit = binding.activation.as_ref().ok_or_else(denied)?;
    let expected = binding.host_revision.ok_or_else(denied)?;
    let current = settings.last_config.as_deref().ok_or_else(denied)?;
    if binding.preference.is_some()
        || (current != edit.previous && (!reverse || current != binding.profile))
    {
        return Err(denied());
    }
    let mut previous = settings.clone();
    previous.last_config = Some(edit.previous.clone());
    if project(
        &previous,
        &binding.profile,
        choice,
        binding.build.kind,
        previous_choice,
        edit,
    ) != Some(expected)
    {
        return Err(denied());
    }
    if reverse {
        return Ok((current != edit.previous).then_some(previous));
    }
    previous.last_config = Some(binding.profile.clone());
    Ok(Some(previous))
}

// Projection can only preflight a previous managed delivery. The old
// session's normal policy must still authorize launch after reversal.
fn validate_return(
    settings: &Settings,
    binding: &Binding,
    prior: &Binding,
    previous_choice: Option<KernelKind>,
    choice: Option<KernelKind>,
) -> io::Result<()> {
    if binding.preference.is_some() && binding.build.kind == KernelKind::Mihomo {
        return super::preference::validate_return(settings, choice, binding, prior);
    }
    let edit = binding.activation.as_ref().ok_or_else(denied)?;
    if prior.profile != edit.previous
        || prior.build.kind == KernelKind::Mihomo
        || prior.build.kind != settings.kernel.for_profile(previous_choice).kind
        || prior.committed_host() != Some(edit.previous_host)
        || decide(settings, binding, previous_choice, choice, true)?.is_none()
    {
        return Err(denied());
    }
    Ok(())
}

pub(in crate::kernel::prepared) struct Return {
    paths: super::AppPaths,
    files: [super::ProviderFile; 2],
    current: Binding,
    prior: Binding,
}

impl Return {
    pub(in crate::kernel::prepared) fn prepare(
        app: &AppHandle,
        current: &Binding,
        prior: &Binding,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        let paths = resolve_app_paths(app).map_err(|_paths| denied())?;
        let pin = |binding: &Binding| {
            super::source(
                &paths.profiles_dir,
                &binding.profile,
                binding.source_revision,
                active,
            )
        };
        let files = [pin(current)?, pin(prior)?];
        let projection = Self {
            paths,
            files,
            current: current.clone(),
            prior: prior.clone(),
        };
        projection.confirm(app, prior)?;
        Ok(projection)
    }

    pub(in crate::kernel::prepared) fn confirm(
        &self,
        app: &AppHandle,
        prior: &Binding,
    ) -> io::Result<()> {
        if prior != &self.prior {
            return Err(denied());
        }
        let old = family(&self.paths, &prior.profile).map_err(|_meta| denied())?;
        let new = family(&self.paths, &self.current.profile).map_err(|_meta| denied())?;
        let state = app.state::<SettingsState>();
        let settings = state.0.try_lock().map_err(|_lock| denied())?;
        validate_return(&settings, &self.current, prior, old, new)?;
        drop(settings);
        super::ProviderFile::confirm_batch(&self.files, &self.paths.profiles_dir)
    }
}

pub(in crate::kernel::prepared) fn publish(
    app: &AppHandle,
    binding: &Binding,
    reverse: bool,
) -> io::Result<()> {
    let edit = binding.activation.as_ref().ok_or_else(denied)?;
    let paths = resolve_app_paths(app).map_err(|_paths| denied())?;
    let _transform =
        crate::lock_profile_transform_within(std::time::Duration::ZERO).ok_or_else(denied)?;
    let _metadata = lock_metadata();
    let previous = family(&paths, &edit.previous).map_err(|_meta| denied())?;
    let choice = family(&paths, &binding.profile).map_err(|_meta| denied())?;
    let state = app.state::<SettingsState>();
    let mut settings = state.0.try_lock().map_err(|_lock| denied())?;
    if let Some(next) = decide(&settings, binding, previous, choice, reverse)? {
        crate::persist_settings(app, &next).map_err(|_disk| denied())?;
        *settings = next;
    }
    drop(settings);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zephyr_kernel::{BuildIdentity, KernelSelection, KernelVersion, Platform};

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn managed_tun_activation_binds_both_hosts_before_and_after_reversal() {
        use KernelKind::{Mihomo, SingBox};
        for (previous, target) in [(Mihomo, SingBox), (SingBox, Mihomo)] {
            let mut settings = Settings {
                last_config: Some("first.yaml".into()),
                tun_enabled: Some(true),
                ..Settings::default()
            };
            let old = Some(previous);
            let new = Some(target);
            if settings.to_global_prefs().tun_enabled != Some(false) {
                // An elevated desktop cannot supply the ordinary half.
                assert!(super::super::launch(&settings, Mihomo).is_none());
                return;
            }
            let edit = ProfileEdit {
                previous: "first.yaml".into(),
                previous_host: host_revision(&settings, "first.yaml", old, previous).unwrap(),
            };
            let stamp = project(&settings, "second.yaml", new, target, old, &edit).unwrap();
            let mut committed = settings.clone();
            committed.last_config = Some("second.yaml".into());
            assert_eq!(
                host_revision(&committed, "second.yaml", new, target),
                Some(stamp)
            );
            assert_eq!(
                super::super::launch(&committed, target).unwrap().elevated,
                target == SingBox
            );
            if previous == Mihomo {
                assert!(project(&settings, "second.yaml", old, previous, old, &edit).is_none());
            }
            settings.tun_enabled = Some(false);
            assert!(project(&settings, "second.yaml", new, target, old, &edit).is_none());
            committed.protect_during_disconnect = Some(true);
            assert_eq!(
                host_revision(&committed, "second.yaml", new, target),
                Some(stamp)
            );
        }
    }

    #[test]
    fn profile_activation_projects_bundled_mihomo_target() {
        let original = Settings {
            last_config: Some("singbox.yaml".into()),
            kernel: KernelSelection {
                kind: KernelKind::SingBox,
                ..KernelSelection::default()
            },
            ..Settings::default()
        };
        let previous_host =
            host_revision(&original, "singbox.yaml", None, KernelKind::SingBox).unwrap();
        let edit = ProfileEdit {
            previous: "singbox.yaml".into(),
            previous_host,
        };

        let projected = project(
            &original,
            "mihomo.yaml",
            Some(KernelKind::Mihomo),
            KernelKind::Mihomo,
            None,
            &edit,
        );
        assert!(projected.is_some());

        let mut changed_predecessor = original;
        changed_predecessor.webrtc_leak_protection = !changed_predecessor.webrtc_leak_protection;
        assert!(project(
            &changed_predecessor,
            "mihomo.yaml",
            Some(KernelKind::Mihomo),
            KernelKind::Mihomo,
            None,
            &edit,
        )
        .is_none());
    }

    #[test]
    fn profile_kernel_reversal_requires_the_committed_managed_host_and_both_choices() {
        for previous in [KernelKind::Xray, KernelKind::SingBox] {
            for target in [KernelKind::SingBox, KernelKind::Xray, KernelKind::Mihomo] {
                let original = Settings {
                    last_config: Some("first.yaml".into()),
                    ..Settings::default()
                };
                let old = Some(previous);
                let new = Some(target);
                let previous_host = host_revision(&original, "first.yaml", old, previous).unwrap();
                let edit = ProfileEdit {
                    previous: "first.yaml".into(),
                    previous_host,
                };
                let binding = Binding {
                    elevated: false,
                    profile: "second.yaml".to_owned(),
                    build: Box::new(BuildIdentity {
                        kind: target,
                        version: KernelVersion::parse_token("1.0.0").unwrap(),
                        platform: Platform::current(),
                        executable_sha256: "a".repeat(64),
                        archive_sha256: "b".repeat(64),
                    }),
                    scope: [1; 32],
                    host_revision: project(&original, "second.yaml", new, target, old, &edit),
                    activation: Some(edit),
                    device: None,
                    preference: None,
                    source_revision: [2; 32],
                    selection_revision: None,
                    intent_revision: 2,
                };
                let mut prior = binding.clone();
                prior.profile = "first.yaml".into();
                prior.build.kind = previous;
                prior.activation = None;
                prior.host_revision = Some(previous_host);
                let active = decide(&original, &binding, old, new, false)
                    .unwrap()
                    .unwrap();
                assert!(validate_return(&active, &binding, &prior, old, new).is_ok());
                assert!(validate_return(&original, &binding, &prior, old, new).is_err());
                assert!(validate_return(&active, &binding, &prior, None, new).is_err());
                assert!(validate_return(&active, &binding, &prior, old, None).is_err());
                assert_eq!(
                    super::previous_host(&active, "first.yaml", old, &binding),
                    None
                );
                prior.host_revision = Some([0; 32]);
                assert!(validate_return(&active, &binding, &prior, old, new).is_err());
            }
        }
    }

    #[test]
    fn profile_kernel_activation_has_one_conditional_write_and_reversible_owner() {
        for target in [KernelKind::Xray, KernelKind::SingBox] {
            let original = Settings {
                last_config: Some("first.yaml".into()),
                ..Settings::default()
            };
            let previous_host =
                host_revision(&original, "first.yaml", None, KernelKind::Mihomo).unwrap();
            let edit = ProfileEdit {
                previous: "first.yaml".to_owned(),
                previous_host,
            };
            let binding = Binding {
                elevated: false,
                profile: "second.yaml".to_owned(),
                build: Box::new(BuildIdentity {
                    kind: target,
                    version: KernelVersion::parse_token("1.0.0").unwrap(),
                    platform: Platform::current(),
                    executable_sha256: "a".repeat(64),
                    archive_sha256: "b".repeat(64),
                }),
                scope: [1; 32],
                host_revision: project(&original, "second.yaml", Some(target), target, None, &edit),
                activation: Some(edit),
                device: None,
                preference: None,
                source_revision: [2; 32],
                selection_revision: None,
                intent_revision: 2,
            };
            let write = |settings: &Settings, reverse| {
                decide(settings, &binding, None, Some(target), reverse)
            };
            let active = write(&original, false).unwrap().unwrap();
            assert_eq!(active.last_config.as_deref(), Some("second.yaml"));
            assert_eq!(active.kernel, original.kernel);
            assert!(write(&active, false).is_err());
            assert!(write(&original, true).unwrap().is_none());
            assert_eq!(
                super::previous_host(&active, "first.yaml", None, &binding),
                Some(previous_host)
            );
            let restored = write(&active, true).unwrap().unwrap();
            assert_eq!(restored.last_config, original.last_config);
            for reverse in [true, false] {
                assert!(decide(
                    &original,
                    &binding,
                    Some(KernelKind::Mihomo),
                    Some(target),
                    reverse
                )
                .is_err());
                assert!(decide(&original, &binding, None, None, reverse).is_err());
                let mut changed = active.clone();
                changed.last_config = Some("third.yaml".to_owned());
                assert!(write(&changed, reverse).is_err());
                let mut changed = original.clone();
                changed.webrtc_leak_protection = !changed.webrtc_leak_protection;
                assert!(write(&changed, reverse).is_err());
            }
        }
    }
}
