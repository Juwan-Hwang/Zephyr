//! Native runs have no managed controller or system proxy authority. A local
//! handshake is evidence for a listener only, never external connectivity.
use super::{ManagedChild, ProcessOwner, ProcessRole};
use std::{sync::Arc, time::Duration};
use tokio::time::{sleep, timeout_at, Instant};
use zephyr_kernel::recovery::{Health, Observation};
use zephyr_kernel_install::CheckedConfig;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NativeObservation {
    ProcessOnly,
    LocalHandshakes(usize),
}

impl ManagedChild {
    pub(crate) fn native_current(&self, owner: ProcessOwner) -> bool {
        self.0
            .lock()
            .ok()
            .and_then(|mut process| Self::receipt(&mut process, owner))
            .is_some_and(|receipt| receipt.native_probes().is_some())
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
            #[cfg(not(target_os = "linux"))]
            let _ = probes;
            #[cfg(target_os = "linux")]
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

/// The observation timer must not prolong a retired process or its build lease.
/// Drop the window on sleep, network change or loss of operation ownership.
pub struct NativeWindow {
    process: std::sync::Weak<std::sync::Mutex<super::Process>>,
    owner: ProcessOwner,
    evidence: NativeObservation,
    change: zephyr_kernel::recovery::Change,
    window: Observation,
    network: tokio::sync::watch::Receiver<u64>,
    last_check: std::time::SystemTime,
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
            window: Observation::new(change, std::time::Instant::now()),
            network: super::network::observe(),
            last_check: std::time::SystemTime::now(),
        })
    }

    #[must_use]
    pub const fn change(&self) -> zephyr_kernel::recovery::Change {
        self.change
    }

    /// A sleep may elapse on the wall clock while monotonic time is paused.
    /// A delayed callback or clock correction cannot establish stable health.
    fn interrupted(&self) -> bool {
        self.network.has_changed().unwrap_or(true)
            || !self
                .last_check
                .elapsed()
                .is_ok_and(|gap| gap <= Duration::from_secs(5))
    }

    pub(crate) fn restart_observation(&mut self) {
        drop(self.network.borrow_and_update());
        self.window = Observation::new(self.change, std::time::Instant::now());
        self.last_check = std::time::SystemTime::now();
    }

    #[must_use]
    pub(crate) fn evidence_current(&self) -> bool {
        !self.interrupted()
    }

    /// At most one probe in flight. A network notification drops the old
    /// future. Never add a timeout across sleep to the local failure count.
    pub async fn tick(&mut self) -> Option<Health> {
        let child = ManagedChild(self.process.upgrade()?);
        if self.interrupted() {
            self.restart_observation();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        let status = tokio::select! {
            biased;
            changed = self.network.changed() => {
                changed.ok()?;
                self.restart_observation();
                return Some(Health::Pending);
            }
            observed = child.confirm_native(self.owner, deadline) => observed,
        };
        if child.try_wait().ok()?.is_some() {
            return Some(Health::Restore);
        }
        if self.interrupted() {
            self.restart_observation();
            return Some(Health::Pending);
        }
        self.last_check = std::time::SystemTime::now();
        self.window
            .sample(
                self.change,
                std::time::Instant::now(),
                status == Some(self.evidence),
            )
            .ok()
    }

    /// No lifecycle guard or strong process reference survives the timer.
    pub async fn wait(&mut self) -> Option<Health> {
        loop {
            sleep(Duration::from_millis(750)).await;
            match self.tick().await? {
                Health::Pending => (),
                decision @ (Health::Stable | Health::Restore) => return Some(decision),
            }
        }
    }

    /// On the blocking pool under lifecycle ownership, after rechecking the
    /// network revision. A newer handoff or stop takes precedence on disk.
    pub fn promote(
        &self,
        store: &mut zephyr_kernel_install::recovery::Store,
    ) -> std::io::Result<()> {
        let current = store.read()?;
        if store.stop_requested()?
            || !self.evidence_current()
            || !self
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
    #[cfg(target_os = "linux")]
    if retiring.is_some_and(|pid| super::linux::owns_listeners(pid, &conflicts)) {
        return Ok(());
    }
    #[cfg(not(target_os = "linux"))]
    let _ = retiring;
    Err(ErrorKind::AddrInUse.into())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::net::{TcpListener, UdpSocket};
    use zephyr_kernel::NativeTransport;

    #[test]
    fn native_bind_conflicts_require_the_live_owner_for_each_transport() -> std::io::Result<()> {
        let owner = super::super::linux::identity(std::process::id())
            .ok_or(std::io::ErrorKind::NotFound)?;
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
