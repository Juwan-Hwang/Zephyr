//! Reconcile the previous session before admitting ordinary startup work.
//! The GUI thread never waits for a process, self-check or retry deadline.
use super::{
    crypto, eligible, install, user_stopped_since, AppHandle, Failure, Journal, Lifecycle, Resume,
    Store,
};
use crate::{
    core_manager::core::core_process::user_stop_count, kernel::supervisor::retry::RetryRequest,
};
use std::{path::Path, time::Duration};
use tauri::Manager as _;
use tokio::sync::watch;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Checking,
    Ordinary,
    Extension,
    Stopped,
    Repair,
    ProtectionUnavailable,
}

pub(crate) struct Startup(watch::Sender<Status>);

impl Startup {
    fn finish_reconciliation(&self, status: Status, stopped: impl FnOnce() -> bool) {
        // Even a missing journal can finish after Stop, before the UI has
        // submitted its first ordinary start and captured a fresh stop epoch.
        self.0.send_modify(|current| {
            *current = if status == Status::Ordinary && stopped() {
                Status::Stopped
            } else {
                status
            };
        });
    }

    fn protection_blocked(&self) -> bool {
        *self.0.borrow() == Status::ProtectionUnavailable
    }

    // Called under the settings lock, only after a host-owned confirmation.
    // A successful write still needs journal reconciliation, not Ordinary.
    fn release_requirement(
        &self,
        current: &mut crate::Settings,
        persist: impl FnOnce(&crate::Settings) -> Result<(), String>,
    ) -> Result<(), super::Issue> {
        if !self.protection_blocked() || !current.protect_during_disconnect {
            return Err(super::Issue::Stale);
        }
        let mut next = current.clone();
        next.protect_during_disconnect = false;
        persist(&next).map_err(|_io| super::Issue::Unavailable)?;
        self.0.send_replace(Status::Checking);
        *current = next;
        Ok(())
    }

    fn can_enter(&self) -> bool {
        matches!(
            *self.0.borrow(),
            Status::Ordinary | Status::Stopped | Status::Extension
        )
    }

    // After journal promotion there is no longer a rollback claim. A failed
    // publish must block managed handoffs as well as ordinary restarts.
    #[cfg(target_os = "linux")]
    pub(super) fn published(&self, result: std::io::Result<()>) -> std::io::Result<()> {
        self.0.send_replace(if result.is_ok() {
            Status::Ordinary
        } else {
            Status::Repair
        });
        result
    }
}

impl Default for Startup {
    fn default() -> Self {
        Self(watch::channel(Status::Checking).0)
    }
}

pub(crate) fn begin(app: &AppHandle, settings_authoritative: bool) {
    // No independent platform guard has yet supplied verifiable evidence.
    // Decide before journal recovery, which can itself start a process.
    if require_network(app).is_err() {
        app.state::<Startup>()
            .0
            .send_replace(Status::ProtectionUnavailable);
        return;
    }
    start_reconciliation(app, settings_authoritative, user_stop_count());
}

fn start_reconciliation(app: &AppHandle, settings_authoritative: bool, stop_epoch: u64) {
    let handle = app.clone();
    let worker = app.clone();
    tauri::async_runtime::spawn(async move {
        let task = tokio::task::spawn_blocking(move || {
            reconcile(&worker, stop_epoch, settings_authoritative)
        });
        let status = match task.await {
            Ok(Ok(status)) => status,
            Ok(Err(Failure::Stopped)) => Status::Stopped,
            Ok(Err(_)) | Err(_) => Status::Repair,
        };
        handle
            .state::<Startup>()
            .finish_reconciliation(status, || user_stopped_since(stop_epoch));
        if status == Status::Repair {
            crate::backend_event::emit_to_main(
                &handle,
                "kernel-transition",
                serde_json::json!({"status": "recovery_failed"}),
            );
        }
    });
}

const PROTECTION_UNAVAILABLE: &str = "KERNEL_PROTECTION_UNAVAILABLE";

