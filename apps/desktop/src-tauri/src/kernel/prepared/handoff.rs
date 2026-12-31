//! Checked managed restarts. The policy owner supplies fresh intent and
//! authorization. No caller can promote a read-only preview into a restart.
use super::{
    admission::{self, HandoffError, HandoffResult, Lifecycle},
    cold::{preference, LaunchAccess},
    install,
    managed::{Error, Intent, Request},
    native::{self, observe, startup},
    previous::{Origin, Previous},
    providers::{recovery::Binding, Decision},
    AppHandle, Base, CoreState, Delivery, Issue, NativeDraft, PreparedChange, ProviderFile, Uuid,
};
use crate::{
    core_manager::core::{core_process::user_stopped_since, crypto},
    kernel::supervisor::{
        observe::StabilityWindow,
        recovery::{
            managed::{ManagedApplying, ManagedCandidate, ManagedRun, Pending},
            Failure, Rollback, SessionHost as _,
        },
        retry::FallbackCheck,
        ProcessOwner, Supervisor,
    },
};
use std::{io, sync::Arc};
use tauri::Manager as _;
use zephyr_kernel::recovery::{Journal, Resume};
use zephyr_kernel_install::{plans::AdmissionTicket, recovery::Store};

enum Source {
    Profile {
        request: Arc<Request>,
        files: Vec<ProviderFile>,
    },
    Bundled {
        request: Arc<Request>,
        files: Vec<ProviderFile>,
        text: Arc<crate::kernel::state::AcceptedText>,
    },
    #[cfg(target_os = "linux")]
    Routed(zephyr_kernel::recovery::Snapshot),
}

impl Source {
    fn input(&self) -> Option<(&Request, &[ProviderFile])> {
        match self {
            Self::Profile { request, files } | Self::Bundled { request, files, .. } => {
                Some((request, files))
            }
            #[cfg(target_os = "linux")]
            Self::Routed(_) => None,
        }
    }
}

pub(super) struct ManagedPlan {
    ticket: AdmissionTicket<PreparedChange, NativeDraft>,
    base: Base,
    source: Source,
    binding: Binding,
    accepted_stale: bool,
    candidate: ManagedCandidate,
}

