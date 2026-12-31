//! Cold starts require the saved profile. A foreground profile activation
//! requires an explicit target, a verified foreground source and an exact run.
//! Neither path accepts build paths or grants from the webview.
use super::{
    admission::{HandoffError, HandoffResult},
    cold::{self, authorized, confirm_published},
    diagnostics::Trace,
    handoff::ManagedPlan,
    managed, native, providers, AppHandle, Base, Delivery, Issue, PreparedChange, Previews, Uuid,
    NATIVE,
};
use crate::kernel::supervisor::{
    bundled,
    recovery::{Candidate, Failure, Rollback, SessionHost as _},
    retry::FallbackCheck,
    ProcessOwner, Supervisor,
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
use sha2::{Digest as _, Sha256};
use std::sync::Arc;
use tauri::Manager as _;
#[cfg(test)]
use zephyr_kernel::Flavor;
use zephyr_kernel::{recovery::Snapshot, KernelKind};
use zephyr_kernel_install::{
    plans::AdmissionTicket,
    recovery::{BundledLaunch, Store},
};

#[cfg(any(windows, target_os = "macos"))]
pub(super) mod device;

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

// Ordinary Mihomo cold starts don't carry a managed predecessor to restore.
fn require_dispatch(target: KernelKind, expected: Option<KernelKind>) -> Result<(), Issue> {
    match expected {
        Some(requested) if requested != target => Err(Issue::Stale),
        _ if !crate::kernel::commands::SELECTABLE.contains(&target) => Err(Issue::Selection),
        None if target == KernelKind::Mihomo => Err(Issue::Selection),
        _ => Ok(()),
    }
}

pub(super) fn confirm(app: &AppHandle, request: &managed::Request) -> Result<(), Issue> {
    if request.intent == managed::Intent::Restart {
        let state = app.state::<crate::core_manager::CoreState>();
        let core = state.0.lock().map_err(|_lock| Issue::Unavailable)?;
        let binding = core
            .extension_session()
            .and_then(|session| session.mode.binding())
            .ok_or(Issue::Stale)?;
        let stale = binding.profile != request.profile
            || binding.build.kind != request.target
            || binding.elevated != request.input.launch.elevated
            || binding.committed_host() != request.host_revision
            || binding.selection_revision != request.selection_revision
            || request.activation.is_some()
            || request.preference.is_some();
        drop(core);
        if stale {
            return Err(Issue::Stale);
        }
    }
    if request.target == KernelKind::Mihomo && request.activation.is_none() {
        if request.sequence != current_prism_input_generation() {
            return Err(Issue::Stale);
        }
        return cold::confirm_switch(app, request);
    }
    let paths = resolve_app_paths(app).map_err(|_paths| Issue::Unavailable)?;
    let family = kernel_preference::canonical_family(&paths, &request.profile)
        .map_err(|_profile| Issue::Read)?;
    let state = app.state::<SettingsState>();
    let settings = state.0.try_lock().map_err(|_lock| Issue::Busy)?;
    if cold::launch(&settings, request.target).as_ref() != Some(&request.input.launch)
        || (request.input.launch.elevated && request.build.is_some())
    {
        return Err(Issue::Privilege);
    }
    let (kind, stamp) = if request.intent == managed::Intent::Restart {
        let stamp = cold::running_revision(
            &settings,
            &request.profile,
            family,
            request.target,
            request.selection_revision,
            request.host_revision,
        )
        .ok_or(Issue::Stale)?;
        (request.target, stamp)
    } else if request.activation.is_some() {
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
    fn read(app: &AppHandle, base: Base) -> Result<(Self, Option<[u8; 32]>), Issue> {
        let slot = app.state::<crate::core_manager::CoreState>();
        let core = slot.0.lock().map_err(|_lock| Issue::Unavailable)?;
        base.require(Base::capture(&core)?)?;
        let run = base.run.ok_or(Issue::Unconfirmed)?;
        let primary = core.process().ok_or(Issue::Unconfirmed)?;
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        if primary.federated() {
            return Err(Issue::Unconfirmed);
        }
        #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
        let _ = primary;
        let kind = core.kernel();
        let (name, committed, source) = if let Some(session) = core.extension_session() {
            let binding = session.mode.binding().ok_or(Issue::Unconfirmed)?;
            if session.owner.run != run || kind != binding.build.kind {
                return Err(Issue::Stale);
            }
            (
                binding.profile.clone(),
                Some(binding.committed_host().ok_or(Issue::Stale)?),
                Some(binding.source_revision),
            )
        } else if kind == KernelKind::Mihomo {
            (
                core.last_config_path().ok_or(Issue::Selection)?.to_owned(),
                None,
                None,
            )
        } else {
            return Err(Issue::Unconfirmed);
        };
        drop(core);
        Ok((
            Self {
                name,
                kind,
                committed,
            },
            source,
        ))
    }

    fn edit(
        self,
        settings: &Settings,
        old: Option<KernelKind>,
    ) -> Result<providers::recovery::ProfileEdit, Issue> {
        let previous_host =
            cold::committed_revision(settings, &self.name, old, self.kind, self.committed)
                .ok_or(Issue::Stale)?;
        if self.committed.is_some_and(|stamp| stamp != previous_host) {
            return Err(Issue::Stale);
        }
        Ok(providers::recovery::ProfileEdit {
            previous: self.name,
            previous_host,
        })
    }
}

enum Dispatch<'a> {
    Start(String),
    Refresh(&'a providers::recovery::Binding),
    Activate(String, KernelKind),
    Switch(super::check::Target<'a>),
}

pub(super) fn switch_request(
    app: &AppHandle,
    requested: super::check::Target<'_>,
    base: Base,
    active: &dyn Fn() -> bool,
) -> Result<(managed::Request, Arc<AcceptedText>), Issue> {
    prepare(app, Dispatch::Switch(requested), base, active)
}

fn running_binding(app: &AppHandle, base: Base) -> Result<providers::recovery::Binding, Issue> {
    let state = app.state::<crate::core_manager::CoreState>();
    let core = state.0.lock().map_err(|_lock| Issue::Unavailable)?;
    base.require(Base::capture(&core)?)?;
    let session = core.extension_session().ok_or(Issue::Unconfirmed)?;
    if Some(session.owner.run) != base.run {
        return Err(Issue::Stale);
    }
    let binding = session.mode.binding().ok_or(Issue::Selection)?.clone();
    drop(core);
    Ok(binding)
}

/// A version change uses the current profile and live choices like a refresh,
/// but may replace only the build. Installing a release grants no such intent.
pub(super) fn version_request(
    app: &AppHandle,
    base: Base,
    kind: KernelKind,
    tag: &str,
    archive: &str,
    active: &dyn Fn() -> bool,
) -> Result<managed::Request, Issue> {
    let binding = running_binding(app, base)?;
    if binding.elevated || binding.build.kind != kind || binding.build.archive_sha256 == archive {
        return Err(Issue::Selection);
    }
    let selected =
        super::install::selected_build(app, kind, tag, archive).map_err(|_invalid| Issue::Build)?;
    let (mut request, _) = prepare(app, Dispatch::Refresh(&binding), base, active)?;
    if request.source_revision != binding.source_revision {
        return Err(Issue::RebuildProfile);
    }
    request.build = selected;
    Ok(request)
}

pub(super) fn version_text(
    app: &AppHandle,
    base: Base,
    request: &managed::Request,
    active: &dyn Fn() -> bool,
) -> Result<Arc<AcceptedText>, Issue> {
    let binding = running_binding(app, base)?;
    let previous = cold::receipt(
        &super::install::root(app).map_err(|_root| Issue::Build)?,
        &binding.build,
    )
    .map_err(|_invalid| Issue::Build)?;
    if request.build == previous || request.source_revision != binding.source_revision {
        return Err(Issue::Stale);
    }
    confirm(app, request)?;
    plain_profile(app, &request.profile)?;
    let paths = resolve_app_paths(app).map_err(|_paths| Issue::Unavailable)?;
    let (original, _) = cold::read_profile(&paths.profiles_dir, &request.profile, active)
        .map_err(|_io| Issue::Read)?;
    if Sha256::digest(original.as_bytes()).as_slice() != request.source_revision {
        return Err(Issue::Stale);
    }
    let mut text = AcceptedText::new(Arc::clone(&request.input.source));
    text.profile = Some(Arc::new(ProfileSource {
        name: request.profile.clone(),
        original,
    }));
    Ok(Arc::new(text))
}

fn project(
    original: &str,
    secret: &str,
    mut prefs: core_process::GlobalPreferences,
    launch: &providers::Launch,
) -> Result<(String, u16, Option<providers::Speed>), Issue> {
    if launch.elevated {
        // Rebuild the same ordinary input as the live switch, including
        // host port overrides. Never inject a diagnostic listener here.
        prefs.tun_enabled = Some(false);
        let (yaml, port) =
            core_process::project_runtime_policy(original, secret, Some(&prefs), None)
                .ok_or(Issue::Read)?;
        let ordinary = serde_yaml::to_string(&yaml).map_err(|_yaml| Issue::Read)?;
        let source =
            zephyr_kernel::managed::device_only_source(&ordinary).ok_or(Issue::Privilege)?;
        return Ok((source, port, None));
    }
    let (effective, port, _) =
        core_process::prepare_runtime_config(original, secret, Some(&prefs)).ok_or(Issue::Read)?;
    let yaml = serde_yaml::from_str(&effective).map_err(|_yaml| Issue::Read)?;
    let speed = crate::speed_test::managed_speed_test(&yaml).map(providers::Speed::from);
    Ok((effective, port, speed))
}

fn prepare(
    app: &AppHandle,
    dispatch: Dispatch<'_>,
    base: Base,
    active: &dyn Fn() -> bool,
) -> Result<(managed::Request, Arc<AcceptedText>), Issue> {
    let sequence = current_prism_input_generation();
    let paths = resolve_app_paths(app).map_err(|_paths| Issue::Unavailable)?;
    let mut predecessor = None;
    let mut preference = None;
    let mut refresh = None;
    let (profile, expected) = match dispatch {
        Dispatch::Start(name) => (name, None),
        Dispatch::Refresh(binding) => {
            refresh = Some(binding);
            (binding.profile.clone(), None)
        }
        Dispatch::Activate(name, kind) => (name, Some(kind)),
        Dispatch::Switch(requested) => {
            let (previous, source) = Previous::read(app, base)?;
            let name = previous.name.clone();
            predecessor = Some((previous, source.ok_or(Issue::Unconfirmed)?));
            match requested {
                super::check::Target::Exact(KernelKind::Mihomo) => (),
                super::check::Target::Preference(change) => {
                    let (edit, kind) = cold::preference::resolve(app, &name, change)?;
                    if kind != KernelKind::Mihomo {
                        return Err(Issue::Selection);
                    }
                    preference = Some(edit);
                }
                _ => return Err(Issue::Selection),
            }
            (name, None)
        }
    };
    let family =
        kernel_preference::canonical_family(&paths, &profile).map_err(|_profile| Issue::Read)?;
    let source_profile = if expected.is_some() {
        let (origin, _) = Previous::read(app, base)?;
        if origin.name == profile {
            return Err(Issue::Selection);
        }
        let old = kernel_preference::canonical_family(&paths, &origin.name)
            .map_err(|_profile| Issue::Read)?;
        Some((origin, old))
    } else {
        None
    };
    let state = app.state::<SettingsState>();
    let mut settings = state.0.lock().map_err(|_lock| Issue::Unavailable)?.clone();
    if predecessor.is_none() && refresh.is_none() {
        require_dispatch(settings.kernel.for_profile(family).kind, expected)?;
    }
    let activation = if let Some((previous, old)) = source_profile {
        let edit = previous.edit(&settings, old)?;
        settings.last_config = Some(profile.clone());
        Some(edit)
    } else {
        None
    };
    let (target, stamp) = if let Some(binding) = refresh {
        let target = binding.build.kind;
        let stamp = cold::running_revision(
            &settings,
            &profile,
            family,
            target,
            binding.selection_revision,
            binding.committed_host(),
        )
        .filter(|stamp| Some(*stamp) == binding.committed_host())
        .ok_or(Issue::Stale)?;
        (target, stamp)
    } else if let Some((previous, _)) = &predecessor {
        let committed = cold::committed_revision(
            &settings,
            &profile,
            family,
            previous.kind,
            previous.committed,
        )
        .or_else(|| cold::switch_to(&settings, &profile, family, previous.kind));
        if committed.is_none() || previous.committed != committed {
            return Err(Issue::Stale);
        }
        (
            KernelKind::Mihomo,
            cold::switch_to(&settings, &profile, family, KernelKind::Mihomo).ok_or(Issue::Stale)?,
        )
    } else {
        authorized(&settings, &profile, family)?
    };
    let launch = cold::launch(&settings, target).ok_or(Issue::Privilege)?;
    if refresh.is_some_and(|binding| binding.elevated != launch.elevated) {
        return Err(Issue::Stale);
    }
    super::admission::desktop(app)?;
    let selections = if refresh.is_some() {
        super::previous::Origin::refresh_selections(app, base)?
    } else {
        selections(&settings, &profile)?
    };
    let prefs = settings.to_global_prefs();
    drop(settings);
    plain_profile(app, &profile)?;
    let (original, _file) =
        cold::read_profile(&paths.profiles_dir, &profile, active).map_err(|_read| Issue::Read)?;
    let secret = core_process::generate_secret();
    let (effective, controller_port, speed) = project(&original, &secret, prefs, &launch)?;
    let source: Arc<str> = Arc::from(effective);
    let source_revision = Sha256::digest(original.as_bytes()).into();
    if predecessor.is_some_and(|(_, source)| source != source_revision) {
        return Err(Issue::RebuildProfile);
    }
    let mut text = AcceptedText::new(Arc::clone(&source));
    text.profile = Some(Arc::new(ProfileSource {
        name: profile.clone(),
        original,
    }));
    let request = managed::Request {
        target,
        intent: if refresh.is_some() {
            managed::Intent::Restart
        } else {
            managed::Intent::Activate
        },
        sequence,
        profile,
        source_revision,
        selection_revision: refresh.and_then(|binding| binding.selection_revision),
        host_revision: Some(stamp),
        preference,
        activation,
        input: Arc::new(providers::Input {
            source,
            controller_port,
            secret,
            speed,
            selections,
            launch,
            approved_native_revision: None,
        }),
        home: paths.core_dir,
        files: std::collections::BTreeSet::new(),
        private_urls: std::collections::BTreeSet::new(),
        build: match refresh {
            Some(binding) => cold::receipt(&paths.app_data_dir.join("kernels"), &binding.build)
                .map_err(|_receipt| Issue::Build)?,
            None => None,
        },
    };
    base.require(Base::read(app)?)?;
    super::admission::request(app, &request)?;
    confirm(app, &request)?;
    Ok((request, Arc::new(text)))
}

const fn preparation_issue(error: managed::Error) -> Issue {
    match error {
        managed::Error::State(issue) => issue,
        managed::Error::Prepare(providers::Issue::Audit(
            zephyr_kernel::managed::AuditIssue::Path(zephyr_kernel::managed::PathIssue::Selection(
                ..,
            )),
        )) => Issue::Selection,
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
                    Resume::VerifyTarget => {
                        #[cfg(all(test, target_os = "linux"))]
                        if let Some((source, target)) = app
                            .try_state::<AdmissionFault>()
                            .and_then(|fault| fault.replace.lock().unwrap().take())
                        {
                            std::fs::rename(source, target).unwrap();
                        }
                    }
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
) -> Result<(ActivationPlan, Option<cold::LaunchAccess>), super::check::Blocked> {
    let id = Uuid::parse_str(&ready.plan_id).map_err(|_id| Issue::Stale)?;
    let blocker = match ready.kind {
        KernelKind::Mihomo => None,
        KernelKind::SingBox | KernelKind::Xray => match ready.managed {
            Some(review) => review.activation_blocker(),
            None => Some(Issue::CheckOnly.into()),
        },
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

enum ActivationPlan {
    Managed(Box<ManagedPlan>),
    Bundled(Box<BundledPlan>),
}

impl ActivationPlan {
    fn run(
        self,
        app: &AppHandle,
        access: Option<cold::LaunchAccess>,
    ) -> Result<HandoffResult, HandoffError> {
        match self {
            Self::Managed(plan) => plan.run(
                app,
                access.ok_or_else(|| HandoffError::Admission(Issue::Privilege.into()))?,
            ),
            Self::Bundled(plan) => plan.run(app),
        }
    }
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct RejectBundledPublication(pub std::sync::atomic::AtomicBool);

#[cfg(all(test, target_os = "linux"))]
pub(super) struct ActivationBarrier(pub Box<dyn Fn() -> std::io::Result<()> + Send + Sync>);

#[cfg(all(test, target_os = "linux"))]
#[derive(Default)]
pub(super) struct AdmissionFault {
    pub replace: std::sync::Mutex<Option<(std::path::PathBuf, std::path::PathBuf)>>,
    pub busy: std::sync::atomic::AtomicBool,
}

enum BundledRequest {
    Profile(Arc<managed::Request>),
    #[cfg(any(windows, target_os = "macos"))]
    Device {
        generation: u64,
    },
}

impl BundledRequest {
    fn guard(&self, app: &AppHandle) -> Result<(), Issue> {
        match self {
            Self::Profile(request) => super::admission::request(app, request).map(|_| ()),
            #[cfg(any(windows, target_os = "macos"))]
            Self::Device { .. } => super::admission::desktop(app),
        }
    }

    fn confirm(&self, app: &AppHandle, edit: &providers::recovery::Binding) -> Result<(), Issue> {
        match self {
            Self::Profile(request) if request.host_revision == edit.host_revision => {
                confirm(app, request)
            }
            Self::Profile(_) => Err(Issue::Stale),
            #[cfg(any(windows, target_os = "macos"))]
            Self::Device { generation } => device::confirm(app, edit, *generation),
        }
    }
}

pub(super) struct BundledPlan {
    activation: providers::recovery::Binding,
    ticket: AdmissionTicket<PreparedChange, super::NativeDraft>,
    base: Base,
    request: BundledRequest,
    profile_file: zephyr_kernel_install::ProviderFile,
    profiles_dir: std::path::PathBuf,
    candidate: Candidate<bundled::Binding, bundled::Fallback>,
}

impl BundledPlan {
    pub(super) fn prepare(
        app: &AppHandle,
        id: Uuid,
        admission: super::Admission,
    ) -> Result<Self, Issue> {
        let (change, ticket) = admission.claim.split();
        let Delivery::Bundled {
            request,
            text,
            checked,
            dependencies,
        } = change.delivery
        else {
            return Err(Issue::Selection);
        };
        let base = change.base;
        if request.activation.is_none() {
            wait_for_predecessor(app, base, || ticket.check().map_err(Issue::from))?;
            plain_profile(app, &request.profile)?;
            confirm(app, &request)?;
        }
        let instance = base
            .instance
            .checked_add(if base.run.is_some() { 2 } else { 1 })
            .ok_or(Issue::Stale)?;
        let owner = ProcessOwner {
            operation: id.as_u64_pair().0,
            ..ProcessOwner::primary(instance)
        };
        let key =
            crate::core_manager::core::crypto::kernel_snapshot_key().ok_or(Issue::Recovery)?;
        let paths = resolve_app_paths(app).map_err(|_paths| Issue::Unavailable)?;
        let (source, profile_file) =
            cold::read_profile(&paths.profiles_dir, &request.profile, &|| true)
                .map_err(|_error| Issue::Stale)?;
        if <[u8; 32]>::from(Sha256::digest(source.as_bytes())) != request.source_revision {
            return Err(Issue::Stale);
        }
        let exe = core_process::get_core_exe_path(app).map_err(|_path| Issue::Unavailable)?;
        let launch = Arc::new(
            BundledLaunch::verify(&paths.core_dir, &exe, &[], &|| true)
                .map_err(|_error| Issue::Build)?,
        );
        checked.confirm().map_err(|_error| Issue::Stale)?;
        if launch.identity() != checked.launch().identity()
            || checked.delivered() != text.delivered().as_bytes()
        {
            return Err(Issue::Build);
        }
        // The isolated launch check below opens the same names and requires
        // the preview's exact digests, never a freshly accepted manifest.
        drop(checked);
        let proxy =
            core_process::extract_configured_proxy_endpoint(text.delivered()).ok_or(Issue::Read)?;
        let snapshot = Snapshot {
            id: uuid::Uuid::new_v4().into_bytes(),
            run: owner.run.durable().map_err(|_error| Issue::Recovery)?,
        };
        if text.profile.is_none() {
            return Err(Issue::RebuildProfile);
        }
        let providers::Selections::Profile(remembered) = &request.input.selections else {
            return Err(Issue::Selection);
        };
        let activation = providers::recovery::Binding {
            elevated: false,
            profile: request.profile.clone(),
            build: Box::new(launch.identity().clone()),
            scope: Sha256::digest(text.delivered().as_bytes()).into(),
            host_revision: request.host_revision,
            preference: request.preference,
            activation: request.activation.clone(),
            device: None,
            source_revision: request.source_revision,
            selection_revision: None,
            intent_revision: request.sequence,
        };
        let target = bundled::TargetInput {
            activation: activation.clone(),
            root: paths.app_data_dir.join("kernels"),
            launch,
            snapshot,
            host: request.host_revision.ok_or(Issue::Stale)?,
            text,
            dependencies,
            secret: request.input.secret.clone(),
            proxy,
            controller_port: request.input.controller_port,
            remembered: remembered.clone(),
            speed: request.input.speed.clone(),
        };
        let fallback = bundled::prepare_target(target, &|| ticket.check().is_ok())
            .map_err(|_error| Issue::Check)?;
        let binding = fallback.binding();
        let candidate = Candidate::prepare_with_target(
            owner,
            binding,
            fallback,
            snapshot,
            |_binding, prepared_fallback, id| prepared_fallback.seal(&key, id),
        )
        .map_err(|_error| Issue::Check)?;
        ticket.check().map_err(Issue::from)?;
        Ok(Self {
            activation,
            ticket,
            base,
            request: BundledRequest::Profile(request),
            profile_file,
            profiles_dir: paths.profiles_dir,
            candidate,
        })
    }

    pub(super) fn run(self, app: &AppHandle) -> Result<HandoffResult, HandoffError> {
        self.run_with(app, None)
    }

    fn run_with(
        self,
        app: &AppHandle,
        prior: Option<(
            super::previous::Origin,
            zephyr_kernel_install::recovery::SealedSnapshot,
        )>,
    ) -> Result<HandoffResult, HandoffError> {
        use crate::core_manager::core::core_process::user_stopped_since;
        use crate::core_manager::CoreState;
        use crate::kernel::prepared::admission::Lifecycle;
        use crate::kernel::prepared::native::startup;
        if !startup::can_enter(app) {
            return Err(Failure::Frozen.into());
        }
        let supervisor = Supervisor::installed().map_err(|_missing| Failure::Frozen)?;
        let home = super::install::root(app).map_err(|_root| Failure::Frozen)?;
        let key =
            crate::core_manager::core::crypto::kernel_snapshot_key().ok_or(Failure::Frozen)?;
        let base = self.base;
        let request = self.request;
        self.profile_file
            .revalidate(&self.profiles_dir, &|| !user_stopped_since(base.stop_epoch))
            .map_err(|_error| HandoffError::Admission(Issue::Stale.into()))?;
        // The session owner borrows this predicate synchronously. Switch from
        // the projected preference to the committed host only after persistence.
        let pending = std::cell::Cell::new(true);
        let allowed = |binding: &bundled::Binding| {
            request
                .guard(app)
                .map_err(|_guard| std::io::ErrorKind::PermissionDenied)?;
            if Some(binding.host) != self.activation.host_revision
                || binding.elevated != self.activation.elevated
                || binding.device_switch() != self.activation.device.is_some()
            {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            if pending.get() {
                return request
                    .confirm(app, &self.activation)
                    .map_err(|_issue| std::io::ErrorKind::PermissionDenied.into());
            }
            confirm_published(app, &self.activation)
                .map_err(|_issue| std::io::ErrorKind::PermissionDenied)?;
            #[cfg(test)]
            if let Some(rejection) = app.try_state::<RejectBundledPublication>() {
                rejection
                    .0
                    .store(true, std::sync::atomic::Ordering::Release);
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            Ok(())
        };
        let (origin, sealed) = match prior {
            Some((origin, sealed)) => (origin, Some(sealed)),
            None => super::previous::Origin::prepare(app, base, &home, &key)
                .map_err(|issue| HandoffError::Admission(issue.into()))?,
        };
        let state = app.state::<CoreState>();
        let mut store = Store::acquire(&home).map_err(|_disk| Failure::Frozen)?;
        let journal_before = store.read().map_err(|_disk| Failure::Frozen)?;
        let stopping = || user_stopped_since(base.stop_epoch);
        let (mut host, fallback) = origin
            .capture::<bundled::Restored>(&state.0, &stopping, &allowed, &journal_before)
            .map_err(HandoffError::Transition)?;
        let retiring = {
            let current = state.0.lock().map_err(|_lock| Failure::Frozen)?;
            current
                .process()
                .and_then(crate::kernel::supervisor::ManagedChild::identity)
        };
        let mut reserved = Some(
            self.candidate
                .reserve(&mut store, &journal_before, host.snapshot(), sealed)
                .and_then(|pending| {
                    pending.preflight_bundled(
                        &mut store,
                        retiring,
                        &FallbackCheck {
                            key: &key,
                            root: &home,
                            source: fallback.as_deref(),
                            authorize: &|_| Ok(()),
                        },
                    )
                })
                .map_err(|_error| HandoffError::Transition(Failure::Frozen))?,
        );
        let lifecycle_guard =
            match tokio::runtime::Handle::current().block_on(Lifecycle::acquire(app)) {
                Ok(guard) => guard,
                Err(issue) => {
                    if let Some(unused) = reserved.take() {
                        unused
                            .cancel(&mut store)
                            .map_err(|_error| Failure::Frozen)?;
                    }
                    return Err(HandoffError::Admission(issue.into()));
                }
            };
        #[cfg(all(test, target_os = "linux"))]
        let writer = app.try_state::<AdmissionFault>().and_then(|fault| {
            fault
                .busy
                .swap(false, std::sync::atomic::Ordering::AcqRel)
                .then(|| crate::prism::pipeline::RUN_CONFIG_LOCK.lock().unwrap())
        });
        let admission = origin
            .reconfirm()
            .map_err(managed::Error::from)
            .and_then(|()| {
                lifecycle_guard.with_config(|| {
                    request.guard(app)?;
                    if self.activation.device.is_some()
                        && super::admission::bundled_source(app)? == self.activation.elevated
                    {
                        return Err(Issue::Stale.into());
                    }
                    self.profile_file
                        .revalidate(&self.profiles_dir, &|| !stopping())
                        .map_err(|_error| Issue::Stale)?;
                    request.confirm(app, &self.activation)?;
                    let current = state.0.lock().map_err(|_lock| Issue::Unavailable)?;
                    if origin.current(&current)? != host.snapshot() {
                        return Err(Issue::Stale.into());
                    }
                    drop(current);
                    self.ticket.admit().map_err(Issue::from)?;
                    Ok(reserved
                        .take()
                        .ok_or(Issue::Stale)?
                        .begin(&mut store, retiring)
                        .map_err(|_error| Issue::Recovery)?)
                })
            });
        #[cfg(all(test, target_os = "linux"))]
        drop(writer);
        let mut applying = match admission {
            Ok(applying) => applying,
            Err(issue) => {
                if let Some(unused) = reserved.take() {
                    unused
                        .cancel(&mut store)
                        .map_err(|_error| Failure::Frozen)?;
                }
                return Err(HandoffError::Admission(issue));
            }
        };
        startup::handoff(app);
        let standby = applying.take_standby();
        let change = applying.change();
        super::diagnostics::admitted(app, change);
        let file = applying.run_file();
        let started = applying
            .launch_bundled(&mut store, supervisor, &mut host, |binding| {
                crate::kernel::guard::ensure(app, binding.elevated).map_err(std::io::Error::other)
            })
            .ok()
            .and_then(|(live, expected)| {
                let window = crate::kernel::supervisor::observe::StabilityWindow::bundled(
                    &live,
                    self.activation.clone(),
                    file,
                )?;
                Some((live, window, expected))
            });
        if let Some((live, mut window, expected)) = started {
            let run = live.owner.run;
            let publication = lifecycle_guard.with_config(|| {
                if stopping() || !matches!(store.stop_requested(), Ok(false)) {
                    return Err(Issue::Stale.into());
                }
                self.profile_file
                    .revalidate(&self.profiles_dir, &|| !stopping())
                    .map_err(|_source| Issue::Stale)?;
                request.confirm(app, &self.activation)?;
                let write = self.activation.writes_settings();
                if write {
                    cold::preference::commit(app, &self.activation)
                        .map_err(|_settings| Issue::Recovery)?;
                }
                pending.set(false);
                if stopping()
                    || !matches!(store.stop_requested(), Ok(false))
                    || store.update(&expected, |j| j.verified(change)).is_err()
                    || !matches!(store.stop_requested(), Ok(false))
                    || host.publish_with(live, ()).is_err()
                {
                    if write {
                        cold::preference::reverse(app, &self.activation)
                            .map_err(|_reverse| Issue::Recovery)?;
                    }
                    return Err(Issue::Recovery.into());
                }
                Ok(())
            });
            if publication.is_ok() {
                window.restart_observation();
                drop(store);
                drop(lifecycle_guard);
                native::observe::schedule(app.clone(), window, base.stop_epoch, standby);
                return Ok(HandoffResult::Observing { run });
            }
        }
        let journal = store.read().map_err(|_disk| Failure::Frozen)?;
        let transition = journal
            .active()
            .filter(|active| active.change == change)
            .ok_or(Failure::Frozen)?;
        if stopping() || journal.resume() == zephyr_kernel::recovery::Resume::Stopped {
            if journal.resume() != zephyr_kernel::recovery::Resume::Stopped {
                store
                    .update(&journal, zephyr_kernel::recovery::Journal::stop)
                    .map_err(|_disk| Failure::Frozen)?;
            }
            host.retire(transition).map_err(|_retire| Failure::Frozen)?;
            return Err(Failure::Stopped.into());
        }
        let owner = ProcessOwner::rollback(change)?;
        super::diagnostics::event(app, change, super::diagnostics::Code::StartFailed);
        let rollback_standby = standby.ok_or(Failure::RecoveryFailed)?;
        let claim = Rollback {
            store: &mut store,
            expected: &journal,
            owner,
            supervisor,
        }
        .claim(&mut host, false)?;
        let restored = native::restore(app, Some(rollback_standby), claim, host, || {
            cold::preference::rollback(app, &lifecycle_guard, &self.activation)
        })?;
        startup::released(app, &mut store, restored)?;
        drop(lifecycle_guard);
        Ok(HandoffResult::RolledBack { run: owner.run })
    }
}

pub(super) const HOST_NAME: &str = if cfg!(target_os = "macos") {
    "macOS helper"
} else {
    "Windows service"
};

pub(super) fn route_notice(target: KernelKind, hosted: bool, elevated: bool) -> Option<String> {
    let name = target.id();
    if elevated {
        let fallback = if hosted {
            "Recovery may restart the previous privileged tunnel."
        } else {
            "If there is an ordinary previous profile, recovery will attempt to restore it without TUN."
        };
        Some(format!("Allow the {HOST_NAME} to run the pinned {name} build with administrator privileges?\n\nThis profile will manage device-wide IPv4, IPv6 and DNS routes. It will disable the speed-test listener and local proxy ports from both the profile and global settings, including after refresh, restart or recovery. Switching interrupts existing connections. Traffic may bypass the tunnel while it is disconnected. {fallback}"))
    } else if hosted {
        Some(format!("Stop device-wide TUN and start {name} without administrator privileges?\n\nThis interrupts connections. IPv4, IPv6 and DNS traffic may go directly to the network. The saved TUN preference stays on. If this switch fails, the {HOST_NAME} may restart the previous privileged tunnel."))
    } else {
        None
    }
}

fn verify(
    app: &AppHandle,
    id: Uuid,
    text: Arc<AcceptedText>,
) -> Result<(ActivationPlan, Option<cold::LaunchAccess>), Issue> {
    let previews = app.state::<Previews>();
    let claim = previews.plans.claim(NATIVE, id.as_u128())?;
    let bundled = matches!(claim.candidate().delivery, Delivery::Bundled { .. });
    let current = match &claim.candidate().delivery {
        Delivery::Managed { request, .. } | Delivery::Bundled { request, .. } => {
            Arc::clone(request)
        }
        Delivery::Native { .. } => return Err(Issue::Selection),
        #[cfg(target_os = "linux")]
        Delivery::Routed { request, .. } => Arc::clone(request),
        #[cfg(target_os = "linux")]
        Delivery::Reselect(_) => return Err(Issue::Selection),
    };
    if current.activation.is_some() || current.intent == managed::Intent::Restart {
        wait_for_predecessor(app, claim.candidate().base, || {
            claim.check().map_err(Issue::from)
        })?;
    }
    plain_profile(app, &current.profile)?;
    confirm(app, &current)?;
    let elevated = current.input.launch.elevated;
    let hosted = super::admission::request(app, &current)?;
    if let Some(message) = route_notice(current.target, hosted, elevated)
        .filter(|_| current.intent == managed::Intent::Activate)
    {
        use tauri_plugin_dialog::{DialogExt as _, MessageDialogButtons};
        let dialog = Arc::clone(&previews.picker)
            .try_lock_owned()
            .map_err(|_busy| Issue::Busy)?;
        claim.check()?;
        let accepted = app
            .dialog()
            .message(message)
            .title("Zephyr: Managed TUN")
            .buttons(MessageDialogButtons::OkCancel)
            .blocking_show();
        drop(dialog);
        if !accepted {
            return Err(Issue::Cancelled);
        }
        claim.check()?;
        claim.candidate().base.require(Base::read(app)?)?;
        confirm(app, &current)?;
        #[cfg(target_os = "macos")]
        if elevated {
            super::admission::authorize_host()?;
            claim.check()?;
            claim.candidate().base.require(Base::read(app)?)?;
            confirm(app, &current)?;
        }
    }
    let admission = PreparedChange::verify_claim(app, claim, Some(&current), false)
        .map_err(preparation_issue)?;
    if bundled {
        let plan = BundledPlan::prepare(app, id, admission)?;
        Ok((ActivationPlan::Bundled(Box::new(plan)), None))
    } else {
        let plan = ManagedPlan::prepare(app, id, admission, Some(text), false)
            .map_err(preparation_issue)?;
        let access = plan.access(app)?;
        Ok((ActivationPlan::Managed(Box::new(plan)), Some(access)))
    }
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

/// Re-read and check the latest saved bytes, not a preview held over the
/// quiet window. A background request cannot install or switch builds.
pub(super) async fn refresh(
    app: AppHandle,
    run: super::RunRef,
    binding: providers::recovery::Binding,
) -> Result<(), Issue> {
    let base = Base::read(&app)?;
    if base.run != Some(run) || !native::startup::can_enter(&app) {
        return Err(Issue::Stale);
    }
    let operation = managed::Operation::background(&app)?;
    let trace = Trace::begin(&app, operation.plan, Some(binding.build.kind));
    let result = refresh_checked(app, base, binding, operation, trace.clone()).await;
    if let Err(error) = &result {
        trace.blocked(error);
    }
    result
}

async fn refresh_checked(
    app: AppHandle,
    base: Base,
    binding: providers::recovery::Binding,
    operation: managed::Operation,
    trace: Trace,
) -> Result<(), Issue> {
    base.require(operation.base)?;
    let active = operation.work.observer();
    let handle = app.clone();
    let expected = binding.build.clone();
    let (request, text) =
        super::worker(move || prepare(&handle, Dispatch::Refresh(&binding), base, &active)).await?;
    let ready = operation
        .prepare(request, None)
        .await
        .map_err(preparation_issue)?;
    trace.ready(&ready);
    let (plan, access) = claim(&app, ready, text)
        .await
        .map_err(|_blocked| Issue::CheckOnly)?;
    let ActivationPlan::Managed(managed) = &plan else {
        return Err(Issue::Stale);
    };
    if managed.identity() != expected.as_ref() {
        return Err(Issue::Build);
    }
    let result = super::worker(move || {
        trace
            .deliver(|| plan.run(&app, access))
            .map_err(|_error| Issue::Recovery)
    })
    .await?;
    match result {
        HandoffResult::Observing { .. } => Ok(()),
        HandoffResult::RolledBack { .. } => Err(Issue::Recovery),
    }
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
    let trace = Trace::begin(&app, operation.plan, None);
    let result = start_checked(app, profile, base, operation, trace.clone()).await;
    if let Err(error) = &result {
        trace.blocked(error);
    }
    result
}

async fn start_checked(
    app: AppHandle,
    profile: String,
    base: Base,
    operation: managed::Operation,
    trace: Trace,
) -> Result<CoreStartResult, Issue> {
    base.require(operation.base)?;
    let active = operation.work.observer();
    let handle = app.clone();
    let (request, text) =
        super::worker(move || prepare(&handle, Dispatch::Start(profile), base, &active)).await?;
    let ready = operation
        .prepare(request, None)
        .await
        .map_err(preparation_issue)?;
    trace.ready(&ready);
    let (plan, access) = claim(&app, ready, text).await.map_err(|blocker| {
        if let super::check::Blocked::State(issue) = blocker {
            issue
        } else {
            Issue::CheckOnly
        }
    })?;
    let outcome = super::worker(move || {
        trace
            .deliver(|| plan.run(&app, access))
            .map_err(|_handoff| Issue::Recovery)
    })
    .await?;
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
    if !crate::kernel::commands::SELECTABLE.contains(&kind) {
        return Err(ActivationFailure::Blocked {
            reason: super::check::Blocked::UnsupportedTarget,
        });
    }
    let operation = managed::Operation::begin(&app, Some(expected)).map_err(blocked)?;
    let trace = Trace::begin(&app, operation.plan, Some(kind));
    let result = activate_checked(app, profile, kind, started, operation, trace.clone()).await;
    if let Err(error) = &result {
        trace.blocked(error);
    }
    result
}

async fn activate_checked(
    app: AppHandle,
    profile: String,
    kind: KernelKind,
    started: tauri::ipc::Channel<String>,
    operation: managed::Operation,
    trace: Trace,
) -> Result<HandoffResult, native::ActivationFailure> {
    use native::ActivationFailure;
    let blocked = |issue: Issue| ActivationFailure::Blocked {
        reason: issue.into(),
    };
    let base = operation.base;
    started
        .send(operation.ticket().to_string())
        .map_err(|_channel| blocked(Issue::Cancelled))?;
    let active = operation.work.observer();
    let handle = app.clone();
    let (request, text) =
        super::worker(move || prepare(&handle, Dispatch::Activate(profile, kind), base, &active))
            .await
            .map_err(blocked)?;
    let ready =
        operation
            .prepare(request, None)
            .await
            .map_err(|issue| ActivationFailure::Blocked {
                reason: issue.into(),
            })?;
    trace.ready(&ready);
    let (plan, access) = claim(&app, ready, text)
        .await
        .map_err(|reason| ActivationFailure::Blocked { reason })?;
    #[cfg(all(test, target_os = "linux"))]
    if let Some(barrier) = app.try_state::<ActivationBarrier>() {
        (barrier.0)().map_err(|_disconnect| blocked(Issue::Cancelled))?;
    }
    tokio::task::spawn_blocking(move || trace.deliver(|| plan.run(&app, access)))
        .await
        .map_err(|_worker| ActivationFailure::Frozen)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use zephyr_kernel::KernelSelection;

    #[test]
    fn managed_tun_activation_discloses_both_sides_of_the_handoff() {
        assert!(route_notice(KernelKind::Mihomo, false, false).is_none());
        for (target, old, new, disclosure) in [
            (NATIVE, false, true, "without TUN"),
            (NATIVE, true, true, "previous privileged tunnel"),
            (KernelKind::Mihomo, true, false, "directly to the network"),
        ] {
            let message = route_notice(target, old, new).unwrap();
            assert!(message.contains(disclosure));
            assert!(message.contains("IPv4, IPv6 and DNS"));
            assert!(message.contains(HOST_NAME));
        }
    }

    #[test]
    fn managed_tun_projection_rejects_unapproved_listeners() {
        let prefs = core_process::GlobalPreferences {
            tun_enabled: Some(false),
            ..core_process::GlobalPreferences::default()
        };
        let launch = providers::Launch {
            elevated: true,
            ..providers::Launch::default()
        };
        let render = |source: &str| project(source, "test", prefs.clone(), &launch);
        let source = "tun: {enable: false, strict-route: true, dns-hijack: ['any:53', 'tcp://any:53']}\nrules: ['MATCH,DIRECT']\n";
        let (text, _, speed) = render(source).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&text).unwrap();
        assert!(speed.is_none() && doc.get("listeners").is_none());
        assert_eq!(doc["tun"]["enable"].as_bool(), Some(true));
        assert_eq!(doc["tun"]["strict-route"].as_bool(), Some(true));
        assert_eq!(doc["tun"]["dns-hijack"].as_sequence().unwrap().len(), 2);
        assert!(render(&format!("{source}<<: {{allow-lan: true}}\n")).is_err());
        for extra in [
            "listeners: [{type: http, port: 9091}]",
            "dns: {enable: true, listen: '127.0.0.1:5252'}",
            "redir-port: 1234",
            "mixed-port: invalid",
        ] {
            assert!(render(&format!("{source}{extra}\n")).is_err());
        }
        assert_eq!(prefs.tun_enabled, Some(false));
    }

    #[test]
    fn managed_tun_restart_and_refresh_close_profile_and_global_ports_only_on_the_host() {
        let source = "mixed-port: 7890\nport: 7891\nsocks-port: 7892\ntun: {enable: true, strict-route: true, dns-hijack: ['any:53', 'tcp://any:53']}\nrules: ['MATCH,DIRECT']\n";
        let service = providers::Launch {
            elevated: true,
            ..providers::Launch::default()
        };
        for ports in [None, Some(8000_u16)] {
            let prefs = core_process::GlobalPreferences {
                tun_enabled: Some(false),
                mixed_port: ports,
                http_port: ports.map(|p| p + 1),
                socks_port: ports.map(|p| p + 2),
                ..core_process::GlobalPreferences::default()
            };
            for secret in ["restart", "refresh"] {
                let (text, _, speed) = project(source, secret, prefs.clone(), &service).unwrap();
                let doc: serde_yaml::Value = serde_yaml::from_str(&text).unwrap();
                assert!(speed.is_none());
                assert_eq!(doc["tun"]["enable"].as_bool(), Some(true));
                assert_eq!(doc["secret"].as_str(), Some(secret));
                for key in ["port", "socks-port", "mixed-port"] {
                    assert_eq!(doc[key].as_u64(), Some(0));
                }
            }
            let (ordinary, _, _) =
                project(source, "local", prefs, &providers::Launch::default()).unwrap();
            let doc: serde_yaml::Value = serde_yaml::from_str(&ordinary).unwrap();
            assert_eq!(doc["tun"]["enable"].as_bool(), Some(false));
            assert_eq!(
                doc["mixed-port"].as_u64(),
                Some(u64::from(ports.unwrap_or(7890)))
            );
        }
    }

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
    fn ordinary_cold_start_cannot_enter_the_managed_handoff() {
        use KernelKind::{Mihomo, SingBox, Xray};
        assert!(matches!(
            require_dispatch(Mihomo, None),
            Err(Issue::Selection)
        ));
        assert!(require_dispatch(Mihomo, Some(Mihomo)).is_ok());
        assert!(matches!(
            require_dispatch(Mihomo, Some(Xray)),
            Err(Issue::Stale)
        ));
        assert!(require_dispatch(SingBox, None).is_ok());
        assert_eq!(
            require_dispatch(Xray, None).is_ok(),
            cfg!(target_os = "linux")
        );
        assert_eq!(
            require_dispatch(Xray, Some(Xray)).is_ok(),
            cfg!(target_os = "linux")
        );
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
        let bundled = KernelKind::Mihomo;
        let stamp = cold::host_revision(&settings, profile, Some(bundled), bundled).unwrap();
        assert_eq!(
            authorized(&settings, profile, Some(bundled)).unwrap(),
            (bundled, stamp)
        );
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
