//! Desktop-owned on-demand installations. Neither listing nor installing a build
//! starts a session or takes a lifecycle lock.
use crate::{core_manager::resolve_app_paths, updater, SettingsState};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tauri::{AppHandle, Manager as _};
use tokio::sync::{Notify, OnceCell};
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

#[derive(Default)]
struct State {
    jobs: Transfers,
    removing: BTreeSet<KernelKind>,
    interrupt: BTreeMap<KernelKind, Arc<Notify>>,
    present: BTreeMap<KernelKind, Presence>,
    lookup: BTreeMap<KernelKind, Arc<OnceCell<Presence>>>,
    latest: BTreeMap<KernelKind, ReleaseHint>,
    // An absent entry denotes the pinned channel. A concurrent request for a
    // different build must never receive the current worker's completion.
    update_target: BTreeMap<KernelKind, String>,
    updates: BTreeMap<KernelKind, BTreeMap<String, UpdateInstall>>,
    discovery: BTreeMap<KernelKind, uuid::Uuid>,
}

struct UpdateInstall {
    receipt: BuildReceipt,
    retired: bool,
    verified: bool,
}

impl State {
    fn check_request(&self, kind: KernelKind, tag: Option<&str>) -> Result<(), &'static str> {
        if self.removing.contains(&kind)
            || (self.jobs.progress(kind).is_some_and(Progress::pending)
                && self.update_target.get(&kind).map(String::as_str) != tag)
        {
            return Err("KERNEL_STORE_BUSY");
        }
        if let Some(tag) = tag {
            let hint = self
                .latest
                .get(&kind)
                .filter(|latest| latest.tag == tag && latest.newer_than_pin)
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
    /// All readers share a cell until the next installation or retirement.
    /// Never hold the store mutex over the disk read or while waiting for it.
    async fn inspect(
        &self,
        kind: KernelKind,
        read: impl FnOnce() -> Presence + Send + 'static,
    ) -> Result<(), &'static str> {
        let cell = {
            let mut state = self.0.lock().map_err(|_poison| "KERNEL_STORE_BUSY")?;
            if matches!(
                state.present.get(&kind),
                Some(Ok(_) | Err(Failure::Corrupt))
            ) {
                return Ok(());
            }
            Arc::clone(state.lookup.entry(kind).or_default())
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
            .get(&kind)
            .is_some_and(|current| Arc::ptr_eq(current, &cell))
        {
            state.lookup.remove(&kind);
            state.present.insert(kind, result);
            drop(state);
        }
        Ok(())
    }

    fn active(&self, worker: Worker) -> bool {
        self.0.lock().is_ok_and(|state| state.jobs.active(worker))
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
                    retired: false,
                    verified: true,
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
            state.interrupt.remove(&worker.kind);
            if state.update_target.contains_key(&worker.kind) {
                return true;
            }
            state.lookup.remove(&worker.kind);
            if installed {
                state.present.insert(worker.kind, Ok(true));
            } else {
                // A failed probe or post-rename sync says nothing about presence.
                state.present.remove(&worker.kind);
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
            if let Some(interrupt) = state.interrupt.remove(&kind) {
                interrupt.notify_one();
            }
        }
        Ok(true)
    }
}

const fn developer_access() -> Result<(), &'static str> {
    if cfg!(any(debug_assertions, feature = "devtools")) {
        Ok(())
    } else {
        Err("KERNEL_EXTENSIONS_DISABLED")
    }
}

fn root(app: &AppHandle) -> Result<PathBuf, &'static str> {
    resolve_app_paths(app)
        .map(|paths| paths.app_data_dir.join("kernels"))
        .map_err(|_error| "KERNEL_STORE_UNAVAILABLE")
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Listing {
    kind: KernelKind,
    bundled: bool,
    pinned_version: String,
    compatibility: Compatibility,
    latest: Option<ReleaseHint>,
    requested_update: Option<String>,
    installed_updates: Vec<String>,
    download_bytes: Option<u64>,
    installed: Option<bool>,
    progress: &'static str,
    failure: Option<&'static str>,
    repair: Option<&'static str>,
    received_bytes: Option<u64>,
    features: Option<BuildFeatures>,
}

