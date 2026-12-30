//! Capture the route and synthetic ranges from a single confirmed generation.
use super::{Failure, FakeIpRanges, Policy};
use crate::{
    core_manager::{core::session::Mode, CoreData},
    kernel::state::RunRef,
};
use std::{collections::BTreeSet, path::PathBuf};
use zephyr_kernel::control::ProxyEndpoint;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    Ordinary,
    Native,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Managed(Option<[u8; 5]>),
    #[cfg(target_os = "linux")]
    Routed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Route {
    pub instance: u64,
    pub run: Option<RunRef>,
    pub endpoint: Option<ProxyEndpoint>,
    pub source: Source,
}

impl Route {
    pub(super) fn read(core: &CoreData) -> Result<Self, Failure> {
        let run = core.run_ref();
        if core.runtime_reload_unconfirmed() || core.started_at().is_some() != run.is_some() {
            return Err(Failure::StaleRun);
        }
        let source = if let Some(session) = core.extension_session() {
            let child = core.process().ok_or(Failure::StaleRun)?;
            if session.owner.run.instance != core.instance_revision()
                || session.owner.run.durable().ok() != Some(session.snapshot.run)
            {
                return Err(Failure::StaleRun);
            }
            match &session.mode {
                Mode::Native { .. } if child.native_current(session.owner) => Source::Native,
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                Mode::Managed { audited, .. } if child.managed_current(session.owner, audited) => {
                    Source::Managed(audited.fake_ip_pool())
                }
                #[cfg(target_os = "linux")]
                Mode::Routed { document, .. } if child.routed_current(session.owner, document) => {
                    Source::Routed
                }
                _ => return Err(Failure::StaleRun),
            }
        } else {
            Source::Ordinary
        };
        Ok(Self {
            instance: core.instance_revision(),
            run,
            endpoint: match source {
                #[cfg(target_os = "linux")]
                Source::Routed => None,
                _ => run.and_then(|_| core.last_proxy_endpoint()),
            },
            source,
        })
    }

    pub(super) fn ranges(self, core: &CoreData) -> Result<FakeIpRanges, Failure> {
        match self.source {
            Source::Ordinary if self.run.is_some() => core
                .applied()
                .filter(|applied| Some(applied.run) == self.run)
                .and_then(|applied| applied.dns.ranges.clone())
                .ok_or(Failure::StaleRun),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Source::Managed(Some([a, b, c, d, bits])) => FakeIpRanges::default()
                .with_ipv4_pool([a, b, c, d].into(), bits)
                .ok_or(Failure::StaleRun),
            _ => Ok(FakeIpRanges::default()),
        }
    }

    pub(super) fn policy(
        self,
        profile: String,
        home: PathBuf,
        files: BTreeSet<String>,
        private: BTreeSet<String>,
        ranges: FakeIpRanges,
    ) -> Policy {
        let mut policy = Policy::new(profile, home, files, private, ranges);
        // A native file supplies neither a trusted resolver nor permission to
        // reach the network. Check this before joining any in-flight request.
        policy.local_only = self.source == Source::Native;
        policy
    }
}

/// An extension never publishes a legacy Mihomo controller or proxy port.
/// Only an audited, still-owned delivery can authorize direct downloads.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(crate) fn download_ranges(core: &CoreData) -> Option<FakeIpRanges> {
    let route = Route::read(core).ok()?;
    match route.source {
        Source::Managed(_) => route.ranges(core).ok(),
        #[cfg(target_os = "linux")]
        Source::Routed => route.ranges(core).ok(),
        Source::Native | Source::Ordinary => None,
    }
}

#[cfg(all(test, target_os = "linux"))]
impl Policy {
    pub(crate) fn session_fixture(core: &CoreData, home: PathBuf) -> Result<Self, Failure> {
        let route = Route::read(core)?;
        Ok(route.policy(
            "test".to_owned(),
            home,
            BTreeSet::from(["domains.yaml".to_owned()]),
            BTreeSet::new(),
            route.ranges(core)?,
        ))
    }

    pub(crate) const fn local_only(&self) -> bool {
        self.local_only
    }
}

/// A weak reference authorizes only a fresh, process-verified connection.
/// The caller must use this socket for the transfer, without reconnecting.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(crate) struct ManagedProxy {
    peer: crate::kernel::supervisor::PrimaryPeer,
    endpoint: ProxyEndpoint,
    config: std::sync::Arc<zephyr_kernel::managed::AuditedConfig>,
    binding: super::recovery::Binding,
    access: crate::core_manager::core::session::ManagedAccess,
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
impl ManagedProxy {
    pub(crate) fn capture(core: &CoreData) -> Option<Self> {
        let route = Route::read(core).ok()?;
        let session = core.extension_session()?;
        let Mode::Managed {
            binding,
            audited,
            access,
            ..
        } = &session.mode
        else {
            return None;
        };
        Some(Self {
            peer: core.process()?.primary_peer(session.owner.run),
            endpoint: route.endpoint?,
            config: std::sync::Arc::clone(audited),
            binding: binding.clone(),
            access: access.clone(),
        })
    }

    pub(crate) async fn connect(
        &self,
        deadline: tokio::time::Instant,
    ) -> Option<(tokio::net::TcpStream, zephyr_kernel::control::ProxyScheme)> {
        use crate::kernel::control::ready::{read_primary, reject_challenge};
        use zephyr_kernel::ClashRequest;
        tokio::time::timeout_at(deadline, async {
            let host = self.config.host()?;
            let mode = self.config.modes();
            let settings = read_primary(
                &self.peer,
                host.controller_port,
                host.secret,
                &ClashRequest::get_configs(),
                64 * 1024,
                deadline,
                || true,
            )
            .await?;
            if !mode.confirmed(mode.initial(), &serde_json::from_slice(&settings).ok()?) {
                return None;
            }
            reject_challenge(&self.peer, host.controller_port, deadline).await?;
            let stream = self.peer.connect(self.endpoint.port, deadline).await?;
            let authorize = std::sync::Arc::clone(&self.access.authorize);
            let binding = self.binding.clone();
            tokio::task::spawn_blocking(move || authorize(&binding))
                .await
                .ok()?
                .ok()?;
            self.peer
                .current()
                .then_some((stream, self.endpoint.scheme))
        })
        .await
        .ok()
        .flatten()
    }
}
