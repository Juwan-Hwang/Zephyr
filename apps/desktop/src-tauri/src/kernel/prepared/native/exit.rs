//! Exit delivery stays lossless. Each task can only act on its original dead
//! process. The retry budget and the journal are rechecked at admission.
use super::{
    authorize, crypto, eligible, install, user_stopped_since, AppHandle, CoreState, Failure, Issue,
    Lifecycle, NativeBinding, NativeOwner, Store, Supervisor,
};
use crate::{
    core_manager::core::{
        core_process::user_stop_count,
        session::{RecoveryFallback, RecoverySources},
    },
    kernel::supervisor::{
        network,
        retry::{Restart, RetryRequest},
        ExitReport,
    },
};
use std::{path::Path, time::Duration};
use tauri::Manager as _;
use zephyr_kernel::recovery::Snapshot;

#[derive(Clone)]
struct ExtensionExit {
    report: ExitReport,
    stop_epoch: u64,
}

impl ExtensionExit {
    fn current(&self, app: &AppHandle) -> Result<RecoverySources, Failure> {
        if user_stopped_since(self.stop_epoch) {
            return Err(Failure::Stopped);
        }
        let slot = app.state::<CoreState>();
        let state = slot.0.lock().map_err(|_lock| Failure::Frozen)?;
        let active = state.extension_session().ok_or(Failure::Stale)?;
        if active.owner != self.report.owner
            || state.kernel() != self.report.kind
            || state.run_ref() != Some(active.owner.run)
            || state.runtime_reload_unconfirmed()
        {
            return Err(Failure::Stale);
        }
        let child = state.process().ok_or(Failure::Stale)?;
        if !matches!(child.try_wait(), Ok(Some(status)) if status.code() == self.report.code) {
            return Err(Failure::Stale);
        }
        let snapshot = active.sources();
        drop(state);
        Ok(snapshot)
    }

    async fn recover(self, app: &AppHandle) -> Result<&'static str, Failure> {
        // Retain the original exit and stop epoch across the entire loop.
        // Each attempt must re-prove ownership before obtaining a fresh ticket.
        RetryRequest::reschedule(|| self.clone().attempt(app)).await
    }

    async fn attempt(self, app: &AppHandle) -> Result<&'static str, Failure> {
        let mut changes = network::observe();
        network::wait_until_awake(&mut changes)
            .await
            .ok_or(Failure::Frozen)?;
        let root = install::root(app).map_err(|_root| Failure::Frozen)?;
        let schedule_app = app.clone();
        let (pending, retry, path) = tokio::task::spawn_blocking(move || {
            self.current(&schedule_app)?;
            let store = writer(&root)?;
            let retry = RetryRequest::schedule(&store, &self.report)?;
            Ok::<_, Failure>((self, retry, root))
        })
        .await
        .map_err(|_worker| Failure::Frozen)??;
        let due = retry.due();
        if let Some(deadline) = due {
            tokio::time::sleep_until(deadline.into()).await;
        }
        // A suspend can span the entire backoff. No readiness evidence has
        // been collected yet; prepare from the new generation after wake.
        let revision = network::wait_until_awake(&mut changes)
            .await
            .ok_or(Failure::Frozen)?;
        let check_app = app.clone();
        let (death, plan, home) = tokio::task::spawn_blocking(move || {
            let sources = pending.current(&check_app)?;
            if !network::awake_at(revision) {
                return Err(Failure::Stale);
            }
            eligible(&check_app).map_err(|_permission| Failure::Frozen)?;
            let key = crypto::kernel_snapshot_key().ok_or(Failure::Frozen)?;
            let active = || !user_stopped_since(pending.stop_epoch);
            let plan = retry.prepare_current(
                writer(&path)?,
                &path,
                &key,
                &sources,
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                |binding| super::super::cold::access(&check_app, binding, &active),
                &active,
            )?;
            Ok::<_, Failure>((pending, plan, path))
        })
        .await
        .map_err(|_worker| Failure::Frozen)??;
        let lifecycle = Lifecycle::acquire(app).await.map_err(|issue| {
            if issue == Issue::Busy {
                Failure::Busy
            } else {
                Failure::Frozen
            }
        })?;
        let handle = app.clone();
        tokio::task::spawn_blocking(move || {
            let sources = death.current(&handle)?;
            let previous = sources.current.snapshot;
            if previous != plan.previous() {
                return Err(Failure::Stale);
            }
            eligible(&handle).map_err(|_permission| Failure::Frozen)?;
            let mut store = Store::existing(&home)
                .map_err(|issue| {
                    if issue.kind() == std::io::ErrorKind::WouldBlock {
                        Failure::Busy
                    } else {
                        Failure::Frozen
                    }
                })?
                .ok_or(Failure::Stale)?;
            Admission {
                app: &handle,
                lifecycle: &lifecycle,
                stop_epoch: death.stop_epoch,
                revision: previous.run.instance,
            }
            .launch(
                plan,
                &mut store,
                Some(previous),
                if due.is_some() {
                    sources.fallback
                } else {
                    None
                },
            )?;
            Ok(if due.is_some() {
                "restarted"
            } else {
                "rolled_back"
            })
        })
        .await
        .map_err(|_worker| Failure::Frozen)?
    }
}

