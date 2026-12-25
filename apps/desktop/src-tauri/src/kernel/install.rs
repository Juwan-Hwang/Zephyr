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
use tokio::sync::Notify;
use zephyr_kernel::{
    compat::{renderer_supports, Compatibility, ReleaseHint},
    dist::InstallPlan,
    extension::pinned_plan,
    manifest::Manifest,
    singbox::BuildFeatures,
    KernelKind, KernelVersion,
};
use zephyr_kernel_install::{
    transfer::{Progress, Transfers, Worker},
    StagedBuild, VerifiedBuild,
};

#[derive(Default)]
struct State {
    jobs: Transfers,
    removing: BTreeSet<KernelKind>,
    interrupt: BTreeMap<KernelKind, Arc<Notify>>,
    present: BTreeMap<KernelKind, bool>,
    latest: BTreeMap<KernelKind, ReleaseHint>,
    discovery: BTreeMap<KernelKind, uuid::Uuid>,
}

#[derive(Clone, Default)]
pub(crate) struct Installations(Arc<Mutex<State>>);

impl Installations {
    fn active(&self, worker: Worker) -> bool {
        self.0.lock().is_ok_and(|state| state.jobs.active(worker))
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
            state.present.insert(worker.kind, installed);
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
    download_bytes: Option<u64>,
    installed: Option<bool>,
    progress: &'static str,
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
        let needs_lookup = plan.is_some()
            && !store
                .0
                .lock()
                .map_err(|_poison| "KERNEL_STORE_BUSY")?
                .present
                .contains_key(&kind);
        if needs_lookup {
            let directory = root(&app)?;
            let found = tauri::async_runtime::spawn_blocking(move || {
                VerifiedBuild::open(&directory, kind).is_ok()
            })
            .await
            .map_err(|_join| "KERNEL_STORE_UNAVAILABLE")?;
            store
                .0
                .lock()
                .map_err(|_poison| "KERNEL_STORE_BUSY")?
                .present
                .entry(kind)
                .or_insert(found);
        }
        let state = store.0.lock().map_err(|_poison| "KERNEL_STORE_BUSY")?;
        let (progress, received_bytes, features) = match state.jobs.progress(kind) {
            None => ("idle", None, None),
            Some(Progress::Inspecting) => ("inspecting", None, None),
            Some(Progress::Downloading(bytes)) => ("downloading", Some(*bytes), None),
            Some(Progress::Verifying) => ("verifying", None, None),
            Some(Progress::Publishing) => ("publishing", None, None),
            Some(Progress::Installed(features)) => ("installed", None, Some(features.clone())),
            Some(Progress::Failed) => ("failed", None, None),
            Some(Progress::Cancelled) => ("cancelled", None, None),
        };
        let installed = state.present.get(&kind).copied();
        let latest = state.latest.get(&kind).cloned();
        drop(state);
        result.push(Listing {
            kind,
            bundled: entry.bundled,
            pinned_version: entry.version.clone(),
            compatibility: renderer_supports(kind, &version),
            latest,
            download_bytes: plan.map(|asset| asset.size),
            installed,
            progress,
            received_bytes,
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
    store
        .0
        .lock()
        .map_err(|_poison| "KERNEL_STORE_BUSY")?
        .discovery
        .insert(kind, request);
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
pub(crate) fn install_kernel(app: AppHandle, kind: KernelKind) -> Result<String, &'static str> {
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
        if state.removing.contains(&kind) {
            return Err("KERNEL_STORE_BUSY");
        }
        state.jobs.subscribe(kind, ticket.as_u128()).map(|worker| {
            let interrupt = Arc::new(Notify::new());
            state.interrupt.insert(kind, Arc::clone(&interrupt));
            (worker, interrupt)
        })
    };
    if let Some((worker, interrupt)) = started {
        tauri::async_runtime::spawn(async move {
            let result = prepare(&app, &store, worker, &plan, directory, &interrupt).await;
            store.advance(worker, result.map_or(Progress::Failed, Progress::Installed));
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
pub(crate) async fn uninstall_kernel(app: AppHandle, kind: KernelKind) -> Result<(), &'static str> {
    developer_access()?;
    pinned_plan(kind).map_err(|_error| "KERNEL_NO_EXTENSION")?;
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
        let result = zephyr_kernel_install::uninstall(&directory, kind);
        let mut state = store.0.lock().map_err(|_poison| "KERNEL_STORE_BUSY")?;
        state.removing.remove(&kind);
        if result.is_ok() {
            state.jobs.forget(kind);
            state.present.insert(kind, false);
        }
        drop(state);
        result.map_err(|error| {
            if error.kind() == std::io::ErrorKind::WouldBlock {
                "KERNEL_IN_USE"
            } else {
                "KERNEL_REMOVE_FAILED"
            }
        })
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
) -> Option<BuildFeatures> {
    let kind = worker.kind;
    let local = directory.clone();
    let local_jobs = store.clone();
    let existing = tauri::async_runtime::spawn_blocking(move || {
        if !local_jobs.active(worker) {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        let checked = VerifiedBuild::open(&local, kind)?;
        let probed = checked.probe_if(&|| local_jobs.active(worker))?;
        if !local_jobs.advance(worker, Progress::Publishing) {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        super::version_cache::record(&local, &probed.build);
        Ok::<_, std::io::Error>(probed)
    })
    .await
    .ok()?;
    if let Ok(probed) = existing {
        return Some(probed.features);
    }
    if !store.advance(worker, Progress::Downloading(0)) {
        return None;
    }
    let mirror = app
        .state::<SettingsState>()
        .0
        .lock()
        .ok()?
        .kernel_mirror
        .clone();
    let url = download_url(plan, mirror.as_deref())?;
    let folder = directory.clone();
    let temporary = tauri::async_runtime::spawn_blocking(move || {
        zephyr_kernel_install::download_workspace(&folder, kind)
    })
    .await
    .ok()?
    .ok()?;
    let path = temporary.path().join("archive");
    let transfer = updater::download_extension(app, &url, &path, plan.size, |bytes| {
        store.advance(worker, Progress::Downloading(bytes));
    });
    tokio::select! {
        biased;
        () = interrupt.notified() => return None,
        result = transfer => result.ok()?,
    }
    if !store.advance(worker, Progress::Verifying) {
        return None;
    }
    let jobs = store.clone();
    tauri::async_runtime::spawn_blocking(move || {
        use std::io::Read as _;
        jobs.active(worker).then_some(())?;
        let max_size = pinned_plan(kind).ok()?.size;
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .ok()?
            .take(max_size + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        drop(temporary);
        jobs.active(worker).then_some(())?;
        let candidate = StagedBuild::pinned(&directory, kind, &bytes).ok()?;
        drop(bytes);
        let installed = candidate
            .install_if(&|| jobs.active(worker), || {
                jobs.advance(worker, Progress::Publishing)
            })
            .ok()?;
        super::version_cache::record(&directory, &installed.build);
        Some(installed.features)
    })
    .await
    .ok()?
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
