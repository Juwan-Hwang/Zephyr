//! Cold starts require the saved profile. A foreground profile activation
//! requires an explicit target, a verified foreground source and an exact run.
//! Neither path accepts build paths or grants from the webview.
use super::{
    admission::HandoffResult, cold, handoff::ManagedPlan, managed, native, providers, AppHandle,
    Base, Delivery, Issue, PreparedChange, Previews, Uuid, NATIVE,
};
use crate::{
    core_manager::{
        core::{core_process, kernel_preference},
        resolve_app_paths, CoreStartResult,
    },
    kernel::state::{AcceptedText, ProfileSource},
    prism::{self, host::current_prism_input_generation},
    Settings, SettingsState,
};
use crate::kernel::supervisor::{
    bundled,
    recovery::{Candidate, SessionHost},
    retry::FallbackCheck,
    ProcessOwner, Supervisor,
};
use sha2::{Digest as _, Sha256};
use std::sync::Arc;
use tauri::Manager as _;
use zephyr_kernel::{Flavor, KernelKind};
#[cfg(target_os = "linux")]
use zephyr_kernel::{recovery::Snapshot, control::ProxyEndpoint};
#[cfg(target_os = "linux")]
use zephyr_kernel_install::recovery::{BundledLaunch, SealedSnapshot, Store};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Remembered {
    group: Option<String>,
    node: String,
}

fn selections(settings: &Settings, profile: &str) -> Result<providers::Selections, Issue> {
    let Some(value) = settings.last_proxy_selection.get(profile) else {
        return Ok(providers::Selections::Profile(None));
    };
    let saved: Remembered = serde_json::from_str(value).map_err(|_json| Issue::Selection)?;
    if saved
        .group
        .as_deref()
        .is_some_and(|name| name.trim().is_empty())
        || saved.node.trim().is_empty()
    {
        return Err(Issue::Selection);
    }
    Ok(providers::Selections::Profile(Some((
        saved.group,
        saved.node,
    ))))
}

// Until an offline Prism build is available, refuse a fresh base when the
// normal startup would add a patch, script or DNS overlay. Never silently
// start a reduced policy just because the controller is not running yet.
fn plain_profile(app: &AppHandle, profile: &str) -> Result<(), Issue> {
    let prism = app
        .try_state::<prism::PrismState>()
        .ok_or(Issue::Unavailable)?;
    let meta = prism::overrides::load_meta(&prism).map_err(|_metadata| Issue::Read)?;
    if meta.items.iter().any(|item| {
        item.pending_removal
            || (item.enabled
                && (item.global || item.profile_ids.iter().any(|name| name == profile)))
    }) {
        return Err(Issue::RebuildProfile);
    }
    let path = prism::prism_data_dir(app).map_err(|_path| Issue::Read)?;
    for entry in std::fs::read_dir(path).map_err(|_dir| Issue::Read)? {
        if entry
            .map_err(|_entry| Issue::Read)?
            .file_name()
            .to_string_lossy()
            .ends_with(".prism.yaml")
        {
            return Err(Issue::RebuildProfile);
        }
    }
    Ok(())
}

fn authorized(
    settings: &Settings,
    profile: &str,
    family: Option<KernelKind>,
) -> Result<(KernelKind, [u8; 32]), Issue> {
    let target = settings.kernel.for_profile(family);
    if target.flavor != Flavor::Release
        || target.kind == KernelKind::Mihomo
        || settings.dns_rewrite_enabled == Some(true)
        || !settings.custom_args.is_empty()
    {
        return Err(Issue::Selection);
    }
    let stamp = cold::host_revision(settings, profile, family, target.kind).ok_or(Issue::Stale)?;
    Ok((target.kind, stamp))
}

