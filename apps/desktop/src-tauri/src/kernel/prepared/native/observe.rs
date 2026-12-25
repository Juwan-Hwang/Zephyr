//! The window owns neither the process nor the writer. A concurrent change
//! may supersede this entire task, including a queued blocking callback.
use super::{
    authorize, crypto, install, managed, user_stopped_since, AppHandle, CoreState, Failure, Issue,
    Lifecycle, NativeOwner, ProcessOwner, Resume, Rollback, StabilityWindow, Store, Supervisor,
};
use crate::kernel::state::RunRef;
use std::time::Duration;
use tauri::Manager as _;
use zephyr_kernel::recovery::{Change, Health};

enum Action {
    Retry,
    Recheck,
    Done,
}

/// Only publish an invalidation for the exact operation that caused it. The
/// UI must reacquire current state, never install a session from this event.
fn notify(app: &AppHandle, change: Change, status: &'static str) {
    let run = RunRef::new(change.target.run.instance, 0);
    if run.durable().ok() == Some(change.target.run) {
        crate::backend_event::emit_to_main(
            app,
            "kernel-transition",
            serde_json::json!({"run": run, "status": status}),
        );
    }
}

pub(super) fn schedule(app: AppHandle, mut window: StabilityWindow, stop_epoch: u64) {
    tauri::async_runtime::spawn(async move {
        let change = window.change();
        'observe: loop {
            let Some(decision) = window.wait().await else {
                return;
            };
            loop {
                if user_stopped_since(stop_epoch) {
                    return;
                }
                let lifecycle = match Lifecycle::acquire(&app).await {
                    Ok(guard) => guard,
                    Err(Issue::Busy) => {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        continue;
                    }
                    Err(_) => {
                        notify(&app, change, "frozen");
                        return;
                    }
                };
                let handle = app.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let action = finish(&handle, &lifecycle, &window, stop_epoch, decision);
                    (window, action)
                })
                .await;
                let Ok((returned, action)) = result else {
                    notify(&app, change, "frozen");
                    return;
                };
                window = returned;
                match action {
                    Ok(Action::Done) => return,
                    Ok(Action::Recheck) => {
                        window.restart_observation();
                        continue 'observe;
                    }
                    Ok(Action::Retry) => tokio::time::sleep(Duration::from_millis(250)).await,
                    Err(failure) => {
                        let status = match failure {
                            Failure::StartFailed => "start_failed",
                            Failure::RecoveryFailed => "recovery_failed",
                            Failure::Frozen => "frozen",
                            Failure::Stopped | Failure::Stale => return,
                        };
                        notify(&app, change, status);
                        return;
                    }
                }
            }
        }
    });
}

fn finish(
    app: &AppHandle,
    lifecycle: &Lifecycle,
    window: &StabilityWindow,
    stop_epoch: u64,
    decision: Health,
) -> Result<Action, Failure> {
    let change = window.change();
    let home = install::root(app).map_err(|_paths| Failure::Frozen)?;
    let mut store = match Store::acquire(&home) {
        Ok(writer) => writer,
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(Action::Retry),
        Err(_) => return Err(Failure::Frozen),
    };
    let journal = store.read().map_err(|_read| Failure::Frozen)?;
    if store.stop_requested().map_err(|_io| Failure::Frozen)? {
        return Err(Failure::Stopped);
    }
    if journal.resume() != Resume::VerifyTarget
        || journal.active().is_none_or(|t| t.change != change)
    {
        return Err(Failure::Stale);
    }
    let state = app.state::<CoreState>();
    let stopping = || user_stopped_since(stop_epoch);
    let allowed = |binding: &super::NativeBinding| authorize(app, binding);
    let instance = change.target.run.instance;
    let mut host = NativeOwner::capture(&state.0, instance, &stopping, &allowed)
        .map_err(|_owner| Failure::Stale)?;
    if host.snapshot() != Some(change.target) || stopping() {
        return Err(Failure::Stale);
    }
    if !window.evidence_current() {
        return Ok(Action::Recheck);
    }
    match decision {
        Health::Pending => return Ok(Action::Recheck),
        Health::Stable => {
            super::eligible(app).map_err(|_guard| Failure::Frozen)?;
            match lifecycle.with_config(|| {
                if stopping() {
                    return Err(Issue::Stale.into());
                }
                Ok(window.promote(&mut store))
            }) {
                Ok(Ok(())) => notify(app, change, "stable"),
                Ok(Err(error)) if error.kind() == std::io::ErrorKind::Interrupted => {
                    return Ok(Action::Recheck)
                }
                Err(managed::Error::State(Issue::Busy)) => return Ok(Action::Retry),
                Err(managed::Error::State(Issue::Stale)) => return Err(Failure::Stopped),
                Ok(Err(_)) | Err(_) => return Err(Failure::Frozen),
            }
        }
        Health::Restore => {
            let key = crypto::kernel_snapshot_key().ok_or(Failure::Frozen)?;
            let supervisor = Supervisor::installed().map_err(|_missing| Failure::Frozen)?;
            // Retirement advances the slot revision. Reserve another fresh
            // revision for the verified fallback that will replace it.
            let owner = ProcessOwner {
                operation: change.operation,
                ..ProcessOwner::primary(instance.checked_add(2).ok_or(Failure::Frozen)?)
            };
            let rollback = Rollback {
                store: &mut store,
                expected: &journal,
                owner,
                supervisor,
            };
            let claim = match lifecycle.with_config(|| {
                if !window.evidence_current() {
                    return Err(Issue::Stale.into());
                }
                Ok(rollback.claim(&mut host, false))
            }) {
                Ok(result) => result?,
                Err(managed::Error::State(Issue::Busy)) => return Ok(Action::Retry),
                Err(managed::Error::State(Issue::Stale)) => return Ok(Action::Recheck),
                Err(_) => return Err(Failure::Frozen),
            };
            let restored = claim.execute(&home, &key, &mut host)?;
            host.publish(restored).map_err(|_commit| Failure::Frozen)?;
            notify(app, change, "rolled_back");
        }
    }
    Ok(Action::Done)
}
