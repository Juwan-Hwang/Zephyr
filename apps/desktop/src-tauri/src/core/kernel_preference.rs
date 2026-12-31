//! Keep preference writes and profile activation on the same host resolver.
//! A request that affects the live delivery must pass through preflight.
use super::{
    config_manager::{
        actual_entry_name, is_reserved_config_name, save_subscription_metadata_field_raw,
    },
    crypto::{lock_metadata, metadata_for_config, read_metadata_raw, ProfilesMetadata},
    resolve_app_paths,
    session::Mode,
    AppPaths, CoreData, CoreState, CORE_START_LOCK,
};
use crate::kernel::commands::{main_document, ExpectedRun, SessionHint, SELECTABLE};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tauri::{AppHandle, Manager as _};
use zephyr_core::config::sanitizer::{sanitize_config_file_name, validate_path_within_dir};
use zephyr_kernel::{
    selection::{Intent, Profile, Resolution, Session},
    Flavor, KernelKind, KernelSelection,
};

const STALE: &str = "KERNEL_PREFERENCE_STALE";
const BUSY: &str = "KERNEL_PREFERENCE_BUSY";
const PROFILE: &str = "KERNEL_PROFILE_UNAVAILABLE";
const STORAGE: &str = "KERNEL_PREFERENCE_STORAGE";
const UNSUPPORTED: &str = "KERNEL_PREFERENCE_UNSUPPORTED";

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Change {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    SetFederation {
        previous: bool,
        enabled: bool,
    },
    SetDefault {
        kind: KernelKind,
    },
    SetOverride {
        profile: String,
        kind: KernelKind,
    },
    ClearOverride {
        profile: String,
    },
    ClearMatching {
        profile: String,
        kind: KernelKind,
    },
    EditInactive {
        profile: String,
        before: Option<KernelKind>,
        after: Option<KernelKind>,
    },
    Activate {
        profile: String,
    },
}

#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum Outcome {
    Saved,
    RequiresHandoff { target: KernelSelection },
}

struct Choice {
    name: String,
    family: Option<KernelKind>,
}

impl Choice {
    fn profile(&self) -> Profile<'_> {
        Profile {
            name: &self.name,
            family: self.family,
        }
    }

    fn load(paths: &AppPaths, name: &str) -> Result<Self, &'static str> {
        let clean = sanitize_config_file_name(name.to_owned()).map_err(|_invalid| PROFILE)?;
        if clean != name || is_reserved_config_name(name) {
            return Err(PROFILE);
        }
        let path = paths.profiles_dir.join(name);
        validate_path_within_dir(&path, &paths.profiles_dir).map_err(|_invalid| PROFILE)?;
        if !path.symlink_metadata().is_ok_and(|entry| entry.is_file()) {
            return Err(PROFILE);
        }
        let stored = actual_entry_name(&paths.profiles_dir, name);
        if is_reserved_config_name(&stored) {
            return Err(PROFILE);
        }
        Ok(Self {
            family: family(paths, &stored)?,
            name: stored,
        })
    }
}

impl Change {
    fn choice(&self, paths: &AppPaths) -> Result<Option<Choice>, &'static str> {
        match self {
            Self::SetDefault { .. } => Ok(None),
            Self::ClearMatching { .. } => Err(STALE),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Self::SetFederation { .. } => Err(STALE),
            Self::SetOverride { profile, .. }
            | Self::EditInactive { profile, .. }
            | Self::ClearOverride { profile }
            | Self::Activate { profile } => Choice::load(paths, profile).map(Some),
        }
    }

    fn intent<'a>(&self, selected: Option<Profile<'a>>) -> Result<Intent<'a>, &'static str> {
        if matches!(self, Self::SetDefault { kind } | Self::SetOverride { kind, .. }
            if !SELECTABLE.contains(kind))
        {
            return Err(UNSUPPORTED);
        }
        Ok(match self {
            Self::ClearMatching { .. } => return Err(STALE),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Self::SetFederation { .. } => return Err(STALE),
            Self::SetDefault { kind } => Intent::SetDefault(KernelSelection {
                kind: *kind,
                flavor: Flavor::Release,
            }),
            Self::Activate { .. } => Intent::Activate(selected.ok_or(PROFILE)?),
            Self::EditInactive {
                profile,
                before,
                after,
            } => {
                let stored = selected.ok_or(PROFILE)?;
                if stored.name != profile || stored.family != *before || before == after {
                    return Err(STALE);
                }
                Intent::SetOverride {
                    profile: stored.name,
                    family: *after,
                }
            }
            Self::SetOverride { .. } | Self::ClearOverride { .. } => Intent::SetOverride {
                profile: selected.ok_or(PROFILE)?.name,
                family: if let Self::SetOverride { kind, .. } = self {
                    Some(*kind)
                } else {
                    None
                },
            },
        })
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) fn handoff(
        &self,
        paths: &AppPaths,
        active: Profile<'_>,
        default: KernelSelection,
    ) -> Option<(zephyr_kernel::selection::PreferenceEdit, KernelSelection)> {
        if matches!(self, Self::EditInactive { .. }) {
            return None;
        }
        let choice = self.choice(paths).ok()?;
        let intent = self.intent(choice.as_ref().map(Choice::profile)).ok()?;
        zephyr_kernel::selection::PreferenceEdit::prepare(intent, default, active)
    }
}

