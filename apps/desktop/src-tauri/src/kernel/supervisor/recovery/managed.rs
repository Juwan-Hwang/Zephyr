//! Managed launch and rollback use the same durable handoff as native runs.
//! A checked delivery is consumed once. Only an authenticated snapshot can
//! supply a replacement, with a fresh build probe and an offline self-check.
use super::{
    Applying, Candidate, Failure, ProcessOwner, ProcessRole, Rollback, RunRef, SessionHost,
    Snapshot, Store, Supervisor, VerifiedBuild,
};
#[cfg(target_os = "linux")]
use crate::kernel::supervisor::routed;
use crate::kernel::{
    providers::{
        self,
        recovery::{Binding, Delivery, Saved},
        Effective,
    },
    supervisor::{native::check_listeners, ManagedChild, OwnedPid},
};
use std::{collections::BTreeSet, io, net::SocketAddr, sync::Arc, time::Duration};
#[cfg(target_os = "linux")]
use zephyr_kernel::control::{Fact, ProxyEndpoint};
use zephyr_kernel::{control::RuntimeFacts, managed::AuditedConfig, NativeTransport};

pub enum Protocol {
    Clash {
        audited: Arc<AuditedConfig>,
        effective: Arc<Effective>,
    },
    #[cfg(target_os = "linux")]
    Routed(Arc<zephyr_kernel::xray::render::Audited>),
}

pub struct ManagedRun {
    pub started_at: std::time::Instant,
    pub child: ManagedChild,
    pub owner: ProcessOwner,
    pub snapshot: Snapshot,
    pub binding: Binding,
    pub receipt: Arc<zephyr_kernel_install::BuildReceipt>,
    pub protocol: Protocol,
    pub facts: RuntimeFacts,
}

pub enum Pending {
    Clash(Box<providers::Candidate>),
    #[cfg(target_os = "linux")]
    Routed(Box<routed::Candidate>),
}

pub type ManagedCandidate = Candidate<Binding, Pending>;
pub type ManagedApplying = Applying<Binding, Pending>;

type Sockets = BTreeSet<(SocketAddr, NativeTransport)>;

fn sockets(config: &AuditedConfig, elevated: bool) -> io::Result<Sockets> {
    if elevated {
        let plan = providers::hosted_tun(config).ok_or(io::ErrorKind::PermissionDenied)?;
        return Ok([(plan.controller, NativeTransport::Tcp)].into());
    }
    config
        .loopback_bindings()
        .ok_or_else(|| io::ErrorKind::Unsupported.into())
}

impl Delivery {
    pub(in crate::kernel::supervisor) fn sockets(&self, elevated: bool) -> io::Result<Sockets> {
        match self {
            Self::Clash(delivery) => sockets(&delivery.audited, elevated),
            #[cfg(target_os = "linux")]
            Self::Routed(candidate) => Ok(candidate.bindings()),
        }
    }
    pub(in crate::kernel::supervisor) fn verify_policy(&self) -> io::Result<()> {
        match self {
            Self::Clash(delivery) => delivery.checked.verify_cache_policy(),
            #[cfg(target_os = "linux")]
            Self::Routed(candidate) => candidate.check_endpoint(),
        }
    }
    pub(in crate::kernel::supervisor) fn verify_for_admission(
        &mut self,
    ) -> io::Result<zephyr_kernel_install::LaunchCheck> {
        match self {
            Self::Clash(delivery) => delivery.checked.verify_for_admission(),
            #[cfg(target_os = "linux")]
            Self::Routed(candidate) => candidate.receipt_mut()?.verify_for_admission(),
        }
    }
}

impl Pending {
    fn into_delivery(self) -> Delivery {
        match self {
            Self::Clash(candidate) => candidate.into_delivery(),
            #[cfg(target_os = "linux")]
            Self::Routed(candidate) => Delivery::Routed(candidate),
        }
    }
    fn confirm(
        &self,
        accepted_stale: bool,
        retiring: Option<OwnedPid>,
        elevated: bool,
    ) -> io::Result<()> {
        let bindings = match self {
            Self::Clash(candidate) => {
                candidate
                    .checked(accepted_stale)
                    .map_err(|_issue| io::ErrorKind::InvalidData)?
                    .verify_cache_policy()?;
                sockets(candidate.audited(), elevated)?
            }
            #[cfg(target_os = "linux")]
            Self::Routed(candidate) => {
                candidate.check_endpoint()?;
                candidate.bindings()
            }
        };
        check_listeners(&bindings, retiring)
    }
}

