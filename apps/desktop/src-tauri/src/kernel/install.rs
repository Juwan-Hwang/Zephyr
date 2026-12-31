//! Desktop-owned on-demand installations. Neither listing nor installing a build
//! starts a session or takes a lifecycle lock.
mod recovery;
#[cfg(all(test, target_os = "linux"))]
pub(super) mod updates;

use crate::{core_manager::resolve_app_paths, updater, SettingsState};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tauri::{AppHandle, Manager as _};
use tauri_plugin_dialog::{DialogExt as _, MessageDialogButtons};
use tokio::sync::{watch, Notify, OnceCell};
use zephyr_kernel::{
    compat::{renderer_supports, Compatibility, ReleaseHint},
    dist::InstallPlan,
    extension::pinned_plan,
    manifest::Manifest,
    BuildFeatures, KernelKind, KernelVersion,
};
use zephyr_kernel_install::{
    transfer::{Failure, Progress, Transfers, Worker},
    BuildReceipt, ProbeEvidence, ProbedBuild, StagedBuild, VerifiedBuild,
};

type Presence = Result<bool, Failure>;
// None identifies the bundled manifest pin. A tag never shares storage
// evidence, a repair action or a byte count with that pin.
type Channel = (KernelKind, Option<String>);

#[derive(Default)]
struct State {
    jobs: Transfers,
    completion: BTreeMap<KernelKind, watch::Sender<bool>>,
    inventory: BTreeMap<KernelKind, Arc<OnceCell<Vec<zephyr_kernel_install::UpdateSlot>>>>,
    removing: BTreeSet<KernelKind>,
    interrupt: BTreeMap<KernelKind, Arc<Notify>>,
    present: BTreeMap<Channel, Presence>,
    lookup: BTreeMap<Channel, Arc<OnceCell<Presence>>>,
    update_bytes: BTreeMap<KernelKind, u64>,
    latest: BTreeMap<KernelKind, ReleaseHint>,
    // An absent entry denotes the pinned channel. A concurrent request for a
    // different build must never receive the current worker's completion.
    update_target: BTreeMap<KernelKind, String>,
    updates: BTreeMap<KernelKind, BTreeMap<String, UpdateInstall>>,
    discovery: BTreeMap<KernelKind, uuid::Uuid>,
}

struct UpdateInstall {
    receipt: BuildReceipt,
    last_present: bool,
}

impl State {
    fn target(&self, kind: KernelKind) -> Channel {
        (kind, self.update_target.get(&kind).cloned())
    }

    fn invalidate(&mut self, kind: KernelKind) {
        let key = self.target(kind);
        self.lookup.remove(&key);
        self.present.remove(&key);
    }

    fn download_total(&self, kind: KernelKind, pin: Option<u64>) -> Option<u64> {
        if self.update_target.contains_key(&kind) {
            self.update_bytes.get(&kind).copied()
        } else {
            pin
        }
    }

    fn storage_issue(&self, key: &Channel, pin: &str) -> Option<InstallIssue> {
        let failure = self.present.get(key)?.as_ref().err()?;
        let mut issue = InstallIssue::new(*failure, key.1.as_deref(), pin);
        if let Some(tag) = &key.1 {
            issue.archive_sha256 = self
                .updates
                .get(&key.0)
                .and_then(|updates| updates.get(tag))
                .map(|update| update.receipt.archive_sha256().to_owned());
        }
        Some(issue)
    }

    fn check_request(&self, kind: KernelKind, tag: Option<&str>) -> Result<(), &'static str> {
        if self.removing.contains(&kind)
            || (self.jobs.progress(kind).is_some_and(Progress::pending)
                && self.update_target.get(&kind).map(String::as_str) != tag)
        {
            return Err("KERNEL_STORE_BUSY");
        }
        if let Some(observed) = tag {
            let hint = self
                .latest
                .get(&kind)
                .filter(|latest| latest.tag == observed && latest.newer_than_pin)
                .ok_or("KERNEL_CHECK_SUPERSEDED")?;
            if hint.compatibility != Compatibility::Supported {
                return Err("KERNEL_RENDERER_UNSUPPORTED");
            }
        }
        Ok(())
    }
}

struct Request {
    tag: Option<String>,
    receipt: Option<BuildReceipt>,
    prior: Option<ProbeEvidence>,
}

#[derive(Clone, Default)]
pub(crate) struct Installations(Arc<Mutex<State>>);

impl Installations {
    pub(super) fn cached_features(&self, kind: KernelKind) -> Option<BuildFeatures> {
        let state = self.0.lock().ok()?;
        match state.jobs.progress(kind) {
            Some(Progress::Installed(evidence)) if !state.removing.contains(&kind) => {
                Some(evidence.features().clone())
            }
            _ => None,
        }
    }

    /// Native menus must not block on disk verification, downloads or startup.
    /// This hint never authorizes a launch; preflight rechecks the actual build.
    pub(crate) fn known_installed(&self, kind: KernelKind) -> bool {
        kind == KernelKind::Mihomo
            || self.0.lock().is_ok_and(|state| {
                !state.removing.contains(&kind)
                    && state.present.get(&(kind, None)) == Some(&Ok(true))
            })
    }