pub(super) fn confirm(app: &AppHandle, request: &managed::Request) -> Result<(), Issue> {
    let paths = resolve_app_paths(app).map_err(|_paths| Issue::Unavailable)?;
    let family = kernel_preference::canonical_family(&paths, &request.profile)
        .map_err(|_profile| Issue::Read)?;
    let state = app.state::<SettingsState>();
    let settings = state.0.try_lock().map_err(|_lock| Issue::Busy)?;
    let (kind, stamp) = if request.activation.is_some() {
        let stamp =
            cold::activation_stamp(&paths, &settings, request, family).ok_or(Issue::Stale)?;
        (settings.kernel.for_profile(family).kind, stamp)
    } else {
        authorized(&settings, &request.profile, family)?
    };
    drop(settings);
    if request.target != kind
        || request.host_revision != Some(stamp)
        || request.sequence != current_prism_input_generation()
    {
        return Err(Issue::Stale);
    }
    Ok(())
}

struct Previous {
    name: String,
    kind: KernelKind,
    committed: Option<[u8; 32]>,
}

impl Previous {
    fn read(app: &AppHandle, base: Base, profile: &str) -> Result<Self, Issue> {
        use crate::core_manager::core::session::Mode;
        let slot = app.state::<crate::core_manager::CoreState>();
        let core = slot.0.lock().map_err(|_lock| Issue::Unavailable)?;
        base.require(Base::capture(&core)?)?;
        let run = base.run.ok_or(Issue::Unconfirmed)?;
        if core
            .process()
            .is_none_or(crate::kernel::supervisor::ManagedChild::federated)
        {
            return Err(Issue::Unconfirmed);
        }
        let kind = core.kernel();
        let (name, committed) = if let Some(session) = core.extension_session() {
            let (Mode::Managed { binding, .. } | Mode::Routed { binding, .. }) = &session.mode
            else {
                return Err(Issue::Unconfirmed);
            };
            if session.owner.run != run || kind != binding.build.kind {
                return Err(Issue::Stale);
            }
            (
                binding.profile.clone(),
                Some(binding.committed_host().ok_or(Issue::Stale)?),
            )
        } else if kind == KernelKind::Mihomo {
            (
                core.last_config_path().ok_or(Issue::Selection)?.to_owned(),
                None,
            )
        } else {
            return Err(Issue::Unconfirmed);
        };
        drop(core);
        if name == profile {
            return Err(Issue::Selection);
        }
        Ok(Self {
            name,
            kind,
            committed,
        })
    }

    fn edit(
        self,
        settings: &Settings,
        old: Option<KernelKind>,
    ) -> Result<providers::recovery::ProfileEdit, Issue> {
        let previous_host =
            cold::host_revision(settings, &self.name, old, self.kind).ok_or(Issue::Stale)?;
        if self.committed.is_some_and(|stamp| stamp != previous_host) {
            return Err(Issue::Stale);
        }
        Ok(providers::recovery::ProfileEdit {
            previous: self.name,
            previous_host,
        })
    }
}

