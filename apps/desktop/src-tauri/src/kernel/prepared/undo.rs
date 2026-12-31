//! A user undo has its own operation and admission. The old process stays
//! live through confirmation and the full offline self-check. Neither the
//! destination nor the settings to reverse can come from the webview.
use super::{
    admission::{HandoffError, Lifecycle},
    cold,
    diagnostics::Trace,
    install, native,
    previous::Origin,
    providers::recovery::Binding,
    AppHandle, Base, CoreState, Issue, KernelKind, Previews, RunRef,
};
use crate::{
    core_manager::core::{
        core_process::user_stopped_since,
        crypto,
        session::{NativeOwner, RecoveryAccess, RecoveryFallback, RecoverySource},
    },
    kernel::{
        commands::ExpectedRun,
        supervisor::{
            recovery::{Failure, Rollback},
            retry::{FallbackCheck, Standby},
            OwnedPid, ProcessOwner, Supervisor,
        },
    },
};
use std::{path::Path, sync::Arc, time::Instant};
use tauri::Manager as _;
use tauri_plugin_dialog::{DialogExt as _, MessageDialogButtons};
use zephyr_kernel::recovery::{Journal, Snapshot};
use zephyr_kernel_install::{plans::PLAN_TTL, recovery::Store};

pub(super) struct Undo {
    trace: Trace,
    base: Base,
    current: Snapshot,
    fallback: Arc<RecoverySource>,
    reversal: Option<Binding>,
    expires: Instant,
}

enum Destination {
    Previous(Standby),
    Reversing(Box<cold::ReturnToBundled>),
    Managed(Standby, Box<cold::activation::Return>),
}

fn return_policy(
    app: &AppHandle,
    destination: &RecoveryAccess,
    reversal: Option<&Binding>,
) -> Result<bool, Issue> {
    if matches!(destination, RecoveryAccess::Bundled(_)) {
        return super::admission::return_to_bundled(app, reversal);
    }
    super::admission::eligible(app, destination.elevated())?;
    Ok(destination.elevated())
}

impl Undo {
    pub(super) fn prepare(
        app: &AppHandle,
        expected: &ExpectedRun,
        ask: impl FnOnce(String) -> bool,
    ) -> Result<Self, Issue> {
        let trace = Trace::begin_undo(app);
        let result = Self::confirm(app, expected, ask, trace.clone());
        if let Err(issue) = &result {
            trace.blocked(issue);
        }
        result
    }