#[tauri::command]
pub(crate) async fn list_kernels(app: AppHandle) -> Result<Vec<Listing>, &'static str> {
    developer_access()?;
    let store = app.state::<Installations>();
    let manifest = Manifest::embedded().map_err(|_error| "KERNEL_INVALID_MANIFEST")?;
    let mut result = Vec::new();
    for (&kind, entry) in &manifest.kernels {
        let plan = pinned_plan(kind).ok();
        let version = KernelVersion::parse_token(&entry.version)
            .map_err(|_error| "KERNEL_INVALID_MANIFEST")?;
        // First access after restart rechecks the files off the UI thread.
        // Never spawn, download or examine any profile just to populate a list.
        if plan.is_some() {
            let directory = root(&app)?;
            store
                .inspect(kind, move || {
                    VerifiedBuild::lookup(&directory, kind).map(|build| build.is_some())
                })
                .await?;
        }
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
        let presence = state.present.get(&kind).copied();
        let installed = presence.and_then(Result::ok);
        let failure = match state.jobs.progress(kind) {
            Some(Progress::Failed(reason)) => Some(*reason),
            _ => presence.and_then(Result::err),
        };
        let latest = state.latest.get(&kind).cloned();
        let requested_update = state.update_target.get(&kind).cloned();
        let installed_updates = state
            .updates
            .get(&kind)
            .into_iter()
            .flatten()
            .filter(|(_, update)| !update.retired && update.verified)
            .map(|(tag, _)| tag.clone())
            .collect();
        drop(state);
        result.push(Listing {
            kind,
            bundled: entry.bundled,
            pinned_version: entry.version.clone(),
            compatibility: renderer_supports(kind, &version),
            latest,
            requested_update,
            installed_updates,
            download_bytes: plan.map(|asset| asset.size),
            installed,
            progress,
            received_bytes,
            failure: failure.map(Failure::code),
            repair: (failure == Some(Failure::Corrupt)).then_some("uninstall-and-reinstall"),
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
    developer_access()?;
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
pub(crate) fn install_kernel(
    app: AppHandle,
    kind: KernelKind,
    latest_tag: Option<String>,
) -> Result<String, &'static str> {
    developer_access()?;
    let plan = pinned_plan(kind).map_err(|_error| "KERNEL_NO_EXTENSION")?;
    if renderer_supports(kind, &plan.version) != Compatibility::Supported {
        return Err("KERNEL_RENDERER_UNSUPPORTED");
    }
    let directory = root(&app)?;
    let ticket = uuid::Uuid::new_v4();
    let store = app.state::<Installations>().inner().clone();
    let started = {
        let mut state = store.0.lock().map_err(|_poison| "KERNEL_STORE_BUSY")?;
        state.check_request(kind, latest_tag.as_deref())?;
        let prior = if let Some(Progress::Installed(evidence)) = state.jobs.progress(kind) {
            Some(evidence.clone())
        } else {
            None
        };
        state.jobs.subscribe(kind, ticket.as_u128()).map(|worker| {
            let interrupt = Arc::new(Notify::new());
            state.interrupt.insert(kind, Arc::clone(&interrupt));
            let receipt = if let Some(tag) = &latest_tag {
                state.update_target.insert(kind, tag.clone());
                state
                    .updates
                    .get_mut(&kind)
                    .and_then(|updates| updates.get_mut(tag))
                    .filter(|entry| !entry.retired)
                    .map(|entry| {
                        entry.verified = false;
                        entry.receipt.clone()
                    })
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
        })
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
    Ok(ticket.to_string())
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)] // Tauri injects State by value.
pub(crate) fn cancel_kernel_install(
    store: tauri::State<'_, Installations>,
    kind: KernelKind,
    ticket: &str,
) -> Result<bool, &'static str> {
    developer_access()?;
    let id = uuid::Uuid::parse_str(ticket).map_err(|_parse| "KERNEL_INVALID_TICKET")?;
    store.cancel(kind, id.as_u128())
}

#[tauri::command]
pub(crate) async fn uninstall_kernel(
    app: AppHandle,
    kind: KernelKind,
    latest_tag: Option<String>,
) -> Result<(), &'static str> {
    developer_access()?;
    pinned_plan(kind).map_err(|_error| "KERNEL_NO_EXTENSION")?;
    let directory = root(&app)?;
    let store = app.state::<Installations>().inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let receipt = {
            let mut state = store.0.lock().map_err(|_poison| "KERNEL_STORE_BUSY")?;
            let receipt = latest_tag
                .as_ref()
                .map(|tag| {
                    state
                        .updates
                        .get(&kind)
                        .and_then(|updates| updates.get(tag))
                        .map(|entry| entry.receipt.clone())
                        .ok_or("KERNEL_BUILD_UNKNOWN")
                })
                .transpose()?;
            if state.jobs.progress(kind).is_some_and(Progress::pending)
                || !state.removing.insert(kind)
            {
                return Err("KERNEL_STORE_BUSY");
            }
            receipt
        };
        let retired = match receipt {
            Some(update) => update.uninstall(&directory),
            None => zephyr_kernel_install::uninstall(&directory, kind),
        };
        {
            let mut state = store.0.lock().map_err(|_poison| "KERNEL_STORE_BUSY")?;
            if retired.is_ok() {
                if state.update_target.get(&kind) == latest_tag.as_ref() {
                    state.jobs.forget(kind);
                    state.update_target.remove(&kind);
                }
                if let Some(tag) = &latest_tag {
                    if let Some(entry) = state
                        .updates
                        .get_mut(&kind)
                        .and_then(|updates| updates.get_mut(tag))
                    {
                        entry.retired = true;
                    }
                } else {
                    state.lookup.remove(&kind);
                    state.present.insert(kind, Ok(false));
                }
            }
        }
        let result = match retired {
            Ok(build) => {
                super::version_cache::forget(&directory, kind);
                build
                    .cleanup()
                    .map_err(|_error| "KERNEL_REMOVED_CLEANUP_PENDING")
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Err("KERNEL_IN_USE"),
            Err(_) => Err("KERNEL_REMOVE_FAILED"),
        };
        store
            .0
            .lock()
            .map_err(|_poison| "KERNEL_STORE_BUSY")?
            .removing
            .remove(&kind);
        result
    })
    .await
    .map_err(|_join| "KERNEL_STORE_UNAVAILABLE")?
}

