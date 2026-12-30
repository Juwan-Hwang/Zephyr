//! Only a locally reviewed plan may enter the native launch path. A picker
//! approval permits a check, never a launch or a system proxy takeover.
pub(crate) mod exit;
pub(super) mod observe;
pub(crate) use observe::authorize_extension;
pub(crate) mod startup;
use super::{
    admission::{HandoffError, HandoffResult, Lifecycle},
    install, managed,
    previous::{Origin, Previous},
    AppHandle, Base, Delivery, Issue, NativeDraft, PreparedChange, Previews, Uuid,
};
use crate::{
    core_manager::{
        core::{core_process::user_stopped_since, crypto, session::NativeOwner, tun_manager},
        CoreState,
    },
    kernel::supervisor::{
        native::check_listeners,
        observe::StabilityWindow,
        recovery::{
            Failure, NativeApplying, NativeBinding, NativeCandidate, Rollback, SessionHost as _,
        },
        retry::{FallbackCheck, Standby},
        OwnedPid, ProcessOwner, Supervisor,
    },
};
use std::{collections::BTreeSet, net::SocketAddr, sync::Arc};
use tauri::Manager as _;
use tauri_plugin_dialog::{DialogExt as _, MessageDialogButtons};
use zephyr_kernel::{
    recovery::{Journal, Resume, Snapshot},
    NativeEffects, NativeTransport,
};
use zephyr_kernel_install::{plans::AdmissionTicket, recovery::Store};

type Ticket = AdmissionTicket<PreparedChange, NativeDraft>;

pub struct NativePlan {
    ticket: Ticket,
    base: Base,
    candidate: NativeCandidate,
    sockets: BTreeSet<(SocketAddr, NativeTransport)>,
}

fn notice(name: &str, effects: &NativeEffects, replacing: bool) -> String {
    let count = effects.listeners.len();
    let sets = effects.local_rule_sets;
    let controller = if effects.private_controller {
        "yes"
    } else {
        "no"
    };
    let interruption = if replacing {
        "This will stop the current process and interrupt its connections."
    } else {
        "There is no running process to restore if startup fails."
    };
    format!("Run the selected {name} configuration unchanged?\n\n{interruption}\n\nLoopback listeners {count}\nPrivate controller {controller}\nLocal rule sets {sets}\n\nThe configuration can access the network. Zephyr will keep an encrypted recovery copy. No elevation, managed TUN or automatic system proxy changes. Only continue if you trust these files.")
}

pub(super) fn eligible(app: &AppHandle) -> Result<(), Issue> {
    if tun_manager::is_tun_mode()
        || tun_manager::is_tun_toggling()
        || !crate::sys_proxy::ownership_absent(app)
    {
        return Err(Issue::Unconfirmed);
    }
    zephyr_kernel_install::check_native_privileges().map_err(|_error| Issue::Privilege)
}

