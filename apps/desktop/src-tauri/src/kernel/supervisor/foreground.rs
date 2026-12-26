//! A live managed session may have changed its selectors or entered a
//! temporary mode since publication. Only replace a reproducible delivery.
use super::{network, ManagedChild, PrimaryPeer, ProcessOwner};
use crate::{
    core_manager::{
        core::session::{ManagedAccess, Mode},
        CoreData,
    },
    kernel::{control::ready, providers::recovery::Binding},
};
use std::sync::Arc;
use tokio::time::{timeout_at, Instant};
use zephyr_kernel::{
    managed::{AuditedConfig, VerifiedSelection},
    recovery::Snapshot,
    ClashRequest,
};

pub(crate) struct Capture {
    owner: ProcessOwner,
    snapshot: Snapshot,
    peer: PrimaryPeer,
    network: u64,
    config: Arc<AuditedConfig>,
    access: ManagedAccess,
    binding: Binding,
}

impl Capture {
    pub(crate) fn read(core: &CoreData, network: u64) -> Option<Self> {
        let session = core.extension_session()?;
        let Mode::Managed {
            binding,
            access,
            audited,
            ..
        } = &session.mode
        else {
            return None;
        };
        let capture = Self {
            owner: session.owner,
            snapshot: session.snapshot,
            peer: core.process()?.primary_peer(session.owner.run),
            network,
            config: Arc::clone(audited),
            access: access.clone(),
            binding: binding.clone(),
        };
        capture.current(core).then_some(capture)
    }

    fn live(&self) -> bool {
        self.network == network::revision()
            && self
                .peer
                .process
                .upgrade()
                .is_some_and(|child| ManagedChild(child).managed_current(self.owner, &self.config))
    }

    /// Short commit check. Never run authorization or HTTP under the state lock.
    pub(crate) fn current(&self, core: &CoreData) -> bool {
        let Some(session) = core.extension_session() else {
            return false;
        };
        let Mode::Managed {
            binding,
            access,
            audited,
            ..
        } = &session.mode
        else {
            return false;
        };
        !core.runtime_reload_unconfirmed()
            && core.run_ref() == Some(self.owner.run)
            && self.owner.run.durable().ok() == Some(self.snapshot.run)
            && session.owner == self.owner
            && session.snapshot == self.snapshot
            && binding == &self.binding
            && Arc::ptr_eq(&access.authorize, &self.access.authorize)
            && Arc::ptr_eq(audited, &self.config)
            && core
                .process()
                .is_some_and(|child| self.peer.process.ptr_eq(&Arc::downgrade(&child.0)))
            && self.live()
    }

    /// Blocking worker, first before reservation and again under mode
    /// ownership. Both reads must match the same immutable archived defaults.
    pub(crate) fn delivered(&self, deadline: Instant) -> Option<Vec<VerifiedSelection>> {
        if !self.live() || Instant::now() >= deadline {
            return None;
        }
        (self.access.authorize)(&self.binding).ok()?;
        let host = self.config.host()?;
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
                let policy = self.config.modes();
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
        let choices = self.config.delivered_selections(&groups).ok()?;
        (self.access.authorize)(&self.binding).ok()?;
        (self.live() && Instant::now() < deadline).then_some(choices)
    }
}
