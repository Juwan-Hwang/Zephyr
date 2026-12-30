//! The process holds the pending pair across timeouts, cancellation and late
//! callbacks. Only a fresh proof for this exact delivery can thaw the writer.
use super::{linux, lock, ManagedChild, Process, ProcessOwner, ProcessRole};
use crate::kernel::control::ready::{initial, Start};
use rand::RngExt as _;
use std::{io, os::fd::AsRawFd as _, sync::Arc, time::Duration};
use tokio::time::{sleep_until, timeout_at, Instant};
use zephyr_kernel::{
    control::RuntimeFacts,
    managed::{AuditedConfig, PendingSignal},
};
use zephyr_kernel_install::{SignalWrite, StagedSignal};

#[derive(Default)]
pub(super) struct Delivery {
    pub(super) confirmed: Option<Arc<AuditedConfig>>,
    pub(super) refresh: Option<super::idle::RefreshState>,
    pending: Option<Arc<Attempt>>,
}

impl Delivery {
    pub(super) const fn frozen(&self) -> bool {
        self.pending.is_some()
    }
}

struct Attempt {
    target: ProcessOwner,
    pair: Arc<PendingSignal>,
    sent: bool,
}

/// Prepared on the blocking pool. Does not own the running child or give
/// permission to change it after the source generation has been retired.
pub struct SignalPlan {
    source: ProcessOwner,
    target: ProcessOwner,
    staged: StagedSignal,
}

impl SignalPlan {
    /// Exact bytes and dependencies for the private recovery snapshot.
    #[must_use]
    pub fn candidate(&self) -> &PendingSignal {
        self.staged.candidate()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use]
pub enum Dispatch {
    AwaitingEvidence,
    Unknown,
}

/// A sample is deliberately separate from publication. Recheck the operation
/// and the process under the lifecycle owner's commit guard.
pub struct SignalProof {
    attempt: Arc<Attempt>,
    facts: RuntimeFacts,
    expires: Instant,
}

fn stale() -> io::Error {
    io::Error::other("kernel delivery no longer applicable")
}

fn eligible(config: &AuditedConfig) -> bool {
    // A controller handshake alone cannot verify the device or routes.
    config.loopback_bindings().is_some()
}

impl Process {
    fn owns(&mut self, owner: ProcessOwner) -> bool {
        owner.role == ProcessRole::Primary
            && !self.requested
            && self.identity.is_some()
            && self.checked.is_some()
            && self.registration.as_ref().is_some_and(|r| r.owner == owner)
            && matches!(self.try_wait(), Ok(None))
    }

    fn accepts(&mut self, source: ProcessOwner) -> bool {
        self.delivery.pending.is_none() && self.owns(source)
    }

    fn waiting(&mut self, target: ProcessOwner) -> Option<&Arc<Attempt>> {
        let owner = self.registration.as_ref()?.owner;
        if owner.operation != target.operation || !self.owns(owner) {
            return None;
        }
        self.delivery
            .pending
            .as_ref()
            .filter(|p| p.target == target)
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

    // The monitor briefly locks the same child to open its pidfd. Wait for
    // contention only, and never hold the guard over a suspension point.
    async fn with_process<T>(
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
                if !eligible(&config)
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

    /// No external check here. The pinned kernel validates before its second
    /// read. A different process, build or dependency set needs a fresh start.
    pub fn prepare_signal(
        &self,
        source: ProcessOwner,
        target: ProcessOwner,
        template: &AuditedConfig,
        active: &dyn Fn() -> bool,
    ) -> io::Result<SignalPlan> {
        if target.role != ProcessRole::Primary
            || target.run.session != source.run.session
            || target.run.instance != source.run.instance
            || target.run.apply <= source.run.apply
            || target.operation == source.operation
            || !eligible(template)
            || !active()
        {
            return Err(stale());
        }
        let (checked, previous) = {
            let mut process = lock(&self.0);
            if !process.accepts(source) {
                return Err(stale());
            }
            (
                Arc::clone(process.checked.as_ref().ok_or_else(stale)?),
                Arc::clone(process.delivery.confirmed.as_ref().ok_or_else(stale)?),
            )
        };
        let secret: String = rand::rng()
            .sample_iter(rand::distr::Alphanumeric)
            .take(32)
            .map(char::from)
            .collect();
        let pair = PendingSignal::prepare(previous, template, &secret).ok_or_else(stale)?;
        let staged = checked.stage_signal(Arc::new(pair), active)?;
        Ok(SignalPlan {
            source,
            target,
            staged,
        })
    }

    /// Called after lifecycle admission. Err is strictly before replacement.
    /// From rename until proof or verified stop, even a lost signal freezes
    /// all later writes. Only the process handle held here may receive HUP.
    pub fn dispatch_signal(&self, plan: SignalPlan) -> io::Result<Dispatch> {
        let mut process = lock(&self.0);
        if !process.accepts(plan.source) {
            return Err(stale());
        }
        let pidfd = linux::pidfd(process.child.id()).ok_or_else(stale)?;
        let pair = Arc::clone(plan.staged.candidate());
        let Process {
            registration,
            checked,
            delivery,
            ..
        } = &mut *process;
        let reg = registration.as_mut().ok_or_else(stale)?;
        let current = delivery.confirmed.as_deref().ok_or_else(stale)?;
        if !std::ptr::eq(current, pair.previous()) {
            return Err(stale());
        }
        let status = plan.staged.replace(checked.as_ref().ok_or_else(stale)?)?;
        reg.owner.operation = plan.target.operation;
        let sent = status == SignalWrite::Installed && {
            // SAFETY: the descriptor was opened while holding our unreaped
            // child's lock. No user-supplied PID, group or siginfo pointer.
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    pidfd.as_raw_fd(),
                    libc::SIGHUP,
                    std::ptr::null::<libc::siginfo_t>(),
                    0_u32,
                ) == 0
            }
        };
        delivery.pending = Some(Arc::new(Attempt {
            target: plan.target,
            pair,
            sent,
        }));
        drop(process);
        Ok(if sent {
            Dispatch::AwaitingEvidence
        } else {
            Dispatch::Unknown
        })
    }

    /// A timeout is inconclusive. Reconciliation can only reread the pending
    /// pair. It never signals again or reopens the file for writing.
    pub async fn reconcile_signal(
        &self,
        target: ProcessOwner,
        deadline: Instant,
    ) -> Option<SignalProof> {
        let attempt = self
            .with_process(deadline, |process| process.waiting(target).cloned())
            .await?;
        if !attempt.sent {
            return None;
        }
        let facts = self
            .sample(
                attempt.pair.next(),
                Start::Signal {
                    previous: attempt.pair.previous(),
                },
                deadline,
            )
            .await?;
        Some(SignalProof {
            attempt,
            facts,
            expires: deadline,
        })
    }

    #[must_use]
    pub fn commit_signal(&self, proof: SignalProof) -> Option<(Arc<AuditedConfig>, RuntimeFacts)> {
        let mut process = self.0.try_lock().ok()?;
        let target = proof.attempt.target;
        if !Arc::ptr_eq(process.waiting(target)?, &proof.attempt) || Instant::now() >= proof.expires
        {
            return None;
        }
        let next = Arc::clone(proof.attempt.pair.next());
        process.registration.as_mut()?.owner = target;
        process.delivery.confirmed = Some(Arc::clone(&next));
        process.delivery.pending = None;
        process.delivery.refresh = None;
        drop(process);
        drop(proof.attempt);
        Some((next, proof.facts))
    }
}