/// Shared by a stable process exit and a reconciled cold restart. Only
/// admission is under the config lock. The outer lifecycle covers publication.
pub(super) struct Admission<'a> {
    pub app: &'a AppHandle,
    pub lifecycle: &'a Lifecycle,
    pub stop_epoch: u64,
    pub revision: u64,
}

impl Admission<'_> {
    pub(super) fn launch(
        &self,
        restart: Restart,
        store: &mut Store,
        replacing: Option<Snapshot>,
        fallback: Option<RecoveryFallback>,
    ) -> Result<(), Failure> {
        let slot = self.app.state::<CoreState>();
        let supervisor = Supervisor::installed().map_err(|_missing| Failure::Frozen)?;
        let stopping = || user_stopped_since(self.stop_epoch);
        match restart {
            Restart::Native(plan) => {
                let allowed = |binding: &NativeBinding| authorize(self.app, binding);
                let mut host = NativeOwner::capture_for(
                    &slot.0,
                    self.revision,
                    &stopping,
                    &allowed,
                    replacing,
                )
                .map_err(|_owner| Failure::Stale)?;
                let admission = self
                    .lifecycle
                    .admit_retry(|| plan.admit(store, supervisor, &mut host))?;
                let live = admission.launch(&mut host)?;
                self.check_stop(store)?;
                host.publish_retry(live, (), fallback)
                    .map_err(|_evidence| Failure::Frozen)
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Restart::Managed(plan, access) => {
                #[cfg(target_os = "linux")]
                use super::super::refresh;
                use crate::{
                    core_manager::core::session::SessionOwner,
                    kernel::{
                        providers::recovery::Binding, supervisor::recovery::managed::ManagedRun,
                    },
                };
                let allowed = |binding: &Binding| {
                    eligible(self.app).map_err(|_guard| std::io::ErrorKind::PermissionDenied)?;
                    (access.authorize)(binding)
                };
                let mut host = SessionOwner::<ManagedRun>::capture_for(
                    &slot.0,
                    self.revision,
                    &stopping,
                    &allowed,
                    replacing,
                )
                .map_err(|_owner| Failure::Stale)?;
                #[cfg(target_os = "linux")]
                let pending = replacing
                    .filter(|_| plan.restarts_current())
                    .and_then(|snapshot| {
                        refresh::Interrupted::capture(self.app, snapshot, &access)
                    });
                let admission = self
                    .lifecycle
                    .admit_retry(|| plan.admit(store, supervisor, &mut host))?;
                let live = admission.launch_managed(&mut host)?;
                self.check_stop(store)?;
                #[cfg(target_os = "linux")]
                let resumed = pending.and_then(|item| item.restore(&live).map(|r| (live.owner, r)));
                host.publish_retry(live, access.clone(), fallback)
                    .map_err(|_evidence| Failure::Frozen)?;
                #[cfg(target_os = "linux")]
                if let Some((owner, (operation, decision))) = resumed {
                    refresh::restarted(self.app, owner, operation, decision);
                }
                Ok(())
            }
        }
    }

    pub(super) fn check_stop(&self, store: &Store) -> Result<(), Failure> {
        if store.stop_requested().map_err(|_io| Failure::Frozen)?
            || user_stopped_since(self.stop_epoch)
        {
            return Err(Failure::Stopped);
        }
        Ok(())
    }
}

// Preparation only. A retiring transition may still be holding its lease
// when the supervisor first reports the exit. Never wait with lifecycle held.
fn writer(home: &Path) -> Result<Store, Failure> {
    for _ in 0..100 {
        match Store::existing(home) {
            Ok(store) => return store.ok_or(Failure::Stale),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return Err(Failure::Frozen),
        }
    }
    Err(Failure::Busy)
}

pub(crate) fn dispatch(app: &AppHandle, report: &ExitReport) {
    if !report.abrupt_primary() {
        return;
    }
    let handle = app.clone();
    let run = report.owner.run;
    let death = ExtensionExit {
        report: report.clone(),
        stop_epoch: user_stop_count(),
    };
    tauri::async_runtime::spawn(async move {
        let status = match death.recover(&handle).await {
            Ok(status) => status,
            Err(Failure::Stale | Failure::Stopped) => return,
            Err(Failure::Busy | Failure::Frozen) => "frozen",
            Err(Failure::StartFailed | Failure::RecoveryFailed) => "recovery_failed",
        };
        crate::backend_event::emit_to_main(
            &handle,
            "kernel-transition",
            serde_json::json!({"run": run, "status": status}),
        );
    });
}