impl ManagedCandidate {
    /// Seal on the blocking pool, before admission. The caller retains the
    /// plan's cancellation, source and dependency guards through admission.
    #[cfg(test)]
    pub fn prepare(
        original: &[u8],
        checked: providers::Candidate,
        key: &[u8; 32],
        owner: ProcessOwner,
        binding: Binding,
    ) -> io::Result<Self> {
        Self::from_pending(
            original,
            Pending::Clash(Box::new(checked)),
            key,
            owner,
            binding,
        )
    }

    pub(crate) fn from_pending(
        original: &[u8],
        pending: Pending,
        key: &[u8; 32],
        owner: ProcessOwner,
        binding: Binding,
    ) -> io::Result<Self> {
        Self::prepare_with(
            owner,
            binding,
            pending,
            |metadata, candidate, id| match candidate {
                Pending::Clash(clash) => {
                    sockets(clash.audited(), metadata.elevated)?;
                    clash.seal(original, metadata, key, id)
                }
                #[cfg(target_os = "linux")]
                Pending::Routed(routed) => routed.seal(original, metadata, key, id),
            },
        )
    }
}

impl super::Reservation<Binding, Pending> {
    pub(crate) fn preflight(
        self,
        store: &mut Store,
        check: &super::FallbackCheck<'_>,
        accepted_stale: bool,
    ) -> io::Result<super::Ready<Binding, Pending>> {
        let ready = self.preflight_with(store, check, |candidate| match candidate {
            Pending::Clash(clash) => clash
                .checked_mut(accepted_stale)
                .map_err(|_stale| io::Error::from(io::ErrorKind::InvalidData))?
                .verify_for_admission()
                .map(Some),
            #[cfg(target_os = "linux")]
            Pending::Routed(routed) => routed.receipt_mut()?.verify_for_admission().map(Some),
        })?;
        #[cfg(any(windows, target_os = "macos"))]
        let ready = {
            let mut staged = ready;
            if staged.pending.binding.elevated {
                let Pending::Clash(clash) = &staged.pending.checked;
                let prepared = clash
                    .checked(accepted_stale)
                    .map_err(|_stale| io::Error::from(io::ErrorKind::InvalidData))
                    .and_then(|receipt| {
                        super::super::privileged::Hosted::prepare(
                            receipt,
                            clash.audited(),
                            staged.pending.owner.run.instance,
                        )
                    });
                match prepared {
                    Ok(host) => staged.files.host = Some(host),
                    Err(error) => {
                        staged.cancel(store)?;
                        return Err(error);
                    }
                }
            }
            staged
        };
        Ok(ready)
    }
}

impl super::Ready<Binding, Pending> {
    /// Only a verified handle for the process being replaced may excuse
    /// an occupied endpoint. Check again after the process has retired.
    pub fn begin(
        self,
        store: &mut Store,
        retiring: Option<OwnedPid>,
        accepted_stale: bool,
    ) -> io::Result<ManagedApplying> {
        let ready =
            self.pending
                .checked
                .confirm(accepted_stale, retiring, self.pending.binding.elevated);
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
        self.launch_committing(store, supervisor, host, |_| Ok(()), |_| Ok(()))
    }