pub(super) fn authorize(app: &AppHandle, binding: &NativeBinding) -> std::io::Result<()> {
    if Uuid::parse_str(&binding.profile).is_err() || eligible(app).is_err() {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

impl NativePlan {
    /// Blocking pool, with no lifecycle or writer guards held. No user input
    /// is accepted as a profile identifier, revision or executable path.
    pub fn prepare(app: &AppHandle, id: Uuid) -> Result<Self, managed::Error> {
        eligible(app)?;
        let admission = PreparedChange::verify(app, id, None, false)?;
        let (change, ticket) = admission.claim.split();
        let base = change.base;
        let Delivery::Native { source, checked } = change.delivery else {
            return Err(Issue::CheckOnly.into());
        };
        let view = source.inspect().map_err(Issue::from)?;
        let dialog = Arc::clone(&app.state::<Previews>().picker)
            .try_lock_owned()
            .map_err(|_busy| Issue::Busy)?;
        ticket.check().map_err(Issue::from)?;
        let name = checked.identity().kind.id();
        let consent = app
            .dialog()
            .message(notice(name, view.effects(), base.run.is_some()))
            .title(format!("Zephyr · {name}"))
            .buttons(MessageDialogButtons::OkCancel)
            .blocking_show();
        drop(dialog);
        if !consent {
            return Err(Issue::Cancelled.into());
        }
        ticket.check().map_err(Issue::from)?;
        base.require(Base::read(app)?)?;
        let sockets = view.bindings().clone();
        let instance = base
            .instance
            .checked_add(if base.run.is_some() { 2 } else { 1 })
            .ok_or(Issue::Stale)?;
        let owner = ProcessOwner {
            operation: id.as_u64_pair().0,
            ..ProcessOwner::primary(instance)
        };
        let binding = NativeBinding {
            profile: Uuid::new_v4().to_string(),
            source_revision: checked.native_revision().ok_or(Issue::CheckOnly)?,
            intent_revision: owner.operation,
        };
        let key = crypto::kernel_snapshot_key().ok_or(Issue::Recovery)?;
        let candidate = NativeCandidate::prepare(&source, *checked, &key, owner, binding)
            .map_err(|_error| Issue::Check)?;
        ticket.check().map_err(Issue::from)?;
        Ok(Self {
            ticket,
            base,
            candidate,
            sockets,
        })
    }

    /// The active process must either own a durable snapshot or be stopped.
    /// Ordinary primaries still require their own verified base image.
    fn current(
        app: &AppHandle,
        origin: &Origin,
        sockets: &BTreeSet<(SocketAddr, NativeTransport)>,
    ) -> Result<(Option<Snapshot>, Option<OwnedPid>), Issue> {
        let slot = app.state::<CoreState>();
        let state = slot.0.lock().map_err(|_poison| Issue::Unavailable)?;
        let snapshot = origin.current(&state)?;
        #[cfg(target_os = "linux")]
        let retiring = state
            .process()
            .and_then(crate::kernel::supervisor::ManagedChild::identity);
        #[cfg(not(target_os = "linux"))]
        let retiring = None;
        drop(state);
        check_listeners(sockets, retiring).map_err(|_error| Issue::Occupied)?;
        Ok((snapshot, retiring))
    }

    /// On a blocking worker. Never hold the file lock during large writes,
    /// dialogs or verification. A rejected admission leaves the old run live.
    fn enter(
        self,
        app: &AppHandle,
        store: &mut Store,
        prior: Previous<'_>,
    ) -> Result<(Lifecycle, NativeApplying), managed::Error> {
        let Self {
            ticket,
            base: _,
            candidate,
            sockets,
        } = self;
        ticket.check().map_err(Issue::from)?;
        let (previous, retiring) = Self::current(app, prior.origin, &sockets)?;
        if previous != prior.snapshot {
            return Err(Issue::Stale.into());
        }
        let journal = if previous.is_none() {
            store.reconcile_stop()
        } else {
            store.read()
        }
        .map_err(|_error| Issue::Recovery)?;
        let mut pending = Some(
            candidate
                .reserve(store, &journal, previous, prior.sealed)
                .and_then(|pending| pending.preflight(store, &prior.check))
                .map_err(|_error| Issue::Recovery)?,
        );
        let result = (|| {
            let lifecycle = tokio::runtime::Handle::current().block_on(Lifecycle::acquire(app))?;
            eligible(app)?;
            prior.origin.reconfirm()?;
            let applying = lifecycle.with_config(|| {
                if Self::current(app, prior.origin, &sockets)? != (previous, retiring) {
                    return Err(Issue::Stale.into());
                }
                ticket.admit().map_err(Issue::from)?;
                Ok(pending
                    .take()
                    .ok_or(Issue::Stale)?
                    .begin(store, retiring)
                    .map_err(|_error| Issue::Recovery)?)
            })?;
            Ok((lifecycle, applying))
        })();
        if let Some(reservation) = pending {
            reservation
                .cancel(store)
                .map_err(|_error| Issue::Recovery)?;
        }
        result
    }
}

impl NativePlan {
    /// Execute on one blocking worker. The authenticated image is the source
    /// of this local attachment. It owns no managed settings or proxy state.
    pub fn run(self, app: &AppHandle) -> Result<HandoffResult, HandoffError> {
        if !startup::can_enter(app) {
            return Err(Failure::Frozen.into());
        }
        let supervisor = Supervisor::installed().map_err(|_error| Failure::Frozen)?;
        let home = install::root(app).map_err(|_error| Failure::Frozen)?;
        let key = crypto::kernel_snapshot_key().ok_or(Failure::Frozen)?;
        let base = self.base;
        let state = app.state::<CoreState>();
        let stopping = || user_stopped_since(base.stop_epoch);
        let allowed = |binding: &NativeBinding| authorize(app, binding);
        let (origin, sealed) = Origin::prepare(app, base, &home, &key)
            .map_err(|issue| HandoffError::Admission(issue.into()))?;
        let mut store = Store::acquire(&home).map_err(|_error| Failure::Frozen)?;
        let journal_before = store.read().map_err(|_disk| Failure::Frozen)?;
        let (mut host, fallback) = origin
            .capture::<crate::kernel::supervisor::recovery::NativeRun>(
                &state.0,
                &stopping,
                &allowed,
                &journal_before,
            )?;
        let (_lifecycle, mut applying) = self
            .enter(
                app,
                &mut store,
                Previous {
                    origin: &origin,
                    snapshot: host.snapshot(),
                    sealed,
                    check: FallbackCheck {
                        root: &home,
                        key: &key,
                        source: fallback.as_deref(),
                        authorize: &allowed,
                    },
                },
            )
            .map_err(HandoffError::Admission)?;
        startup::handoff(app);
        let change = applying.change();
        super::diagnostics::admitted(app, change);
        let standby = applying.take_standby();
        let attempted = applying.launch(&mut store, supervisor, &mut host);
        if let Ok(live) = attempted {
            let run = live.owner.run;
            let window = StabilityWindow::native(&live)
                .filter(|_window| host.publish_replacing(live, (), fallback).is_ok());
            if let Some(verified) = window {
                observe::schedule(app.clone(), verified, base.stop_epoch, standby);
                return Ok(HandoffResult::Observing { run });
            }
        }
        let journal = store.read().map_err(|_error| Failure::Frozen)?;
        let transition = journal
            .active()
            .filter(|active| active.change == change)
            .ok_or(Failure::Frozen)?;
        if host.stopping() || journal.resume() == Resume::Stopped {
            if journal.resume() != Resume::Stopped {
                store
                    .update(&journal, Journal::stop)
                    .map_err(|_error| Failure::Frozen)?;
            }
            host.retire(transition).map_err(|_error| Failure::Frozen)?;
            return Err(Failure::Stopped.into());
        }
        let instance = change
            .target
            .run
            .instance
            .checked_add(1)
            .ok_or(Failure::Frozen)?;
        let owner = ProcessOwner {
            operation: change.operation,
            ..ProcessOwner::primary(instance)
        };
        super::diagnostics::event(app, change, super::diagnostics::Code::StartFailed);
        let claim = Rollback {
            store: &mut store,
            expected: &journal,
            owner,
            supervisor,
        }
        .claim(&mut host, false)?;
        let restored = restore(app, standby, claim, host, || Ok(()))?;
        startup::released(app, &mut store, restored)?;
        Ok(HandoffResult::RolledBack { run: owner.run })
    }
}

pub(super) fn restore<R: crate::core_manager::core::session::ForegroundRun>(
    app: &AppHandle,
    standby: Option<Standby>,
    claim: crate::kernel::supervisor::recovery::ClaimedRollback<'_>,
    host: crate::core_manager::core::session::SessionOwner<'_, R>,
    before_authorize: impl FnOnce() -> std::io::Result<()>,
) -> Result<Option<Snapshot>, Failure> {
    // The claim has retired the target by the time the fallback first asks
    // for authorization. A failed reverse edit must fail the durable restore.
    let pending = std::cell::Cell::new(Some(before_authorize));
    Standby::restore(
        standby,
        claim,
        host,
        &|binding| authorize(app, binding),
        &|| {
            eligible(app).map_err(|_guard| std::io::ErrorKind::PermissionDenied)?;
            if let Some(undo) = pending.take() {
                undo()?;
            }
            Ok(())
        },
    )
}

/// The webview can request delivery only by the opaque ID returned after
/// self-check. No path, settings, controller or grant crosses this boundary.
#[derive(serde::Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum ActivationFailure {
    Blocked { reason: super::check::Blocked },
    Stopped,
    StartFailed,
    RecoveryFailed,
    Frozen,
}

impl From<HandoffError> for ActivationFailure {
    fn from(error: HandoffError) -> Self {
        let reason = match error {
            HandoffError::Admission(problem) => problem.into(),
            HandoffError::Transition(failure) => match failure {
                Failure::Busy => Issue::Busy.into(),
                Failure::Stale => Issue::Stale.into(),
                Failure::Stopped => return Self::Stopped,
                Failure::StartFailed => return Self::StartFailed,
                Failure::RecoveryFailed => return Self::RecoveryFailed,
                Failure::Frozen => return Self::Frozen,
            },
        };
        Self::Blocked { reason }
    }
}

#[tauri::command]
pub(crate) async fn activate_native_kernel(
    window: tauri::WebviewWindow,
    app: AppHandle,
    plan_id: String,
) -> Result<HandoffResult, ActivationFailure> {
    super::require_main(&window).map_err(|reason| ActivationFailure::Blocked {
        reason: reason.into(),
    })?;
    activate(app, &plan_id, NativePlan::prepare, NativePlan::run).await
}

pub(super) async fn activate<P: Send + 'static>(
    app: AppHandle,
    plan_id: &str,
    prepare: impl FnOnce(&AppHandle, Uuid) -> Result<P, managed::Error> + Send + 'static,
    run: impl FnOnce(P, &AppHandle) -> Result<HandoffResult, HandoffError> + Send + 'static,
) -> Result<HandoffResult, ActivationFailure> {
    let id = Uuid::parse_str(plan_id).map_err(|_invalid| ActivationFailure::Blocked {
        reason: Issue::Stale.into(),
    })?;
    // A cancelled caller waiting for the host confirmation cannot leave a
    // detached dialog worker with permission to begin a handoff.
    let handle = app.clone();
    let trace = super::diagnostics::Trace::resume(&app, id);
    let plan = tokio::task::spawn_blocking(move || prepare(&handle, id))
        .await
        .map_err(|_worker| ActivationFailure::Blocked {
            reason: Issue::Unavailable.into(),
        })?
        .map_err(HandoffError::Admission)
        .map_err(ActivationFailure::from)
        .inspect_err(|failure| trace.blocked(failure))?;
    // Once handed to this worker the ticket remains explicitly cancellable
    // until admission. After that the worker owns reconciliation to completion.
    tokio::task::spawn_blocking(move || trace.deliver(|| run(plan, &app)))
        .await
        .map_err(|_worker| ActivationFailure::Frozen)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activation_receipts_distinguish_repair_from_verified_rollback(
    ) -> Result<(), serde_json::Error> {
        use serde_json::{json, to_value};
        let blocked = HandoffError::Admission(Issue::RebuildProfile.into());
        assert_eq!(
            to_value(ActivationFailure::from(blocked))?,
            json!({"status":"blocked", "reason":{"state":"rebuild_profile"}})
        );
        for (issue, status) in [
            (Failure::RecoveryFailed, "recovery_failed"),
            (Failure::StartFailed, "start_failed"),
            (Failure::Frozen, "frozen"),
            (Failure::Stopped, "stopped"),
        ] {
            assert_eq!(
                to_value(ActivationFailure::from(HandoffError::Transition(issue)))?,
                json!({"status":status})
            );
        }
        let run = crate::kernel::state::RunRef::new(94, 0);
        assert_eq!(
            to_value(HandoffResult::RolledBack { run })?,
            json!({"status":"rolled_back", "run":run})
        );
        assert_eq!(
            to_value(HandoffResult::Observing { run })?,
            json!({"status":"observing", "run":run})
        );
        Ok(())
    }

    #[test]
    fn launch_notice_distinguishes_first_start_from_replacement() {
        let effects = NativeEffects {
            private_controller: true,
            network_access: true,
            ..NativeEffects::default()
        };
        let first = notice("candidate", &effects, false);
        assert!(first.contains("selected candidate configuration"));
        assert!(first.contains("no running process"));
        assert!(first.contains("Private controller yes"));
        let switch = notice("candidate", &effects, true);
        assert!(switch.contains("interrupt"));
        assert!(!switch.contains("no running process"));
    }
}
