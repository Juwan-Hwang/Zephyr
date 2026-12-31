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
        self.current_native(owner).is_some()
    }

    pub(crate) fn native_version(&self, owner: ProcessOwner) -> Option<String> {
        Some(self.current_native(owner)?.identity().version.raw.clone())
    }

    fn current_native(&self, owner: ProcessOwner) -> Option<Arc<CheckedConfig>> {
        self.0
            .lock()
            .ok()
            .and_then(|mut process| Self::receipt(&mut process, owner))
            .filter(|receipt| receipt.native_probes().is_some())
    }

    fn receipt(process: &mut super::Process, owner: ProcessOwner) -> Option<Arc<CheckedConfig>> {
        if owner.role != ProcessRole::Primary
            || process.requested
            || process.registration.as_ref()?.owner != owner
            || process.try_wait().ok()?.is_some()
        {
            return None;
        }
        process.checked.clone()
    }

    // Opening the monitor's pidfd can race the first readiness sample. Wait
    // only for transient contention, within the caller's overall deadline.
    async fn native_receipt(&self, owner: ProcessOwner) -> Option<Arc<CheckedConfig>> {
        loop {
            match self.0.try_lock() {
                Ok(mut process) => return Self::receipt(&mut process, owner),
                Err(std::sync::TryLockError::Poisoned(_)) => return None,
                Err(std::sync::TryLockError::WouldBlock) => (),
            }
            sleep(Duration::from_millis(5)).await;
        }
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
            let receipt = self.native_receipt(owner).await?;
            let probes = receipt.native_probes()?;
            let current = || async {
                self.native_receipt(owner)
                    .await
                    .is_some_and(|live| Arc::ptr_eq(&live, &receipt))
                    && Instant::now() < deadline
            };
            #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
            let _ = probes;
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            if !probes.is_empty() {
                for probe in probes {
                    loop {
                        if !current().await {
                            return None;
                        }
                        if let Some(stream) = self.connect_loopback(probe.port, deadline).await {
                            crate::kernel::control::ready::handshake(stream, probe.scheme).await?;
                            break;
                        }
                        sleep(Duration::from_millis(25)).await;
                    }
                }
                return current()
                    .await
                    .then_some(NativeObservation::LocalHandshakes(probes.len()));
            }
            // No verified peer transport on this platform, or no safe local
            // protocol handshake. Catch immediate exits, then keep observing.
            sleep(Duration::from_millis(250)).await;
            current().await.then_some(NativeObservation::ProcessOnly)
        })
        .await
        .ok()
        .flatten()
    }
}

/// Bind without sending data. This check grants no right to use a controller.
/// Only a live, verified old owner can excuse a conflict. Recheck after start
/// via the candidate receipt since releasing a temporary bind opens a race.
pub fn check_listeners(
    requested: &std::collections::BTreeSet<(std::net::SocketAddr, zephyr_kernel::NativeTransport)>,
    retiring: Option<super::OwnedPid>,
) -> std::io::Result<()> {
    use std::io::ErrorKind;
    use std::net::UdpSocket;
    use tokio::net::TcpSocket;
    use zephyr_kernel::NativeTransport;
    let mut conflicts = std::collections::BTreeSet::new();
    for &(address, transport) in requested {
        if !address.ip().is_loopback() || address.port() == 0 {
            return Err(ErrorKind::InvalidInput.into());
        }
        let result = match transport {
            NativeTransport::Tcp => {
                // A temporary listener could accept a user connection and drop it.
                let socket = if address.is_ipv4() {
                    TcpSocket::new_v4()?
                } else {
                    TcpSocket::new_v6()?
                };
                #[cfg(unix)]
                socket.set_reuseaddr(true)?;
                socket.bind(address)
            }
            NativeTransport::Udp => UdpSocket::bind(address).map(drop),
        };
        if let Err(error) = result {
            if error.kind() != ErrorKind::AddrInUse {
                return Err(error);
            }
            conflicts.insert((address, transport));
        }
    }
    if conflicts.is_empty() {
        return Ok(());
    }
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    if retiring.is_some_and(|pid| super::owns_listeners(pid, &conflicts)) {
        return Ok(());
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    let _ = retiring;
    Err(ErrorKind::AddrInUse.into())
}

#[cfg(all(test, any(target_os = "linux", windows, target_os = "macos")))]
mod tests {
    use super::*;
    use std::net::{TcpListener, UdpSocket};
    use zephyr_kernel::NativeTransport;

    #[test]
    fn native_bind_conflicts_require_the_live_owner_for_each_transport() -> std::io::Result<()> {
        #[cfg(target_os = "linux")]
        let identity = super::super::linux::identity(std::process::id());
        #[cfg(target_os = "macos")]
        let identity = super::super::macos_root::identity(std::process::id());
        #[cfg(windows)]
        let identity = {
            // SAFETY: the current process pseudo-handle needs no cleanup.
            let handle = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() };
            super::super::windows::identity_handle(handle, std::process::id())
        };
        let owner = identity.ok_or(std::io::ErrorKind::NotFound)?;
        for ip in ["127.0.0.1", "::1"] {
            let tcp = TcpListener::bind((ip, 0))?;
            let address = tcp.local_addr()?;
            let udp = UdpSocket::bind(address)?;
            let binds = std::collections::BTreeSet::from([
                (address, NativeTransport::Tcp),
                (address, NativeTransport::Udp),
            ]);
            assert!(check_listeners(&binds, None).is_err());
            let mut stale = owner;
            stale.started_at += 1;
            assert!(check_listeners(&binds, Some(stale)).is_err());
            check_listeners(&binds, Some(owner))?;
            drop(tcp);
            assert!(check_listeners(&binds, None).is_err());
            drop(udp);
            check_listeners(&binds, None)?;
        }
        Ok(())
    }
}
