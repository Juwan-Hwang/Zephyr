//! Confirm the checked child, controller and all local sockets together.
//! Only Linux can replace a delivery on the same process via a signal.
use super::{ManagedChild, Process, ProcessOwner, ProcessRole};
use crate::kernel::control::ready::{initial, Start};
use std::{sync::Arc, time::Duration};
use tokio::time::{sleep_until, timeout_at, Instant};
use zephyr_kernel::{control::RuntimeFacts, managed::AuditedConfig};

#[derive(Default)]
pub(super) struct Delivery {
    pub(super) confirmed: Option<Arc<AuditedConfig>>,
    pub(super) refresh: Option<super::idle::RefreshState>,
    #[cfg(any(windows, target_os = "macos"))]
    pub(super) tun: Option<Tunnel>,
    #[cfg(target_os = "linux")]
    pub(super) pending: Option<Arc<super::signal::Attempt>>,
}

/// Only the privileged launcher can supply a binding. The first successful
/// sample fixes the device for subsequent stability and wake checks.
#[cfg(any(windows, target_os = "macos"))]
pub(super) struct Tunnel {
    pub(super) owner: ProcessOwner,
    pub(super) plan: zephyr_kernel::managed::TunPlan,
    pub(super) device: Option<super::tun::Device>,
}

#[cfg(any(windows, target_os = "macos"))]
impl super::PrimaryPeer {
    pub(crate) async fn tunnel_current(&self) -> bool {
        let snapshot = || {
            let child = self.process.upgrade()?;
            let process = child.try_lock().ok()?;
            let tun = process.delivery.tun.as_ref()?;
            if process.local()
                || tun.owner.run != self.run
                || process.registration.as_ref()?.owner != tun.owner
            {
                return None;
            }
            Some((tun.plan.clone(), tun.device?))
        };
        let Some((plan, pinned)) = snapshot() else {
            return false;
        };
        self.current()
            && tokio::task::spawn_blocking(move || super::tun::observe(&plan))
                .await
                .is_ok_and(|device| device == Some(pinned))
            && snapshot().is_some_and(|(_, device)| device == pinned)
            && self.current()
    }
}

impl Delivery {
    pub(super) const fn frozen(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.pending.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }
}

pub(super) fn eligible(config: &AuditedConfig) -> bool {
    // A controller handshake alone cannot verify the device or routes.
    config.loopback_bindings().is_some()
}

impl Process {
    fn accepts_config(&self, config: &AuditedConfig) -> bool {
        #[cfg(any(windows, target_os = "macos"))]
        if let Some(tun) = &self.delivery.tun {
            return config.private_tun() == Some(&tun.plan)
                && self.registration.as_ref().is_some_and(|reg| {
                    reg.owner == tun.owner && reg.kind == zephyr_kernel::KernelKind::SingBox
                });
        }
        eligible(config)
    }

    pub(super) fn owns(&mut self, owner: ProcessOwner) -> bool {
        owner.role == ProcessRole::Primary
            && !self.requested
            && self.identity.is_some()
            && self.checked.is_some()
            && self.registration.as_ref().is_some_and(|r| r.owner == owner)
            && matches!(self.try_wait(), Ok(None))
    }

    pub(super) fn accepts(&mut self, source: ProcessOwner) -> bool {
        !self.delivery.frozen() && self.owns(source)
    }
}

