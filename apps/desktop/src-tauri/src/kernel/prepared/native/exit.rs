//! Exit delivery stays lossless. Each task can only act on its original dead
//! process. The retry budget and the journal are rechecked at admission.
use super::{
    authorize, crypto, eligible, install, user_stopped_since, AppHandle, CoreState, Failure,
    Lifecycle, NativeBinding, NativeOwner, Store, Supervisor,
};
use crate::{
    core_manager::core::core_process::user_stop_count,
    kernel::supervisor::{retry::RetryRequest, ExitReport},
};
use std::{path::Path, time::Duration};
use tauri::Manager as _;
use zephyr_kernel::recovery::Snapshot;

#[derive(Clone)]
struct NativeExit {
    report: ExitReport,
    stop_epoch: u64,
}

impl NativeExit {
    fn current(&self, app: &AppHandle) -> Result<Snapshot, Failure> {
        if user_stopped_since(self.stop_epoch) {
            return Err(Failure::Stopped);
        }
        let slot = app.state::<CoreState>();
        let state = slot.0.lock().map_err(|_lock| Failure::Frozen)?;
        let active = state.native_session().ok_or(Failure::Stale)?;
        if active.owner != self.report.owner {
            return Err(Failure::Stale);
        }
        let child = state.process().ok_or(Failure::Stale)?;
        if !matches!(child.try_wait(), Ok(Some(status)) if status.code() == self.report.code) {
            return Err(Failure::Stale);
        }
        let snapshot = active.snapshot;
        drop(state);
        Ok(snapshot)
    }

    async fn recover(self, app: &AppHandle) -> Result<&'static str, Failure> {
        // Retain the original exit and stop epoch across the entire loop.
        // Each attempt must re-prove ownership before obtaining a fresh ticket.
        RetryRequest::reschedule(|| self.clone().attempt(app)).await
    }

    async fn attempt(self, app: &AppHandle) -> Result<&'static str, Failure> {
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
        let check_app = app.clone();
        let (death, plan, key, home) = tokio::task::spawn_blocking(move || {
            pending.current(&check_app)?;
            eligible(&check_app).map_err(|_permission| Failure::Frozen)?;
            let key = crypto::kernel_snapshot_key().ok_or(Failure::Frozen)?;
            let plan = retry.prepare(writer(&path)?, &path, &key, &|| {
                !user_stopped_since(pending.stop_epoch)
            })?;
            Ok::<_, Failure>((pending, plan, key, path))
        })
        .await
        .map_err(|_worker| Failure::Frozen)??;
        let lifecycle = Lifecycle::acquire(app)
            .await
            .map_err(|_busy| Failure::Frozen)?;
        let handle = app.clone();
        tokio::task::spawn_blocking(move || {
            let previous = death.current(&handle)?;
            if previous != plan.previous() {
                return Err(Failure::Stale);
            }
            eligible(&handle).map_err(|_permission| Failure::Frozen)?;
            let slot = handle.state::<CoreState>();
            let stopping = || user_stopped_since(death.stop_epoch);
            let allowed = |binding: &NativeBinding| authorize(&handle, binding);
            let mut host =
                NativeOwner::capture(&slot.0, previous.run.instance, &stopping, &allowed)
                    .map_err(|_owner| Failure::Stale)?;
            let mut store = Store::existing(&home)
                .map_err(|issue| {
                    if issue.kind() == std::io::ErrorKind::WouldBlock {
                        Failure::Stale
                    } else {
                        Failure::Frozen
                    }
                })?
                .ok_or(Failure::Stale)?;
            let supervisor = Supervisor::installed().map_err(|_missing| Failure::Frozen)?;
            let admission = lifecycle
                .with_config(|| Ok(plan.admit(&mut store, supervisor, &mut host)))
                .map_err(|_busy| Failure::Frozen)??;
            let live = admission.launch(&home, &key, &mut host)?;
            host.publish(live).map_err(|_evidence| Failure::Frozen)?;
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
    Err(Failure::Stale)
}

pub(crate) fn dispatch(app: &AppHandle, report: &ExitReport) {
    if !report.abrupt_primary() {
        return;
    }
    let handle = app.clone();
    let run = report.owner.run;
    let death = NativeExit {
        report: report.clone(),
        stop_epoch: user_stop_count(),
    };
    tauri::async_runtime::spawn(async move {
        let status = match death.recover(&handle).await {
            Ok(status) => status,
            Err(Failure::Stale | Failure::Stopped) => return,
            Err(Failure::Frozen) => "frozen",
            Err(Failure::StartFailed | Failure::RecoveryFailed) => "recovery_failed",
        };
        crate::backend_event::emit_to_main(
            &handle,
            "kernel-transition",
            serde_json::json!({"run": run, "status": status}),
        );
    });
}
