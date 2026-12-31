//! Only a separately authorized handoff may edit the bundled device setting.
//! The saved preference can already be on while an ordinary process is running.
use super::{denied, device_policy, family, host_revision, AppHandle, Binding, Revision, Settings};
use crate::{
    core_manager::{core::crypto::lock_metadata, resolve_app_paths},
    kernel::providers::recovery::DeviceEdit,
    SettingsState,
};
use std::{io, sync::Arc};
use tauri::Manager as _;
use zephyr_kernel::{KernelKind, Platform};
use zephyr_kernel_install::recovery::{BundledLaunch, Store};

pub(in crate::kernel::prepared) fn project(
    settings: &Settings,
    profile: &str,
    choice: Option<KernelKind>,
    enable: bool,
) -> Option<(DeviceEdit, Revision)> {
    let mut next = settings.clone();
    next.tun_enabled = Some(enable);
    // The elevated half must always be explicitly enabled, including when
    // returning to it after an interrupted request to switch it off.
    if !device_policy(if enable { &next } else { settings }) {
        return None;
    }
    let stamp = |s| host_revision(s, profile, choice, KernelKind::Mihomo);
    let edit = DeviceEdit {
        before: settings.tun_enabled,
        previous_host: stamp(settings)?,
    };
    Some((edit, stamp(&next)?))
}

fn validated(
    settings: &Settings,
    choice: Option<KernelKind>,
    binding: &Binding,
) -> Option<DeviceEdit> {
    let edit = binding.device?;
    if binding.build.kind != KernelKind::Mihomo
        || binding.build.platform != Platform::current()
        || binding.preference.is_some()
        || binding.activation.is_some()
        || binding.selection_revision.is_some()
    {
        return None;
    }
    let mut previous = settings.clone();
    previous.tun_enabled = edit.before;
    let stamps = project(&previous, &binding.profile, choice, binding.elevated)?;
    (stamps == (edit, binding.host_revision?)).then_some(edit)
}

pub(super) fn published(
    settings: &Settings,
    choice: Option<KernelKind>,
    binding: &Binding,
) -> Option<()> {
    validated(settings, choice, binding)?;
    (settings.tun_enabled == Some(binding.elevated)).then_some(())
}

fn change(
    current: Option<bool>,
    before: Option<bool>,
    enable: bool,
    reverse: bool,
) -> io::Result<Option<bool>> {
    if current != before && (!reverse || current != Some(enable)) {
        return Err(denied());
    }
    Ok(if reverse { before } else { Some(enable) })
}

pub(super) fn publish(app: &AppHandle, binding: &Binding, reverse: bool) -> io::Result<()> {
    let paths = resolve_app_paths(app).map_err(|_paths| denied())?;
    let _transform =
        crate::lock_profile_transform_within(std::time::Duration::ZERO).ok_or_else(denied)?;
    let _metadata = lock_metadata();
    let choice = family(&paths, &binding.profile).map_err(|_meta| denied())?;
    let state = app.state::<SettingsState>();
    let mut settings = state.0.try_lock().map_err(|_lock| denied())?;
    let edit = validated(&settings, choice, binding).ok_or_else(denied)?;
    let value = change(settings.tun_enabled, edit.before, binding.elevated, reverse)?;
    if value != settings.tun_enabled {
        let mut next = settings.clone();
        next.tun_enabled = value;
        crate::persist_settings(app, &next).map_err(|_disk| denied())?;
        *settings = next;
    }
    drop(settings);
    Ok(())
}