#[tauri::command]
pub(crate) async fn release_disconnect_requirement(
    window: tauri::WebviewWindow,
    app: AppHandle,
) -> Result<bool, super::Issue> {
    use super::{Issue, Previews};
    use std::sync::Arc;
    use tauri_plugin_dialog::{DialogExt as _, MessageDialogButtons};

    super::super::require_main(&window)?;
    let picker = Arc::clone(&app.state::<Previews>().picker)
        .try_lock_owned()
        .map_err(|_busy| Issue::Busy)?;
    if !app.state::<Startup>().protection_blocked() {
        return Err(Issue::Stale);
    }
    let stop = user_stop_count();
    let host = app.clone();
    let confirmed = super::super::worker(move || {
        Ok(host.dialog()
            .message("Disable the TUN disconnect protection requirement on this device and resume startup? Traffic may bypass the proxy if the tunnel disconnects.")
            .title("Zephyr")
            .buttons(MessageDialogButtons::OkCancel)
            .blocking_show())
    }).await?;
    if !confirmed {
        return Ok(false);
    }
    super::super::require_main(&window)?;
    super::super::worker(move || {
        let settings = app.state::<crate::SettingsState>();
        let mut current = settings.0.lock().map_err(|_lock| Issue::Unavailable)?;
        if user_stopped_since(stop) {
            return Err(Issue::Stale);
        }
        app.state::<Startup>()
            .release_requirement(&mut current, |next| crate::persist_settings(&app, next))?;
        drop(current);
        drop(picker);
        start_reconciliation(&app, true, stop);
        Ok(true)
    })
    .await
}

pub(crate) fn require_network(app: &AppHandle) -> Result<(), &'static str> {
    let settings = app.state::<crate::SettingsState>();
    let strict = settings
        .0
        .lock()
        .map_err(|_lock| "KERNEL_SETTINGS_UNAVAILABLE")?
        .protect_during_disconnect;
    if strict {
        return Err(PROTECTION_UNAVAILABLE);
    }
    Ok(())
}

/// Only wait outside lifecycle ownership. A failed worker must not authorize
/// ordinary startup by merely dropping the sender.
pub(crate) async fn wait_for_scheduler(app: &AppHandle) -> bool {
    settled(app.state::<Startup>().0.subscribe(), true).await
}

async fn settled(mut rx: watch::Receiver<Status>, scheduler: bool) -> bool {
    let result = rx
        .wait_for(|state| {
            *state != Status::Checking
                && (!scheduler || !matches!(state, Status::Repair | Status::ProtectionUnavailable))
        })
        .await;
    matches!(result, Ok(status) if *status == Status::Ordinary
        || (scheduler && matches!(*status, Status::Stopped | Status::Extension)))
}

const BLOCKED: &str = "Kernel requires a prepared handoff or recovery";

pub(crate) async fn wait_for_ordinary(app: &AppHandle) -> Result<(), String> {
    let gate = app.state::<Startup>();
    if settled(gate.0.subscribe(), false).await {
        Ok(())
    } else if gate.protection_blocked() {
        Err(PROTECTION_UNAVAILABLE.to_owned())
    } else {
        Err(BLOCKED.to_owned())
    }
}

pub(crate) fn require_ordinary(app: &AppHandle) -> Result<(), String> {
    (*app.state::<Startup>().0.borrow() == Status::Ordinary)
        .then_some(())
        .ok_or_else(|| BLOCKED.to_owned())
}

pub(in crate::kernel::prepared) fn can_enter(app: &AppHandle) -> bool {
    app.state::<Startup>().can_enter()
}

pub(in crate::kernel::prepared) fn handoff(app: &AppHandle) {
    app.state::<Startup>().0.send_replace(Status::Extension);
}

pub(super) fn ordinary(app: &AppHandle) {
    app.state::<Startup>().0.send_replace(Status::Ordinary);
}

