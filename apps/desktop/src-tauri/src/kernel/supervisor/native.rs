//! Native runs have no managed controller or system proxy authority. A local
//! handshake is evidence for a listener only, never external connectivity.
use super::{ManagedChild, ProcessOwner, ProcessRole};
use std::{sync::Arc, time::Duration};
use tokio::time::{sleep, timeout_at, Instant};
use zephyr_kernel_install::CheckedConfig;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NativeObservation {
    ProcessOnly,
    LocalHandshakes(usize),
}

impl ManagedChild {
    pub(crate) fn native_current(&self, owner: ProcessOwner) -> bool {
        self.native_receipt(owner)
            .is_some_and(|receipt| receipt.native_probes().is_some())
    }

    fn native_receipt(&self, owner: ProcessOwner) -> Option<Arc<CheckedConfig>> {
        let mut process = self.0.try_lock().ok()?;
        if owner.role != ProcessRole::Primary
            || process.requested
            || process.registration.as_ref()?.owner != owner
            || process.try_wait().ok()?.is_some()
        {
            return None;
        }
        let checked = Arc::clone(process.checked.as_ref()?);
        drop(process);
        Some(checked)
    }

    /// Never use a caller-supplied port or send credentials. Only probe the
    /// actual self-check receipt. A failed required probe cannot be downgraded
    /// to process-only evidence. Recheck ownership after every wait.
    pub async fn confirm_native(
        &self,
        owner: ProcessOwner,
        deadline: Instant,
    ) -> Option<NativeObservation> {
        timeout_at(deadline, async {
            let receipt = self.native_receipt(owner)?;
            let probes = receipt.native_probes()?;
            let current = || {
                Instant::now() < deadline
                    && self
                        .native_receipt(owner)
                        .is_some_and(|live| Arc::ptr_eq(&live, &receipt))
            };
            #[cfg(not(target_os = "linux"))]
            let _ = probes;
            #[cfg(target_os = "linux")]
            if !probes.is_empty() {
                for probe in probes {
                    loop {
                        if !current() {
                            return None;
                        }
                        if let Some(stream) = self.connect_loopback(probe.port, deadline).await {
                            crate::kernel::control::ready::handshake(stream, probe.scheme).await?;
                            break;
                        }
                        sleep(Duration::from_millis(25)).await;
                    }
                }
                return current().then_some(NativeObservation::LocalHandshakes(probes.len()));
            }
            // No verified peer transport on this platform, or no safe local
            // protocol handshake. Catch immediate exits, then keep observing.
            sleep(Duration::from_millis(250)).await;
            current().then_some(NativeObservation::ProcessOnly)
        })
        .await
        .ok()
        .flatten()
    }
}

/// The observation timer must not prolong a retired process or its build lease.
/// Drop the window on sleep, network change or loss of operation ownership.
pub struct NativeWindow {
    process: std::sync::Weak<std::sync::Mutex<super::Process>>,
    owner: ProcessOwner,
    evidence: NativeObservation,
    change: zephyr_kernel::recovery::Change,
    window: zephyr_kernel::recovery::Observation,
}

impl NativeWindow {
    #[must_use]
    pub fn begin(live: &super::recovery::NativeRun) -> Option<Self> {
        let change = zephyr_kernel::recovery::Change {
            operation: live.owner.operation,
            target: live.snapshot,
        };
        if live.owner.run.durable().ok()? != live.snapshot.run
            || !live.child.native_current(live.owner)
        {
            return None;
        }
        Some(Self {
            process: Arc::downgrade(&live.child.0),
            owner: live.owner,
            evidence: live.evidence,
            change,
            window: zephyr_kernel::recovery::Observation::new(change, std::time::Instant::now()),
        })
    }

    #[must_use]
    pub const fn change(&self) -> zephyr_kernel::recovery::Change {
        self.change
    }

    /// At most one probe in flight. Never substitute an external reachability
    /// result or weaker process-only evidence for a previously verified peer.
    pub async fn tick(&mut self) -> Option<zephyr_kernel::recovery::Health> {
        let child = ManagedChild(self.process.upgrade()?);
        let deadline = Instant::now() + Duration::from_secs(2);
        let status = child.confirm_native(self.owner, deadline).await;
        if child.try_wait().ok()?.is_some() {
            return Some(zephyr_kernel::recovery::Health::Restore);
        }
        self.window
            .sample(
                self.change,
                std::time::Instant::now(),
                status == Some(self.evidence),
            )
            .ok()
    }

    /// On the blocking pool under lifecycle ownership, after rechecking the
    /// network revision. A newer handoff or stop takes precedence on disk.
    pub fn promote(
        self,
        store: &mut zephyr_kernel_install::recovery::Store,
    ) -> std::io::Result<()> {
        let current = store.read()?;
        if !self
            .process
            .upgrade()
            .is_some_and(|process| ManagedChild(process).native_current(self.owner))
        {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        store.update(&current, |j| j.promote(&self.window))?;
        Ok(())
    }
}
