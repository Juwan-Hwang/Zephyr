//! Managed launch and rollback use the same durable handoff as native runs.
//! A checked delivery is consumed once. Only an authenticated snapshot can
//! supply a replacement, with a fresh build probe and an offline self-check.
use super::{
    Applying, Candidate, Failure, ProcessOwner, ProcessRole, Rollback, RunRef, SessionHost,
    Snapshot, Store, Supervisor, VerifiedBuild,
};
use crate::kernel::{
    providers::{
        self,
        recovery::{Binding, Delivery, Saved},
        Effective,
    },
    supervisor::{native::check_listeners, ManagedChild, OwnedPid},
};
use std::{io, sync::Arc, time::Duration};
use zephyr_kernel::{control::RuntimeFacts, managed::AuditedConfig};

pub struct ManagedRun {
    pub started_at: std::time::Instant,
    pub child: ManagedChild,
    pub owner: ProcessOwner,
    pub snapshot: Snapshot,
    pub binding: Binding,
    pub receipt: Arc<zephyr_kernel_install::BuildReceipt>,
    pub audited: Arc<AuditedConfig>,
    pub effective: Arc<Effective>,
    pub facts: RuntimeFacts,
}

pub type ManagedCandidate = Candidate<Binding, providers::Candidate>;
pub type ManagedApplying = Applying<Binding, providers::Candidate>;

fn local(config: &AuditedConfig, retiring: Option<OwnedPid>) -> io::Result<()> {
    let required = config
        .loopback_bindings()
        .ok_or(io::ErrorKind::Unsupported)?;
    check_listeners(&required, retiring)
}

impl ManagedCandidate {
    /// Seal on the blocking pool, before admission. The caller retains the
    /// plan's cancellation, source and dependency guards through admission.
    pub fn prepare(
        original: &[u8],
        checked: providers::Candidate,
        key: &[u8; 32],
        owner: ProcessOwner,
        binding: Binding,
    ) -> io::Result<Self> {
        if checked.audited().loopback_bindings().is_none() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        Self::prepare_with(owner, binding, checked, |metadata, candidate, id| {
            candidate.seal(original, metadata, key, id)
        })
    }
}

impl super::Reservation<Binding, providers::Candidate> {
    pub(crate) fn preflight(
        self,
        store: &mut Store,
        check: &super::FallbackCheck<'_>,
        accepted_stale: bool,
    ) -> io::Result<super::Ready<Binding, providers::Candidate>> {
        self.preflight_with(store, check, |candidate| {
            candidate
                .checked_mut(accepted_stale)
                .map_err(|_stale| io::ErrorKind::InvalidData.into())
        })
    }
}

impl super::Ready<Binding, providers::Candidate> {
    /// Only a verified handle for the process being replaced may excuse
    /// an occupied endpoint. Check again after the process has retired.
    pub fn begin(
        self,
        store: &mut Store,
        retiring: Option<OwnedPid>,
        accepted_stale: bool,
    ) -> io::Result<ManagedApplying> {
        let ready = self
            .pending
            .checked
            .checked(accepted_stale)
            .map_err(|_stale| io::Error::from(io::ErrorKind::InvalidData))
            .and_then(zephyr_kernel_install::CheckedConfig::verify_cache_policy)
            .and_then(|_| local(self.pending.checked.audited(), retiring));
        if let Err(issue) = ready {
            self.cancel(store)?;
            return Err(issue);
        }
        self.apply(store, retiring)
    }
}

impl ManagedApplying {
    #[cfg(test)]
    pub fn launch(
        self,
        store: &mut Store,
        supervisor: &Supervisor,
        host: &mut impl SessionHost<Binding, ManagedRun>,
    ) -> io::Result<ManagedRun> {
        self.launch_committing(store, supervisor, host, |_| Ok(()))
    }