    /// A failure enumerating unknown updates does not invalidate an independent
    /// pin or a receipt. Only failure to access shared state affects the list.
    async fn inspect_extension(
        &self,
        kind: KernelKind,
        directory: PathBuf,
    ) -> Result<Option<&'static str>, &'static str> {
        let inventory_issue = self.recover(kind, &directory).await.err();
        let updates: Vec<_> = self
            .0
            .lock()
            .map_err(|_poison| "KERNEL_STORE_BUSY")?
            .updates
            .get(&kind)
            .into_iter()
            .flatten()
            .map(|(tag, entry)| (tag.clone(), entry.receipt.clone()))
            .collect();
        for (tag, receipt) in updates {
            let folder = directory.clone();
            self.inspect((kind, Some(tag)), move || {
                receipt.lookup(&folder).map(|build| build.is_some())
            })
            .await?;
        }
        self.inspect((kind, None), move || {
            VerifiedBuild::lookup(&directory, kind).map(|build| build.is_some())
        })
        .await?;
        Ok(inventory_issue)
    }

    /// All readers share a cell until the next installation or retirement.
    /// Never hold the store mutex over the disk read or while waiting for it.
    async fn inspect(
        &self,
        key: Channel,
        read: impl FnOnce() -> Presence + Send + 'static,
    ) -> Result<(), &'static str> {
        let cell = {
            let mut state = self.0.lock().map_err(|_poison| "KERNEL_STORE_BUSY")?;
            if matches!(state.present.get(&key), Some(Ok(_) | Err(Failure::Corrupt))) {
                return Ok(());
            }
            Arc::clone(state.lookup.entry(key.clone()).or_default())
        };
        let result = *cell
            .get_or_init(|| async move {
                tokio::task::spawn_blocking(read)
                    .await
                    .unwrap_or(Err(Failure::Store))
            })
            .await;
        let mut state = self.0.lock().map_err(|_poison| "KERNEL_STORE_BUSY")?;
        if state
            .lookup
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, &cell))
        {
            state.lookup.remove(&key);
            if let Some(entry) = key.1.as_ref().and_then(|tag| {
                state
                    .updates
                    .get_mut(&key.0)
                    .and_then(|entries| entries.get_mut(tag))
            }) {
                // A busy lease or an inaccessible store does not prove removal.
                if let Ok(present) = result {
                    entry.last_present = present;
                } else if result == Err(Failure::Corrupt) {
                    entry.last_present = false;
                }
            }
            state.present.insert(key, result);
            drop(state);
        }
        Ok(())
    }

    fn active(&self, worker: Worker) -> bool {
        self.0.lock().is_ok_and(|state| state.jobs.active(worker))
    }

    fn update_total(&self, worker: Worker, bytes: u64) -> Result<(), Failure> {
        let mut state = self.0.lock().map_err(|_poison| Failure::Store)?;
        if !state.jobs.active(worker) || !state.update_target.contains_key(&worker.kind) {
            return Err(Failure::Cancelled);
        }
        state.update_bytes.insert(worker.kind, bytes);
        drop(state);
        Ok(())
    }

    fn after_inspection(
        &self,
        worker: Worker,
        local: Result<Option<ProbeEvidence>, Failure>,
    ) -> Result<Option<ProbeEvidence>, Failure> {
        let existing = local?;
        if existing.is_none() && !self.advance(worker, Progress::Downloading(0)) {
            return Err(Failure::Cancelled);
        }
        Ok(existing)
    }

    fn record(
        &self,
        worker: Worker,
        root: &std::path::Path,
        probed: ProbedBuild,
    ) -> Result<ProbeEvidence, Failure> {
        // Publishing owns this worker until completion. Persist update pins
        // off the state lock and before reporting the build as installed.
        let identity = probed.build.identity();
        let pin = pinned_plan(worker.kind).map_err(|_plan| Failure::Store)?;
        if identity.archive_sha256 != pin.expected_sha256.as_str() {
            let key =
                crate::core_manager::core::crypto::kernel_snapshot_key().ok_or(Failure::Store)?;
            probed
                .build
                .remember_update(&key)
                .map_err(|_io| Failure::Store)?;
        }
        let mut state = self.0.lock().map_err(|_poison| Failure::Store)?;
        if !state.jobs.active(worker)
            || state.jobs.progress(worker.kind) != Some(&Progress::Publishing)
        {
            return Err(Failure::Cancelled);
        }
        if let Some(tag) = state.update_target.get(&worker.kind).cloned() {
            if probed.build.identity().version.raw != tag {
                return Err(Failure::Integrity);
            }
            state.updates.entry(worker.kind).or_default().insert(
                tag,
                UpdateInstall {
                    receipt: probed.build.receipt(),
                    last_present: true,
                },
            );
        }
        drop(state);
        super::version_cache::record(root, &probed.build);
        Ok(probed.evidence)
    }

    fn advance(&self, worker: Worker, progress: Progress) -> bool {
        let Ok(mut state) = self.0.lock() else {
            return false;
        };
        let installed = matches!(progress, Progress::Installed(_));
        let finished = !progress.pending();
        let accepted = state.jobs.advance(worker, progress);
        if accepted && finished {
            if let Some(completion) = state.completion.remove(&worker.kind) {
                completion.send_replace(installed);
            }
            state.interrupt.remove(&worker.kind);
            state.inventory.remove(&worker.kind);
            // A failed probe or post-rename sync says nothing about presence.
            state.invalidate(worker.kind);
            if installed {
                let key = state.target(worker.kind);
                state.present.insert(key, Ok(true));
            }
        }
        accepted
    }

    fn cancel(&self, kind: KernelKind, ticket: u128) -> Result<bool, &'static str> {
        let mut state = self.0.lock().map_err(|_poison| "KERNEL_STORE_BUSY")?;
        if !state.jobs.cancel(kind, ticket) {
            return Ok(false);
        }
        if state.jobs.progress(kind) == Some(&Progress::Cancelled) {
            // Keep the receipt, but make the next listing check its files.
            state.invalidate(kind);
            state.completion.remove(&kind);
            if let Some(interrupt) = state.interrupt.remove(&kind) {
                interrupt.notify_one();
            }
        }
        Ok(true)
    }
}