/// Called with the writer and lifecycle guards still held. Release the
/// transition only after the verified ordinary generation was published.
pub(in crate::kernel::prepared) fn released(
    app: &AppHandle,
    store: &mut Store,
    restored: Option<zephyr_kernel::recovery::Snapshot>,
) -> Result<(), Failure> {
    if let Some(snapshot) = restored {
        if store.stop_requested().map_err(|_io| Failure::Frozen)? {
            return Err(Failure::Stopped);
        }
        let journal = store.read().map_err(|_io| Failure::Frozen)?;
        store
            .update(&journal, |j| j.release_restored(snapshot))
            .map_err(|_io| Failure::Frozen)?;
        ordinary(app);
    }
    Ok(())
}

fn open(home: &Path) -> Result<Option<(Store, Journal)>, Failure> {
    for _ in 0..60 {
        match Store::startup(home) {
            Ok(value) => return Ok(value),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break,
        }
    }
    Err(Failure::Frozen)
}

fn reconcile(
    app: &AppHandle,
    stop_epoch: u64,
    settings_authoritative: bool,
) -> Result<Status, Failure> {
    let home = install::root(app).map_err(|_paths| Failure::Frozen)?;
    let Some((writer, journal)) = open(&home)? else {
        return Ok(Status::Ordinary);
    };
    match journal.resume() {
        Resume::Normal if journal.active().is_none() => return Ok(Status::Ordinary),
        Resume::Stopped => return Ok(Status::Stopped),
        Resume::Repair | Resume::Discard(_) => return Err(Failure::Frozen),
        Resume::Normal | Resume::RollBack | Resume::VerifyTarget | Resume::VerifyRestore(_) => {}
    }
    if !settings_authoritative {
        return Err(Failure::Frozen);
    }
    let stopping = || user_stopped_since(stop_epoch);
    if stopping() {
        return Err(Failure::Stopped);
    }
    eligible(app).map_err(|_permission| Failure::Frozen)?;
    let key = crypto::kernel_snapshot_key().ok_or(Failure::Frozen)?;
    #[cfg(target_os = "linux")]
    let mut store = writer;
    #[cfg(not(target_os = "linux"))]
    let store = writer;
    #[cfg(target_os = "linux")]
    if recover_ordinary(app, &mut store, &journal, &key, &stopping)? {
        return Ok(Status::Ordinary);
    }
    #[cfg(target_os = "linux")]
    let interrupted = (journal.resume() != Resume::Normal).then(|| journal.clone());
    let request = if journal.resume() == Resume::Normal {
        RetryRequest::startup(&store, journal, &key)?
    } else {
        RetryRequest::interrupted(&store, journal)?
    };
    drop(store);
    if let Some(due) = request.due() {
        std::thread::sleep(due.saturating_duration_since(std::time::Instant::now()));
    }
    let lease = Store::existing(&home)
        .map_err(|_io| Failure::Frozen)?
        .ok_or(Failure::Stale)?;
    let active = || !stopping();
    let fallback = request.cold_fallback();
    let plan = request.prepare_cold(
        lease,
        &home,
        &key,
        #[cfg(target_os = "linux")]
        |binding| {
            let access = || super::super::cold::access(app, binding, &active);
            let Some(expected) = &interrupted else {
                return access();
            };
            // A crash may have happened on either side of the settings write.
            // An already authorized predecessor needs no target authority.
            access().or_else(|_denied| {
                reverse_activation(app, expected, &home, &key, binding, &active)?;
                access()
            })
        },
        &active,
    )?;
    let lifecycle = tokio::runtime::Handle::current()
        .block_on(Lifecycle::acquire(app))
        .map_err(|_lock| Failure::Frozen)?;
    let mut writer = Store::existing(&home)
        .map_err(|_io| Failure::Frozen)?
        .ok_or(Failure::Stale)?;
    writer.require_retired().map_err(|_io| Failure::Frozen)?;
    eligible(app).map_err(|_permission| Failure::Frozen)?;
    super::exit::Admission {
        app,
        lifecycle: &lifecycle,
        stop_epoch,
        revision: 0,
    }
    .launch(plan, &mut writer, None, fallback)?;
    // Admission owns the lifecycle through publication, including the
    // blocking readiness proof. Release the writer before the start guard.
    drop(writer);
    drop(lifecycle);
    Ok(Status::Extension)
}