    fn confirm(
        app: &AppHandle,
        expected: &ExpectedRun,
        ask: impl FnOnce(String) -> bool,
        trace: Trace,
    ) -> Result<Self, Issue> {
        let state = app.state::<CoreState>();
        let core = state.0.lock().map_err(|_lock| Issue::Unavailable)?;
        let base = Base::capture(&core)?;
        let session = core.extension_session().ok_or(Issue::Stale)?;
        if base.run != Some(session.owner.run) || !expected.matches(session.owner.run) {
            return Err(Issue::Stale);
        }
        let current = session.snapshot;
        let sources = session.sources();
        drop(core);
        let Some(RecoveryFallback::Live(fallback)) = sources.fallback else {
            return Err(Issue::Recovery);
        };
        let reversal = match &sources.current.access {
            RecoveryAccess::Managed { binding, .. }
                if binding.preference.is_some()
                    || binding.activation.is_some()
                    || (binding.elevated
                        && binding.selection_revision.is_some()
                        && matches!(fallback.access, RecoveryAccess::Bundled(_))) =>
            {
                let reversible = match &fallback.access {
                    RecoveryAccess::Bundled(_) => true,
                    RecoveryAccess::Managed { binding: old, .. } => {
                        binding.activation.as_ref().is_some_and(|edit| {
                            edit.previous == old.profile
                                && old.committed_host() == Some(edit.previous_host)
                        })
                    }
                    RecoveryAccess::Native(_) => false,
                };
                if !reversible {
                    return Err(Issue::Recovery);
                }
                Some(binding.as_ref().clone())
            }
            RecoveryAccess::Bundled(_)
            | RecoveryAccess::Native(_)
            | RecoveryAccess::Managed { .. } => None,
        };
        let hosted = return_policy(app, &fallback.access, reversal.as_ref())?;
        let (kind, name) = match &fallback.access {
            RecoveryAccess::Bundled(_) => (KernelKind::Mihomo, KernelKind::Mihomo.id()),
            RecoveryAccess::Native(_) => {
                (super::NATIVE, "the previous unchanged native configuration")
            }
            RecoveryAccess::Managed { binding, .. } => {
                (binding.build.kind, binding.build.kind.id())
            }
        };
        trace.undo_target(kind);
        let edit = if reversal
            .as_ref()
            .is_some_and(|binding| binding.activation.is_some())
        {
            "The previously active profile will also be restored."
        } else if reversal
            .as_ref()
            .is_some_and(|binding| binding.preference.is_some())
        {
            "The kernel preference saved by this switch will also be restored."
        } else {
            "Kernel preferences will stay unchanged."
        };
        let expires = Instant::now() + PLAN_TTL;
        let _dialog = Arc::clone(&app.state::<Previews>().picker)
            .try_lock_owned()
            .map_err(|_busy| Issue::Busy)?;
        let routing = if fallback.access.elevated() {
            " The privileged host will restore the previous TUN. Traffic may bypass it while disconnected."
        } else if hosted {
            " This stops device-wide TUN. IPv4, IPv6 and DNS traffic may go directly to the network."
        } else {
            ""
        };
        if !ask(format!("Return to {name}? Zephyr will verify the previous configuration first. Restarting will interrupt current connections. {edit}{routing}")) {
            return Err(Issue::Cancelled);
        }
        base.require(Base::read(app)?)?;
        #[cfg(target_os = "macos")]
        if fallback.access.elevated() {
            super::admission::authorize_host()?;
            base.require(Base::read(app)?)?;
        }
        Ok(Self {
            trace,
            base,
            current,
            fallback,
            reversal,
            expires,
        })
    }

    pub(super) fn prompt(app: &AppHandle, expected: &ExpectedRun) -> Result<Self, Issue> {
        Self::prepare(app, expected, |message| {
            app.dialog()
                .message(message)
                .title("Zephyr")
                .buttons(MessageDialogButtons::OkCancel)
                .blocking_show()
        })
    }

    fn check(&self, app: &AppHandle) -> Result<(), Issue> {
        if Instant::now() >= self.expires {
            return Err(Issue::Expired);
        }
        if !native::startup::can_enter(app) {
            return Err(Issue::Recovery);
        }
        self.base.require(Base::read(app)?)?;
        return_policy(app, &self.fallback.access, self.reversal.as_ref()).map(|_| ())
    }

    fn destination(
        &self,
        app: &AppHandle,
        store: &Store,
        journal: &Journal,
        home: &Path,
        key: &[u8; 32],
    ) -> Result<Destination, Issue> {
        let tx = journal.active().ok_or(Issue::Stale)?;
        let old = self.fallback.snapshot;
        let instance = self.base.instance.checked_add(2).ok_or(Issue::Recovery)?;
        if tx.current() != Some(self.current) || tx.fallback != Some(old) {
            return Err(Issue::Stale);
        }
        let authorize = |binding: &_| native::authorize(app, binding);
        let check = FallbackCheck {
            root: home,
            key,
            source: Some(&self.fallback),
            authorize: &authorize,
        };
        if let Some(binding) = &self.reversal {
            let active = || {
                !user_stopped_since(self.base.stop_epoch)
                    && crate::kernel::supervisor::network::awake_at(self.base.network)
                    && Instant::now() < self.expires
            };
            if let RecoveryAccess::Managed { binding: prior, .. } = &self.fallback.access {
                let projection = cold::activation::Return::prepare(app, binding, prior, &active)
                    .map_err(|_check| Issue::Stale)?;
                let standby = check
                    .prepare_with(
                        store,
                        old,
                        instance,
                        Some(&|saved| projection.confirm(app, saved)),
                    )
                    .map_err(|_check| Issue::Recovery)?;
                return Ok(Destination::Managed(standby, Box::new(projection)));
            }
            let standby = cold::ReturnToBundled::prepare(
                app,
                store,
                key,
                &self.fallback,
                &active,
                binding,
                #[cfg(any(windows, target_os = "macos"))]
                instance,
            )
            .map_err(|_check| Issue::Recovery)?;
            return Ok(Destination::Reversing(Box::new(standby)));
        }
        check
            .prepare(store, old, instance)
            .map(Destination::Previous)
            .map_err(|_check| Issue::Recovery)
    }