pub(crate) fn root(app: &AppHandle) -> Result<PathBuf, &'static str> {
    resolve_app_paths(app)
        .map(|paths| paths.app_data_dir.join("kernels"))
        .map_err(|_error| "KERNEL_STORE_UNAVAILABLE")
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(super) fn selected_build(
    app: &AppHandle,
    kind: KernelKind,
    tag: &str,
    archive: &str,
) -> Result<Option<BuildReceipt>, Failure> {
    let pin = pinned_plan(kind).map_err(|_manifest| Failure::Store)?;
    if pin.version.raw == tag && pin.expected_sha256.as_str() == archive {
        return Ok(None);
    }
    let store = app.state::<Installations>();
    let state = store.0.lock().map_err(|_lock| Failure::Store)?;
    let found = state
        .installed_update(kind, tag, archive)
        .ok_or(Failure::Corrupt)?;
    drop(state);
    let key = crate::core_manager::core::crypto::kernel_snapshot_key().ok_or(Failure::Store)?;
    let directory = root(app).map_err(|_root| Failure::Store)?;
    let sealed = BuildReceipt::restore_update(&directory, &key, kind, tag, archive)
        .map_err(|_receipt| Failure::Corrupt)?;
    (found == sealed)
        .then_some(Some(sealed))
        .ok_or(Failure::Corrupt)
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
impl State {
    fn installed_update(&self, kind: KernelKind, tag: &str, archive: &str) -> Option<BuildReceipt> {
        if self.present.get(&(kind, Some(tag.to_owned()))) != Some(&Ok(true)) {
            return None;
        }
        self.updates
            .get(&kind)?
            .get(tag)
            .filter(|entry| entry.last_present && entry.receipt.archive_sha256() == archive)
            .map(|entry| entry.receipt.clone())
    }
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
fn active_archive(app: &AppHandle, kind: KernelKind) -> Option<String> {
    use crate::core_manager::CoreState;
    let slot = app.try_state::<CoreState>()?;
    let core = slot.0.lock().ok()?;
    let session = core.extension_session()?;
    let binding = session.mode.binding()?;
    let archive = (binding.build.kind == kind).then(|| binding.build.archive_sha256.clone());
    drop(core);
    archive
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InstallIssue {
    version: String,
    latest_tag: Option<String>,
    failure: &'static str,
    repair: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    archive_sha256: Option<String>,
}

impl InstallIssue {
    fn new(failure: Failure, tag: Option<&str>, pin: &str) -> Self {
        Self {
            version: tag.unwrap_or(pin).to_owned(),
            latest_tag: tag.map(str::to_owned),
            failure: failure.code(),
            repair: (failure == Failure::Corrupt).then_some("uninstall-and-reinstall"),
            archive_sha256: None,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Listing {
    kind: KernelKind,
    bundled: bool,
    activation_supported: bool,
    federation_helper: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    balancer_access: Option<zephyr_kernel::xray::BalancerAccess>,
    pinned_version: String,
    source_repo: String,
    license: zephyr_kernel::License,
    compatibility: Compatibility,
    latest: Option<ReleaseHint>,
    requested_update: Option<String>,
    installed_updates: Vec<String>,
    installed_archives: BTreeMap<String, String>,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    active_archive: Option<String>,
    unverified_updates: Option<Vec<recovery::UnverifiedUpdate>>,
    inventory_issue: Option<&'static str>,
    pinned_download_bytes: Option<u64>,
    download_bytes: Option<u64>,
    installed: Option<bool>,
    progress: &'static str,
    transfer_issue: Option<InstallIssue>,
    storage_issues: Vec<InstallIssue>,
    received_bytes: Option<u64>,
    features: Option<BuildFeatures>,
}

#[tauri::command]
pub(crate) async fn list_kernels(app: AppHandle) -> Result<Vec<Listing>, &'static str> {
    let store = app.state::<Installations>();
    let manifest = Manifest::embedded().map_err(|_error| "KERNEL_INVALID_MANIFEST")?;
    let mut result = Vec::new();
    for (&kind, entry) in &manifest.kernels {
        let plan = pinned_plan(kind).ok();
        let version = KernelVersion::parse_token(&entry.version)
            .map_err(|_error| "KERNEL_INVALID_MANIFEST")?;
        // First access after restart rechecks the files off the UI thread.
        // Never spawn, download or examine any profile just to populate a list.
        let inventory_issue = if plan.is_some() {
            match root(&app) {
                Ok(directory) => store.inspect_extension(kind, directory).await?,
                Err(issue) => Some(issue),
            }
        } else {
            None
        };
        let state = store.0.lock().map_err(|_poison| "KERNEL_STORE_BUSY")?;
        let (progress, received_bytes, features) = match state.jobs.progress(kind) {
            None => ("idle", None, None),
            Some(Progress::Inspecting) => ("inspecting", None, None),
            Some(Progress::Downloading(bytes)) => ("downloading", Some(*bytes), None),
            Some(Progress::Verifying) => ("verifying", None, None),
            Some(Progress::Publishing) => ("publishing", None, None),
            Some(Progress::Installed(features)) => {
                ("installed", None, Some(features.features().clone()))
            }
            Some(Progress::Failed(_)) => ("failed", None, None),
            Some(Progress::Cancelled) => ("cancelled", None, None),
        };
        let installed = state
            .present
            .get(&(kind, None))
            .copied()
            .and_then(Result::ok);
        let latest = state.latest.get(&kind).cloned();
        let requested_update = state.update_target.get(&kind).cloned();
        let transfer_issue = match state.jobs.progress(kind) {
            Some(Progress::Failed(reason)) => Some(InstallIssue::new(
                *reason,
                requested_update.as_deref(),
                &entry.version,
            )),
            _ => None,
        };
        let mut storage_issues: Vec<_> = state
            .storage_issue(&(kind, None), &entry.version)
            .into_iter()
            .collect();
        let mut installed_updates = Vec::new();
        let mut installed_archives = BTreeMap::new();
        if let Some(pin) = plan.as_ref().filter(|_| installed == Some(true)) {
            installed_archives.insert(
                entry.version.clone(),
                pin.expected_sha256.as_str().to_owned(),
            );
        }
        for (tag, update) in state.updates.get(&kind).into_iter().flatten() {
            let key = (kind, Some(tag.clone()));
            if update.last_present && state.present.get(&key) == Some(&Ok(true)) {
                installed_updates.push(tag.clone());
                installed_archives.insert(tag.clone(), update.receipt.archive_sha256().to_owned());
            }
            if let Some(issue) = state.storage_issue(&key, &entry.version) {
                storage_issues.push(issue);
            }
        }
        let unverified_updates = match (plan.is_some(), inventory_issue) {
            (false, _) => Some(Vec::new()),
            (true, Some(_)) => None,
            (true, None) => state.pending_updates(kind),
        };
        let pinned_download_bytes = plan.map(|asset| asset.size);
        let download_bytes = state.download_total(kind, pinned_download_bytes);
        drop(state);
        result.push(Listing {
            kind,
            bundled: entry.bundled,
            activation_supported: super::commands::SELECTABLE.contains(&kind),
            federation_helper: cfg!(any(target_os = "linux", windows, target_os = "macos"))
                && kind == KernelKind::SingBox,
            balancer_access:
                (kind == KernelKind::Xray).then(|| {
                    zephyr_kernel::xray::BalancerAccess::for_platform(
                        zephyr_kernel::Platform::current(),
                    )
                }),
            pinned_version: entry.version.clone(),
            source_repo: entry.repo.clone(),
            license: kind.license(),
            compatibility: renderer_supports(kind, &version),
            latest,
            requested_update,
            installed_updates,
            installed_archives,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            active_archive: active_archive(&app, kind),
            unverified_updates,
            inventory_issue,
            pinned_download_bytes,
            download_bytes,
            installed,
            progress,
            received_bytes,
            transfer_issue,
            storage_issues,
            features,
        });
    }
    Ok(result)
}

/// Listing is local. Only this explicit operation queries release metadata.
#[tauri::command]
pub(crate) async fn check_kernel_update(
    app: AppHandle,
    kind: KernelKind,
) -> Result<ReleaseHint, &'static str> {
    super::prepared::native::startup::require_outbound(&app).await?;
    let store = app.state::<Installations>();
    let request = uuid::Uuid::new_v4();
    {
        let mut state = store.0.lock().map_err(|_poison| "KERNEL_STORE_BUSY")?;
        state.latest.remove(&kind);
        state.discovery.insert(kind, request);
    }
    let hint = updater::discover_kernel_release(&app, kind).await;
    let mut state = store.0.lock().map_err(|_poison| "KERNEL_STORE_BUSY")?;
    if state.discovery.get(&kind) != Some(&request) {
        return Err("KERNEL_CHECK_SUPERSEDED");
    }
    state.discovery.remove(&kind);
    let latest = hint.ok_or("KERNEL_RELEASE_UNAVAILABLE")?;
    state.latest.insert(kind, latest.clone());
    drop(state);
    Ok(latest)
}

#[tauri::command]
pub(crate) async fn install_kernel(
    app: AppHandle,
    kind: KernelKind,
    latest_tag: Option<String>,
) -> Result<String, &'static str> {
    subscribe(app, kind, latest_tag)
        .await
        .map(|(ticket, _completion)| ticket.to_string())
}

async fn subscribe(
    app: AppHandle,
    kind: KernelKind,
    latest_tag: Option<String>,
) -> Result<(uuid::Uuid, watch::Receiver<bool>), &'static str> {
    super::prepared::native::startup::require_network_async(&app).await?;
    let plan = pinned_plan(kind).map_err(|_error| "KERNEL_NO_EXTENSION")?;
    if renderer_supports(kind, &plan.version) != Compatibility::Supported {
        return Err("KERNEL_RENDERER_UNSUPPORTED");
    }
    let directory = root(&app)?;
    let ticket = uuid::Uuid::new_v4();
    let store = app.state::<Installations>().inner().clone();
    let (started, completion) = {
        let mut state = store.0.lock().map_err(|_poison| "KERNEL_STORE_BUSY")?;
        state.check_request(kind, latest_tag.as_deref())?;
        let prior = if let Some(Progress::Installed(evidence)) = state.jobs.progress(kind) {
            Some(evidence.clone())
        } else {
            None
        };
        let started = state.jobs.subscribe(kind, ticket.as_u128()).map(|worker| {
            state.completion.insert(kind, watch::channel(false).0);
            let interrupt = Arc::new(Notify::new());
            state.interrupt.insert(kind, Arc::clone(&interrupt));
            state.update_bytes.remove(&kind);
            let receipt = if let Some(tag) = &latest_tag {
                state.update_target.insert(kind, tag.clone());
                state
                    .updates
                    .get(&kind)
                    .and_then(|updates| updates.get(tag))
                    .map(|entry| entry.receipt.clone())
            } else {
                state.update_target.remove(&kind);
                None
            };
            (
                worker,
                interrupt,
                Request {
                    tag: latest_tag,
                    prior,
                    receipt,
                },
            )
        });
        let completion = state
            .completion
            .get(&kind)
            .ok_or("KERNEL_STORE_BUSY")?
            .subscribe();
        drop(state);
        (started, completion)
    };
    if let Some((worker, interrupt, request)) = started {
        tauri::async_runtime::spawn(async move {
            let result = prepare(&app, &store, worker, &plan, directory, &interrupt, request).await;
            store.advance(
                worker,
                result.map_or_else(Progress::Failed, Progress::Installed),
            );
        });
    }
    Ok((ticket, completion))
}

// A foreground preparation is one subscriber, not the owner of the download.
// Cancellation, including dropping the future, leaves other subscribers alone.
struct Consumer(Installations, KernelKind, u128);
impl Drop for Consumer {
    fn drop(&mut self) {
        let _cancelled = self.0.cancel(self.1, self.2);
    }
}

pub(super) async fn for_activation(
    app: &AppHandle,
    kind: KernelKind,
    active: &(impl Fn() -> bool + Sync),
) -> Result<(), Failure> {
    if !active() {
        return Err(Failure::Cancelled);
    }
    let (ticket, mut completion) = subscribe(app.clone(), kind, None)
        .await
        .map_err(|_store| Failure::Store)?;
    let _consumer = Consumer(
        app.state::<Installations>().inner().clone(),
        kind,
        ticket.as_u128(),
    );
    loop {
        if !active() {
            return Err(Failure::Cancelled);
        }
        tokio::select! {
            done = completion.changed() => {
                if done.is_err() || !*completion.borrow() { return Err(Failure::Download); }
                return if active() { Ok(()) } else { Err(Failure::Cancelled) };
            }
            () = tokio::time::sleep(std::time::Duration::from_millis(125)) => (),
        }
    }
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)] // Tauri injects State by value.
pub(crate) fn cancel_kernel_install(
    store: tauri::State<'_, Installations>,
    kind: KernelKind,
    ticket: &str,
) -> Result<bool, &'static str> {
    let id = uuid::Uuid::parse_str(ticket).map_err(|_parse| "KERNEL_INVALID_TICKET")?;
    store.cancel(kind, id.as_u128())
}

