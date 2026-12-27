//! One ordinary extension with a private control socket. The endpoint is
//! reserved before rendering and owned by the same process as the receipt.
use super::{ManagedChild, ProcessOwner, ProcessRole, Supervisor};
use crate::kernel::control::{
    ready::{handshake, DispatchError},
    rpc::{Endpoint, Session},
};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::{
    sync::Mutex,
    time::{sleep, timeout_at, Instant},
};
use zephyr_kernel::{
    control::ProxyScheme,
    xray::render::{self, Audited},
    KernelKind,
};
use zephyr_kernel_install::{CheckedConfig, LaunchCheck, VerifiedBuild};

#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    Cancelled,
    Endpoint,
    Probe,
    Render(render::Failure),
    Check,
    Changed,
    Launch,
    Readiness,
}

pub struct Candidate {
    #[cfg(target_os = "linux")]
    effective: Arc<str>,
    endpoint: Endpoint,
    document: Arc<Audited>,
    checked: CheckedConfig,
}

pub struct Admitted {
    candidate: Candidate,
    pins: LaunchCheck,
}

pub(super) struct Control {
    owner: ProcessOwner,
    endpoint: Endpoint,
    document: Arc<Audited>,
    serial: Mutex<()>,
}

impl Candidate {
    /// Blocking pool only. The caller snapshots the profile and settings
    /// before this work and revalidates their revisions at handoff.
    pub fn prepare(
        build: VerifiedBuild,
        text: &str,
        mixed: u16,
        choices: &BTreeMap<usize, usize>,
        active: &dyn Fn() -> bool,
    ) -> Result<Self, Failure> {
        if !active() {
            return Err(Failure::Cancelled);
        }
        if build.identity().kind != KernelKind::Xray {
            return Err(Failure::Probe);
        }
        let probed = build
            .probe_native_if(active)
            .map_err(|_error| Failure::Probe)?;
        let endpoint = Endpoint::reserve().map_err(|_error| Failure::Endpoint)?;
        let document = render::prepare(
            text,
            probed.evidence.features(),
            mixed,
            Some(endpoint.path()),
            choices,
        )
        .map_err(Failure::Render)?;
        let checked = probed
            .check_xray(&document, active)
            .map_err(|_error| Failure::Check)?;
        Ok(Self {
            #[cfg(target_os = "linux")]
            effective: Arc::from(text),
            endpoint,
            document: Arc::new(document),
            checked,
        })
    }

    #[must_use]
    pub fn document(&self) -> &Audited {
        &self.document
    }

    /// File hashing and privilege checks stay outside lifecycle locks.
    pub fn admit(mut self) -> Result<Admitted, Failure> {
        if !self.checked.checked_xray(&self.document) {
            return Err(Failure::Changed);
        }
        let pins = self
            .checked
            .verify_for_admission()
            .map_err(|_error| Failure::Changed)?;
        Ok(Admitted {
            candidate: self,
            pins,
        })
    }
}

impl Admitted {
    /// Recheck immediately before retiring the previous instance and again
    /// before spawn. A pre-existing socket invalidates the entire candidate.
    pub fn confirm(&self) -> Result<(), Failure> {
        if !self.candidate.endpoint.vacant() {
            return Err(Failure::Endpoint);
        }
        self.pins.confirm().map_err(|_error| Failure::Changed)
    }

    pub async fn launch(
        self,
        supervisor: &Supervisor,
        owner: ProcessOwner,
        deadline: Instant,
        active: &(dyn Fn() -> bool + Sync),
    ) -> Result<ManagedChild, Failure> {
        if owner.role != ProcessRole::Primary || !active() || Instant::now() >= deadline {
            return Err(Failure::Cancelled);
        }
        self.confirm()?;
        self.candidate
            .start(supervisor, owner, deadline, active)
            .await
    }
}

impl Candidate {
    /// The shared journal tracks its own admission file pins. In both paths
    /// `primary_command` verifies the checked directory again before spawn.
    pub(super) async fn start(
        self,
        supervisor: &Supervisor,
        owner: ProcessOwner,
        deadline: Instant,
        active: &(dyn Fn() -> bool + Sync),
    ) -> Result<ManagedChild, Failure> {
        if owner.role != ProcessRole::Primary || !active() || Instant::now() >= deadline {
            return Err(Failure::Cancelled);
        }
        if !self.endpoint.vacant() {
            return Err(Failure::Endpoint);
        }
        let Self {
            endpoint,
            document,
            checked,
            ..
        } = self;
        let child = supervisor
            .monitored(checked, owner)
            .map_err(|_error| Failure::Launch)?;
        let control = Arc::new(Control {
            owner,
            endpoint,
            document,
            serial: Mutex::new(()),
        });
        {
            let mut process = child.0.lock().map_err(|_lock| Failure::Launch)?;
            if !process
                .registration
                .as_ref()
                .is_some_and(|r| r.owner == owner && r.kind == KernelKind::Xray)
                || process.requested
            {
                return Err(Failure::Launch);
            }
            process.routed = Some(Arc::clone(&control));
        }
        let ready = timeout_at(deadline, async {
            while active() && control.current(&child) {
                if control.sample(&child, deadline).await {
                    return active().then_some(());
                }
                sleep(Duration::from_millis(20)).await;
            }
            None
        })
        .await;
        if !matches!(ready, Ok(Some(()))) {
            return Err(Failure::Readiness);
        }
        Ok(child)
    }
}

