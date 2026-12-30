//! The window owns neither the process nor the writer. A concurrent change
//! may supersede this entire task, including a queued blocking callback.
use super::super::diagnostics::{event, Code};
use super::{
    authorize, install, managed, user_stopped_since, AppHandle, CoreState, Failure, Issue,
    Lifecycle, NativeOwner, ProcessOwner, Resume, Rollback, StabilityWindow, Store, Supervisor,
};
use crate::{
    core_manager::core::session::RecoveryAccess,
    kernel::{state::RunRef, supervisor::retry::Standby},
};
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
fn notify(app: &AppHandle, change: Change, status: Code) {
    event(app, change, status);
    let run = RunRef::new(change.target.run.instance, 0);
    if run.durable().ok() == Some(change.target.run) {
        crate::backend_event::emit_to_main(
            app,
            "kernel-transition",
            serde_json::json!({"run": run, "status": status}),
        );
    }
}

pub(in crate::kernel::prepared) fn schedule(
    app: AppHandle,
    mut window: StabilityWindow,
    stop_epoch: u64,
    mut standby: Option<Standby>,
) {
    event(&app, window.change(), Code::Observing);
    tauri::async_runtime::spawn(async move {
        let change = window.change();
        'observe: loop {
            let Some(decision) = window.wait().await else {
                event(&app, change, Code::Stale);
                return;
            };
            loop {
                if user_stopped_since(stop_epoch) {
                    event(&app, change, Code::Stopped);
                    return;
                }
                let lifecycle = match Lifecycle::acquire(&app).await {
                    Ok(guard) => guard,
                    Err(Issue::Busy) => {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        continue;
                    }
                    Err(_) => {
                        notify(&app, change, Code::Frozen);
                        return;
                    }
                };
                let handle = app.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let action = finish(
                        &handle,
                        &lifecycle,
                        &window,
                        stop_epoch,
                        decision,
                        &mut standby,
                    );
                    (window, standby, action)
                })
                .await;
                let Ok((returned, saved, action)) = result else {
                    notify(&app, change, Code::Frozen);
                    return;
                };
                window = returned;
                standby = saved;
                match action {
                    Ok(Action::Done) => return,
                    Ok(Action::Recheck) => {
                        window.restart_observation();
                        continue 'observe;
                    }
                    Ok(Action::Retry) => tokio::time::sleep(Duration::from_millis(250)).await,
                    Err(failure) => {
                        let status = match failure {
                            Failure::StartFailed => Code::StartFailed,
                            Failure::RecoveryFailed => Code::RecoveryFailed,
                            Failure::Busy | Failure::Frozen => Code::Frozen,
                            Failure::Stopped | Failure::Stale => {
                                event(
                                    &app,
                                    change,
                                    if failure == Failure::Stopped {
                                        Code::Stopped
                                    } else {
                                        Code::Stale
                                    },
                                );
                                return;
                            }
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
    standby: &mut Option<Standby>,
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
    let instance = change.target.run.instance;
    let access = current(&state, window)?;
    if stopping() {
        return Err(Failure::Stale);
    }
    if !window.evidence_current() {
        return Ok(Action::Recheck);
    }
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    let effective = if matches!(decision, Health::Stable)
        && window
            .trial_file()
            .is_some_and(|file| file.confirm_trial().is_err())
    {
        Health::Restore
    } else {
        decision
    };
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    let effective = decision;
    match effective {
        Health::Pending => return Ok(Action::Recheck),
        Health::Stable => {
            if let Some(policy) = &access {
                authorize_extension(app, policy)?;
            }
            match lifecycle.with_config(|| {
                if stopping() {
                    return Err(Issue::Stale.into());
                }
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                if let Some((proof, binding)) = window.ordinary() {
                    super::super::cold::confirm_published(app, binding)?;
                    let slot = state.0.lock().map_err(|_lock| Issue::Unavailable)?;
                    if stopping() || !proof.owns_slot(&slot) {
                        return Err(Issue::Stale.into());
                    }
                    drop(slot);
                }
                let result = window.promote(&mut store);
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                if result.is_ok() && access.is_some() && !stopping() {
                    if let Some(old) = standby.as_ref() {
                        old.release_bundled_file();
                    }
                }
                if result.is_ok() && access.is_none() && !stopping() {
                    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                    if let Some(file) = window.trial_file() {
                        app.state::<super::startup::Startup>()
                            .published(file.publish_after_promotion())
                            .map_err(|_error| Issue::Recovery)?;
                        return Ok(result);
                    }
                    super::startup::ordinary(app);
                }
                Ok(result)
            }) {
                Ok(Ok(())) => notify(app, change, Code::Stable),
                Ok(Err(error)) if error.kind() == std::io::ErrorKind::Interrupted => {
                    return Ok(Action::Recheck)
                }
                Err(managed::Error::State(Issue::Busy)) => return Ok(Action::Retry),
                Err(managed::Error::State(Issue::Stale)) => return Err(Failure::Stopped),
                Ok(Err(_)) | Err(_) => return Err(Failure::Frozen),
            }
        }
        Health::Restore => {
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
            let allowed = |binding: &super::NativeBinding| authorize(app, binding);
            let extension = || {
                NativeOwner::capture_for(
                    &state.0,
                    instance,
                    &stopping,
                    &allowed,
                    Some(change.target),
                )
            };
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            let captured = match window.ordinary() {
                Some((proof, _)) => NativeOwner::capture_ordinary(
                    &state.0,
                    proof,
                    change.target,
                    Some(change.operation),
                    &stopping,
                    &allowed,
                ),
                None => extension(),
            };
            #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
            let captured = extension();
            let mut host = captured.map_err(|_owner| Failure::Stale)?;
            let claim = match lifecycle.with_config(|| {
                if !window.evidence_current() {
                    return Err(Issue::Stale.into());
                }
                event(app, change, Code::VerificationFailed);
                Ok(rollback.claim(&mut host, false))
            }) {
                Ok(result) => result?,
                Err(managed::Error::State(Issue::Busy)) => return Ok(Action::Retry),
                Err(managed::Error::State(Issue::Stale)) => return Ok(Action::Recheck),
                Err(_) => return Err(Failure::Frozen),
            };
            let restored = super::restore(app, standby.take(), claim, host, || {
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                if let Some((_, binding)) = window.ordinary() {
                    super::super::cold::preference::rollback(app, lifecycle, binding)?;
                } else if let Some(RecoveryAccess::Managed { binding, .. }) = &access {
                    super::super::cold::preference::rollback(app, lifecycle, binding)?;
                }
                Ok(())
            })?;
            super::startup::released(app, &mut store, restored)?;
            notify(app, change, Code::RolledBack);
        }
    }
    Ok(Action::Done)
}

pub(crate) fn authorize_extension(app: &AppHandle, access: &RecoveryAccess) -> Result<(), Failure> {
    match access {
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        RecoveryAccess::Bundled(_) => return Err(Failure::Stale),
        RecoveryAccess::Native(binding) => authorize(app, binding),
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        RecoveryAccess::Managed {
            binding,
            access: policy,
            ..
        } => {
            super::eligible(app).map_err(|_guard| Failure::Frozen)?;
            (policy.authorize)(binding)
        }
    }
    .map_err(|_permission| Failure::Frozen)
}

fn current(state: &CoreState, window: &StabilityWindow) -> Result<Option<RecoveryAccess>, Failure> {
    let change = window.change();
    let slot = state.0.lock().map_err(|_lock| Failure::Frozen)?;
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    if let Some((proof, _)) = window.ordinary() {
        return proof.owns_slot(&slot).then_some(None).ok_or(Failure::Stale);
    }
    let session = slot
        .extension_session()
        .filter(|session| {
            session.owner.operation == change.operation
                && session.snapshot == change.target
                && slot.run_ref() == Some(session.owner.run)
                && !slot.runtime_reload_unconfirmed()
        })
        .ok_or(Failure::Stale)?;
    let policy = session.recovery_access();
    drop(slot);
    Ok(Some(policy))
}