    /// A failed save leaves the journal in Applying. Never publish or mark
    /// Observing until the host has committed the exact verified delivery.
    pub(crate) fn launch_committing(
        self,
        store: &mut Store,
        supervisor: &Supervisor,
        host: &mut impl SessionHost<Binding, ManagedRun>,
        commit: impl FnOnce(&Binding) -> io::Result<()>,
    ) -> io::Result<ManagedRun> {
        self.launch_with(
            store,
            host,
            |candidate, binding, owner, snapshot, lifecycle| {
                let live = supervisor.start_managed(
                    candidate.into_delivery(),
                    binding,
                    owner,
                    snapshot,
                    lifecycle,
                )?;
                if lifecycle.stopping() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                commit(&live.binding)?;
                if !live.current() {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                Ok(live)
            },
        )
    }
}

impl Rollback<'_, '_> {
    /// Resolve the exact previous installation under the host's policy.
    /// Replay checks the complete sealed build identity before executing it.
    pub fn managed(
        self,
        key: &[u8; 32],
        resolve: impl FnOnce(&Binding) -> io::Result<VerifiedBuild>,
        host: &mut impl SessionHost<Binding, ManagedRun>,
        crash_loop: bool,
    ) -> Result<ManagedRun, Failure> {
        self.claim(host, crash_loop)?
            .execute_managed(key, resolve, host)
    }
}

impl super::ClaimedRollback<'_> {
    pub(crate) fn execute_managed(
        self,
        key: &[u8; 32],
        resolve: impl FnOnce(&Binding) -> io::Result<VerifiedBuild>,
        host: &mut impl SessionHost<Binding, ManagedRun>,
    ) -> Result<ManagedRun, Failure> {
        self.execute_with(host, |store, supervisor, owner, snapshot, lifecycle| {
            let saved = Saved::open(store, key, snapshot.id)?;
            let binding = saved.binding().clone();
            lifecycle.authorize(&binding)?;
            let build = resolve(&binding)?;
            let delivery = saved.replay(build, &binding, &|| {
                !lifecycle.stopping() && matches!(store.stop_requested(), Ok(false))
            })?;
            if store.stop_requested()? {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let live = supervisor.start_managed(delivery, binding, owner, snapshot, lifecycle)?;
            Ok((live.snapshot, live))
        })
    }
}

impl Supervisor {
    pub(in crate::kernel::supervisor) fn start_managed(
        &self,
        delivery: Delivery,
        binding: Binding,
        owner: ProcessOwner,
        snapshot: Snapshot,
        host: &mut impl SessionHost<Binding, ManagedRun>,
    ) -> io::Result<ManagedRun> {
        if owner.role != ProcessRole::Primary
            || owner.run != RunRef::new(snapshot.run.instance, 0)
            || owner.run.durable().ok() != Some(snapshot.run)
            || binding.profile != delivery.audited.profile_id()
            || binding.build.as_ref() != delivery.checked.identity()
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        local(&delivery.audited, None)?;
        host.authorize(&binding)?;
        if host.stopping() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let receipt = Arc::new(delivery.checked.receipt());
        let child = self.monitored(delivery.checked, owner)?;
        let started_at = std::time::Instant::now();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let facts = tokio::runtime::Handle::current()
            .block_on(child.confirm_managed(owner, Arc::clone(&delivery.audited), deadline))
            .ok_or(io::ErrorKind::TimedOut)?;
        let live = ManagedRun {
            started_at,
            child,
            owner,
            snapshot,
            binding,
            receipt,
            audited: delivery.audited,
            effective: delivery.effective,
            facts,
        };
        host.authorize(&live.binding)?;
        if host.stopping() || !live.current() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        host.commit(&live)?;
        if !live.current() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(live)
    }
}

impl ManagedRun {
    #[must_use]
    pub fn current(&self) -> bool {
        self.owner.run.durable().ok() == Some(self.snapshot.run)
            && self.child.managed_current(self.owner, &self.audited)
    }
}