impl Control {
    async fn sample(&self, child: &ManagedChild, deadline: Instant) -> bool {
        let current = || self.current(child);
        let session = Session {
            endpoint: &self.endpoint,
            child,
            deadline,
            current: &current,
        };
        if !session.ready().await {
            return false;
        }
        let Some(stream) = child
            .connect_loopback(self.document.mixed(), deadline)
            .await
        else {
            return false;
        };
        handshake(stream, ProxyScheme::Socks5h).await.is_some() && current()
    }

    fn current(&self, child: &ManagedChild) -> bool {
        child.0.lock().is_ok_and(|mut process| {
            !process.requested
                && process
                    .registration
                    .as_ref()
                    .is_some_and(|r| r.owner == self.owner && r.kind == KernelKind::Xray)
                && process
                    .routed
                    .as_deref()
                    .is_some_and(|c| std::ptr::eq(c, self))
                && matches!(process.try_wait(), Ok(None))
        })
    }
}

impl ManagedChild {
    fn routed_control(&self, owner: ProcessOwner) -> Option<Arc<Control>> {
        self.0
            .lock()
            .ok()?
            .routed
            .clone()
            .filter(|control| control.owner == owner)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn routed_current(&self, owner: ProcessOwner, document: &Arc<Audited>) -> bool {
        self.routed_control(owner).is_some_and(|control| {
            Arc::ptr_eq(&control.document, document) && control.current(self)
        })
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn sample_routed(&self, owner: ProcessOwner, deadline: Instant) -> bool {
        let Some(control) = self.routed_control(owner) else {
            return false;
        };
        timeout_at(deadline, control.sample(self, deadline))
            .await
            .unwrap_or(false)
    }

    /// Check the recoverable state under the same serial guard as RPC writes.
    /// The admission check holds start ownership until the old child retires.
    #[cfg(target_os = "linux")]
    pub(super) async fn routed_pristine(
        &self,
        owner: ProcessOwner,
        deadline: Instant,
    ) -> Option<()> {
        let control = self.routed_control(owner)?;
        let _guard = timeout_at(deadline, control.serial.lock()).await.ok()?;
        self.sample_routed(owner, deadline).await.then_some(())?;
        let current = || control.current(self);
        let session = Session {
            endpoint: &control.endpoint,
            child: self,
            deadline,
            current: &current,
        };
        session
            .automatic(control.document.controls().values())
            .await?;
        current().then_some(())
    }

    /// Group and member are source slots in this generation. A static group
    /// is never in the RPC map. Serialize read, mutation and readback together.
    pub async fn balancer(
        &self,
        owner: ProcessOwner,
        slot: usize,
        action: Action,
        deadline: Instant,
        active: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<usize>, DispatchError> {
        let control = self.routed_control(owner).ok_or(DispatchError::Unsent)?;
        let group = control
            .document
            .controls()
            .get(&slot)
            .ok_or(DispatchError::Unsent)?;
        let _guard = timeout_at(deadline, control.serial.lock())
            .await
            .map_err(|_elapsed| DispatchError::Unsent)?;
        let current = || active() && control.current(self);
        let session = Session {
            endpoint: &control.endpoint,
            child: self,
            deadline,
            current: &current,
        };
        match action {
            Action::Read => session
                .observe(group)
                .await
                .map(|live| live.selected())
                .ok_or(DispatchError::Unsent),
            Action::Set(target) => session.select(group, target).await.map(|()| target),
        }
    }
}

#[derive(Clone, Copy)]
pub enum Action {
    Read,
    Set(Option<usize>),
}

/// A published reference alone cannot keep a retired process alive.
pub(crate) struct BalancerPeer {
    process: std::sync::Weak<std::sync::Mutex<super::Process>>,
    owner: ProcessOwner,
}

impl ManagedChild {
    pub(crate) fn balancer_peer(&self, owner: ProcessOwner) -> Option<BalancerPeer> {
        let process = self.0.try_lock().ok()?;
        (process.routed.as_ref()?.owner == owner && !process.requested).then(|| BalancerPeer {
            process: Arc::downgrade(&self.0),
            owner,
        })
    }
}

impl BalancerPeer {
    pub(crate) const fn owner(&self) -> ProcessOwner {
        self.owner
    }

    pub(crate) async fn dispatch(
        &self,
        group: usize,
        action: Action,
        deadline: Instant,
        active: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<usize>, DispatchError> {
        let child = ManagedChild(self.process.upgrade().ok_or(DispatchError::Unsent)?);
        child
            .balancer(self.owner, group, action, deadline, active)
            .await
    }
}

#[cfg(target_os = "linux")]
pub(crate) mod recovery;

#[cfg(test)]
pub(in crate::kernel) mod tests;