/// Only the interrupted request's authenticated fallback reaches this hook.
/// Reopen the writer after the image reader has released it, then prove the
/// same operation still owns both files and the active profile setting.
#[cfg(target_os = "linux")]
fn reverse_activation(
    app: &AppHandle,
    expected: &Journal,
    home: &Path,
    key: &[u8; 32],
    prior: &crate::kernel::providers::recovery::Binding,
    active: &dyn Fn() -> bool,
) -> std::io::Result<()> {
    use super::super::cold::{activation, preference};
    use crate::kernel::providers::recovery::Saved;
    use std::io::ErrorKind;
    let transition = expected.active().ok_or(ErrorKind::InvalidData)?;
    if !matches!(
        expected.resume(),
        Resume::RollBack | Resume::VerifyTarget | Resume::VerifyRestore(_)
    ) || transition.fallback.is_none()
        || !active()
    {
        return Err(ErrorKind::Interrupted.into());
    }
    let store = Store::existing(home)?.ok_or(ErrorKind::NotFound)?;
    if store.read()? != *expected || store.stop_requested()? {
        return Err(ErrorKind::Interrupted.into());
    }
    store.require_retired()?;
    let target = transition.change.target;
    let edit = if zephyr_kernel_install::recovery::BundledImage::identifies(&store, key, target.id)?
    {
        use crate::core_manager::{core::core_process::get_core_exe_path, resolve_app_paths};
        use zephyr_kernel_install::recovery::{BundledImage, BundledLaunch};
        let paths = resolve_app_paths(app).map_err(|_paths| ErrorKind::NotFound)?;
        let exe = get_core_exe_path(app).map_err(|_exe| ErrorKind::NotFound)?;
        let launch = BundledLaunch::verify(&paths.core_dir, &exe, &[], active)?;
        let profile = app
            .state::<crate::SettingsState>()
            .0
            .try_lock()
            .map_err(|_lock| ErrorKind::WouldBlock)?
            .last_config
            .clone()
            .ok_or(ErrorKind::InvalidData)?;
        let image = BundledImage::open(&store, key, target.id)?;
        crate::kernel::supervisor::bundled::Binding::interrupted_edit(
            &image, &launch, target, &profile,
        )?
    } else {
        Saved::open(&store, key, target.id)?.binding().clone()
    };
    let binding = &edit;
    let projection = activation::Return::prepare(app, binding, prior, active)?;
    let lifecycle = tokio::runtime::Handle::current()
        .block_on(Lifecycle::acquire(app))
        .map_err(|_lock| ErrorKind::WouldBlock)?;
    eligible(app).map_err(|_guard| ErrorKind::PermissionDenied)?;
    preference::rollback_checked(app, &lifecycle, binding, || {
        projection.confirm(app, prior)?;
        if !active() || store.stop_requested()? || store.read()? != *expected {
            return Err(ErrorKind::Interrupted.into());
        }
        store.require_retired()
    })
}

