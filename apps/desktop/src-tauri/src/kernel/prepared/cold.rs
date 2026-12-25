//! A sealed delivery proves what ran. To resume it the host must still
//! authorize the same profile, preferences and unprivileged installation.
use super::{managed::Request, providers::recovery::Binding, AppHandle, NATIVE};
use crate::{
    core_manager::{
        core::{crypto, session::ManagedAccess},
        resolve_app_paths,
    },
    KernelChannel, Settings, SettingsState,
};
use sha2::{Digest as _, Sha256};
use std::{io, path::Path, sync::Arc};
use tauri::Manager as _;
use zephyr_core::config::sanitizer::sanitize_config_file_name;
use zephyr_kernel_install::{read_provider_file, ProviderFile, VerifiedBuild};

type Revision = [u8; 32];

fn fingerprint(settings: &Settings, profile: &str) -> Option<Revision> {
    if settings.last_config.as_deref() != Some(profile)
        || settings.kernel.kind != NATIVE
        || settings.kernel.flavor != zephyr_kernel::Flavor::Release
        || settings.tun_enabled == Some(true)
        || settings.protect_during_disconnect
        || settings
            .kernel_args
            .get(&NATIVE)
            .is_some_and(|args| !args.is_empty())
        || settings
            .kernel_channel
            .get(&NATIVE)
            .copied()
            .unwrap_or_default()
            != KernelChannel::Pinned
    {
        return None;
    }
    // Bind routing and protection choices, excluding unrelated UI preferences.
    let bytes = serde_json::to_vec(&(
        "zephyr/managed-host/v1",
        profile,
        settings.kernel,
        settings.node_federation,
        (
            &settings.mode,
            settings.tun_enabled,
            settings.allow_lan,
            settings.ipv6,
        ),
        (settings.mixed_port, settings.socks_port, settings.http_port),
        (
            settings.dns_rewrite_enabled,
            &settings.dns_nameservers,
            &settings.dns_fallbacks,
        ),
        settings.unified_delay,
        settings.webrtc_leak_protection,
        settings.last_proxy_selection.get(profile),
        settings.primary_group_preference.get(profile),
    ))
    .ok()?;
    Some(Sha256::digest(bytes).into())
}

pub(super) fn revision(app: &AppHandle, request: &Request) -> Option<Revision> {
    // A grant made for a particular operation has no cross-session authority.
    if !request.private_urls.is_empty()
        || !request.files.is_empty()
        || request.input.approved_native_revision.is_some()
        || request.build.is_some()
    {
        return None;
    }
    let state = app.state::<SettingsState>();
    let settings = state.0.lock().ok()?;
    let stamp = fingerprint(&settings, &request.profile);
    drop(settings);
    stamp
}

fn denied() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

/// Verify the source before taking lifecycle locks. Keep the actual file
/// version through the last authorization, even for encrypted profiles.
fn source(
    home: &Path,
    profile: &str,
    expected: Revision,
    active: &dyn Fn() -> bool,
) -> io::Result<ProviderFile> {
    let name = sanitize_config_file_name(profile.to_owned()).map_err(|_name| denied())?;
    if name != profile || name == "run_config.yaml" {
        return Err(denied());
    }
    let bytes = read_provider_file(home, &name, 32 * 1024 * 1024, active)?;
    let stored = Sha256::digest(&bytes).into();
    let text = crypto::decode_profile(String::from_utf8(bytes).map_err(|_utf8| denied())?)
        .map_err(|_crypto| denied())?;
    if Revision::from(Sha256::digest(text.as_bytes())) != expected {
        return Err(denied());
    }
    ProviderFile::verify(home, &name, stored, active)
}

pub(super) fn access(
    app: &AppHandle,
    binding: &Binding,
    active: &dyn Fn() -> bool,
) -> io::Result<ManagedAccess> {
    let expected = binding.host_revision.ok_or_else(denied)?;
    let paths = resolve_app_paths(app).map_err(|_paths| denied())?;
    let root = paths.app_data_dir.join("kernels");
    let profiles = paths.profiles_dir;
    let settings = Arc::clone(&app.state::<SettingsState>().0);
    let profile = binding.profile.clone();
    let digest = binding.source_revision;
    let files = [source(&profiles, &profile, digest, active)?];
    let access = ManagedAccess {
        authorize: Arc::new(move |saved| {
            if saved.profile != profile
                || saved.source_revision != digest
                || saved.build.kind != NATIVE
                || saved.host_revision != Some(expected)
            {
                return Err(denied());
            }
            let guard = settings.lock().map_err(|_lock| denied())?;
            let current = fingerprint(&guard, &profile);
            drop(guard);
            if current != Some(expected) {
                return Err(denied());
            }
            ProviderFile::confirm_batch(&files, &profiles)
        }),
        resolve: Arc::new(move |saved| VerifiedBuild::reopen(&root, &saved.build, None)),
    };
    (access.authorize)(binding)?;
    Ok(access)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cold_authority_tracks_selection_protection_and_source() -> io::Result<()> {
        let profile = "a.yaml";
        let mut settings = Settings {
            last_config: Some(profile.to_owned()),
            ..Settings::default()
        };
        assert_eq!(fingerprint(&settings, profile), None);
        settings.kernel.kind = NATIVE;
        let initial = fingerprint(&settings, profile).ok_or_else(denied)?;
        settings.close_to_tray = !settings.close_to_tray;
        assert_eq!(fingerprint(&settings, profile), Some(initial));
        assert_eq!(fingerprint(&settings, "b.yaml"), None);
        settings.webrtc_leak_protection = !settings.webrtc_leak_protection;
        assert_ne!(fingerprint(&settings, profile), Some(initial));
        settings
            .kernel_channel
            .insert(NATIVE, KernelChannel::Latest);
        assert_eq!(fingerprint(&settings, profile), None);
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(profile);
        let body = b"# local\r\nmode: rule\r\n";
        std::fs::write(&path, body)?;
        let digest = Sha256::digest(body).into();
        assert!(source(dir.path(), "../a.yaml", digest, &|| true).is_err());
        assert!(source(dir.path(), profile, [0; 32], &|| true).is_err());
        let files = [source(dir.path(), profile, digest, &|| true)?];
        std::fs::write(path, b"mode: direct\n")?;
        assert!(ProviderFile::confirm_batch(&files, dir.path()).is_err());
        Ok(())
    }
}