#[tauri::command]
pub(crate) async fn uninstall_kernel(
    app: AppHandle,
    kind: KernelKind,
    latest_tag: Option<String>,
    archive_sha256: Option<String>,
    cleanup_only: Option<bool>,
) -> Result<(), &'static str> {
    pinned_plan(kind).map_err(|_error| "KERNEL_NO_EXTENSION")?;
    if latest_tag.is_none() && (archive_sha256.is_some() || cleanup_only.is_some()) {
        return Err("KERNEL_BUILD_UNKNOWN");
    }
    let directory = root(&app)?;
    let store = app.state::<Installations>().inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        {
            let mut state = store.0.lock().map_err(|_poison| "KERNEL_STORE_BUSY")?;
            if state.jobs.progress(kind).is_some_and(Progress::pending)
                || !state.removing.insert(kind)
            {
                return Err("KERNEL_STORE_BUSY");
            }
        }
        let result = match latest_tag {
            Some(tag) => remove_update(
                &store,
                &directory,
                kind,
                &tag,
                archive_sha256.as_deref(),
                cleanup_only,
            ),
            None => remove_pin(&app, &store, &directory, kind),
        };
        let mut state = store.0.lock().map_err(|_poison| "KERNEL_STORE_BUSY")?;
        state.inventory.remove(&kind);
        state.removing.remove(&kind);
        drop(state);
        result
    })
    .await
    .map_err(|_join| "KERNEL_STORE_UNAVAILABLE")?
}

