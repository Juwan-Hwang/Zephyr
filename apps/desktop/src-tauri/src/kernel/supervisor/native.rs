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