/// Reading a preference never decrypts a subscription URL. Corrupt metadata
/// cannot be treated as consent to follow a different default.
pub(crate) fn family(paths: &AppPaths, name: &str) -> Result<Option<KernelKind>, &'static str> {
    let raw = match read_metadata_raw(paths).map_err(|_invalid| STORAGE)? {
        None => return Ok(None),
        Some((_, true)) => return Err(STORAGE),
        Some((raw, false)) => raw,
    };
    let metadata: ProfilesMetadata = serde_json::from_value(raw).map_err(|_invalid| STORAGE)?;
    Ok(metadata_for_config(&metadata, &paths.profiles_dir, name).and_then(|record| record.kernel))
}

/// A launch binds its saved name to both the source and its metadata. A
/// lookup alias cannot become a second name for either side of a handoff.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(crate) fn canonical_family(
    paths: &AppPaths,
    name: &str,
) -> Result<Option<KernelKind>, &'static str> {
    let choice = Choice::load(paths, name)?;
    if choice.name != name {
        return Err(PROFILE);
    }
    Ok(choice.family)
}

enum Active {
    Stopped,
    Builtin,
    Profile(String),
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Extension(String),
    Native,
}

impl Active {
    fn capture(
        core: &CoreData,
        hint: Option<SessionHint>,
        expected: Option<&ExpectedRun>,
    ) -> Result<Self, &'static str> {
        match (hint, expected) {
            (Some(SessionHint::Stopped), None) => Ok(Self::Stopped),
            (Some(SessionHint::Active { run }), Some(seen)) if seen.matches(run) => Ok(match core
                .extension_session()
                .map(|session| &session.mode)
            {
                Some(Mode::Native { .. }) => Self::Native,
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                Some(mode) => Self::Extension(mode.binding().ok_or(STALE)?.profile.clone()),
                None => core
                    .last_config_path()
                    .map_or(Self::Builtin, |name| Self::Profile(name.to_owned())),
            }),
            _ => Err(STALE),
        }
    }
}

fn apply(
    paths: &AppPaths,
    active: &Active,
    default: KernelSelection,
    change: &Change,
    save_default: impl FnOnce(KernelSelection) -> Result<(), &'static str>,
) -> Result<Outcome, &'static str> {
    // A verified ordinary run can load another ordinary file after its old
    // source was moved. Only that path has no rollback snapshot to prepare.
    // Validate the destination first and keep both checks for every handoff.
    let choice = change.choice(paths)?;
    let intent = change.intent(choice.as_ref().map(Choice::profile))?;
    if matches!(active, Active::Profile(_))
        && matches!(intent, Intent::Activate(_))
        && matches!(
            intent.resolve(default, Session::Running(None)),
            Resolution::Prepare {
                target: KernelSelection::MIHOMO,
                ..
            }
        )
    {
        return Ok(Outcome::RequiresHandoff {
            target: KernelSelection::MIHOMO,
        });
    }
    let live;
    let session = match active {
        Active::Stopped => Session::Stopped,
        Active::Native => Session::Native,
        Active::Builtin => Session::Running(None),
        Active::Profile(name) => {
            live = Choice::load(paths, name)?;
            Session::Running(Some(live.profile()))
        }
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        Active::Extension(name) => {
            live = Choice::load(paths, name)?;
            if live.name != *name {
                return Err(STALE);
            }
            Session::Running(Some(live.profile()))
        }
    };
    if let Resolution::Prepare { target, .. } = intent.resolve(default, session) {
        if matches!(change, Change::EditInactive { .. }) {
            return Err(STALE);
        }
        #[cfg(target_os = "linux")]
        let managed_activation =
            matches!(active, Active::Extension(_)) && matches!(intent, Intent::Activate(_));
        #[cfg(not(target_os = "linux"))]
        let managed_activation = false;
        if !SELECTABLE.contains(&target.kind)
            || (target.kind == KernelKind::Xray
                && !matches!(active, Active::Profile(_))
                && !managed_activation)
        {
            return Err(UNSUPPORTED);
        }
        return Ok(Outcome::RequiresHandoff { target });
    }
    // Only persist independent choices supported by this host at startup.
    if matches!(intent, Intent::SetDefault(KernelSelection { kind, .. })
        | Intent::SetOverride { family: Some(kind), .. }
        if !crate::kernel::commands::independent_preference(kind))
    {
        return Err(UNSUPPORTED);
    }
    match intent {
        Intent::SetDefault(selection) => save_default(selection)?,
        Intent::SetOverride { profile, family } => {
            if family.is_none() && self::family(paths, profile)?.is_none() {
                return Ok(Outcome::Saved);
            }
            save_override(paths, profile, family)?;
        }
        Intent::Activate(_) => return Err(STALE),
    }
    Ok(Outcome::Saved)
}

