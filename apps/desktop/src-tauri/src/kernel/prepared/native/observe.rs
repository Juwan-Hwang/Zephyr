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

#[cfg(any(windows, target_os = "macos"))]
use super::super::cold::activation::Return;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
use crate::kernel::{providers::recovery::Binding, supervisor::ManagedChild};

struct Fallback {
    standby: Option<Standby>,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    validation: Validation,
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
enum Validation {
    Unchecked,
    #[cfg(any(windows, target_os = "macos"))]
    Direct,
    #[cfg(any(windows, target_os = "macos"))]
    Reversing(Box<Return>),
    Bundled(Option<Box<Binding>>),
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
impl Validation {
    fn prepare(
        app: &AppHandle,
        window: &StabilityWindow,
        access: Option<&RecoveryAccess>,
        standby: &mut Standby,
        stopping: &dyn Fn() -> bool,
    ) -> Result<Self, Failure> {
        super::admission::desktop(app).map_err(|_guard| Failure::Frozen)?;
        let binding = match (window.ordinary(), access) {
            (Some((_, binding)), None) => Some(binding),
            (None, Some(RecoveryAccess::Managed { binding, .. })) => Some(binding.as_ref()),
            (None, Some(RecoveryAccess::Native(_))) => None,
            _ => return Err(Failure::Stale),
        };
        let active = || !stopping() && window.evidence_current();
        #[cfg(any(windows, target_os = "macos"))]
        let owner = ProcessOwner::rollback(window.change())?;
        #[cfg(any(windows, target_os = "macos"))]
        if let Some(prior) = standby.managed_prior() {
            let binding = binding.ok_or(Failure::Stale)?;
            if binding.activation.is_some() || binding.preference.is_some() {
                let projection = Return::prepare(app, binding, prior, &active)
                    .map_err(|_host| Failure::Frozen)?;
                standby
                    .prepare_rollback(owner, Some(&|saved| projection.confirm(app, saved)))
                    .map_err(|_budget| Failure::Frozen)?;
                return Ok(Self::Reversing(Box::new(projection)));
            }
            standby
                .prepare_rollback(owner, None)
                .map_err(|_budget| Failure::Frozen)?;
            return Ok(Self::Direct);
        }
        // Q7 and a successor that inherited the stable predecessor may
        // have no profile edit or temporary selection to reverse.
        let undo = binding
            .filter(|target| target.writes_settings() || target.selection_revision.is_some());
        let retiring = app
            .state::<CoreState>()
            .0
            .lock()
            .map_err(|_lock| Failure::Frozen)?
            .process()
            .and_then(ManagedChild::identity);
        standby
            .project_bundled(undo)
            .and_then(|plan| {
                plan.revalidate_rollback(
                    #[cfg(any(windows, target_os = "macos"))]
                    owner,
                    retiring,
                    &active,
                )
            })
            .map_err(|_invalid| Failure::Frozen)?;
        Ok(Self::Bundled(undo.cloned().map(Box::new)))
    }

