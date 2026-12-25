//! Only a locally reviewed plan may enter the native launch path. A picker
//! approval permits a check, never a launch or a system proxy takeover.
use super::{
    admission::Lifecycle, install, managed, AppHandle, Base, Delivery, Issue, NativeDraft,
    PreparedChange, Previews, Uuid,
};
use crate::{
    core_manager::{
        core::{crypto, tun_manager},
        CoreState,
    },
    kernel::supervisor::{
        native::check_listeners,
        recovery::{NativeApplying, NativeBinding, NativeCandidate},
        ProcessOwner,
    },
};
use std::{collections::BTreeSet, net::SocketAddr, sync::Arc};
use tauri::Manager as _;
use tauri_plugin_dialog::{DialogExt as _, MessageDialogButtons};
use zephyr_kernel::{recovery::Snapshot, NativeEffects, NativeTransport};
use zephyr_kernel_install::{plans::AdmissionTicket, recovery::Store};

type Ticket = AdmissionTicket<PreparedChange, NativeDraft>;

pub struct NativePlan {
    ticket: Ticket,
    base: Base,
    candidate: NativeCandidate,
    sockets: BTreeSet<(SocketAddr, NativeTransport)>,
}

fn notice(effects: &NativeEffects, replacing: bool) -> String {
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
    format!("Run the selected sing-box configuration unchanged?\n\n{interruption}\n\nLoopback listeners {count}\nPrivate controller {controller}\nLocal rule sets {sets}\n\nThe configuration can access the network. Zephyr will keep an encrypted recovery copy. No elevation, managed TUN or automatic system proxy changes. Only continue if you trust these files.")
}

fn eligible(app: &AppHandle) -> Result<(), Issue> {
    if tun_manager::is_tun_mode()
        || tun_manager::is_tun_toggling()
        || !crate::sys_proxy::ownership_absent(app)
    {
        return Err(Issue::Unconfirmed);
    }
    zephyr_kernel_install::check_native_privileges().map_err(|_error| Issue::Privilege)
}

impl NativePlan {
    /// Blocking pool, with no lifecycle or writer guards held. No user input
    /// is accepted as a profile identifier, revision or executable path.
    pub fn prepare(app: &AppHandle, id: Uuid) -> Result<Self, managed::Error> {
        install::developer_access().map_err(|_disabled| Issue::Unavailable)?;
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
        let consent = app
            .dialog()
            .message(notice(view.effects(), base.run.is_some()))
            .title("Zephyr · sing-box")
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
    /// The first managed-to-native handoff needs a separate managed base image.
    fn current(
        app: &AppHandle,
        base: Base,
        sockets: &BTreeSet<(SocketAddr, NativeTransport)>,
    ) -> Result<Option<Snapshot>, Issue> {
        let slot = app.state::<CoreState>();
        let state = slot.0.lock().map_err(|_poison| Issue::Unavailable)?;
        base.require(Base::capture(&state)?)?;
        let active = state.native_session();
        if active.is_some() != base.run.is_some() || state.process().is_some() != active.is_some() {
            return Err(Issue::Unconfirmed);
        }
        let snapshot = active.map(|session| session.snapshot);
        #[cfg(target_os = "linux")]
        let retiring = state
            .process()
            .and_then(crate::kernel::supervisor::ManagedChild::identity);
        #[cfg(not(target_os = "linux"))]
        let retiring = None;
        drop(state);
        check_listeners(sockets, retiring).map_err(|_error| Issue::Occupied)?;
        Ok(snapshot)
    }

    /// On a blocking worker. Never hold the file lock during large writes,
    /// dialogs or verification. A rejected admission leaves the old run live.
    pub fn enter(
        self,
        app: &AppHandle,
        store: &mut Store,
    ) -> Result<(Lifecycle, NativeApplying), managed::Error> {
        let Self {
            ticket,
            base,
            candidate,
            sockets,
        } = self;
        ticket.check().map_err(Issue::from)?;
        let previous = Self::current(app, base, &sockets)?;
        let journal = store.read().map_err(|_error| Issue::Recovery)?;
        let mut pending = Some(
            candidate
                .reserve(store, &journal, previous, None)
                .map_err(|_error| Issue::Recovery)?,
        );
        let result = (|| {
            let lifecycle = tokio::runtime::Handle::current().block_on(Lifecycle::acquire(app))?;
            eligible(app)?;
            if Self::current(app, base, &sockets)? != previous {
                return Err(Issue::Stale.into());
            }
            let applying = lifecycle.with_config(|| {
                base.require(Base::read(app)?)?;
                ticket.admit().map_err(Issue::from)?;
                Ok(pending
                    .take()
                    .ok_or(Issue::Stale)?
                    .begin(store)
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