fn remove_pin(
    app: &AppHandle,
    store: &Installations,
    directory: &std::path::Path,
    kind: KernelKind,
) -> Result<(), &'static str> {
    let paths = resolve_app_paths(app).map_err(|_paths| "KERNEL_PROFILE_UNAVAILABLE")?;
    let retired = crate::core_manager::core::config_manager::retire_profile_pin(
        &paths,
        kind,
        |names| {
            let pages = names.chunks(8);
            let total = pages.len();
            pages.enumerate().all(|(index, page)| {
                let list = page.iter().map(|name| format!("{name:?}")).collect::<Vec<_>>().join("\n");
                let message = format!(
                    "Uninstall the pinned {} build?\n\nThese profiles explicitly use it ({}/{total}):\n{list}\n\nTheir settings will be kept. They may need to download the kernel again before they can start.",
                    kind.id(), index + 1
                );
                app.dialog().message(message).title("Zephyr")
                    .buttons(MessageDialogButtons::OkCancel).blocking_show()
            })
        },
        || zephyr_kernel_install::uninstall(directory, kind),
    )?;
    match retired {
        None => Ok(()),
        Some(result) => finish_removal(store, directory, kind, None, result),
    }
}

fn remove_update(
    store: &Installations,
    directory: &std::path::Path,
    kind: KernelKind,
    tag: &str,
    archive_sha256: Option<&str>,
    cleanup_only: Option<bool>,
) -> Result<(), &'static str> {
    let update = recovery::select(directory, kind, tag, archive_sha256, cleanup_only)?;
    finish_removal(
        store,
        directory,
        kind,
        Some(&update),
        update.uninstall(directory),
    )
}

