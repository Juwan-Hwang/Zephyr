//! The authenticated pipe pins the build and startup. Controller data is
//! useful only after matching that receipt against the accepted delivery.
use std::num::NonZeroU64;
use zephyr_kernel::BuildIdentity;
use zephyr_service::protocol::{StartCore, Startup};

fn accepts(
    receipt: &StartCore,
    generation: u64,
    build: &BuildIdentity,
    delivered: &[u8],
    closed: &[u8],
) -> bool {
    let Some(instance) = NonZeroU64::new(generation) else {
        return false;
    };
    let expected = match receipt.startup {
        Startup::Delivered => StartCore::managed(instance, build, delivered),
        Startup::ControllerOnly(_) => {
            StartCore::bundled_rollback(instance, build, delivered, closed)
        }
    };
    build.kind == zephyr_kernel::Kernel::default().kind() && expected.as_ref() == Ok(receipt)
}

#[cfg(any(windows, target_os = "macos"))]
use super::super::{
    delivery::Tunnel, tun, OwnedPid, Process, ProcessHandle, ProcessRole, ServiceProcess,
};
#[cfg(any(windows, target_os = "macos"))]
use super::{stale, BundledLaunch, Capture, PrimaryPeer, Sockets, Speed};
#[cfg(any(windows, target_os = "macos"))]
use std::{io, sync::Arc};

#[cfg(any(windows, target_os = "macos"))]
impl ServiceProcess {
    fn owns(&self, identity: OwnedPid) -> bool {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle as _;
            super::super::windows::identity_handle(self.process.as_raw_handle(), self.pid)
                == Some(identity)
        }
        #[cfg(target_os = "macos")]
        {
            self.pid == identity.pid
                && self.started_at == identity.started_at
                && identity.current_root()
        }
    }
}

#[cfg(any(windows, target_os = "macos"))]
impl super::ManagedChild {
    /// A receipt permits observation only. Full delivery, device and route
    /// checks still precede admission and are repeated before retirement.
    pub(crate) fn bundled_service(&self, run: crate::kernel::state::RunRef) -> Option<bool> {
        let process = self.0.try_lock().ok()?;
        let ProcessHandle::Service(service) = &process.child else {
            return Some(false);
        };
        let registration = process.registration.as_ref()?;
        let identity = process.identity?;
        (!process.requested
            && process.checked.is_none()
            && registration.owner.role == ProcessRole::Primary
            && registration.owner.run == run
            && registration.kind == zephyr_kernel::Kernel::default().kind()
            && service.request.kernel == registration.kind
            && service.request.instance.get() == run.instance
            && service.owns(identity))
        .then_some(true)
    }
}

#[cfg(any(windows, target_os = "macos"))]
pub(super) struct Evidence {
    pub(super) plan: zephyr_kernel::managed::TunPlan,
    request: StartCore,
    sockets: Sockets,
    identity: OwnedPid,
}

#[cfg(any(windows, target_os = "macos"))]
impl Evidence {
    pub(super) fn capture(
        saved: &Capture,
        launch: &BundledLaunch,
    ) -> io::Result<Option<Arc<Self>>> {
        let (identity, request) = {
            let child = saved.peer.process.upgrade().ok_or_else(stale)?;
            let process = child.lock().map_err(|_lock| stale())?;
            let ProcessHandle::Service(service) = &process.child else {
                return Ok(None);
            };
            (process.identity.ok_or_else(stale)?, service.request.clone())
        };
        if !saved.args.is_empty() || saved.tun_patch.is_some() {
            return Err(stale());
        }
        let delivered = saved.text.delivered();
        let speed = saved.text.speed.as_deref();
        let (plan, ports) = zephyr_kernel::managed::TunPlan::from_bundled(
            delivered.as_bytes(),
            zephyr_kernel::Platform::current(),
            speed.map(Speed::proof).as_ref(),
        )
        .ok_or_else(stale)?;
        if !accepts(
            &request,
            saved.peer.run.instance,
            launch.identity(),
            delivered.as_bytes(),
            ports.closed(),
        ) {
            return Err(stale());
        }
        let mut sockets = zephyr_kernel::mihomo::private_tun_listeners(
            delivered,
            saved.port,
            &saved.secret,
            saved.proxy,
        )
        .ok_or_else(stale)?;
        if matches!(request.startup, Startup::ControllerOnly(_)) {
            sockets = super::without_diagnostic(sockets, speed)?;
        }
        Ok(Some(Arc::new(Self {
            plan,
            request,
            sockets,
            identity,
        })))
    }

