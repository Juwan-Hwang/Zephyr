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
        || kind == KernelKind::Mihomo
        || settings.last_config.as_deref() != Some(&edit.previous)
    {
        return None;
    }
    let old = host_revision(
        settings,
        &edit.previous,
        previous_choice,
        KernelKind::Mihomo,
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

pub(super) fn publish(app: &AppHandle, binding: &Binding, reverse: bool) -> io::Result<()> {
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
    use zephyr_kernel::{BuildIdentity, KernelVersion, Platform};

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