fn finish_removal(
    store: &Installations,
    directory: &std::path::Path,
    kind: KernelKind,
    selected: Option<&zephyr_kernel_install::UpdateSlot>,
    retired: std::io::Result<zephyr_kernel_install::RetiredBuild>,
) -> Result<(), &'static str> {
    if retired.is_ok() {
        let latest_tag = selected.map(|update| update.tag().to_owned());
        let mut state = store.0.lock().map_err(|_poison| "KERNEL_STORE_BUSY")?;
        state.inventory.remove(&kind);
        let affected = selected.is_none_or(|update| {
            !update.retired()
                && state
                    .updates
                    .get(&kind)
                    .and_then(|known| known.get(update.tag()))
                    .is_none_or(|known| known.receipt.archive_sha256() == update.archive_sha256())
        });
        if affected {
            if state.update_target.get(&kind) == latest_tag.as_ref() {
                state.jobs.forget(kind);
                state.update_target.remove(&kind);
                state.update_bytes.remove(&kind);
            }
            if let Some(tag) = &latest_tag {
                if let Some(updates) = state.updates.get_mut(&kind) {
                    updates.remove(tag);
                }
            }
            let key = (kind, latest_tag);
            state.lookup.remove(&key);
            state.present.insert(key, Ok(false));
        }
    }
    match retired {
        Ok(build) => {
            super::version_cache::forget(directory, kind);
            build
                .cleanup()
                .map_err(|_error| "KERNEL_REMOVED_CLEANUP_PENDING")
        }
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Err("KERNEL_IN_USE"),
        Err(_) => Err("KERNEL_REMOVE_FAILED"),
    }
}

async fn prepare(
    app: &AppHandle,
    store: &Installations,
    worker: Worker,
    pinned: &InstallPlan,
    directory: PathBuf,
    interrupt: &Notify,
    request: Request,
) -> Result<ProbeEvidence, Failure> {
    let Request {
        tag,
        prior,
        receipt,
    } = request;
    let kind = worker.kind;
    let update = tag.is_some();
    let local = directory.clone();
    let local_jobs = store.clone();
    let existing = tauri::async_runtime::spawn_blocking(move || {
        if !local_jobs.active(worker) {
            return Err(Failure::Cancelled);
        }
        let local_build = match receipt {
            Some(installed) => installed.lookup(&local)?,
            None if update => None,
            None => VerifiedBuild::lookup(&local, kind)?,
        };
        let Some(checked) = local_build else {
            return Ok(None);
        };
        let probed = checked
            .probe_reusing(&|| local_jobs.active(worker), prior)
            .map_err(|_error| Failure::Probe)?;
        if !local_jobs.advance(worker, Progress::Publishing) {
            return Err(Failure::Cancelled);
        }
        local_jobs.record(worker, &local, probed).map(Some)
    })
    .await
    .map_err(|_join| Failure::Store)?;
    if let Some(features) = store.after_inspection(worker, existing)? {
        return Ok(features);
    }
    let latest = if let Some(observed) = tag {
        Some(tokio::select! {
            biased;
            () = interrupt.notified() => return Err(Failure::Cancelled),
            result = updater::extension_update(app, kind, &observed) => result?,
        })
    } else {
        None
    };
    let plan = latest
        .as_ref()
        .map_or(pinned, zephyr_kernel::extension::LatestPlan::artifact);
    if latest.is_some() {
        store.update_total(worker, plan.size)?;
    }
    let mirror = app
        .state::<SettingsState>()
        .0
        .lock()
        .map_err(|_poison| Failure::Store)?
        .kernel_mirror
        .clone();
    let url = download_url(plan, mirror.as_deref()).ok_or(Failure::Download)?;
    let folder = directory.clone();
    let temporary = tauri::async_runtime::spawn_blocking(move || {
        zephyr_kernel_install::download_workspace(&folder, kind)
    })
    .await
    .map_err(|_join| Failure::Store)?
    .map_err(|_error| Failure::Store)?;
    let path = temporary.path().join("archive");
    let max_size = plan.size;
    let transfer = updater::download_extension(app, &url, &path, max_size, |bytes| {
        store.advance(worker, Progress::Downloading(bytes));
    });
    tokio::select! {
        biased;
        () = interrupt.notified() => return Err(Failure::Cancelled),
        result = transfer => result.map_err(|_error| Failure::Download)?,
    }
    if !store.advance(worker, Progress::Verifying) {
        return Err(Failure::Cancelled);
    }
    let jobs = store.clone();
    tauri::async_runtime::spawn_blocking(move || {
        use std::io::Read as _;
        if !jobs.active(worker) {
            return Err(Failure::Cancelled);
        }
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .map_err(|_error| Failure::Store)?
            .take(max_size + 1)
            .read_to_end(&mut bytes)
            .map_err(|_error| Failure::Store)?;
        drop(temporary);
        if !jobs.active(worker) {
            return Err(Failure::Cancelled);
        }
        let candidate = match latest {
            Some(update) => StagedBuild::latest(&directory, &update, &bytes)?,
            None => StagedBuild::stage(&directory, kind, &bytes)?,
        };
        drop(bytes);
        let mut publishing = false;
        let installed = candidate
            .install_if(&|| jobs.active(worker), || {
                publishing = jobs.advance(worker, Progress::Publishing);
                publishing
            })
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::WouldBlock {
                    Failure::Busy
                } else if error.kind() == std::io::ErrorKind::Interrupted {
                    Failure::Cancelled
                } else if publishing {
                    Failure::Store
                } else {
                    Failure::Probe
                }
            })?;
        jobs.record(worker, &directory, installed)
    })
    .await
    .map_err(|_join| Failure::Store)?
}

