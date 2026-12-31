//! A sealed delivery proves what ran. To resume it the host must still
//! authorize the same profile, preferences, installation and launch host.
use super::{managed::Request, providers::recovery::Binding, AppHandle, Base, Issue};
use crate::{
    core_manager::core::{
        core_process::{get_core_exe_path, user_stopped_since},
        session::{RecoveryAccess, RecoverySource},
    },
    kernel::{state::ProfileSource, supervisor::bundled},
};
use crate::{
    core_manager::{
        core::{
            crypto, kernel_preference::canonical_family as family, session::ManagedAccess, AppPaths,
        },
        resolve_app_paths,
    },
    KernelChannel, Settings, SettingsState,
};
use sha2::{Digest as _, Sha256};
use std::{
    io,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tauri::Manager as _;
use zephyr_core::config::sanitizer::sanitize_config_file_name;
use zephyr_kernel::{control::Mode, recovery::Snapshot, KernelKind};
use zephyr_kernel_install::recovery::{BundledLaunch, SealedSnapshot, Store};
use zephyr_kernel_install::{
    read_provider_file, BuildReceipt, ProfileRevision, ProviderFile, VerifiedBuild,
};

type Revision = [u8; 32];

pub(super) mod activation;
pub(super) mod device;
pub(super) mod preference;

#[cfg(test)]
use super::NATIVE;

#[cfg(test)]
fn fingerprint(
    settings: &Settings,
    profile: &str,
    override_kind: Option<KernelKind>,
) -> Option<Revision> {
    host_revision(settings, profile, override_kind, NATIVE)
}

// A foreground switch can outlive the app without changing its global
// default. Bind both the original preference and the explicit target.
#[cfg(test)]
fn switch_revision(
    settings: &Settings,
    profile: &str,
    override_kind: Option<KernelKind>,
) -> Option<Revision> {
    switch_to(settings, profile, override_kind, NATIVE)
}

pub(super) fn switch_to(
    settings: &Settings,
    profile: &str,
    override_kind: Option<KernelKind>,
    target: KernelKind,
) -> Option<Revision> {
    if target == KernelKind::Mihomo {
        let source = settings.kernel.for_profile(override_kind).kind;
        if settings.dns_rewrite_enabled == Some(true)
            || !settings.custom_args.is_empty()
            || launch(settings, target)?.elevated
        {
            return None;
        }
        let baseline = host_revision(settings, profile, override_kind, source)?;
        return Some(
            Sha256::new()
                .chain_update(b"zephyr/bundled-switch/v1")
                .chain_update(baseline)
                .finalize()
                .into(),
        );
    }
    let baseline = host_revision(settings, profile, override_kind, KernelKind::Mihomo)?;
    switch_stamp(settings, baseline, target)
}

fn switch_stamp(settings: &Settings, baseline: Revision, target: KernelKind) -> Option<Revision> {
    if !matches!(target, KernelKind::SingBox | KernelKind::Xray) {
        return None;
    }
    let domain = if launch(settings, target)?.elevated {
        "zephyr/foreground-switch/device-only/v1"
    } else {
        "zephyr/foreground-switch/v1"
    };
    Some(
        Sha256::new()
            .chain_update(domain)
            .chain_update(baseline)
            .chain_update(target.id())
            .finalize()
            .into(),
    )
}

fn pinned(settings: &Settings, kind: KernelKind) -> bool {
    settings.kernel_args.get(&kind).is_none_or(Vec::is_empty)
        && settings
            .kernel_channel
            .get(&kind)
            .copied()
            .unwrap_or_default()
            == KernelChannel::Pinned
}

// A profile's own tun.enable or an installed service is never a grant.
fn device_policy(settings: &Settings) -> bool {
    cfg!(any(windows, target_os = "macos"))
        && settings.tun_enabled == Some(true)
        && settings.allow_lan != Some(true)
        && settings.dns_rewrite_enabled != Some(true)
        && settings.custom_args.is_empty()
}

pub(super) fn launch(settings: &Settings, kind: KernelKind) -> Option<super::providers::Launch> {
    if !pinned(settings, kind) {
        return None;
    }
    if super::supports_unprivileged_policy(settings) {
        return Some(super::providers::Launch::default());
    }
    if !device_policy(settings) {
        return None;
    }
    // Ordinary bundled starts still suppress TUN. A hosted predecessor
    // requires its own process receipt and independent device observation.
    let elevated = match kind {
        KernelKind::SingBox => true,
        KernelKind::Mihomo if settings.to_global_prefs().tun_enabled == Some(false) => false,
        KernelKind::Mihomo | KernelKind::Xray => return None,
    };
    Some(super::providers::Launch {
        elevated,
        ..super::providers::Launch::default()
    })
}

pub(super) fn host_revision(
    settings: &Settings,
    profile: &str,
    override_kind: Option<KernelKind>,
    kind: KernelKind,
) -> Option<Revision> {
    // An unrelated default cannot revoke an explicit profile choice. Clearing
    // that choice invalidates a plan even if the family stays the same.
    let selected = settings.kernel.for_profile(override_kind);
    if settings.last_config.as_deref() != Some(profile)
        || selected.kind != kind
        || (kind == KernelKind::Mihomo && !settings.custom_args.is_empty())
        || selected.flavor != zephyr_kernel::Flavor::Release
    {
        return None;
    }
    let launch = launch(settings, kind)?;
    // Bind routing and protection choices, excluding unrelated UI preferences.
    let bytes = serde_json::to_vec(&(
        if launch.elevated {
            "zephyr/managed-host/device-only/v1"
        } else {
            "zephyr/managed-host/v2"
        },
        profile,
        (selected, override_kind),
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

pub(super) fn activation_stamp(
    paths: &AppPaths,
    settings: &Settings,
    request: &Request,
    choice: Option<KernelKind>,
) -> Option<Revision> {
    if request.intent != super::managed::Intent::Activate
        || request.preference.is_some()
        || request.selection_revision.is_some()
        || !matches!(
            request.input.selections,
            super::providers::Selections::Profile(_)
        )
        || settings.dns_rewrite_enabled == Some(true)
        || !settings.custom_args.is_empty()
    {
        return None;
    }
    let edit = request.activation.as_ref()?;
    let old = family(paths, &edit.previous).ok()?;
    activation::project(
        settings,
        &request.profile,
        choice,
        request.target,
        old,
        edit,
    )
}

// A published extension can outlive removal of a redundant override. Only
// accept the old explicit stamp if inheritance independently authorizes the
// very same host now. New plans and preference writes still use host_revision.
pub(super) fn committed_revision(
    settings: &Settings,
    profile: &str,
    choice: Option<KernelKind>,
    target: KernelKind,
    expected: Option<Revision>,
) -> Option<Revision> {
    let current = host_revision(settings, profile, choice, target)?;
    if target != KernelKind::Mihomo
        && choice.is_none()
        && expected.is_some_and(|old| old != current)
    {
        let explicit = host_revision(settings, profile, Some(target), target)?;
        if expected == Some(explicit) {
            return Some(explicit);
        }
    }
    Some(current)
}

pub(super) fn running_revision(
    settings: &Settings,
    profile: &str,
    choice: Option<KernelKind>,
    target: KernelKind,
    selection: Option<Revision>,
    expected: Option<Revision>,
) -> Option<Revision> {
    committed_revision(settings, profile, choice, target, expected)
        .or_else(|| selection.and_then(|_| switch_to(settings, profile, choice, target)))
}

pub(super) fn revision(app: &AppHandle, request: &Request) -> Option<Revision> {
    // A grant made for a particular operation has no cross-session authority.
    if !request.private_urls.is_empty()
        || !request.files.is_empty()
        || request.input.approved_native_revision.is_some()
    {
        return None;
    }
    let paths = resolve_app_paths(app).ok()?;
    let choice = family(&paths, &request.profile).ok()?;
    let state = app.state::<SettingsState>();
    let settings = state.0.lock().ok()?;
    if launch(&settings, request.target)? != request.input.launch {
        return None;
    }
    if request.activation.is_some() {
        return activation_stamp(&paths, &settings, request, choice);
    }
    if !preference::valid(&settings, request, choice) {
        return None;
    }
    let restart = || {
        running_revision(
            &settings,
            &request.profile,
            choice,
            request.target,
            request.selection_revision,
            request.host_revision,
        )
    };
    let stamp = match &request.input.selections {
        super::providers::Selections::Bundled(_) => {
            switch_to(&settings, &request.profile, choice, request.target)
        }
        super::providers::Selections::Managed(_)
            if request.intent == super::managed::Intent::Restart =>
        {
            restart()
        }
        #[cfg(target_os = "linux")]
        super::providers::Selections::Routed(_)
            if request.intent == super::managed::Intent::Restart =>
        {
            restart()
        }
        #[cfg(target_os = "linux")]
        super::providers::Selections::Routed(_) => return None,
        super::providers::Selections::Managed(_) | super::providers::Selections::Profile(_) => {
            host_revision(&settings, &request.profile, choice, request.target)
        }
    };
    drop(settings);
    stamp
}

pub(super) fn authorized(
    settings: &Settings,
    profile: &str,
    family: Option<KernelKind>,
) -> Result<(KernelKind, Revision), Issue> {
    let target = settings.kernel.for_profile(family);
    if target.flavor != zephyr_kernel::Flavor::Release
        || settings.dns_rewrite_enabled == Some(true)
        || !settings.custom_args.is_empty()
    {
        return Err(Issue::Selection);
    }
    let stamp = host_revision(settings, profile, family, target.kind).ok_or(Issue::Stale)?;
    Ok((target.kind, stamp))
}

pub(super) fn confirm_published(app: &AppHandle, binding: &Binding) -> Result<(), Issue> {
    let paths = resolve_app_paths(app).map_err(|_paths| Issue::Unavailable)?;
    let choice = family(&paths, &binding.profile).map_err(|_profile| Issue::Read)?;
    let state = app.state::<SettingsState>();
    let settings = state.0.try_lock().map_err(|_lock| Issue::Busy)?;
    if binding.device.is_some() {
        return device::published(&settings, choice, binding).ok_or(Issue::Stale);
    }
    if !binding.writes_settings() {
        return (switch_to(&settings, &binding.profile, choice, KernelKind::Mihomo)
            .is_some_and(|stamp| Some(stamp) == binding.host_revision))
        .then_some(())
        .ok_or(Issue::Stale);
    }
    let (kind, stamp) = authorized(&settings, &binding.profile, choice)?;
    let active = settings.last_config.as_deref() == Some(binding.profile.as_str());
    drop(settings);
    if !active || kind != KernelKind::Mihomo || Some(stamp) != binding.committed_host() {
        return Err(Issue::Stale);
    }
    Ok(())
}

/// Never queue behind a settings writer while holding the run-config guard.
pub(super) fn confirm_switch(app: &AppHandle, request: &Request) -> Result<(), Issue> {
    let paths = resolve_app_paths(app).map_err(|_paths| Issue::Unavailable)?;
    let choice = family(&paths, &request.profile).map_err(|_invalid| Issue::Stale)?;
    let state = app.state::<SettingsState>();
    let settings = state.0.try_lock().map_err(|error| match error {
        std::sync::TryLockError::WouldBlock => Issue::Busy,
        std::sync::TryLockError::Poisoned(_) => Issue::Unavailable,
    })?;
    let stamp =
        switch_to(&settings, &request.profile, choice, request.target).ok_or(Issue::Stale)?;
    if launch(&settings, request.target).as_ref() != Some(&request.input.launch)
        || (request.input.launch.elevated && !request.device_switch())
    {
        return Err(Issue::Privilege);
    }
    if !preference::valid(&settings, request, choice) {
        return Err(Issue::Stale);
    }
    drop(settings);
    if Some(stamp) != request.host_revision {
        return Err(Issue::Stale);
    }
    Ok(())
}

fn denied() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

/// Verify the source before taking lifecycle locks. Keep the actual file
/// version through the last authorization, even for encrypted profiles.
pub(super) fn source(
    home: &Path,
    profile: &str,
    expected: Revision,
    active: &dyn Fn() -> bool,
) -> io::Result<ProviderFile> {
    let (text, file) = read_profile(home, profile, active)?;
    if Revision::from(Sha256::digest(text.as_bytes())) != expected {
        return Err(denied());
    }
    Ok(file)
}

pub(super) fn read_profile(
    home: &Path,
    profile: &str,
    active: &dyn Fn() -> bool,
) -> io::Result<(String, ProviderFile)> {
    let name = sanitize_config_file_name(profile.to_owned()).map_err(|_name| denied())?;
    if name != profile || name == "run_config.yaml" {
        return Err(denied());
    }
    let bytes = read_provider_file(home, &name, 32 * 1024 * 1024, active)?;
    let stored = Sha256::digest(&bytes).into();
    let text = crypto::decode_profile(String::from_utf8(bytes).map_err(|_utf8| denied())?)
        .map_err(|_crypto| denied())?;
    Ok((text, ProviderFile::verify(home, &name, stored, active)?))
}

pub(super) fn access(
    app: &AppHandle,
    binding: &Binding,
    active: &dyn Fn() -> bool,
) -> io::Result<ManagedAccess> {
    // A replay can never exercise the admission grant of a previous process.
    policy(app, binding, active, None, binding.source_revision, None)
}

// Only the scheduler can attest that the file was replaced by its own
// successful save. The archived predecessor still has its original digest.
pub(super) fn after_save(
    app: &AppHandle,
    binding: &Binding,
    saved: Revision,
    staged: Option<&ProfileRevision>,
) -> io::Result<ManagedAccess> {
    policy(app, binding, &|| true, None, saved, staged)
}

pub(super) struct LaunchAccess {
    pub policy: ManagedAccess,
    pending: Arc<AtomicBool>,
}

impl LaunchAccess {
    pub fn prepare(
        app: &AppHandle,
        binding: &Binding,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        let pending = Arc::new(AtomicBool::new(
            binding.preference.is_some() || binding.activation.is_some(),
        ));
        let policy = policy(
            app,
            binding,
            active,
            Some(Arc::clone(&pending)),
            binding.source_revision,
            None,
        )?;
        Ok(Self { policy, pending })
    }

    pub fn verified(
        &self,
        app: &AppHandle,
        lifecycle: &super::admission::Lifecycle,
        binding: &Binding,
    ) -> io::Result<()> {
        if binding.preference.is_some() || binding.activation.is_some() {
            lifecycle
                .with_config(|| Ok(preference::commit(app, binding)))
                .map_err(|_lock| io::ErrorKind::WouldBlock)??;
            self.pending.store(false, Ordering::Release);
            (self.policy.authorize)(binding)?;
        }
        Ok(())
    }
}

pub(super) fn receipt(
    home: &Path,
    expected: &zephyr_kernel::BuildIdentity,
) -> io::Result<Option<BuildReceipt>> {
    let key = crypto::kernel_snapshot_key().ok_or_else(denied)?;
    BuildReceipt::for_identity(home, &key, expected)
}

fn policy(
    app: &AppHandle,
    binding: &Binding,
    active: &dyn Fn() -> bool,
    pending: Option<Arc<AtomicBool>>,
    on_disk: Revision,
    staged: Option<&ProfileRevision>,
) -> io::Result<ManagedAccess> {
    let target = binding.build.kind;
    if !matches!(target, KernelKind::SingBox | KernelKind::Xray) {
        return Err(denied());
    }
    let expected = binding.host_revision.ok_or_else(denied)?;
    let elevated = binding.elevated;
    let preference = binding.preference;
    let activation = binding.activation.clone();
    if binding.device.is_some() || (activation.is_some() && preference.is_some()) {
        return Err(denied());
    }
    let paths = resolve_app_paths(app).map_err(|_paths| denied())?;
    let root = paths.app_data_dir.join("kernels");
    let build = binding.build.clone();
    let pins = receipt(&root, &build)?;
    if elevated && pins.is_some() {
        // The service has independent manifest pins, never update receipts.
        return Err(denied());
    }
    let settings = Arc::clone(&app.state::<SettingsState>().0);
    let profile = binding.profile.clone();
    let digest = binding.source_revision;
    // Both the live policy and its fallback can survive a scheduled save.
    // Neither may hold the editable name open between authorizations.
    let file = source(&paths.profiles_dir, &profile, on_disk, active)?.into_profile_revision();
    if staged.is_some_and(|original| !original.moved_to(&file)) {
        return Err(denied());
    }
    let access = ManagedAccess {
        authorize: Arc::new(move |saved| {
            if saved.profile != profile
                || saved.elevated != elevated
                || saved.source_revision != digest
                || saved.build != build
                || saved.host_revision != Some(expected)
                || saved.preference != preference
                || saved.activation != activation
            {
                return Err(denied());
            }
            let choice = family(&paths, &profile).map_err(|_invalid| denied())?;
            let preparing = pending
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire));
            let previous = activation
                .as_ref()
                .filter(|_| preparing)
                .map(|edit| family(&paths, &edit.previous))
                .transpose()
                .map_err(|_invalid| denied())?;
            let guard = settings.lock().map_err(|_lock| denied())?;
            if launch(&guard, target).is_none_or(|host| host.elevated != elevated) {
                return Err(denied());
            }
            let authorized = if let (Some(edit), Some(old)) = (&activation, previous) {
                activation::project(&guard, &profile, choice, target, old, edit) == Some(expected)
            } else if let Some(commit) = preference {
                if preparing {
                    preference::permitted(&guard, &profile, choice, commit, expected, target)
                } else {
                    committed_revision(&guard, &profile, choice, target, Some(commit.after))
                        == Some(commit.after)
                }
            } else {
                running_revision(
                    &guard,
                    &profile,
                    choice,
                    target,
                    saved.selection_revision,
                    Some(expected),
                ) == Some(expected)
            };
            drop(guard);
            if !authorized {
                return Err(denied());
            }
            file.confirm(&paths.profiles_dir)
        }),
        resolve: Arc::new(move |saved| VerifiedBuild::reopen(&root, &saved.build, pins.as_ref())),
    };
    (access.authorize)(binding)?;
    Ok(access)
}

/// Resolve executable, settings and source from the current host. No path
/// or launch argument from the encrypted image can grant authority.
struct OrdinaryHost {
    profile: String,
    host: Revision,
    mode: Mode,
    file: ProfileRevision,
    paths: AppPaths,
    settings: Arc<std::sync::Mutex<Settings>>,
}

fn intended_mode(preference: Option<&str>, original: &str) -> Result<Mode, Issue> {
    match preference {
        Some(mode) => Mode::parse(mode),
        None => zephyr_kernel::mihomo::profile_mode(original),
    }
    .ok_or(Issue::Unconfirmed)
}

impl OrdinaryHost {
    fn read(app: &AppHandle, active: &dyn Fn() -> bool) -> Result<(Self, String), Issue> {
        Self::read_for(app, active, None)
    }

    fn read_for(
        app: &AppHandle,
        active: &dyn Fn() -> bool,
        undo: Option<&Binding>,
    ) -> Result<(Self, String), Issue> {
        let settings = Arc::clone(&app.state::<SettingsState>().0);
        let paths = resolve_app_paths(app).map_err(|_paths| Issue::Unavailable)?;
        let profile = if let Some(edit) = undo.and_then(|binding| binding.activation.as_ref()) {
            edit.previous.clone()
        } else {
            settings
                .lock()
                .map_err(|_lock| Issue::Unavailable)?
                .last_config
                .clone()
                .ok_or(Issue::RebuildProfile)?
        };
        let choice = family(&paths, &profile).map_err(|_invalid| Issue::Unavailable)?;
        let (host, preference) = {
            let guard = settings.lock().map_err(|_lock| Issue::Unavailable)?;
            let host = preference::projected_host(&guard, &profile, choice, undo)
                .ok_or(Issue::Unconfirmed)?;
            (host, guard.mode.clone())
        };
        let (original, file) =
            read_profile(&paths.profiles_dir, &profile, active).map_err(|_error| {
                if active() {
                    Issue::RebuildProfile
                } else {
                    Issue::Stale
                }
            })?;
        let mode = intended_mode(preference.as_deref(), &original)?;
        Ok((
            Self {
                profile,
                host,
                mode,
                file: file.into_profile_revision(),
                paths,
                settings,
            },
            original,
        ))
    }

    fn confirm(&self, binding: &bundled::Binding) -> io::Result<()> {
        self.confirm_for(binding, None)
    }

    fn confirm_for(&self, binding: &bundled::Binding, undo: Option<&Binding>) -> io::Result<()> {
        let choice = family(&self.paths, &self.profile).map_err(|_invalid| denied())?;
        let settings = if undo.is_some() {
            self.settings.try_lock().map_err(|_lock| denied())?
        } else {
            self.settings.lock().map_err(|_lock| denied())?
        };
        let current = preference::projected_host(&settings, &self.profile, choice, undo);
        if let Some(target) = undo.filter(|edit| edit.device.is_some()) {
            // projected_host verified the policy on the pre-edit settings.
            if binding.elevated == target.elevated {
                return Err(denied());
            }
        } else if binding.elevated && !device_policy(&settings) {
            return Err(denied());
        }
        drop(settings);
        if binding.host != self.host || current != Some(self.host) || binding.mode != self.mode {
            return Err(denied());
        }
        self.file.confirm(&self.paths.profiles_dir)
    }

    fn policy(
        self,
        app: &AppHandle,
        elevated: bool,
        first: Option<bundled::Fallback>,
    ) -> Arc<bundled::Access> {
        let handle = app.clone();
        let host = Arc::new(self);
        Arc::new(bundled::Access {
            elevated,
            first: std::sync::Mutex::new(first),
            project: {
                // Keep the original file identity across the stability window.
                let prior = Arc::clone(&host);
                Arc::new(move |binding, undo| prior.confirm_for(binding, Some(undo)))
            },
            authorize: Arc::new(move |binding| host.confirm(binding)),
            reopen: Arc::new(move |store, key, snapshot| {
                let active = || matches!(store.stop_requested(), Ok(false));
                let (standby, _) = reopen(&handle, store, key, snapshot, &active)?;
                Ok(standby)
            }),
        })
    }
}

pub(super) fn reopen(
    app: &AppHandle,
    store: &Store,
    key: &[u8; 32],
    snapshot: Snapshot,
    active: &dyn Fn() -> bool,
) -> io::Result<(bundled::Standby, Arc<bundled::Access>)> {
    let (standby, host) = reopen_for(app, store, key, snapshot, active, None)?;
    let access = host.policy(app, standby.binding.elevated, None);
    Ok((standby, access))
}

fn reopen_for(
    app: &AppHandle,
    store: &Store,
    key: &[u8; 32],
    snapshot: Snapshot,
    active: &dyn Fn() -> bool,
    undo: Option<&Binding>,
) -> io::Result<(bundled::Standby, OrdinaryHost)> {
    super::admission::return_to_bundled(app, undo).map_err(|_guard| denied())?;
    let (host, original) = OrdinaryHost::read_for(app, active, undo).map_err(|_host| denied())?;
    let paths = resolve_app_paths(app).map_err(|_paths| denied())?;
    let exe = get_core_exe_path(app).map_err(|_paths| denied())?;
    let standby = bundled::RecoveryIntent {
        root: &paths.app_data_dir.join("kernels"),
        launch: Arc::new(BundledLaunch::verify(&paths.core_dir, &exe, &[], active)?),
        profile: Arc::new(ProfileSource {
            name: host.profile.clone(),
            original,
        }),
        host: host.host,
        snapshot,
    }
    .reopen(store, key, active)?;
    host.confirm_for(&standby.binding, undo)?;
    Ok((standby, host))
}

/// An undo must be checked before retiring the live extension. Only the
/// preparation step may project a pending reversal of its preference.
pub(super) struct ReturnToBundled {
    standby: Box<bundled::Standby>,
    host: OrdinaryHost,
}

impl ReturnToBundled {
    pub(super) fn prepare(
        app: &AppHandle,
        store: &Store,
        key: &[u8; 32],
        source: &RecoverySource,
        active: &dyn Fn() -> bool,
        undo: &Binding,
        #[cfg(any(windows, target_os = "macos"))] instance: u64,
    ) -> io::Result<Self> {
        let (standby, host) = reopen_for(app, store, key, source.snapshot, active, Some(undo))?;
        if !matches!(source.access, RecoveryAccess::Bundled(_))
            || source.access.elevated() != standby.binding.elevated
        {
            return Err(denied());
        }
        #[cfg(any(windows, target_os = "macos"))]
        let standby = {
            let mut staged = standby;
            staged.reserve_host(&host.paths.app_data_dir.join("kernels"), instance)?;
            staged
        };
        Ok(Self {
            standby: Box::new(standby),
            host,
        })
    }

    pub(super) fn admit(
        self,
        app: &AppHandle,
        undo: &Binding,
        retiring: crate::kernel::supervisor::OwnedPid,
    ) -> io::Result<crate::kernel::supervisor::retry::Standby> {
        self.host.confirm_for(&self.standby.binding, Some(undo))?;
        self.standby.admit(Some(retiring))?;
        let access = self.host.policy(app, self.standby.binding.elevated, None);
        Ok(crate::kernel::supervisor::retry::Standby::bundled(
            self.standby,
            access,
        ))
    }
}

fn observe_ordinary(
    app: &AppHandle,
    base: Base,
    capture: bundled::Capture,
    active: &dyn Fn() -> bool,
) -> Result<(OrdinaryHost, bundled::Observation), Issue> {
    let hosted = super::admission::bundled_source(app)?;
    let (host, original) = OrdinaryHost::read(app, active)?;
    if hosted {
        let settings = host.settings.lock().map_err(|_lock| Issue::Unavailable)?;
        if !device_policy(&settings) {
            return Err(Issue::Privilege);
        }
    }
    if host.profile != capture.profile().name || original != capture.profile().original {
        return Err(Issue::RebuildProfile);
    }
    drop(original);
    let paths = resolve_app_paths(app).map_err(|_paths| Issue::Unavailable)?;
    let exe = get_core_exe_path(app).map_err(|_paths| Issue::Unavailable)?;
    let verified = capture
        .verify(&paths.core_dir, &exe, active)
        .map_err(|_build| Issue::Build)?;
    if verified.hosted() != hosted {
        return Err(Issue::Stale);
    }
    let until = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let observation = tokio::runtime::Handle::current()
        .block_on(verified.observe(host.mode, until))
        .ok_or(Issue::Unconfirmed)?;
    base.require(Base::read(app)?)?;
    Ok((host, observation))
}

pub(super) fn switch_choices(
    app: &AppHandle,
    base: Base,
    capture: bundled::Capture,
    target: KernelKind,
    active: &dyn Fn() -> bool,
) -> Result<
    (
        zephyr_kernel::managed::BundledSelections,
        Revision,
        super::providers::Launch,
    ),
    Issue,
> {
    let (host, observation) = observe_ordinary(app, base, capture, active)?;
    // Never attach a newer settings revision to an earlier observation.
    let choice = family(&host.paths, &host.profile).map_err(|_invalid| Issue::Stale)?;
    let settings = host.settings.lock().map_err(|_lock| Issue::Unavailable)?;
    let launch = launch(&settings, target).ok_or(Issue::Privilege)?;
    let stamp = switch_stamp(&settings, host.host, target).ok_or(Issue::Unconfirmed)?;
    if switch_to(&settings, &host.profile, choice, target) != Some(stamp) {
        return Err(Issue::Stale);
    }
    drop(settings);
    let choices = observation
        .selections(launch.elevated)
        .ok_or(Issue::Selection)?;
    host.file
        .confirm(&host.paths.profiles_dir)
        .map_err(|_changed| Issue::RebuildProfile)?;
    Ok((choices, stamp, launch))
}

pub(super) fn ordinary(
    app: &AppHandle,
    base: Base,
    root: &Path,
    key: &[u8; 32],
    capture: bundled::Capture,
) -> Result<(bundled::Observation, Arc<RecoverySource>, SealedSnapshot), Issue> {
    let active = || {
        !user_stopped_since(base.stop_epoch)
            && crate::kernel::supervisor::network::awake_at(base.network)
    };
    let (host, observation) = observe_ordinary(app, base, capture, &active)?;
    let verified = observation.verified();
    let files = verified
        .dependencies(&active)
        .map_err(|_files| Issue::Recovery)?;
    let id = uuid::Uuid::new_v4().into_bytes();
    let (first, sealed) = observation
        .prepare(root, host.host, &files, key, id, &active)
        .map_err(|_check| Issue::Recovery)?;
    let source = RecoverySource {
        snapshot: first.snapshot(),
        access: RecoveryAccess::Bundled(host.policy(app, verified.hosted(), Some(first))),
    };
    Ok((observation, Arc::new(source), sealed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clearing_mode_reverts_to_the_confirmed_profile() {
        let profile = "mode: global";
        assert_eq!(intended_mode(None, "rules: []"), Ok(Mode::Rule));
        assert_eq!(intended_mode(Some("rule"), profile), Ok(Mode::Rule));
        assert_eq!(intended_mode(None, profile), Ok(Mode::Global));
        assert_eq!(
            intended_mode(Some("global"), "mode: rule"),
            Ok(Mode::Global)
        );
        assert_eq!(
            intended_mode(Some("other"), profile),
            Err(Issue::Unconfirmed)
        );
        assert_eq!(intended_mode(None, "mode: []"), Err(Issue::Unconfirmed));
    }

    #[test]
    fn profile_kernel_only_a_committed_matching_host_survives_inheritance() {
        let profile = "work.yaml";
        let mut settings = Settings {
            last_config: Some(profile.to_owned()),
            ..Settings::default()
        };
        let pinned = fingerprint(&settings, profile, Some(NATIVE)).unwrap();
        let resume = |s: &Settings| running_revision(s, profile, None, NATIVE, None, Some(pinned));
        assert_eq!(resume(&settings), None);
        settings.kernel.kind = NATIVE;
        let inherited = fingerprint(&settings, profile, None).unwrap();
        assert_ne!(pinned, inherited);
        assert_eq!(resume(&settings), Some(pinned));
        assert_eq!(
            committed_revision(&settings, profile, None, NATIVE, None),
            Some(inherited)
        );
        assert_ne!(
            committed_revision(&settings, profile, Some(NATIVE), NATIVE, Some(inherited)),
            Some(inherited)
        );
        settings.webrtc_leak_protection = !settings.webrtc_leak_protection;
        assert_ne!(resume(&settings), Some(pinned));
    }

    #[test]
    fn profile_kernel_override_is_independent_of_global_changes_during_recovery() {
        let profile = "work.yaml";
        let mut settings = Settings {
            last_config: Some(profile.to_owned()),
            ..Settings::default()
        };
        let bundled = Some(KernelKind::Mihomo);
        let managed = Some(NATIVE);
        let ordinary = host_revision(&settings, profile, bundled, KernelKind::Mihomo).unwrap();
        let switch = switch_revision(&settings, profile, bundled).unwrap();
        let recovery = fingerprint(&settings, profile, managed).unwrap();
        assert_ne!(switch_revision(&settings, profile, None), Some(switch));
        assert_eq!(fingerprint(&settings, profile, None), None);
        settings.kernel.kind = NATIVE;
        assert_eq!(
            host_revision(&settings, profile, bundled, KernelKind::Mihomo),
            Some(ordinary)
        );
        assert_eq!(switch_revision(&settings, profile, bundled), Some(switch));
        assert_eq!(fingerprint(&settings, profile, managed), Some(recovery));
        assert_ne!(fingerprint(&settings, profile, None), Some(recovery));
        assert_eq!(switch_revision(&settings, profile, managed), None);
        settings.tun_enabled = Some(true);
        let suppressed = cfg!(any(windows, target_os = "macos"))
            && settings.to_global_prefs().tun_enabled == Some(false);
        let device = switch_revision(&settings, profile, bundled);
        assert_eq!(device.is_some(), suppressed);
        assert_ne!(device, Some(switch));
        let hosted = fingerprint(&settings, profile, managed);
        assert_eq!(hosted.is_some(), cfg!(any(windows, target_os = "macos")));
        assert_ne!(hosted, Some(recovery));
        assert_eq!(
            switch_to(&settings, profile, managed, KernelKind::Mihomo).is_some(),
            suppressed
        );
    }

    #[test]
    fn managed_tun_requires_explicit_pinned_and_exclusive_authority() {
        let mut settings = Settings::default();
        assert!(!launch(&settings, NATIVE).unwrap().elevated);
        settings.tun_enabled = Some(true);
        for kind in KernelKind::ALL {
            let ordinary = cfg!(any(windows, target_os = "macos"))
                && settings.to_global_prefs().tun_enabled == Some(false);
            let expected = match kind {
                KernelKind::Mihomo => ordinary.then_some(false),
                KernelKind::SingBox => cfg!(any(windows, target_os = "macos")).then_some(true),
                KernelKind::Xray => None,
            };
            assert_eq!(launch(&settings, kind).map(|host| host.elevated), expected);
        }
        // The preference is not a live bridge. Hosted starts are standalone.
        for grant in [Some(true), Some(false)] {
            settings.node_federation = grant;
            assert_eq!(
                launch(&settings, NATIVE).is_some(),
                cfg!(any(windows, target_os = "macos"))
            );
        }
        settings.protect_during_disconnect = Some(true);
        assert_eq!(
            launch(&settings, NATIVE).is_some(),
            cfg!(any(windows, target_os = "macos"))
        );
        let conflicts: [fn(&mut Settings); 5] = [
            |s| s.allow_lan = Some(true),
            |s| s.dns_rewrite_enabled = Some(true),
            |s| s.custom_args.push("--custom".into()),
            |s| {
                s.kernel_args
                    .entry(NATIVE)
                    .or_default()
                    .push("--custom".into());
            },
            |s| {
                s.kernel_channel.insert(NATIVE, KernelChannel::Latest);
            },
        ];
        for conflict in conflicts {
            let mut changed = settings.clone();
            conflict(&mut changed);
            assert!(launch(&changed, NATIVE).is_none());
        }
    }

    #[test]
    fn cold_authority_tracks_selection_protection_and_source() -> io::Result<()> {
        let profile = "a.yaml";
        let mut settings = Settings {
            last_config: Some(profile.to_owned()),
            ..Settings::default()
        };
        assert_eq!(fingerprint(&settings, profile, None), None);
        let baseline =
            host_revision(&settings, profile, None, KernelKind::Mihomo).ok_or_else(denied)?;
        let explicit = switch_revision(&settings, profile, None).ok_or_else(denied)?;
        assert_eq!(switch_stamp(&settings, baseline, NATIVE), Some(explicit));
        let routed = switch_to(&settings, profile, None, KernelKind::Xray).ok_or_else(denied)?;
        assert_ne!(routed, explicit);
        assert_eq!(
            switch_stamp(&settings, baseline, KernelKind::Xray),
            Some(routed)
        );
        assert!(switch_stamp(&settings, baseline, KernelKind::Mihomo).is_none());
        settings.webrtc_leak_protection = !settings.webrtc_leak_protection;
        assert_ne!(
            switch_stamp(&settings, baseline, NATIVE),
            switch_revision(&settings, profile, None)
        );
        settings.webrtc_leak_protection = !settings.webrtc_leak_protection;
        settings
            .kernel_args
            .insert(NATIVE, vec!["--other".to_owned()]);
        assert!(switch_revision(&settings, profile, None).is_none());
        settings.kernel_args.clear();
        settings.kernel.kind = NATIVE;
        assert!(switch_revision(&settings, profile, None).is_none());
        assert_ne!(fingerprint(&settings, profile, None), Some(explicit));
        let initial = fingerprint(&settings, profile, None).ok_or_else(denied)?;
        settings.close_to_tray = !settings.close_to_tray;
        assert_eq!(fingerprint(&settings, profile, None), Some(initial));
        assert_eq!(fingerprint(&settings, "b.yaml", None), None);
        settings.webrtc_leak_protection = !settings.webrtc_leak_protection;
        assert_ne!(fingerprint(&settings, profile, None), Some(initial));
        settings
            .kernel_channel
            .insert(NATIVE, KernelChannel::Latest);
        assert_eq!(fingerprint(&settings, profile, None), None);
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(profile);
        let body = b"# local\r\nmode: rule\r\n";
        std::fs::write(&path, body)?;
        let digest = Sha256::digest(body).into();
        assert!(source(dir.path(), "../a.yaml", digest, &|| true).is_err());
        assert!(source(dir.path(), profile, [0; 32], &|| true).is_err());
        let file = source(dir.path(), profile, digest, &|| true)?.into_profile_revision();
        std::fs::write(path, b"mode: direct\n")?;
        assert!(file.confirm(dir.path()).is_err());
        Ok(())
    }
}