    /// A failed save leaves the journal in Applying. Never publish or mark
    /// Observing until the host has committed the exact verified delivery.
    pub(crate) fn launch_committing(
        self,
        store: &mut Store,
        supervisor: &Supervisor,
        host: &mut impl SessionHost<Binding, ManagedRun>,
        protect: impl FnOnce(&Binding) -> io::Result<()>,
        commit: impl FnOnce(&Binding) -> io::Result<()>,
    ) -> io::Result<ManagedRun> {
        #[cfg(any(windows, target_os = "macos"))]
        let (applying, prepared) = {
            let mut transaction = self;
            let prepared = transaction.host.take();
            (transaction, prepared)
        };
        #[cfg(not(any(windows, target_os = "macos")))]
        let applying = self;
        applying.launch_with(
            store,
            host,
            protect,
            |candidate, binding, owner, snapshot, _store, lifecycle| {
                let live = supervisor.start_managed(
                    candidate.into_delivery(),
                    #[cfg(any(windows, target_os = "macos"))]
                    prepared,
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
            // This legacy direct replay carries no pre-retirement authorization.
            let live = supervisor.start_managed(
                delivery,
                #[cfg(any(windows, target_os = "macos"))]
                None,
                binding,
                owner,
                snapshot,
                lifecycle,
            )?;
            Ok((live.snapshot, live))
        })
    }
}

impl Supervisor {
    pub(in crate::kernel::supervisor) fn start_managed(
        &self,
        delivery: Delivery,
        #[cfg(any(windows, target_os = "macos"))] prepared: Option<
            super::super::privileged::Hosted,
        >,
        binding: Binding,
        owner: ProcessOwner,
        snapshot: Snapshot,
        host: &mut impl SessionHost<Binding, ManagedRun>,
    ) -> io::Result<ManagedRun> {
        if owner.role != ProcessRole::Primary
            || owner.run != RunRef::new(snapshot.run.instance, 0)
            || owner.run.durable().ok() != Some(snapshot.run)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        #[cfg(any(windows, target_os = "macos"))]
        if binding.elevated != prepared.is_some() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        check_listeners(&delivery.sockets(binding.elevated)?, None)?;
        delivery.verify_policy()?;
        host.authorize(&binding)?;
        if host.stopping() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let started_at = std::time::Instant::now();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let runtime = tokio::runtime::Handle::current();
        let (child, receipt, protocol, facts) = match delivery {
            Delivery::Clash(clash) => {
                if binding.profile != clash.audited.profile_id()
                    || binding.build.as_ref() != clash.checked.identity()
                {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                let receipt = clash.checked.receipt();
                #[cfg(any(windows, target_os = "macos"))]
                let opening = prepared
                    .as_ref()
                    .map(|_| {
                        let plan = providers::hosted_tun(&clash.audited)
                            .ok_or(io::ErrorKind::PermissionDenied)?;
                        super::super::tun::changes::opening(plan)
                    })
                    .transpose()?;
                #[cfg(any(windows, target_os = "macos"))]
                let child = match prepared {
                    Some(hosted) => hosted.start(self, clash.checked, &clash.audited, owner)?,
                    None => self.monitored(clash.checked, owner)?,
                };
                #[cfg(not(any(windows, target_os = "macos")))]
                let child = self.monitored(clash.checked, owner)?;
                let facts = runtime
                    .block_on(child.confirm_managed(owner, Arc::clone(&clash.audited), deadline))
                    .ok_or(io::ErrorKind::TimedOut)?;
                #[cfg(any(windows, target_os = "macos"))]
                if let Some(pending) = opening {
                    pending.opened(&child)?;
                }
                let protocol = Protocol::Clash {
                    audited: clash.audited,
                    effective: clash.effective,
                };
                (child, receipt, protocol, facts)
            }
            #[cfg(target_os = "linux")]
            Delivery::Routed(candidate) => {
                use crate::core_manager::core::core_process::{
                    user_stop_count, user_stopped_since,
                };
                let epoch = user_stop_count();
                if binding.build.as_ref() != candidate.receipt().identity()
                    || binding.scope != candidate.document().source_revision()
                    || host.stopping()
                {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                let receipt = candidate.receipt().receipt();
                let document = candidate.audit();
                let child = runtime
                    .block_on(
                        candidate.start(self, owner, deadline, &|| !user_stopped_since(epoch)),
                    )
                    .map_err(|_failure| io::ErrorKind::ConnectionAborted)?;
                let facts = RuntimeFacts {
                    endpoint: Fact::Observed(Some(ProxyEndpoint::socks5h(document.mixed()))),
                    ..RuntimeFacts::UNKNOWN
                };
                (child, receipt, Protocol::Routed(document), facts)
            }
        };
        let live = ManagedRun {
            started_at,
            child,
            owner,
            snapshot,
            binding,
            receipt: Arc::new(receipt),
            protocol,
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
    #[cfg(all(test, target_os = "linux"))]
    pub(in crate::kernel::supervisor) fn clash(&self) -> (&Arc<AuditedConfig>, &Arc<Effective>) {
        let Protocol::Clash { audited, effective } = &self.protocol else {
            panic!("expected a managed Clash session")
        };
        (audited, effective)
    }

    #[must_use]
    pub fn current(&self) -> bool {
        self.owner.run.durable().ok() == Some(self.snapshot.run)
            && match &self.protocol {
                Protocol::Clash { audited, .. } => self.child.managed_current(self.owner, audited),
                #[cfg(target_os = "linux")]
                Protocol::Routed(document) => self.child.routed_current(self.owner, document),
            }
    }
}