// Separate save intent: a preview must never turn into a write if the
// default changed while the user was choosing a destination.
fn clear_matching(
    paths: &AppPaths,
    active: &Active,
    running: KernelKind,
    settings: &crate::Settings,
    profile: &str,
    kind: KernelKind,
) -> Result<Outcome, &'static str> {
    let name = match active {
        Active::Profile(name) => name,
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        Active::Extension(name) => name,
        _ => return Err(STALE),
    };
    if name != profile
        || settings.last_config.as_deref() != Some(profile)
        || running != kind
        || settings.kernel.kind != kind
    {
        return Err(STALE);
    }
    let choice = Choice::load(paths, profile)?;
    if choice.name != profile
        || choice.family != Some(kind)
        || settings.kernel.for_profile(choice.family) != settings.kernel
    {
        return Err(STALE);
    }
    save_override(paths, profile, None)?;
    Ok(Outcome::Saved)
}

fn save_override(
    paths: &AppPaths,
    profile: &str,
    family: Option<KernelKind>,
) -> Result<(), &'static str> {
    save_subscription_metadata_field_raw(
        paths,
        profile,
        "kernel",
        serde_json::json!(family),
        None,
        "Profile kernel",
    )
    .map_err(|_save| STORAGE)
}

/// Called only under start, mode and run-config ownership. Re-read both
/// fields inside the write guards. Never replace a full settings snapshot
/// captured before the target was checked or while it was starting.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(crate) fn publish(
    app: &AppHandle,
    profile: &str,
    decide: impl FnOnce(&crate::Settings, Option<KernelKind>) -> zephyr_kernel::selection::Write,
) -> Result<(), &'static str> {
    use zephyr_kernel::selection::Write;
    let paths = resolve_app_paths(app).map_err(|_paths| STORAGE)?;
    let _transform = crate::lock_profile_transform_within(Duration::ZERO).ok_or(BUSY)?;
    let _metadata = lock_metadata();
    let choice = Choice::load(&paths, profile)?;
    let state = app.state::<crate::SettingsState>();
    let mut settings = state.0.try_lock().map_err(|_lock| BUSY)?;
    if choice.name != profile || settings.last_config.as_deref() != Some(profile) {
        return Err(STALE);
    }
    let result = match decide(&settings, choice.family) {
        Write::Unchanged => Ok(()),
        Write::Conflict => Err(STALE),
        Write::Override(kind) => save_override(&paths, profile, kind),
        Write::Default(target) => {
            let mut next = settings.clone();
            next.kernel = target;
            crate::persist_settings(app, &next).map_err(|_save| STORAGE)?;
            *settings = next;
            Ok(())
        }
    };
    drop(settings);
    result
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
fn save_federation(
    settings: &mut crate::Settings,
    previous: bool,
    enabled: bool,
    persist: impl FnOnce(&crate::Settings) -> Result<(), &'static str>,
    revoke: Option<impl FnOnce()>,
) -> Result<Outcome, &'static str> {
    if previous == enabled || previous != settings.federation_enabled() {
        return Err(STALE);
    }
    let mut next = settings.clone();
    next.node_federation = Some(enabled);
    persist(&next)?;
    *settings = next;
    if !enabled {
        if let Some(cancel) = revoke {
            cancel();
        }
    }
    Ok(Outcome::Saved)
}