    fn confirm(
        &self,
        app: &AppHandle,
        state: &CoreState,
        standby: &mut Standby,
    ) -> Result<(), Issue> {
        super::admission::desktop(app)?;
        let retiring = state
            .0
            .lock()
            .map_err(|_lock| Issue::Unavailable)?
            .process()
            .and_then(ManagedChild::identity);
        match self {
            Self::Unchecked => return Err(Issue::Recovery),
            #[cfg(any(windows, target_os = "macos"))]
            Self::Direct => standby.confirm(retiring),
            Self::Bundled(undo) => standby
                .project_bundled(undo.as_deref())
                .and_then(|plan| plan.admit(retiring)),
            #[cfg(any(windows, target_os = "macos"))]
            Self::Reversing(projection) => {
                standby.confirm_with(retiring, Some(&|saved| projection.confirm(app, saved)))
            }
        }
        .map_err(|_budget| Issue::Recovery)
    }
}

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
    standby: Option<Standby>,
) {
    event(&app, window.change(), Code::Observing);
    tauri::async_runtime::spawn(async move {
        let change = window.change();
        let mut fallback = Fallback {
            standby,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            validation: Validation::Unchecked,
        };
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
                        lifecycle,
                        &window,
                        stop_epoch,
                        decision,
                        &mut fallback,
                    );
                    (window, fallback, action)
                })
                .await;
                let Ok((returned, saved, action)) = result else {
                    notify(&app, change, Code::Frozen);
                    return;
                };
                window = returned;
                fallback = saved;
                match action {
                    Ok(Action::Done) => return,
                    Ok(Action::Recheck) => {
                        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                        {
                            fallback.validation = Validation::Unchecked;
                        }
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
    lifecycle: Lifecycle,
    window: &StabilityWindow,
    stop_epoch: u64,
    decision: Health,
    fallback: &mut Fallback,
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
                let promoted = match window.promote(&mut store) {
                    Ok(record) => record,
                    Err(error) => return Ok(Err(error)),
                };
                if stopping() {
                    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                    if window.trial_file().is_some() {
                        let _ = app
                            .state::<super::startup::Startup>()
                            .published(Err(std::io::ErrorKind::Interrupted.into()));
                    }
                    return Err(Issue::Stale.into());
                }
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                if access.is_some() {
                    if let Some(old) = fallback.standby.as_ref() {
                        old.release_bundled_file();
                    }
                }
                if access.is_none() {
                    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                    if let Some(file) = window.trial_file() {
                        let result = store.publish_ordinary(&promoted, change, &stopping, || {
                            file.publish_after_promotion()
                        });
                        app.state::<super::startup::Startup>()
                            .published(result)
                            .map_err(|_error| Issue::Recovery)?;
                        return Ok(Ok(()));
                    }
                    super::startup::ordinary(app);
                }
                Ok(Ok(()))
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
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            let mut recheck = {
                let expected = journal.active().ok_or(Failure::Stale)?.fallback;
                match fallback.standby.as_mut() {
                    Some(old) => old.needs_rollback_check(expected)?.then_some(old),
                    None if expected.is_none() => None,
                    None => return Err(Failure::Frozen),
                }
            };
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            if let (Some(old), Validation::Unchecked) =
                (recheck.as_deref_mut(), &fallback.validation)
            {
                // Revalidate the original delivery and any service budget
                // outside both locks. Reenter through full journal admission.
                drop(store);
                drop(lifecycle);
                let checked = Validation::prepare(app, window, access.as_ref(), old, &stopping);
                if stopping() {
                    return Err(Failure::Stopped);
                }
                if !window.evidence_current() {
                    return Ok(Action::Recheck);
                }
                fallback.validation = checked?;
                return Ok(Action::Retry);
            }
            let supervisor = Supervisor::installed().map_err(|_missing| Failure::Frozen)?;
            let owner = ProcessOwner::rollback(change)?;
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
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                if let Some(old) = recheck {
                    let checked = fallback.validation.confirm(app, &state, old);
                    if stopping() || !window.evidence_current() {
                        return Err(Issue::Stale.into());
                    }
                    checked?;
                    current(&state, window).map_err(|_slot| Issue::Recovery)?;
                }
                if stopping() || !window.evidence_current() {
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
            let restored = super::restore(app, fallback.standby.take(), claim, host, || {
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                if let Some((_, binding)) = window.ordinary() {
                    super::super::cold::preference::rollback(app, &lifecycle, binding)?;
                } else if let Some(RecoveryAccess::Managed { binding, .. }) = &access {
                    super::super::cold::preference::rollback(app, &lifecycle, binding)?;
                }
                Ok(())
            })?;
            super::startup::released(app, &mut store, restored)?;
            notify(app, change, Code::RolledBack);
        }
    }
    drop(lifecycle);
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
            super::admission::eligible(app, binding.elevated).map_err(|_guard| Failure::Frozen)?;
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