fn prepare(
    app: &AppHandle,
    profile: String,
    base: Base,
    expected: Option<KernelKind>,
    active: &dyn Fn() -> bool,
) -> Result<(managed::Request, Arc<AcceptedText>), Issue> {
    native::eligible(app)?;
    let sequence = current_prism_input_generation();
    let paths = resolve_app_paths(app).map_err(|_paths| Issue::Unavailable)?;
    let family =
        kernel_preference::canonical_family(&paths, &profile).map_err(|_profile| Issue::Read)?;
    let source_profile = if let Some(requested) = expected {
        let origin = Previous::read(app, base, &profile)?;
        let old = kernel_preference::canonical_family(&paths, &origin.name)
            .map_err(|_profile| Issue::Read)?;
        Some((origin, old, requested))
    } else {
        None
    };
    let state = app.state::<SettingsState>();
    let mut settings = state.0.lock().map_err(|_lock| Issue::Unavailable)?.clone();
    let activation = if let Some((previous, old, kind)) = source_profile {
        if settings.kernel.for_profile(family).kind != kind {
            return Err(Issue::Stale);
        }
        let edit = previous.edit(&settings, old)?;
        settings.last_config = Some(profile.clone());
        Some(edit)
    } else {
        None
    };
    let (target, stamp) = authorized(&settings, &profile, family)?;
    let selections = selections(&settings, &profile)?;
    let prefs = settings.to_global_prefs();
    drop(settings);
    plain_profile(app, &profile)?;
    let (original, _file) =
        cold::read_profile(&paths.profiles_dir, &profile, active).map_err(|_read| Issue::Read)?;
    let secret = core_process::generate_secret();
    let (effective, controller_port, _) =
        core_process::prepare_runtime_config(&original, &secret, Some(&prefs))
            .ok_or(Issue::Read)?;
    let yaml = serde_yaml::from_str(&effective).map_err(|_yaml| Issue::Read)?;
    let speed = crate::speed_test::managed_speed_test(&yaml).map(providers::Speed::from);
    let source: Arc<str> = Arc::from(effective);
    let source_revision = Sha256::digest(original.as_bytes()).into();
    let mut text = AcceptedText::new(Arc::clone(&source));
    text.profile = Some(Arc::new(ProfileSource {
        name: profile.clone(),
        original,
    }));
    let request = managed::Request {
        target,
        intent: managed::Intent::Activate,
        sequence,
        profile,
        source_revision,
        selection_revision: None,
        host_revision: Some(stamp),
        preference: None,
        activation,
        input: Arc::new(providers::Input {
            source,
            controller_port,
            secret,
            speed,
            selections,
            launch: providers::Launch::default(),
            approved_native_revision: None,
        }),
        home: paths.core_dir,
        files: std::collections::BTreeSet::new(),
        private_urls: std::collections::BTreeSet::new(),
        build: None,
    };
    base.require(Base::read(app)?)?;
    confirm(app, &request)?;
    Ok((request, Arc::new(text)))
}

const fn preparation_issue(error: managed::Error) -> Issue {
    match error {
        managed::Error::State(issue) => issue,
        managed::Error::Prepare(_) => Issue::Check,
    }
}