fn download_url(plan: &InstallPlan, mirror: Option<&str>) -> Option<String> {
    let Some(prefix) = mirror.map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(plan.url.to_string());
    };
    let url = url::Url::parse(prefix).ok()?;
    if url.scheme() != "https"
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    Some(format!(
        "{}/{}",
        url.as_str().trim_end_matches('/'),
        plan.url
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_recheck_preserves_channels_and_rejects_old_size() -> Result<(), &'static str>
    {
        let kind = KernelKind::SingBox;
        let store = Installations::default();
        let key = (kind, Some("v1.14.11".to_owned()));
        let worker = {
            let mut state = store.0.lock().map_err(|_poison| "busy")?;
            state.update_target.insert(kind, "v1.14.11".into());
            state.present.insert((kind, None), Err(Failure::Corrupt));
            state.present.insert(key.clone(), Ok(true));
            assert_eq!(state.download_total(kind, Some(10)), None);
            state.jobs.subscribe(kind, 1).ok_or("worker")?
        };
        assert_eq!(store.update_total(worker, 42), Ok(()));
        assert!(store.cancel(kind, 1)?);
        let (notify, received) = tokio::sync::oneshot::channel();
        store
            .inspect(key.clone(), move || {
                let _ = notify.send(true);
                Ok(true)
            })
            .await?;
        assert_eq!(received.await.ok(), Some(true));
        assert_eq!(store.update_total(worker, 1), Err(Failure::Cancelled));
        let state = store.0.lock().map_err(|_poison| "busy")?;
        assert_eq!(state.download_total(kind, Some(10)), Some(42));
        assert_eq!(state.present.get(&key), Some(&Ok(true)));
        assert!(state.storage_issue(&key, "v1.14.10").is_none());
        let issue = state
            .storage_issue(&(kind, None), "v1.14.10")
            .ok_or("pin")?;
        drop(state);
        assert_eq!(issue.version, "v1.14.10");
        assert!(issue.latest_tag.is_none());
        assert_eq!(issue.repair, Some("uninstall-and-reinstall"));
        Ok(())
    }

    #[test]
    fn foreground_cancellation_is_local_and_completion_cannot_follow_a_retry() {
        let store = Installations::default();
        let kind = KernelKind::Xray;
        let (sender, mut result) = watch::channel(false);
        let worker = {
            let mut state = store.0.lock().unwrap();
            let worker = state.jobs.subscribe(kind, 12).unwrap();
            assert!(state.jobs.subscribe(kind, 13).is_none());
            state.completion.insert(kind, sender);
            worker
        };
        drop(Consumer(store.clone(), kind, 12));
        assert!(store.advance(worker, Progress::Downloading(0)));
        assert_eq!(result.has_changed().ok(), Some(false));
        drop(Consumer(store.clone(), kind, 13));
        assert!(result.has_changed().is_err());
        let next = store.0.lock().unwrap().jobs.subscribe(kind, 14).unwrap();
        assert!(!store.advance(worker, Progress::Failed(Failure::Download)));
        assert!(store.advance(next, Progress::Downloading(1)));
        assert!(!*result.borrow_and_update());
    }

    #[test]
    fn repairs_target_only_the_corrupt_channel() {
        let kind = KernelKind::SingBox;
        let pin = (kind, None);
        let latest = (kind, Some("v1.14.11".to_owned()));
        for (pin_bad, latest_bad) in [(true, false), (false, true), (true, true)] {
            let mut state = State::default();
            for (key, bad) in [(&pin, pin_bad), (&latest, latest_bad)] {
                state.present.insert(
                    key.clone(),
                    if bad { Err(Failure::Corrupt) } else { Ok(true) },
                );
            }
            for (key, bad) in [(&pin, pin_bad), (&latest, latest_bad)] {
                let reported = state.storage_issue(key, "v1.14.10");
                assert_eq!(reported.is_some(), bad);
                if let Some(issue) = reported {
                    assert_eq!(issue.latest_tag, key.1);
                    assert_eq!(issue.version, key.1.as_deref().unwrap_or("v1.14.10"));
                    assert_eq!(issue.repair, Some("uninstall-and-reinstall"));
                }
            }
        }
    }

    #[test]
    fn superseded_total_cannot_change_a_smaller_download() -> Result<(), &'static str> {
        let kind = KernelKind::SingBox;
        let store = Installations::default();
        let start = |tag: &str, ticket| {
            let mut state = store.0.lock().map_err(|_poison| "busy")?;
            state.update_target.insert(kind, tag.into());
            state.update_bytes.remove(&kind);
            state.jobs.subscribe(kind, ticket).ok_or("worker")
        };
        let first = start("v1.14.11", 1)?;
        assert_eq!(store.update_total(first, 52), Ok(()));
        assert!(store.cancel(kind, 1)?);
        let next = start("v1.14.12", 2)?;
        assert_eq!(store.update_total(next, 5), Ok(()));
        assert_eq!(store.update_total(first, 52), Err(Failure::Cancelled));
        let state = store.0.lock().map_err(|_poison| "busy")?;
        assert_eq!(state.download_total(kind, Some(10)), Some(5));
        Ok(())
    }

    #[test]
    fn tickets_share_only_the_same_compatible_discovered_build() -> Result<(), &'static str> {
        let mut state = State::default();
        let kind = KernelKind::SingBox;
        let tag = "v1.14.11";
        assert!(state.check_request(kind, Some(tag)).is_err());
        state.latest.insert(
            kind,
            ReleaseHint {
                tag: tag.to_owned(),
                compatibility: Compatibility::Supported,
                newer_than_pin: true,
            },
        );
        state.check_request(kind, Some(tag))?;
        #[cfg(target_os = "linux")]
        {
            state.present.insert((kind, Some(tag.to_owned())), Ok(true));
            assert!(state.installed_update(kind, tag, &"a".repeat(64)).is_none());
        }
        assert!(state.check_request(kind, Some("v1.14.12")).is_err());
        let worker = state.jobs.subscribe(kind, 1).ok_or("worker")?;
        assert_eq!(
            state.check_request(kind, Some(tag)),
            Err("KERNEL_STORE_BUSY")
        );
        state.update_target.insert(kind, tag.to_owned());
        assert_eq!(state.check_request(kind, None), Err("KERNEL_STORE_BUSY"));
        state.check_request(kind, Some(tag))?;
        assert!(state.jobs.subscribe(kind, 2).is_none());
        assert!(state.jobs.cancel(kind, 1));
        assert!(state.jobs.active(worker));
        assert!(state.jobs.cancel(kind, 2));
        state.check_request(kind, None)?;
        state.latest.get_mut(&kind).ok_or("hint")?.compatibility =
            Compatibility::TooNew { maximum: (1, 14) };
        assert_eq!(
            state.check_request(kind, Some(tag)),
            Err("KERNEL_RENDERER_UNSUPPORTED")
        );
        Ok(())
    }

    #[tokio::test]
    async fn overlapping_reads_share_work_and_cannot_undo_retirement() -> Result<(), &'static str> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let kind = KernelKind::SingBox;
        for retire in [false, true] {
            let store = Installations::default();
            let count = Arc::new(AtomicUsize::new(0));
            let (started, ready) = tokio::sync::oneshot::channel();
            let (release, wait) = std::sync::mpsc::channel();
            let first_count = Arc::clone(&count);
            let first = store.inspect((kind, None), move || {
                first_count.fetch_add(1, Ordering::Relaxed);
                let _ = started.send(());
                wait.recv_timeout(std::time::Duration::from_secs(5))
                    .map_err(|_timeout| Failure::Store)?;
                Ok(true)
            });
            let second_count = Arc::clone(&count);
            let second = async {
                ready.await.map_err(|_closed| "missing reader")?;
                let read = store.inspect((kind, None), move || {
                    second_count.fetch_add(1, Ordering::Relaxed);
                    Ok(true)
                });
                tokio::pin!(read);
                tokio::select! {
                    biased;
                    result = &mut read => return result,
                    () = tokio::task::yield_now() => {}
                }
                if retire {
                    let mut state = store.0.lock().map_err(|_poison| "busy")?;
                    state.lookup.remove(&(kind, None));
                    state.present.insert((kind, None), Ok(false));
                }
                release.send(()).map_err(|_closed| "reader gone")?;
                read.await
            };
            tokio::try_join!(first, second)?;
            assert_eq!(count.load(Ordering::Relaxed), 1);
            assert_eq!(
                store
                    .0
                    .lock()
                    .map_err(|_poison| "busy")?
                    .present
                    .get(&(kind, None)),
                Some(&Ok(!retire))
            );
        }
        Ok(())
    }

    #[test]
    fn inspection_errors_never_admit_a_download() -> Result<(), &'static str> {
        let store = Installations::default();
        let kind = KernelKind::SingBox;
        let worker = store
            .0
            .lock()
            .map_err(|_poison| "busy")?
            .jobs
            .subscribe(kind, 1)
            .ok_or("worker")?;
        for failure in [
            Failure::Corrupt,
            Failure::Busy,
            Failure::Probe,
            Failure::Store,
        ] {
            assert_eq!(store.after_inspection(worker, Err(failure)), Err(failure));
            assert_eq!(
                store
                    .0
                    .lock()
                    .map_err(|_poison| "busy")?
                    .jobs
                    .progress(kind),
                Some(&Progress::Inspecting)
            );
        }
        assert_eq!(store.after_inspection(worker, Ok(None)), Ok(None));
        assert_eq!(
            store
                .0
                .lock()
                .map_err(|_poison| "busy")?
                .jobs
                .progress(kind),
            Some(&Progress::Downloading(0))
        );
        Ok(())
    }

    #[test]
    fn mirror_is_a_transport_prefix_only() -> Result<(), Box<dyn std::error::Error>> {
        let plan = pinned_plan(KernelKind::SingBox)?;
        for bad in [
            "http://example.org",
            "https://user:pass@example.org",
            "https://example.org/#x",
            "https://example.org/?x",
        ] {
            assert!(download_url(&plan, Some(bad)).is_none());
        }
        assert_eq!(download_url(&plan, None), Some(plan.url.to_string()));
        assert_eq!(
            download_url(&plan, Some("https://example.org/prefix/")),
            Some(format!("https://example.org/prefix/{}", plan.url))
        );
        Ok(())
    }
}