/// Only called if the current settings no longer admit the predecessor.
/// Recheck its exact delivery before reversing a durable preference write.
pub(in crate::kernel::prepared) fn recover(
    app: &AppHandle,
    store: &Store,
    key: &[u8; 32],
    expected: &zephyr_kernel::recovery::Journal,
    stopping: &dyn Fn() -> bool,
) -> io::Result<(super::bundled::Standby, Arc<super::bundled::Access>)> {
    use super::super::admission::Lifecycle;
    use zephyr_kernel::recovery::Resume;
    let active = || !stopping() && matches!(store.stop_requested(), Ok(false));
    let transition = expected.active().ok_or_else(denied)?;
    if !matches!(
        expected.resume(),
        Resume::RollBack | Resume::VerifyTarget | Resume::VerifyRestore(_)
    ) || !active()
        || store.read()? != *expected
    {
        return Err(denied());
    }
    store.require_retired()?;
    let paths = resolve_app_paths(app).map_err(|_paths| denied())?;
    let exe = super::get_core_exe_path(app).map_err(|_exe| denied())?;
    let launch = BundledLaunch::verify(&paths.core_dir, &exe, &[], &active)?;
    let profile = app
        .state::<SettingsState>()
        .0
        .try_lock()
        .map_err(|_lock| denied())?
        .last_config
        .clone()
        .ok_or_else(denied)?;
    let edit =
        super::bundled::Binding::interrupted_device(store, key, &launch, transition, &profile)?;
    let previous = transition.fallback.ok_or_else(denied)?;
    let (standby, host) = super::reopen_for(app, store, key, previous, &active, Some(&edit))?;
    let lifecycle = tokio::runtime::Handle::current()
        .block_on(Lifecycle::acquire(app))
        .map_err(|_lock| denied())?;
    super::preference::rollback_checked(app, &lifecycle, &edit, || {
        if !active() || store.read()? != *expected {
            return Err(denied());
        }
        store.require_retired()?;
        standby.confirm()?;
        host.confirm_for(&standby.binding, Some(&edit))
    })?;
    drop(lifecycle);
    host.confirm(&standby.binding)?;
    let access = host.policy(app, standby.binding.elevated, None);
    Ok((standby, access))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reversal_preserves_unset_and_never_overwrites_a_third_value() {
        for before in [None, Some(false), Some(true)] {
            for enabled in [true, false] {
                let after = change(before, before, enabled, false).unwrap();
                assert_eq!(after, Some(enabled));
                assert_eq!(change(after, before, enabled, true).unwrap(), before);
                assert_eq!(change(before, before, enabled, true).unwrap(), before);
                for other in [None, Some(false), Some(true)] {
                    if other != before {
                        assert!(change(other, before, enabled, false).is_err());
                        assert_eq!(change(other, before, enabled, true).is_ok(), other == after);
                    }
                }
            }
        }
    }

    #[test]
    fn only_an_ordinary_desktop_with_host_support_can_project_both_hosts() {
        let name = "work.yaml";
        let mut s = Settings {
            last_config: Some(name.into()),
            tun_enabled: None,
            ..Settings::default()
        };
        let ordinary = cfg!(any(windows, target_os = "macos"))
            && s.to_global_prefs().tun_enabled == Some(false);
        let enable = project(&s, name, None, true);
        assert_eq!(enable.is_some(), ordinary);
        assert!(project(&s, name, None, false).is_none());
        assert!(project(&s, name, Some(KernelKind::SingBox), true).is_none());
        assert!(project(&s, "other.yaml", None, true).is_none());
        s.tun_enabled = Some(true);
        let suppressed = project(&s, name, None, true);
        assert_eq!(suppressed.is_some(), ordinary);
        let disable = project(&s, name, None, false);
        assert_eq!(disable.is_some(), ordinary);
        if let Some((previous, after)) = disable {
            assert_eq!(suppressed.unwrap().1, previous.previous_host);
            assert_eq!(enable.unwrap().1, previous.previous_host);
            assert_ne!(previous.previous_host, after);
            s.mixed_port = Some(18901);
            assert_ne!(project(&s, name, None, false).unwrap().1, after);
        }
        s.allow_lan = Some(true);
        assert!(project(&s, name, None, false).is_none());
        assert!(project(&s, name, None, true).is_none());
    }
}