// Preparation can overlap the observation window. An activation edits the
// foreground profile name, so commit only when that exact predecessor is
// stable. Waiting holds no installation writer, lifecycle or settings lock.
fn wait_for_predecessor(
    app: &AppHandle,
    base: Base,
    check: impl Fn() -> Result<(), Issue>,
) -> Result<(), Issue> {
    use zephyr_kernel::recovery::Resume;
    use zephyr_kernel_install::recovery::Store;
    let snapshot = {
        let slot = app.state::<crate::core_manager::CoreState>();
        let core = slot.0.lock().map_err(|_lock| Issue::Unavailable)?;
        base.require(Base::capture(&core)?)?;
        let Some(session) = core.extension_session() else {
            return Ok(());
        };
        let previous = session.snapshot;
        drop(core);
        previous
    };
    let home = super::install::root(app).map_err(|_paths| Issue::Unavailable)?;
    loop {
        check()?;
        base.require(Base::read(app)?)?;
        match Store::existing(&home) {
            Ok(Some(store)) => {
                let journal = store.read().map_err(|_disk| Issue::Recovery)?;
                if journal
                    .active()
                    .and_then(zephyr_kernel::recovery::Transition::current)
                    != Some(snapshot)
                {
                    return Err(Issue::Stale);
                }
                match journal.resume() {
                    Resume::Normal => return Ok(()),
                    Resume::VerifyTarget => (),
                    Resume::Stopped
                    | Resume::Discard(_)
                    | Resume::RollBack
                    | Resume::VerifyRestore(_)
                    | Resume::Repair => return Err(Issue::Busy),
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => (),
            _ => return Err(Issue::Recovery),
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

// Refuse a partial activation before taking any lifecycle guard. A retry
// must resolve the intent and check fresh inputs. No plan ID leaves here.
async fn claim(
    app: &AppHandle,
    ready: super::Ready,
    text: Arc<AcceptedText>,
) -> Result<(ManagedPlan, cold::LaunchAccess), super::check::Blocked> {
    let id = Uuid::parse_str(&ready.plan_id).map_err(|_id| Issue::Stale)?;
    let blocker = match ready.managed {
        Some(review) => review.activation_blocker(),
        None => Some(Issue::CheckOnly.into()),
    };
    if let Some(reason) = blocker {
        PreparedChange::cancel(app, id)?;
        return Err(reason);
    }
    let host = app.clone();
    super::worker(move || verify(&host, id, text))
        .await
        .map_err(Into::into)
}

fn verify(
    app: &AppHandle,
    id: Uuid,
    text: Arc<AcceptedText>,
) -> Result<(ManagedPlan, cold::LaunchAccess), Issue> {
    let previews = app.state::<Previews>();
    let claim = previews.plans.claim(NATIVE, id.as_u128())?;
    let current = match &claim.candidate().delivery {
        Delivery::Managed { request, .. } | Delivery::Routed { request, .. } => Arc::clone(request),
        Delivery::Native { .. } | Delivery::Reselect(_) => return Err(Issue::Selection),
    };
    if current.activation.is_some() {
        wait_for_predecessor(app, claim.candidate().base, || {
            claim.check().map_err(Issue::from)
        })?;
    }
    plain_profile(app, &current.profile)?;
    confirm(app, &current)?;
    let admission = PreparedChange::verify_claim(app, claim, Some(&current), false)
        .map_err(preparation_issue)?;
    let plan =
        ManagedPlan::prepare(app, id, admission, Some(text), false).map_err(preparation_issue)?;
    let access = plan.access(app)?;
    Ok((plan, access))
}

pub(crate) async fn launch(
    app: AppHandle,
    profile: String,
    stop: u64,
) -> Result<CoreStartResult, String> {
    start(app, profile, stop)
        .await
        .map_err(|_issue| "KERNEL_PROFILE_ACTIVATION_FAILED".to_owned())
}

pub(super) async fn start(
    app: AppHandle,
    profile: String,
    stop: u64,
) -> Result<CoreStartResult, Issue> {
    let base = Base::read(&app)?;
    if base.run.is_some() || base.stop_epoch != stop || !native::startup::can_enter(&app) {
        return Err(Issue::Stale);
    }
    let operation = managed::Operation::begin(&app, None)?;
    base.require(operation.base)?;
    let active = operation.work.observer();
    let handle = app.clone();
    let (request, text) =
        super::worker(move || prepare(&handle, profile, base, None, &active)).await?;
    let ready = operation
        .prepare(request, None)
        .await
        .map_err(preparation_issue)?;
    let (plan, access) = claim(&app, ready, text).await.map_err(|blocker| {
        if let super::check::Blocked::State(issue) = blocker {
            issue
        } else {
            Issue::CheckOnly
        }
    })?;
    let outcome =
        super::worker(move || plan.run(&app, access).map_err(|_handoff| Issue::Recovery)).await?;
    let HandoffResult::Observing { run } = outcome else {
        return Err(Issue::Recovery);
    };
    Ok(CoreStartResult {
        run: Some(run),
        managed: true,
        ..CoreStartResult::default()
    })
}

/// Only a user-initiated profile switch has authority to download its
/// missing extension. Authorize the selected name before joining a transfer.
pub(super) async fn activate(
    app: AppHandle,
    profile: String,
    expected: &crate::kernel::commands::ExpectedRun,
    kind: KernelKind,
    started: tauri::ipc::Channel<String>,
) -> Result<HandoffResult, native::ActivationFailure> {
    use native::ActivationFailure;
    let blocked = |issue: Issue| ActivationFailure::Blocked {
        reason: issue.into(),
    };
    let operation = managed::Operation::begin(&app, Some(expected)).map_err(blocked)?;
    let base = operation.base;
    started
        .send(operation.ticket().to_string())
        .map_err(|_channel| blocked(Issue::Cancelled))?;
    let active = operation.work.observer();
    let handle = app.clone();
    let (request, text) =
        super::worker(move || prepare(&handle, profile, base, Some(kind), &active))
            .await
            .map_err(blocked)?;
    let ready =
        operation
            .prepare(request, None)
            .await
            .map_err(|issue| ActivationFailure::Blocked {
                reason: issue.into(),
            })?;
    let (plan, access) = claim(&app, ready, text)
        .await
        .map_err(|reason| ActivationFailure::Blocked { reason })?;
    tokio::task::spawn_blocking(move || plan.run(&app, access))
        .await
        .map_err(|_worker| ActivationFailure::Frozen)?
        .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zephyr_kernel::KernelSelection;

    #[test]
    fn node_only_memory_accepts_null_or_absent_group_but_not_an_empty_label() {
        let mut settings = Settings::default();
        let name = "home.yaml";
        for raw in [r#"{"node":"a","group":null}"#, r#"{"node":"a"}"#] {
            settings
                .last_proxy_selection
                .insert(name.to_owned(), raw.to_owned());
            assert!(
                matches!(selections(&settings, name), Ok(providers::Selections::Profile(Some((None, node)))) if node == "a")
            );
        }
        for raw in [r#"{"node":"a","group":" "}"#, r#"{"group":null,"node":""}"#] {
            settings
                .last_proxy_selection
                .insert(name.to_owned(), raw.to_owned());
            assert!(selections(&settings, name).is_err());
        }
    }

    #[test]
    fn profile_kernel_previous_must_match_the_run_and_the_committed_choice() {
        let name = "first.yaml";
        let settings = Settings {
            last_config: Some(name.into()),
            ..Settings::default()
        };
        let kind = KernelKind::SingBox;
        let stamp = cold::host_revision(&settings, name, Some(kind), kind).unwrap();
        let previous = |committed| Previous {
            name: name.into(),
            kind,
            committed: Some(committed),
        };
        assert!(previous(stamp).edit(&settings, Some(kind)).is_ok());
        assert!(previous(stamp).edit(&settings, None).is_err());
        assert!(previous(stamp)
            .edit(&settings, Some(KernelKind::Xray))
            .is_err());
        assert!(previous([0; 32]).edit(&settings, Some(kind)).is_err());
    }

    #[test]
    fn cold_activation_is_scoped_to_the_stored_profile_and_resolved_family() {
        let profile = "work.yaml";
        let mut settings = Settings {
            last_config: Some(profile.to_owned()),
            kernel: KernelSelection {
                kind: KernelKind::SingBox,
                flavor: Flavor::Release,
            },
            ..Settings::default()
        };
        assert!(authorized(&settings, "other.yaml", None).is_err());
        assert!(authorized(&settings, profile, Some(KernelKind::Mihomo)).is_err());
        assert_eq!(
            authorized(&settings, profile, None).unwrap().0,
            KernelKind::SingBox
        );
        let selected = Some(KernelKind::Xray);
        let (kind, before) = authorized(&settings, profile, selected).unwrap();
        assert_eq!(kind, KernelKind::Xray);
        settings.kernel = KernelSelection::MIHOMO;
        assert_eq!(authorized(&settings, profile, selected).unwrap().1, before);
        settings
            .last_proxy_selection
            .insert(profile.to_owned(), "legacy".to_owned());
        assert!(selections(&settings, profile).is_err());
        settings.last_proxy_selection.insert(
            profile.to_owned(),
            r#"{"group":"Pick","node":"node"}"#.to_owned(),
        );
        assert!(matches!(
            selections(&settings, profile),
            Ok(providers::Selections::Profile(Some(_)))
        ));
        assert_ne!(authorized(&settings, profile, selected).unwrap().1, before);
        settings.dns_rewrite_enabled = Some(true);
        assert!(authorized(&settings, profile, selected).is_err());
    }
}
