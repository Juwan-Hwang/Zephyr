//! A live managed session may have changed its selectors or entered a
//! temporary mode since publication. Only replace a reproducible delivery.
use super::{network, ManagedChild, PrimaryPeer, ProcessOwner};
use crate::{
    core_manager::{
        core::session::{ManagedAccess, Mode},
        CoreData,
    },
    kernel::{
        control::ready,
        providers::{recovery::Binding, Selections},
    },
};
use std::sync::Arc;
use tokio::time::{timeout_at, Instant};
use zephyr_kernel::{
    managed::{AuditedConfig, VerifiedSelection},
    recovery::Snapshot,
    ClashRequest,
};

enum Receipt {
    Clash(Arc<AuditedConfig>),
    #[cfg(target_os = "linux")]
    Routed(Arc<zephyr_kernel::xray::render::Audited>),
}

pub(crate) struct Capture {
    owner: ProcessOwner,
    snapshot: Snapshot,
    peer: PrimaryPeer,
    network: u64,
    config: Receipt,
    access: ManagedAccess,
    binding: Binding,
}

impl Capture {
    pub(crate) fn read(core: &CoreData, network: u64) -> Option<Self> {
        let session = core.extension_session()?;
        let (binding, access, config) = match &session.mode {
            Mode::Managed {
                binding,
                access,
                audited,
                ..
            } => (binding, access, Receipt::Clash(Arc::clone(audited))),
            #[cfg(target_os = "linux")]
            Mode::Routed {
                binding,
                access,
                document,
                ..
            } => (binding, access, Receipt::Routed(Arc::clone(document))),
            Mode::Native { .. } => return None,
        };
        let capture = Self {
            owner: session.owner,
            snapshot: session.snapshot,
            peer: core.process()?.primary_peer(session.owner.run),
            network,
            config,
            access: access.clone(),
            binding: binding.clone(),
        };
        capture.current(core).then_some(capture)
    }

    fn live(&self) -> bool {
        network::awake_at(self.network)
            && self
                .peer
                .process
                .upgrade()
                .is_some_and(|child| match &self.config {
                    Receipt::Clash(config) => {
                        ManagedChild(child).managed_current(self.owner, config)
                    }
                    #[cfg(target_os = "linux")]
                    Receipt::Routed(document) => {
                        ManagedChild(child).routed_current(self.owner, document)
                    }
                })
    }

    /// Short commit check. Never run authorization or HTTP under the state lock.
    pub(crate) fn current(&self, core: &CoreData) -> bool {
        let Some(session) = core.extension_session() else {
            return false;
        };
        let (binding, access) = match (&session.mode, &self.config) {
            (
                Mode::Managed {
                    binding,
                    access,
                    audited,
                    ..
                },
                Receipt::Clash(expected),
            ) if Arc::ptr_eq(audited, expected) => (binding, access),
            #[cfg(target_os = "linux")]
            (
                Mode::Routed {
                    binding,
                    access,
                    document,
                    ..
                },
                Receipt::Routed(expected),
            ) if Arc::ptr_eq(document, expected) => (binding, access),
            _ => return false,
        };
        !core.runtime_reload_unconfirmed()
            && core.run_ref() == Some(self.owner.run)
            && self.owner.run.durable().ok() == Some(self.snapshot.run)
            && session.owner == self.owner
            && session.snapshot == self.snapshot
            && binding == &self.binding
            && Arc::ptr_eq(&access.authorize, &self.access.authorize)
            && core
                .process()
                .is_some_and(|child| self.peer.process.ptr_eq(&Arc::downgrade(&child.0)))
            && self.live()
    }

    pub(crate) fn selections(&self, deadline: Instant) -> Option<Selections> {
        let choices = self.delivered(deadline)?;
        Some(match &self.config {
            Receipt::Clash(_) => Selections::Managed(choices.into()),
            #[cfg(target_os = "linux")]
            Receipt::Routed(doc) => Selections::Routed(doc.static_paths()),
        })
    }

    /// Blocking worker, first before reservation and again under mode
    /// ownership. Both reads must match the same immutable archived defaults.
    pub(crate) fn delivered(&self, deadline: Instant) -> Option<Vec<VerifiedSelection>> {
        if !self.live() || Instant::now() >= deadline {
            return None;
        }
        (self.access.authorize)(&self.binding).ok()?;
        let config = match &self.config {
            Receipt::Clash(config) => config,
            #[cfg(target_os = "linux")]
            Receipt::Routed(_) => {
                // The encrypted snapshot stores static choices. A runtime pin
                // must be reset explicitly before this process can be displaced.
                let child = ManagedChild(self.peer.process.upgrade()?);
                tokio::runtime::Handle::current()
                    .block_on(child.routed_pristine(self.owner, deadline))?;
                (self.access.authorize)(&self.binding).ok()?;
                return (self.live() && Instant::now() < deadline).then(Vec::new);
            }
        };
        let host = config.host()?;
        let port = host.controller_port;
        let groups = tokio::runtime::Handle::current().block_on(async {
            timeout_at(deadline, async {
                let settings = ready::read_primary(
                    &self.peer,
                    port,
                    host.secret,
                    &ClashRequest::get_configs(),
                    64 * 1024,
                    deadline,
                    || self.live(),
                )
                .await?;
                let policy = config.modes();
                if !policy.confirmed(policy.initial(), &serde_json::from_slice(&settings).ok()?) {
                    return None;
                }
                ready::reject_challenge(&self.peer, port, deadline).await?;
                ready::read_primary(
                    &self.peer,
                    port,
                    host.secret,
                    &ClashRequest::proxies(),
                    crate::core_manager::core::MAX_RESPONSE_SIZE,
                    deadline,
                    || self.live(),
                )
                .await
            })
            .await
            .ok()
            .flatten()
        })?;
        let choices = config.delivered_selections(&groups).ok()?;
        #[cfg(any(windows, target_os = "macos"))]
        if let Some(plan) = config.private_tun() {
            let child = ManagedChild(self.peer.process.upgrade()?);
            tokio::runtime::Handle::current()
                .block_on(child.sample_tun(plan, deadline))?
                .then_some(())?;
        }
        (self.access.authorize)(&self.binding).ok()?;
        (self.live() && Instant::now() < deadline).then_some(choices)
    }
}