impl ManagedPlan {
    pub(super) fn identity(&self) -> &zephyr_kernel::BuildIdentity {
        &self.binding.build
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn target(&self) -> zephyr_kernel::KernelKind {
        self.binding.build.kind
    }

    /// On a blocking worker after consent. Bind the unmodified source and
    /// the checked delivery without extending the plan's expiration.
    pub fn prepare(
        app: &AppHandle,
        id: Uuid,
        admission: super::Admission,
        source_text: Option<Arc<crate::kernel::state::AcceptedText>>,
        accepted_stale: bool,
    ) -> Result<Self, Error> {
        let (change, ticket) = admission.claim.split();
        let base = change.base;
        let instance = base
            .instance
            .checked_add(if base.run.is_some() { 2 } else { 1 })
            .ok_or(Issue::Stale)?;
        let owner = ProcessOwner {
            operation: id.as_u64_pair().0,
            ..ProcessOwner::primary(instance)
        };
        let key = crypto::kernel_snapshot_key().ok_or(Issue::Recovery)?;
        #[cfg(target_os = "linux")]
        if let Delivery::Reselect(plan) = change.delivery {
            admission::eligible(app, false)?;
            if source_text.is_some() || accepted_stale || !admission.files.is_empty() {
                return Err(Issue::Stale.into());
            }
            let candidate = ManagedCandidate::from_pending(
                &plan.original,
                Pending::Routed(plan.candidate),
                &key,
                owner,
                plan.binding.clone(),
            )
            .map_err(|_check| Issue::Check)?;
            ticket.check().map_err(Issue::from)?;
            return Ok(Self {
                ticket,
                base,
                source: Source::Routed(plan.snapshot),
                binding: plan.binding,
                accepted_stale,
                candidate,
            });
        }
        let text = source_text.ok_or(Issue::RebuildProfile)?;
        let original = text
            .profile
            .as_ref()
            .ok_or(Issue::RebuildProfile)?
            .original
            .as_bytes();
        let (request, pending) = match change.delivery {
            Delivery::Managed {
                request,
                decision: Decision::CheckPassed(checked),
            } => (request, Pending::Clash(checked)),
            #[cfg(target_os = "linux")]
            Delivery::Routed { request, candidate } => (request, Pending::Routed(candidate)),
            #[cfg(target_os = "linux")]
            Delivery::Reselect(_) => return Err(Issue::CheckOnly.into()),
            Delivery::Native { .. }
            | Delivery::Bundled { .. }
            | Delivery::Managed {
                decision: Decision::Retain(_),
                ..
            } => return Err(Issue::CheckOnly.into()),
        };
        let mut binding = match &pending {
            Pending::Clash(checked) => checked.binding(
                request.source_revision,
                request.selection_revision,
                request.sequence,
            ),
            #[cfg(target_os = "linux")]
            Pending::Routed(candidate) => Binding {
                elevated: false,
                profile: request.profile.clone(),
                build: Box::new(candidate.receipt().identity().clone()),
                scope: candidate.document().source_revision(),
                host_revision: None,
                preference: None,
                activation: None,
                device: None,
                source_revision: request.source_revision,
                selection_revision: request.selection_revision,
                intent_revision: request.sequence,
            },
        };
        admission::request(app, &request)?;
        binding.host_revision = super::cold::revision(app, &request);
        binding.preference = request.preference;
        binding.activation.clone_from(&request.activation);
        if binding.build.kind != request.target
            || binding.elevated != request.input.launch.elevated
            || binding.profile != request.profile
            || binding.host_revision.is_none()
            || binding.host_revision != request.host_revision
        {
            return Err(Issue::Stale.into());
        }
        let candidate =
            ManagedCandidate::from_pending(original, pending, &key, owner, binding.clone())
                .map_err(|_check| Issue::Check)?;
        ticket.check().map_err(Issue::from)?;
        let source = if request.intent == Intent::Restart
            || matches!(
                request.input.selections,
                super::providers::Selections::Profile(_)
            ) {
            let refresh = request.intent == Intent::Restart;
            if base.run.is_some() != (request.activation.is_some() || refresh)
                || (refresh && request.activation.is_some())
                || request.preference.is_some()
                || accepted_stale
            {
                return Err(Issue::Stale.into());
            }
            Source::Profile {
                request,
                files: admission.files,
            }
        } else {
            Source::Bundled {
                request,
                files: admission.files,
                text,
            }
        };
        Ok(Self {
            ticket,
            base,
            source,
            binding,
            accepted_stale,
            candidate,
        })
    }

    pub(super) fn access(&self, app: &AppHandle) -> Result<LaunchAccess, Issue> {
        let access = LaunchAccess::prepare(app, &self.binding, &|| self.ticket.check().is_ok());
        self.ticket.check().map_err(Issue::from)?;
        access.map_err(|_denied| Issue::Privilege)
    }

    fn enter(
        self,
        app: &AppHandle,
        store: &mut Store,
        prior: Previous<'_>,
        authorize: &dyn Fn(&Binding) -> io::Result<()>,
    ) -> Result<(Lifecycle, ManagedApplying), Error> {
        let Self {
            ticket,
            base,
            source,
            binding,
            accepted_stale,
            candidate,
        } = self;
        ticket.check().map_err(Issue::from)?;
        base.require(Base::read(app)?)?;
        let previous = prior.snapshot;
        let journal = if previous.is_some() {
            store.read()
        } else {
            store.reconcile_stop()
        }
        .map_err(|_disk| Issue::Recovery)?;
        if let Source::Profile { .. } = &source {
            if base.run.is_some()
                && (journal.resume() != Resume::Normal
                    || prior.check.source.map(|source| source.snapshot) != previous)
            {
                return Err(Issue::Stale.into());
            }
        }
        #[cfg(target_os = "linux")]
        if let Source::Routed(snapshot) = &source {
            if previous != Some(*snapshot) || journal.resume() != Resume::Normal {
                return Err(Issue::Stale.into());
            }
        }
        let mut reserved = Some(
            candidate
                .reserve(store, &journal, previous, prior.sealed)
                .and_then(|pending| pending.preflight(store, &prior.check, accepted_stale))
                .map_err(|_disk| Issue::Recovery)?,
        );
        let result = (|| {
            let lifecycle = tokio::runtime::Handle::current().block_on(Lifecycle::acquire(app))?;
            authorize(&binding).map_err(|_denied| Issue::Privilege)?;
            prior.origin.reconfirm()?;
            let applying = lifecycle.with_config(|| {
                if let Some((request, files)) = source.input() {
                    if matches!(source, Source::Profile { .. }) {
                        super::profile::confirm(app, request)?;
                    } else {
                        super::cold::confirm_switch(app, request)?;
                    }
                    ProviderFile::confirm_batch(files, &request.home)
                        .map_err(|_file| Issue::Stale)?;
                }
                let slot = app.state::<CoreState>();
                let state = slot.0.lock().map_err(|_lock| Issue::Unavailable)?;
                if let Source::Bundled { text, .. } = &source {
                    if !state
                        .profile_input()
                        .is_some_and(|live| Arc::ptr_eq(&live, text))
                    {
                        return Err(Issue::Stale.into());
                    }
                }
                if prior.origin.current(&state)? != previous {
                    return Err(Issue::Stale.into());
                }
                let retiring = state
                    .process()
                    .and_then(crate::kernel::supervisor::ManagedChild::identity);
                drop(state);
                ticket.admit().map_err(Issue::from)?;
                reserved
                    .take()
                    .ok_or(Issue::Stale)?
                    .begin(store, retiring, accepted_stale)
                    .map_err(|error| {
                        let kind = error.kind();
                        let issue = if kind == io::ErrorKind::AddrInUse {
                            Issue::Occupied
                        } else if kind == io::ErrorKind::InvalidData {
                            Issue::Stale
                        } else if kind == io::ErrorKind::Interrupted {
                            Issue::Cancelled
                        } else {
                            Issue::Recovery
                        };
                        Error::from(issue)
                    })
            })?;
            Ok((lifecycle, applying))
        })();
        if let Some(unused) = reserved {
            unused.cancel(store).map_err(|_disk| Issue::Recovery)?;
        }
        result
    }

    /// Confirm the already prepared host state under the file
    /// lock. Authorization runs outside that lock. A new source or intent
    /// invalidates this operation even if the active process did not change.
    pub(super) fn run(
        self,
        app: &AppHandle,
        access: LaunchAccess,
    ) -> Result<HandoffResult, HandoffError> {
        if !startup::can_enter(app) {
            return Err(Failure::Frozen.into());
        }
        let supervisor = Supervisor::installed().map_err(|_missing| Failure::Frozen)?;
        let home = install::root(app).map_err(|_root| Failure::Frozen)?;
        let key = crypto::kernel_snapshot_key().ok_or(Failure::Frozen)?;
        let base = self.base;
        let state = app.state::<CoreState>();
        let stopping = || user_stopped_since(base.stop_epoch);
        let proposed = self.binding.clone();
        let request = match &self.source {
            Source::Bundled { request, .. } | Source::Profile { request, .. } => {
                Some(Arc::clone(request))
            }
            #[cfg(target_os = "linux")]
            Source::Routed(_) => None,
        };
        let authorize = Arc::clone(&access.policy.authorize);
        let allowed = |binding: &Binding| {
            if binding != &proposed {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            match &request {
                Some(plan) => admission::request(app, plan).map(|_| ()),
                None => admission::eligible(app, false),
            }
            .map_err(|_guard| io::ErrorKind::PermissionDenied)?;
            authorize(binding)
        };
        let (origin, sealed) = Origin::prepare(app, base, &home, &key)
            .map_err(|issue| HandoffError::Admission(issue.into()))?;
        if let Some((request, _)) = self.source.input() {
            if request.intent == Intent::Restart || matches!(self.source, Source::Bundled { .. }) {
                origin
                    .require_selections(request)
                    .map_err(|issue| HandoffError::Admission(issue.into()))?;
            }
        }
        let mut store = Store::acquire(&home).map_err(|_disk| Failure::Frozen)?;
        let journal_before = store.read().map_err(|_disk| Failure::Frozen)?;
        let (mut host, fallback) =
            origin.capture::<ManagedRun>(&state.0, &stopping, &allowed, &journal_before)?;
        let (lifecycle, mut applying) = self
            .enter(
                app,
                &mut store,
                Previous {
                    origin: &origin,
                    snapshot: host.snapshot(),
                    sealed,
                    check: FallbackCheck {
                        key: &key,
                        root: &home,
                        source: fallback.as_deref(),
                        authorize: &|old| native::authorize(app, old),
                    },
                },
                &allowed,
            )
            .map_err(HandoffError::Admission)?;
        startup::handoff(app);
        let change = applying.change();
        super::diagnostics::admitted(app, change);
        let standby = applying.take_standby();
        let started = applying.launch_committing(
            &mut store,
            supervisor,
            &mut host,
            |binding| crate::kernel::guard::ensure(app, binding.elevated).map_err(io::Error::other),
            |verified| access.verified(app, &lifecycle, verified),
        );
        if let Ok(live) = started {
            let run = live.owner.run;
            if let Some(window) = StabilityWindow::managed(&live).filter(|_| {
                host.publish_replacing(live, access.policy, fallback)
                    .is_ok()
            }) {
                drop(store);
                drop(lifecycle);
                observe::schedule(app.clone(), window, base.stop_epoch, standby);
                return Ok(HandoffResult::Observing { run });
            }
        }
        let journal = store.read().map_err(|_disk| Failure::Frozen)?;
        let transition = journal
            .active()
            .filter(|t| t.change == change)
            .ok_or(Failure::Frozen)?;
        if host.stopping() || journal.resume() == Resume::Stopped {
            if journal.resume() != Resume::Stopped {
                store
                    .update(&journal, Journal::stop)
                    .map_err(|_disk| Failure::Frozen)?;
            }
            host.retire(transition).map_err(|_retire| Failure::Frozen)?;
            return Err(Failure::Stopped.into());
        }
        let owner = ProcessOwner::rollback(change)?;
        super::diagnostics::event(app, change, super::diagnostics::Code::StartFailed);
        let claim = Rollback {
            store: &mut store,
            expected: &journal,
            owner,
            supervisor,
        }
        .claim(&mut host, false)?;
        let restored = native::restore(app, standby, claim, host, || {
            preference::rollback(app, &lifecycle, &proposed)
        })?;
        startup::released(app, &mut store, restored)?;
        drop(store);
        drop(lifecycle);
        Ok(HandoffResult::RolledBack { run: owner.run })
    }
}