impl ManagedChild {
    pub(crate) fn managed_current(&self, owner: ProcessOwner, config: &Arc<AuditedConfig>) -> bool {
        let Ok(mut process) = self.0.lock() else {
            return false;
        };
        if !process.accepts(owner)
            || !process
                .delivery
                .confirmed
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, config))
        {
            return false;
        }
        if config.fake_ip_database().is_none() {
            return true;
        }
        let receipt = process.checked.clone();
        drop(process);
        receipt.is_some_and(|checked| checked.verify_runtime_cache().is_ok())
    }

    // The monitor briefly locks the same child during startup. Wait for
    // contention only, and never hold the guard over a suspension point.
    pub(super) async fn with_process<T>(
        &self,
        deadline: Instant,
        read: impl FnOnce(&mut Process) -> Option<T>,
    ) -> Option<T> {
        while Instant::now() < deadline {
            match self.0.try_lock() {
                Ok(mut process) => return read(&mut process),
                Err(std::sync::TryLockError::Poisoned(_)) => return None,
                Err(std::sync::TryLockError::WouldBlock) => (),
            }
            sleep_until(deadline.min(Instant::now() + Duration::from_millis(5))).await;
        }
        None
    }

    /// Bind the first successful observation to the exact bytes that were
    /// launched. No disk reads or control requests under the process lock.
    pub async fn confirm_managed(
        &self,
        owner: ProcessOwner,
        config: Arc<AuditedConfig>,
        deadline: Instant,
    ) -> Option<RuntimeFacts> {
        let receipt = self
            .with_process(deadline, |process| {
                if !process.accepts_config(&config)
                    || !process.accepts(owner)
                    || process.delivery.confirmed.is_some()
                {
                    return None;
                }
                process.checked.clone()
            })
            .await?;
        let (verified, checked_receipt) = timeout_at(
            deadline,
            tokio::task::spawn_blocking(move || {
                receipt
                    .checked_managed(&config)
                    .then_some((config, receipt))
            }),
        )
        .await
        .ok()?
        .ok()??;
        let facts = self.sample(&verified, Start::Spawn, deadline).await?;
        // A new cache is empty until the child initializes its database.
        // Require live writer evidence after readiness, before publication.
        if verified.fake_ip_database().is_some() {
            timeout_at(
                deadline,
                tokio::task::spawn_blocking(move || checked_receipt.verify_runtime_cache()),
            )
            .await
            .ok()?
            .ok()?
            .ok()?;
        }
        self.with_process(deadline, |process| {
            if !process.accepts(owner) || process.delivery.confirmed.is_some() {
                return None;
            }
            process.delivery.confirmed = Some(verified);
            Some(facts)
        })
        .await
    }

    pub(super) async fn sample(
        &self,
        next: &AuditedConfig,
        start: Start<'_>,
        deadline: Instant,
    ) -> Option<RuntimeFacts> {
        while Instant::now() < deadline {
            if let Some(facts) = initial(self, next, start, deadline).await {
                #[cfg(any(windows, target_os = "macos"))]
                if let Some(plan) = next.private_tun() {
                    if self.sample_tun(plan, deadline).await? {
                        return Some(RuntimeFacts {
                            tun_enabled: zephyr_kernel::control::Fact::Observed(true),
                            ..facts
                        });
                    }
                    sleep_until(deadline.min(Instant::now() + Duration::from_millis(50))).await;
                    continue;
                }
                let required = next.loopback_bindings()?;
                let identity = self
                    .with_process(deadline, |process| process.identity)
                    .await?;
                let owned = timeout_at(
                    deadline,
                    tokio::task::spawn_blocking(move || super::owns_listeners(identity, &required)),
                )
                .await
                .ok()?
                .ok()?;
                if owned {
                    return Some(facts);
                }
            }
            if let Ok(mut process) = self.0.try_lock() {
                if process.requested || !matches!(process.try_wait(), Ok(None)) {
                    return None;
                }
            }
            sleep_until(deadline.min(Instant::now() + Duration::from_millis(50))).await;
        }
        None
    }

    #[cfg(any(windows, target_os = "macos"))]
    pub(super) async fn sample_tun(
        &self,
        plan: &zephyr_kernel::managed::TunPlan,
        deadline: Instant,
    ) -> Option<bool> {
        let (owner, identity) = self
            .with_process(deadline, |process| {
                let tun = process.delivery.tun.as_ref()?;
                let owner = tun.owner;
                if &tun.plan != plan || !process.accepts(owner) {
                    return None;
                }
                #[cfg(target_os = "macos")]
                if process.local() || !process.identity?.current_root() {
                    return None;
                }
                Some((owner, process.identity?))
            })
            .await?;
        // The service transferred a query/wait handle. Reopening its elevated
        // child by PID from an ordinary desktop may be denied by the OS.
        #[cfg(windows)]
        let handle = self
            .with_process(deadline, |process| match &process.child {
                super::ProcessHandle::Service(service) => service.process.try_clone().ok(),
                super::ProcessHandle::Local(_) => None,
            })
            .await?;
        let expected = plan.clone();
        let sampled = timeout_at(
            deadline,
            tokio::task::spawn_blocking(move || {
                let required = [(expected.controller, zephyr_kernel::NativeTransport::Tcp)].into();
                let device = super::tun::observe(&expected)?;
                #[cfg(windows)]
                let owned = super::windows::owns_listeners_handle(&handle, identity, &required);
                #[cfg(target_os = "macos")]
                let owned = super::owns_listeners(identity, &required);
                owned.then_some(device)
            }),
        )
        .await
        .ok()?
        .ok()?;
        self.with_process(deadline, |process| {
            if !process.accepts(owner) || process.identity != Some(identity) {
                return None;
            }
            #[cfg(target_os = "macos")]
            if process.local() || !identity.current_root() {
                return None;
            }
            let tun = process.delivery.tun.as_mut()?;
            if tun.owner != owner || &tun.plan != plan {
                return None;
            }
            Some(sampled.is_some_and(|device| *tun.device.get_or_insert(device) == device))
        })
        .await
    }
}