    fn owns(&self, peer: &PrimaryPeer, process: &Process) -> bool {
        let ProcessHandle::Service(service) = &process.child else {
            return false;
        };
        !process.requested
            && process.checked.is_none()
            && process.identity == Some(self.identity)
            && service.request == self.request
            && service.request.instance.get() == peer.run.instance
            && process.registration.as_ref().is_some_and(|r| {
                r.owner.run == peer.run
                    && r.owner.role == ProcessRole::Primary
                    && r.kind == self.request.kernel
            })
            && service.owns(self.identity)
    }

    pub(super) fn matches(&self, peer: &PrimaryPeer) -> bool {
        peer.process.upgrade().is_some_and(|child| {
            child
                .try_lock()
                .is_ok_and(|process| self.owns(peer, &process))
        })
    }

    pub(super) async fn sample(self: &Arc<Self>, peer: &PrimaryPeer, serving: bool) -> Option<()> {
        let child = peer.process.upgrade()?;
        let owns_listeners = {
            let process = child.try_lock().ok()?;
            if !self.owns(peer, &process)
                || (!serving
                    && (!matches!(self.request.startup, Startup::ControllerOnly(_))
                        || process.delivery.tun.is_some()))
            {
                return None;
            }
            #[cfg(windows)]
            {
                let ProcessHandle::Service(service) = &process.child else {
                    return None;
                };
                let handle = service.process.try_clone().ok()?;
                move |identity, required: &Sockets| {
                    super::super::windows::owns_listeners_handle(&handle, identity, required)
                }
            }
            #[cfg(target_os = "macos")]
            {
                super::super::darwin::owns_listeners
            }
        };
        let proof = Arc::clone(self);
        let device = tokio::task::spawn_blocking(move || {
            let controller = [(proof.plan.controller, zephyr_kernel::NativeTransport::Tcp)].into();
            let required = if serving { &proof.sockets } else { &controller };
            let device = serving.then(|| tun::observe(&proof.plan));
            owns_listeners(proof.identity, required).then_some(device)
        })
        .await
        .ok()??;
        let mut process = child.try_lock().ok()?;
        if !self.owns(peer, &process) {
            return None;
        }
        let Some(sample) = device else {
            return process.delivery.tun.is_none().then_some(());
        };
        let observed = sample?;
        // A second preview cannot replace a previous observation for this child.
        let owner = process.registration.as_ref()?.owner;
        let pinned = process.delivery.tun.get_or_insert_with(|| Tunnel {
            owner,
            plan: self.plan.clone(),
            device: Some(observed),
        });
        (pinned.owner == owner && pinned.plan == self.plan && pinned.device == Some(observed))
            .then_some(())
    }
}

#[cfg(test)]
#[test]
fn receipt_binds_live_generation_original_and_startup() {
    let build = BuildIdentity {
        kind: zephyr_kernel::Kernel::default().kind(),
        version: zephyr_kernel::KernelVersion::parse_token("1.19.35").unwrap(),
        platform: zephyr_kernel::Platform::current(),
        executable_sha256: "ab".repeat(32),
        archive_sha256: "cd".repeat(32),
    };
    let instance = NonZeroU64::new(9).unwrap();
    let full = b"delivered";
    let closed = b"controller";
    let recovered = StartCore::bundled_rollback(instance, &build, full, closed).unwrap();
    assert!(!accepts(&recovered, 9, &build, full, b"other"));
    for receipt in [
        StartCore::managed(instance, &build, full).unwrap(),
        recovered,
    ] {
        assert!(accepts(&receipt, 9, &build, full, closed));
        assert!(!accepts(&receipt, 8, &build, full, closed));
        assert!(!accepts(&receipt, 9, &build, b"other", closed));
        assert!(!accepts(
            &StartCore {
                build: [1; 32],
                ..receipt
            },
            9,
            &build,
            full,
            closed
        ));
    }
}