async fn prepare(
    app: &AppHandle,
    store: &Installations,
    worker: Worker,
    plan: &InstallPlan,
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
            Some(receipt) => receipt.lookup(&local)?,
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
    let latest = if let Some(tag) = tag {
        Some(tokio::select! {
            biased;
            () = interrupt.notified() => return Err(Failure::Cancelled),
            result = updater::extension_update(app, kind, &tag) => result?,
        })
    } else {
        None
    };
    let plan = latest
        .as_ref()
        .map_or(plan, zephyr_kernel::extension::LatestPlan::artifact);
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
            let first = store.inspect(kind, move || {
                first_count.fetch_add(1, Ordering::Relaxed);
                let _ = started.send(());
                wait.recv_timeout(std::time::Duration::from_secs(5))
                    .map_err(|_timeout| Failure::Store)?;
                Ok(true)
            });
            let second_count = Arc::clone(&count);
            let second = async {
                ready.await.map_err(|_closed| "missing reader")?;
                let read = store.inspect(kind, move || {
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
                    state.lookup.remove(&kind);
                    state.present.insert(kind, Ok(false));
                }
                release.send(()).map_err(|_closed| "reader gone")?;
                read.await
            };
            tokio::try_join!(first, second)?;
            assert_eq!(count.load(Ordering::Relaxed), 1);
            assert_eq!(
                store.0.lock().map_err(|_poison| "busy")?.present.get(&kind),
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