/// Only interrupted changes can restore a different profile. A stable
/// extension must continue through its own intent and retry checks.
#[cfg(target_os = "linux")]
fn recover_ordinary(
    app: &AppHandle,
    store: &mut Store,
    journal: &Journal,
    key: &[u8; 32],
    stopping: &dyn Fn() -> bool,
) -> Result<bool, Failure> {
    use crate::{
        core_manager::core::session::SessionOwner,
        kernel::supervisor::{
            bundled::{Binding, Restored},
            recovery::Rollback,
            ProcessOwner, Supervisor,
        },
    };
    use zephyr_kernel::recovery::Stage;
    let transition = journal.active().ok_or(Failure::Frozen)?;
    let Some(snapshot) = transition.fallback else {
        return Ok(false);
    };
    if transition.stage == Stage::Stable
        || !zephyr_kernel_install::recovery::BundledImage::identifies(store, key, snapshot.id)
            .map_err(|_io| Failure::Frozen)?
    {
        return Ok(false);
    }
    let owner = ProcessOwner {
        operation: transition.change.operation,
        ..ProcessOwner::primary(1)
    };
    let session = owner
        .run
        .durable()
        .map_err(|_session| Failure::Frozen)?
        .session;
    if transition.change.target.run.session == session
        || matches!(transition.stage, Stage::Restoring(r) | Stage::Restored(r) if r.session == session)
    {
        return Err(Failure::Stale);
    }
    // An intact original choice needs no authority from the failed target.
    // Preserve that recovery path even if the new image is unreadable.
    let reopen = || super::super::cold::reopen(app, store, key, snapshot, &|| !stopping());
    let (standby, access) = match reopen() {
        Ok(ready) => ready,
        Err(_) if !matches!(transition.stage, Stage::Restored(_)) => {
            recover_preference(app, store, key, transition.change.target, stopping)?;
            reopen().map_err(|_check| Failure::Frozen)?
        }
        Err(_) => return Err(Failure::Frozen),
    };
    let lifecycle = tokio::runtime::Handle::current()
        .block_on(Lifecycle::acquire(app))
        .map_err(|_lock| Failure::Frozen)?;
    let slot = app.state::<super::CoreState>();
    let allowed = |binding: &Binding| {
        eligible(app).map_err(|_guard| std::io::ErrorKind::PermissionDenied)?;
        (access.authorize)(binding)
    };
    let mut host = SessionOwner::<Restored>::capture_for(&slot.0, 0, stopping, &allowed, None)
        .map_err(|_owner| Failure::Stale)?;
    let supervisor = Supervisor::installed().map_err(|_missing| Failure::Frozen)?;
    let admission = lifecycle.admit_retry(|| {
        if stopping() || store.stop_requested().map_err(|_io| Failure::Frozen)? {
            return Err(Failure::Stopped);
        }
        store.require_retired().map_err(|_io| Failure::Frozen)?;
        allowed(&standby.binding).map_err(|_denied| Failure::Frozen)?;
        standby.admit(None).map_err(|_guard| Failure::Frozen)?;
        if let Stage::Restored(_) = transition.stage {
            // The previous app committed a verified restore but died before
            // releasing it. Its retired process has no remaining launch claim.
            let published = transition.current().ok_or(Failure::Frozen)?;
            store
                .update(journal, |j| j.release_restored(published))
                .map_err(|_io| Failure::Frozen)?;
            return Ok(None);
        }
        Rollback {
            store,
            expected: journal,
            owner,
            supervisor,
        }
        .claim(&mut host, false)
        .map(Some)
    })?;
    if let Some(claim) = admission {
        let live = claim.execute_bundled(standby, &mut host)?;
        let published = live.snapshot;
        host.publish_with(live, ())
            .map_err(|_commit| Failure::Frozen)?;
        if stopping() || store.stop_requested().map_err(|_io| Failure::Frozen)? {
            return Err(Failure::Stopped);
        }
        let restored = store.read().map_err(|_io| Failure::Frozen)?;
        store
            .update(&restored, |j| j.release_restored(published))
            .map_err(|_io| Failure::Frozen)?;
    }
    // The outer start and mode guards cover readiness, publication and
    // durable release. Only the synchronous config guard ended at admission.
    drop(lifecycle);
    Ok(true)
}