    fn admit(
        &self,
        app: &AppHandle,
        origin: &Origin,
        destination: Destination,
    ) -> Result<Standby, Issue> {
        let slot = app.state::<CoreState>();
        let core = slot.0.lock().map_err(|_lock| Issue::Unavailable)?;
        if Instant::now() >= self.expires || origin.current(&core)? != Some(self.current) {
            return Err(Issue::Stale);
        }
        let retiring: OwnedPid = core
            .process()
            .and_then(crate::kernel::supervisor::ManagedChild::identity)
            .ok_or(Issue::Unconfirmed)?;
        drop(core);
        match destination {
            Destination::Reversing(plan) => plan
                .admit(app, self.reversal.as_ref().ok_or(Issue::Stale)?, retiring)
                .map_err(|_check| Issue::Stale),
            Destination::Managed(plan, projection) => {
                plan.confirm_with(
                    Some(retiring),
                    Some(&|saved| projection.confirm(app, saved)),
                )
                .map_err(|_check| Issue::Stale)?;
                Ok(plan)
            }
            Destination::Previous(plan) => {
                plan.confirm(Some(retiring))
                    .map_err(|_check| Issue::Stale)?;
                Ok(plan)
            }
        }
    }

    pub(super) fn run(self, app: &AppHandle) -> Result<RunRef, HandoffError> {
        let result = self.restore(app);
        self.trace.end_undo(&result);
        result
    }

    fn restore(&self, app: &AppHandle) -> Result<RunRef, HandoffError> {
        let blocked = |issue: Issue| HandoffError::Admission(issue.into());
        self.check(app).map_err(blocked)?;
        let supervisor = Supervisor::installed().map_err(|_missing| Failure::Frozen)?;
        let home = install::root(app).map_err(|_paths| Failure::Frozen)?;
        let key = crypto::kernel_snapshot_key().ok_or(Failure::Frozen)?;
        let (origin, _) = Origin::prepare(app, self.base, &home, &key).map_err(blocked)?;
        let mut store = Store::acquire(&home).map_err(|_lock| Failure::Busy)?;
        let journal = store.read().map_err(|_disk| Failure::Frozen)?;
        let plan = self
            .destination(app, &store, &journal, &home, &key)
            .map_err(blocked)?;
        let owner = ProcessOwner {
            operation: self.trace.operation(),
            ..ProcessOwner::primary(self.base.instance.checked_add(2).ok_or(Failure::Frozen)?)
        };
        let slot = app.state::<CoreState>();
        let stopping = || user_stopped_since(self.base.stop_epoch);
        let allowed = |binding: &_| native::authorize(app, binding);
        let host = NativeOwner::capture_for(
            &slot.0,
            self.base.instance,
            &stopping,
            &allowed,
            Some(self.current),
        )
        .map_err(|_owner| Failure::Stale)?;
        let lifecycle = tokio::runtime::Handle::current()
            .block_on(Lifecycle::acquire(app))
            .map_err(blocked)?;
        self.check(app).map_err(blocked)?;
        origin.reconfirm().map_err(blocked)?;
        let (standby, claim) = lifecycle
            .with_config(|| {
                let standby = self.admit(app, &origin, plan)?;
                self.trace.recovering();
                let claim = Rollback {
                    store: &mut store,
                    expected: &journal,
                    owner,
                    supervisor,
                }
                .undo(self.current, &stopping);
                Ok((standby, claim))
            })
            .map_err(HandoffError::Admission)?;
        let restored = native::restore(app, Some(standby), claim?, host, || {
            if let Some(binding) = &self.reversal {
                cold::preference::rollback(app, &lifecycle, binding)?;
            }
            Ok(())
        })?;
        native::startup::released(app, &mut store, restored)?;
        drop(store);
        drop(lifecycle);
        Ok(owner.run)
    }
}