/// A live action is only a routing decision here. Do not persist it until
/// the handoff has a verified result. A stale webview cannot edit a new run.
#[tauri::command]
pub(crate) async fn set_kernel_preference(
    app: AppHandle,
    window: tauri::WebviewWindow,
    change: Change,
    run: Option<ExpectedRun>,
) -> Result<Outcome, &'static str> {
    if !main_document(window.label(), &window.url().map_err(|_url| STALE)?) {
        return Err("denied");
    }
    let stop = super::core_process::user_stop_count();
    #[cfg(target_os = "macos")]
    let sample = crate::kernel::commands::verified_sample(&app.state::<CoreState>()).await?;
    #[cfg(not(target_os = "macos"))]
    let sample = SessionHint::sample;
    let start = CORE_START_LOCK.try_lock().map_err(|_busy| BUSY)?;
    let mode = super::subscription::lock_mode_for_user()
        .await
        .map_err(|_busy| BUSY)?;
    tokio::task::spawn_blocking(move || {
        let _start = start;
        let _mode = mode;
        let paths = resolve_app_paths(&app).map_err(|_paths| STORAGE)?;
        let _config = crate::config_manager::lock_run_config_within(Duration::from_secs(1))
            .map_err(|_busy| BUSY)?;
        let _transform = crate::lock_profile_transform_within(Duration::ZERO).ok_or(BUSY)?;
        let state = app.state::<CoreState>();
        let (active, running) = {
            let core = state.0.try_lock().map_err(|_lock| BUSY)?;
            if super::core_process::user_stopped_since(stop)
                || crate::prism::pipeline::core_start_in_progress()
            {
                return Err(STALE);
            }
            let active = Active::capture(&core, sample(&core), run.as_ref())?;
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            if let Change::SetFederation { previous, enabled } = change {
                let revoke = core
                    .process()
                    .and_then(crate::kernel::supervisor::ManagedChild::federation_revoker);
                drop(core);
                let settings = app.state::<crate::SettingsState>();
                let mut guard = settings.0.try_lock().map_err(|_lock| BUSY)?;
                let result = save_federation(
                    &mut guard,
                    previous,
                    enabled,
                    |next| crate::persist_settings(&app, next).map_err(|_save| STORAGE),
                    revoke,
                );
                drop(guard);
                return result;
            }
            (active, core.kernel())
        };
        let _metadata = lock_metadata();
        let settings = app.state::<crate::SettingsState>();
        let guard = settings.0.try_lock().map_err(|_lock| BUSY)?;
        if let Change::ClearMatching { profile, kind } = &change {
            if super::core_process::user_stopped_since(stop) {
                return Err(STALE);
            }
            return clear_matching(&paths, &active, running, &guard, profile, *kind);
        }
        let default = guard.kernel;
        drop(guard);
        apply(&paths, &active, default, &change, |target| {
            crate::commit_settings(&app, |settings| settings.kernel = target)
                .map_err(|_storage| STORAGE)
        })
    })
    .await
    .map_err(|_worker| STORAGE)?
}