/// Only an interrupted transition with a bundled predecessor may undo a
/// switch. Retain the journal writer throughout, but keep decryption and
/// profile verification outside the lifecycle and synchronous file guards.
#[cfg(target_os = "linux")]
fn recover_preference(
    app: &AppHandle,
    store: &Store,
    key: &[u8; 32],
    target: zephyr_kernel::recovery::Snapshot,
    stopping: &dyn Fn() -> bool,
) -> Result<(), Failure> {
    use crate::kernel::providers::recovery::Saved;
    use zephyr_kernel_install::recovery::ExtensionImage;
    let image = ExtensionImage::open(store, key, target.id).map_err(|_io| Failure::Frozen)?;
    let ExtensionImage::Managed(managed) = image else {
        return Err(Failure::Frozen);
    };
    let saved = Saved::from_image(managed).map_err(|_invalid| Failure::Frozen)?;
    let binding = saved.binding();
    if binding.preference.is_none() && binding.activation.is_none() {
        return Err(Failure::Frozen);
    }
    let policy = super::super::cold::preference::recovery_source(app, binding, &|| !stopping())
        .map_err(|_source| Failure::Frozen)?;
    let lifecycle = tokio::runtime::Handle::current()
        .block_on(Lifecycle::acquire(app))
        .map_err(|_lock| Failure::Frozen)?;
    if stopping() || store.stop_requested().map_err(|_io| Failure::Frozen)? {
        return Err(Failure::Stopped);
    }
    store.require_retired().map_err(|_io| Failure::Frozen)?;
    super::super::cold::preference::rollback_checked(app, &lifecycle, binding, policy)
        .map_err(|_conflict| Failure::Frozen)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn failed_publication_freezes_both_startup_paths() {
        let gate = Startup::default();
        gate.0.send_replace(Status::Extension);
        assert!(gate.can_enter());
        assert!(gate
            .published(Err(std::io::ErrorKind::AlreadyExists.into()))
            .is_err());
        assert!(!gate.can_enter());
        assert!(!settled(gate.0.subscribe(), false).await);
        let fresh = Startup::default();
        fresh.published(Ok(())).unwrap();
        assert!(fresh.can_enter());
        assert!(settled(fresh.0.subscribe(), false).await);
    }

    #[tokio::test]
    async fn stop_during_reconciliation_prevents_automatic_start_even_without_a_journal() {
        let gate = Startup::default();
        gate.finish_reconciliation(Status::Ordinary, || true);
        assert!(!settled(gate.0.subscribe(), false).await);
        assert!(*gate.0.borrow() == Status::Stopped);
        gate.finish_reconciliation(Status::Repair, || true);
        assert!(!gate.can_enter());
    }

    #[tokio::test]
    async fn unavailable_protection_blocks_both_starts_and_background_network() {
        let gate = Startup::default();
        gate.0.send_replace(Status::ProtectionUnavailable);
        assert!(!gate.can_enter());
        assert!(!settled(gate.0.subscribe(), false).await);
        let mut settings = crate::Settings {
            protect_during_disconnect: true,
            ..Default::default()
        };
        let scheduler = settled(gate.0.subscribe(), true);
        tokio::pin!(scheduler);
        assert!(gate
            .release_requirement(&mut settings, |_| Err("io".to_owned()))
            .is_err());
        assert!(gate.protection_blocked());
        assert!(settings.protect_during_disconnect);
        tokio::select! {
            biased;
            _ = &mut scheduler => panic!("scheduler must wait for confirmed release"),
            () = std::future::ready(()) => (),
        }
        gate.release_requirement(&mut settings, |next| {
            assert!(!next.protect_during_disconnect);
            Ok(())
        })
        .unwrap();
        assert!(!settings.protect_during_disconnect);
        assert!(!gate.can_enter());
        assert!(gate
            .release_requirement(&mut settings, |_| panic!("duplicate write"))
            .is_err());
        tokio::select! {
            biased;
            _ = &mut scheduler => panic!("scheduler must wait for recovery"),
            () = std::future::ready(()) => (),
        }
        gate.finish_reconciliation(Status::Ordinary, || false);
        assert!(scheduler.await);
    }

    #[tokio::test]
    async fn pending_and_repair_cannot_release_an_ordinary_start() {
        let gate = Startup::default();
        let task = settled(gate.0.subscribe(), true);
        tokio::pin!(task);
        for state in [Status::Checking, Status::Repair] {
            gate.0.send_replace(state);
            tokio::select! {
                biased;
                _ = &mut task => panic!("scheduler released without reconciliation"),
                () = std::future::ready(()) => (),
            }
        }
        assert!(!settled(gate.0.subscribe(), false).await);
        gate.0.send_replace(Status::Stopped);
        assert!(task.await);
        for state in [Status::Stopped, Status::Extension, Status::Ordinary] {
            gate.0.send_replace(state);
            assert_eq!(
                settled(gate.0.subscribe(), false).await,
                state == Status::Ordinary
            );
        }
        let (tx, rx) = watch::channel(Status::Checking);
        drop(tx);
        assert!(!settled(rx, false).await);
    }
}