/// Ordinary launch is never an implicit fallback for another family. Sample
/// once before a reuse shortcut and again after lock-free preparation.
pub(super) async fn require_ordinary(app: &AppHandle, name: Option<&str>) -> Result<(), String> {
    let host = app.clone();
    let profile = name.map(str::to_owned);
    let target = tokio::task::spawn_blocking(move || {
        let paths = resolve_app_paths(&host).map_err(|_paths| STORAGE)?;
        let default = host
            .state::<crate::SettingsState>()
            .0
            .lock()
            .map_err(|_lock| BUSY)?
            .kernel;
        let family = match profile {
            Some(name) => family(&paths, &name)?,
            None => None,
        };
        Ok::<_, &'static str>(default.for_profile(family))
    })
    .await
    .map_err(|_worker| STORAGE)??;
    if target == KernelSelection::MIHOMO {
        Ok(())
    } else {
        Err("KERNEL_HANDOFF_REQUIRED".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use KernelKind::{Mihomo, SingBox};

    fn fixture() -> (tempfile::TempDir, AppPaths) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_owned();
        for name in ["live.yaml", "other.yml", "run_config.yaml"] {
            std::fs::write(home.join(name), "rules: []").unwrap();
        }
        let paths = AppPaths {
            profiles_dir: home.clone(),
            app_data_dir: home.clone(),
            core_dir: home,
        };
        (dir, paths)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn profile_kernel_activation_requires_the_exact_regular_file_even_with_metadata() {
        let (_dir, paths) = fixture();
        let dir = &paths.profiles_dir;
        std::fs::write(dir.join("metadata.json"), r#"{"configs":{"live.yaml":{"kernel":"sing-box"},"missing.yaml":{"kernel":"sing-box"}}}"#).unwrap();
        std::os::unix::fs::symlink(dir.join("live.yaml"), dir.join("alias.yaml")).unwrap();
        assert_eq!(canonical_family(&paths, "live.yaml"), Ok(Some(SingBox)));
        assert_eq!(canonical_family(&paths, "other.yml"), Ok(None));
        for name in [
            "alias.yaml",
            "missing.yaml",
            "../live.yaml",
            "run_config.yaml",
        ] {
            assert_eq!(canonical_family(&paths, name), Err(PROFILE));
        }
        std::fs::remove_file(dir.join("live.yaml")).unwrap();
        assert_eq!(canonical_family(&paths, "live.yaml"), Err(PROFILE));
    }

    #[test]
    fn profile_kernel_moved_source_allows_only_ordinary_to_ordinary_activation() {
        let (_dir, paths) = fixture();
        std::fs::remove_file(paths.profiles_dir.join("live.yaml")).unwrap();
        let old = Active::Profile("live.yaml".into());
        let activate = |active: &Active, profile: &str, default| {
            apply(
                &paths,
                active,
                default,
                &Change::Activate {
                    profile: profile.to_owned(),
                },
                |_| panic!("wrote default"),
            )
        };
        let ordinary = KernelSelection::MIHOMO;
        let ext = ordinary.for_profile(Some(SingBox));
        assert_eq!(
            activate(&old, "other.yml", ordinary),
            Ok(Outcome::RequiresHandoff { target: ordinary })
        );
        assert_eq!(activate(&old, "live.yaml", ordinary), Err(PROFILE));
        assert_eq!(activate(&old, "other.yml", ext), Err(PROFILE));
        std::fs::write(
            paths.profiles_dir.join("metadata.json"),
            r#"{"configs":{"other.yml":{"kernel":"mihomo"}}}"#,
        )
        .unwrap();
        assert_eq!(
            activate(&old, "other.yml", ext),
            Ok(Outcome::RequiresHandoff { target: ordinary })
        );
        #[cfg(target_os = "linux")]
        assert_eq!(
            activate(
                &Active::Extension("live.yaml".into()),
                "other.yml",
                ordinary
            ),
            Err(PROFILE)
        );
    }

    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    #[test]
    fn profile_kernel_inventory_only_build_cannot_be_saved_but_can_be_cleared() {
        let (_dir, paths) = fixture();
        let _metadata = lock_metadata();
        let ordinary = KernelSelection::MIHOMO;
        let unsupported = ordinary.for_profile(Some(SingBox));
        let path = paths.profiles_dir.join("metadata.json");
        let original = br#"{"configs":{"live.yaml":{"kernel":"sing-box"}}}"#;
        std::fs::write(&path, original).unwrap();
        for (active, change) in [
            (Active::Stopped, Change::SetDefault { kind: SingBox }),
            (
                Active::Profile("live.yaml".into()),
                Change::EditInactive {
                    profile: "other.yml".into(),
                    before: None,
                    after: Some(SingBox),
                },
            ),
        ] {
            assert_eq!(
                apply(&paths, &active, ordinary, &change, |_| panic!(
                    "wrote default"
                )),
                Err(UNSUPPORTED)
            );
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
        let mut saved = unsupported;
        for change in [
            Change::SetDefault { kind: Mihomo },
            Change::ClearOverride {
                profile: "live.yaml".into(),
            },
        ] {
            assert_eq!(
                apply(&paths, &Active::Stopped, saved, &change, |value| {
                    saved = value;
                    Ok(())
                }),
                Ok(Outcome::Saved)
            );
        }
        assert_eq!(saved, ordinary);
        assert_eq!(family(&paths, "live.yaml"), Ok(None));
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    #[test]
    fn profile_kernel_inactive_editor_cannot_replace_newer_metadata_or_handoff() {
        let (_dir, paths) = fixture();
        let _metadata = lock_metadata();
        let name = "other.yml";
        let edit = |active: &str, before, after| {
            apply(
                &paths,
                &Active::Profile(active.to_owned()),
                KernelSelection::MIHOMO,
                &Change::EditInactive {
                    profile: name.to_owned(),
                    before,
                    after,
                },
                |_| panic!("saved default"),
            )
        };
        assert_eq!(edit(name, None, Some(SingBox)), Err(STALE));
        assert_eq!(edit("live.yaml", None, Some(SingBox)), Ok(Outcome::Saved));
        assert_eq!(edit("live.yaml", None, Some(Mihomo)), Err(STALE));
        assert_eq!(edit(name, Some(SingBox), None), Err(STALE));
        assert_eq!(family(&paths, name), Ok(Some(SingBox)));
        assert_eq!(edit("live.yaml", Some(SingBox), None), Ok(Outcome::Saved));
        assert_eq!(family(&paths, name), Ok(None));
    }

    #[test]
    fn profile_kernel_routed_edits_require_a_supported_live_handoff() {
        let (_dir, paths) = fixture();
        let default = KernelSelection::MIHOMO;
        let kind = KernelKind::Xray;
        assert_eq!(SELECTABLE.contains(&kind), cfg!(target_os = "linux"));
        for change in [
            Change::SetDefault { kind },
            Change::SetOverride {
                profile: "live.yaml".into(),
                kind,
            },
        ] {
            #[cfg(target_os = "linux")]
            assert_eq!(
                apply(
                    &paths,
                    &Active::Profile("live.yaml".into()),
                    default,
                    &change,
                    |_| panic!("unexpected write")
                ),
                Ok(Outcome::RequiresHandoff {
                    target: default.for_profile(Some(kind))
                })
            );
            let mut unattended = vec![Active::Stopped, Active::Native];
            if matches!(change, Change::SetOverride { .. }) {
                unattended.push(Active::Profile("other.yml".into()));
            }
            for active in unattended {
                assert_eq!(
                    apply(&paths, &active, default, &change, |_| panic!(
                        "unexpected write"
                    )),
                    Err(UNSUPPORTED)
                );
            }
        }
        assert!(read_metadata_raw(&paths).unwrap().is_none());
        let activate = Change::Activate {
            profile: "live.yaml".into(),
        };
        #[cfg(target_os = "linux")]
        assert_eq!(
            apply(
                &paths,
                &Active::Extension("other.yml".into()),
                default.for_profile(Some(kind)),
                &activate,
                |_| panic!("unexpected write")
            ),
            Ok(Outcome::RequiresHandoff {
                target: default.for_profile(Some(kind))
            })
        );
        assert_eq!(
            apply(
                &paths,
                &Active::Stopped,
                default.for_profile(Some(kind)),
                &activate,
                |_| panic!()
            ),
            Err(UNSUPPORTED)
        );
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    #[test]
    fn profile_kernel_field_is_atomic_and_an_active_edit_is_only_a_plan() {
        let (_dir, paths) = fixture();
        let path = paths.profiles_dir.join("metadata.json");
        std::fs::write(&path, r#"{"configs":{"live.yaml":{"future":true,"url":"opaque"},"other.yml":{"user_agent":"ua"}}}"#).unwrap();
        let change = Change::SetOverride {
            profile: "live.yaml".to_owned(),
            kind: SingBox,
        };
        let default = KernelSelection::MIHOMO;
        let active = Active::Profile("live.yaml".to_owned());
        let edit = |session: &Active, request: &Change| {
            apply(&paths, session, default, request, |_| {
                panic!("wrote global")
            })
        };
        assert_eq!(
            edit(&Active::Profile("other.yml".to_owned()), &change),
            Ok(Outcome::Saved)
        );
        let saved = std::fs::read(&path).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&saved).unwrap();
        assert_eq!(
            value["configs"]["live.yaml"],
            serde_json::json!({"future":true,"url":"opaque","kernel":SingBox})
        );
        assert_eq!(value["configs"]["other.yml"]["user_agent"], "ua");
        let clear = Change::ClearOverride {
            profile: "live.yaml".to_owned(),
        };
        assert_eq!(
            edit(&active, &clear),
            Ok(Outcome::RequiresHandoff { target: default })
        );
        let activate = Change::Activate {
            profile: "live.yaml".to_owned(),
        };
        let target = default.for_profile(Some(SingBox));
        assert_eq!(
            edit(&active, &activate),
            Ok(Outcome::RequiresHandoff { target })
        );
        assert_eq!(std::fs::read(&path).unwrap(), saved);
        assert_eq!(edit(&Active::Stopped, &clear), Ok(Outcome::Saved));
        assert_eq!(family(&paths, "live.yaml"), Ok(None));
        assert_eq!(
            edit(&active, &change),
            Ok(Outcome::RequiresHandoff { target })
        );
        assert_eq!(family(&paths, "live.yaml"), Ok(None));
    }

    #[test]
    fn profile_kernel_legacy_usage_survives_first_override_and_clear() {
        let (_dir, paths) = fixture();
        let name = "live.yaml";
        let path = paths.profiles_dir.join(name);
        let url = "https://example.org/subscription";
        let usage = "upload=1; download=2; expire=2000000000";
        let source = format!("# URL: {url}\n# SUB_INFO: {usage}\nrules: []\n");
        std::fs::write(&path, &source).unwrap();
        let _guard = lock_metadata();
        let edit = |change| {
            apply(
                &paths,
                &Active::Stopped,
                KernelSelection::MIHOMO,
                &change,
                |_| panic!(),
            )
        };
        let clear = || Change::ClearOverride {
            profile: name.to_owned(),
        };
        assert_eq!(edit(clear()), Ok(Outcome::Saved));
        assert!(read_metadata_raw(&paths).unwrap().is_none());
        for (change, expected) in [
            (
                Change::SetOverride {
                    profile: name.to_owned(),
                    kind: Mihomo,
                },
                Some(Mihomo),
            ),
            (clear(), None),
        ] {
            assert_eq!(edit(change), Ok(Outcome::Saved));
            let metadata = super::super::crypto::load_metadata_strict(&paths).unwrap();
            let listed = metadata_for_config(&metadata, &paths.profiles_dir, name).unwrap();
            assert_eq!(listed.kernel, expected);
            assert_eq!(listed.url.as_deref(), Some(url));
            assert_eq!(listed.sub_info.as_deref(), Some(usage));
            let (raw, _) = read_metadata_raw(&paths).unwrap().unwrap();
            assert!(!raw.to_string().contains(url) && !raw.to_string().contains(usage));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        }
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    #[test]
    fn profile_kernel_default_write_is_scoped_and_persistence_failure_propagates() {
        let (_dir, paths) = fixture();
        let path = paths.profiles_dir.join("metadata.json");
        let live = Active::Profile("live.yaml".to_owned());
        let default = KernelSelection::MIHOMO;
        let change = Change::SetDefault { kind: SingBox };
        let target = default.for_profile(Some(SingBox));
        assert_eq!(
            apply(&paths, &live, default, &change, |_| panic!(
                "persisted early"
            )),
            Ok(Outcome::RequiresHandoff { target })
        );
        std::fs::write(&path, r#"{"configs":{"live.yaml":{"kernel":"mihomo"}}}"#).unwrap();
        let mut written = None;
        assert_eq!(
            apply(&paths, &live, default, &change, |value| {
                written = Some(value);
                Ok(())
            }),
            Ok(Outcome::Saved)
        );
        assert_eq!(written, Some(target));
        assert_eq!(family(&paths, "live.yaml"), Ok(Some(Mihomo)));
        assert_eq!(
            apply(&paths, &Active::Stopped, default, &change, |_| Err(STORAGE)),
            Err(STORAGE)
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    fn federation_default_only_applies_to_missing_or_null_settings() {
        let mut value = serde_json::to_value(crate::Settings::default()).unwrap();
        let fields = value.as_object_mut().unwrap();
        fields.remove("node_federation");
        for stored in [
            None,
            Some(serde_json::Value::Null),
            Some(false.into()),
            Some(true.into()),
        ] {
            let expected = stored.as_ref().and_then(serde_json::Value::as_bool);
            if let Some(field) = stored {
                fields.insert("node_federation".into(), field);
            }
            let settings: crate::Settings =
                serde_json::from_value(serde_json::Value::Object(fields.clone())).unwrap();
            assert_eq!(settings.node_federation, expected);
            assert_eq!(
                settings.to_global_prefs().node_federation,
                expected.unwrap_or(true)
            );
        }
    }

    #[test]
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    fn profile_kernel_federation_is_local_and_revoked_only_after_persistence() {
        let mut settings = crate::Settings::default();
        assert!(settings.to_global_prefs().node_federation);
        let revoked = std::cell::Cell::new(false);
        let revoke = || revoked.set(true);
        let save = |_: &crate::Settings| Ok(());
        assert_eq!(
            save_federation(&mut settings, false, true, save, Some(revoke)),
            Err(STALE)
        );
        assert_eq!(
            save_federation(&mut settings, true, false, |_| Err(STORAGE), Some(revoke)),
            Err(STORAGE)
        );
        assert_eq!(settings.node_federation, None);
        assert!(!revoked.get());
        assert_eq!(
            save_federation(&mut settings, true, false, save, Some(revoke)),
            Ok(Outcome::Saved)
        );
        assert_eq!(settings.node_federation, Some(false));
        assert!(revoked.get());
        assert!(!settings.to_global_prefs().node_federation);
        assert_eq!(
            save_federation(&mut settings, false, true, save, Some(revoke)),
            Ok(Outcome::Saved)
        );
        assert_eq!(settings.node_federation, Some(true));
        let change = Change::SetFederation {
            previous: false,
            enabled: true,
        };
        assert!(change.intent(None).is_err());
    }

    #[test]
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    fn profile_kernel_inheritance_requires_matching_live_and_stored_choices() {
        let (_dir, paths) = fixture();
        let profile = "live.yaml";
        for (kind, active) in [
            (Mihomo, Active::Profile(profile.into())),
            (SingBox, Active::Extension(profile.into())),
        ] {
            save_override(&paths, profile, Some(kind)).unwrap();
            let mut settings = crate::Settings {
                last_config: Some(profile.into()),
                ..crate::Settings::default()
            };
            let other = if kind == Mihomo { SingBox } else { Mihomo };
            let clear = |live: &Active, running, settings: &crate::Settings| {
                clear_matching(&paths, live, running, settings, profile, kind)
            };
            settings.kernel.kind = other;
            assert_eq!(clear(&active, kind, &settings), Err(STALE));
            settings.kernel.kind = kind;
            assert_eq!(clear(&active, other, &settings), Err(STALE));
            assert_eq!(clear(&Active::Stopped, kind, &settings), Err(STALE));
            assert_eq!(
                clear(&Active::Profile("other.yml".into()), kind, &settings),
                Err(STALE)
            );
            assert_eq!(family(&paths, profile), Ok(Some(kind)));
            assert_eq!(clear(&active, kind, &settings), Ok(Outcome::Saved));
            assert_eq!(family(&paths, profile), Ok(None));
            assert_eq!(clear(&active, kind, &settings), Err(STALE));
        }
    }

    #[test]
    fn profile_kernel_backup_is_not_launch_authority() {
        let (_dir, paths) = fixture();
        let primary = paths.profiles_dir.join("metadata.json");
        let backup = paths.profiles_dir.join("metadata.json.bak");
        let name = "live.yaml";
        assert_eq!(family(&paths, name), Ok(None));
        std::fs::write(
            &backup,
            r#"{"configs":{"live.yaml":{"kernel":"sing-box"}}}"#,
        )
        .unwrap();
        assert_eq!(family(&paths, name), Err(STORAGE));
        std::fs::write(&primary, "broken").unwrap();
        assert!(matches!(read_metadata_raw(&paths), Ok(Some((_, true)))));
        assert_eq!(family(&paths, name), Err(STORAGE));
        std::fs::write(&primary, r#"{"configs":{"live.yaml":{"kernel":"mihomo"}}}"#).unwrap();
        assert_eq!(family(&paths, name), Ok(Some(Mihomo)));
    }

    #[test]
    fn profile_kernel_unknown_metadata_and_untrusted_input_cannot_change_intent() {
        let (_dir, paths) = fixture();
        let path = paths.profiles_dir.join("metadata.json");
        std::fs::write(&path, "broken").unwrap();
        for (name, reason) in [
            ("../live.yaml", PROFILE),
            ("run_config.yaml", PROFILE),
            ("gone.yaml", PROFILE),
            ("live.yaml", STORAGE),
        ] {
            let change = Change::ClearOverride {
                profile: name.to_owned(),
            };
            assert_eq!(
                apply(
                    &paths,
                    &Active::Stopped,
                    KernelSelection::MIHOMO,
                    &change,
                    |_| panic!()
                ),
                Err(reason)
            );
        }
        assert_eq!(std::fs::read_to_string(path).unwrap(), "broken");
        for json in [
            serde_json::json!({"action":"activate","profile":"live.yaml","kind":Mihomo}),
            serde_json::json!({"action":"set_override","profile":"live.yaml"}),
            serde_json::json!({"action":"set_default","kind":SingBox,"url":"invalid"}),
        ] {
            assert!(serde_json::from_value::<Change>(json).is_err());
        }
        let stale =
            serde_json::from_str::<ExpectedRun>(r#"{"session":"old","instance":1,"apply":0}"#)
                .unwrap();
        let mut core = CoreData::new();
        assert!(matches!(
            Active::capture(&core, SessionHint::sample(&core), None),
            Ok(Active::Stopped)
        ));
        assert!(Active::capture(&core, SessionHint::sample(&core), Some(&stale)).is_err());
        core.set_started_at(Some(std::time::Instant::now()));
        assert!(Active::capture(&core, SessionHint::sample(&core), None).is_err());
    }
}
