//! Helper readiness belongs to the exact checked process. A TCP accept, a
//! cached group tag or an unauthenticated SOCKS response is insufficient.
mod demand;
mod gate;
mod prepare;
mod selection;
pub(crate) use selection::Selection;
mod sessions;
#[cfg(target_os = "macos")]
use super::darwin as sockets;
#[cfg(target_os = "linux")]
use super::linux as sockets;
#[cfg(windows)]
use super::windows as sockets;
use super::{ManagedChild, ProcessOwner, ProcessRole};
pub use demand::{HelperPermit, HelperQueue};
use futures_util::stream::{FuturesUnordered, StreamExt as _};
pub use gate::LiveBridge;
pub(crate) use prepare::needs_helper;
pub use prepare::PreparedBridge;
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
    time::{sleep, timeout_at, Instant},
};
use zephyr_kernel::bridge::{BridgeEntry, BridgePlan};

/// Counts describe the delivered mapping, including after revocation.
/// They make no assertion about a running helper or reachable destinations.
#[derive(Clone, Copy, serde::Serialize)]
pub(crate) struct NodeAssignments {
    pub(crate) primary: usize,
    pub(crate) helper: usize,
}

/// Reject an operation which could replace the paired delivery or bypass
/// its rule-mode, ordinary-process proof. Call under the existing write guard.
pub(crate) fn require_standalone(app: &tauri::AppHandle) -> Result<(), String> {
    use tauri::Manager as _;
    let state = app.state::<crate::core_manager::CoreState>();
    let core = state.0.try_lock().map_err(|_busy| "Kernel state is busy")?;
    if core.process().is_some_and(ManagedChild::federated) {
        return Err("This change requires a new node federation preflight".to_owned());
    }
    drop(core);
    Ok(())
}

impl ManagedChild {
    pub(crate) fn node_assignments(&self) -> Option<NodeAssignments> {
        super::lock(&self.0)
            .bridge
            .as_ref()
            .map(|bridge| bridge.assignments)
    }

    pub(crate) fn federation_revoker(&self) -> Option<impl FnOnce() + 'static> {
        super::lock(&self.0)
            .bridge
            .as_ref()
            .map(LiveBridge::revoker)
    }

    pub(crate) fn federated(&self) -> bool {
        super::lock(&self.0).bridge.is_some()
    }

    fn owns_helper(&self, owner: ProcessOwner) -> bool {
        owner.role == ProcessRole::Helper
            && self.0.lock().is_ok_and(|mut process| {
                !process.requested
                    && process
                        .registration
                        .as_ref()
                        .is_some_and(|r| r.owner == owner)
                    && process.checked.as_ref().is_some_and(|c| c.is_helper())
                    && matches!(process.try_wait(), Ok(None))
            })
    }

    /// Establish positive and negative authentication evidence without a
    /// CONNECT command. This can never cause a remote dial or DNS lookup.
    pub async fn confirm_helper(
        &self,
        owner: ProcessOwner,
        plan: &BridgePlan,
        deadline: Instant,
    ) -> Option<()> {
        if !self.owns_helper(owner) || Instant::now() >= deadline {
            return None;
        }
        let receipt = self.0.lock().ok()?.checked.clone()?;
        if !receipt.checked_helper(plan) {
            return None;
        }
        timeout_at(deadline, async {
            // Bound both the live sockets and the work of each ownership scan.
            let mut entries = plan.bindings().entries().map(|(_, entry)| entry);
            loop {
                let batch: Vec<_> = entries.by_ref().take(8).collect();
                if batch.is_empty() {
                    break;
                }
                self.confirm_batch(owner, &batch, deadline).await?;
            }
            (self.owns_helper(owner) && Instant::now() < deadline).then_some(())
        })
        .await
        .ok()
        .flatten()
    }

    async fn confirm_batch(
        &self,
        owner: ProcessOwner,
        entries: &[&BridgeEntry],
        deadline: Instant,
    ) -> Option<()> {
        let process = self.0.try_lock().ok()?.identity?;
        let current = || self.owns_helper(owner) && Instant::now() < deadline;
        // All anonymous probes must be rejected before we open fresh sockets
        // for the password exchange. Only the initial bind may still be pending.
        for password in [false, true] {
            let sockets = loop {
                if !current() {
                    return None;
                }
                if let Some(sockets) = verified_connections(process, entries).await {
                    break sockets;
                }
                if password {
                    return None;
                }
                sleep(Duration::from_millis(5)).await;
            };
            if !current() {
                return None;
            }
            let mut pending = FuturesUnordered::new();
            for (mut socket, &entry) in sockets.into_iter().zip(entries) {
                pending.push(async move {
                    if password {
                        authenticate(&mut socket, entry).await
                    } else {
                        exchange(&mut socket, &[5, 1, 0], [5, 255]).await
                    }
                });
            }
            while let Some(confirmed) = pending.next().await {
                confirmed?;
            }
        }
        Some(())
    }
}

async fn verified_connections(
    process: super::OwnedPid,
    entries: &[&BridgeEntry],
) -> Option<Vec<TcpStream>> {
    use std::net::Ipv4Addr;
    // try_join_all preserves input order even if the ports accept out of order.
    let sockets = futures_util::future::try_join_all(
        entries
            .iter()
            .map(|entry| TcpStream::connect((Ipv4Addr::LOCALHOST, entry.port()))),
    )
    .await
    .ok()?;
    let mut peers = Vec::with_capacity(sockets.len());
    for (socket, entry) in sockets.iter().zip(entries) {
        let local = socket.local_addr().ok()?;
        if local.ip() != Ipv4Addr::LOCALHOST {
            return None;
        }
        peers.push((entry.port(), local.port()));
    }
    // connect may have completed before accept. On cancellation only the
    // port pairs can outlive the caller, never sockets or credentials.
    for wait_ms in [0, 5, 20] {
        if wait_ms != 0 {
            sleep(Duration::from_millis(wait_ms)).await;
        }
        let pairs = peers.clone();
        if tokio::task::spawn_blocking(move || sockets::owns_peers(process, &pairs))
            .await
            .ok()?
        {
            return Some(sockets);
        }
    }
    None
}

async fn exchange(stream: &mut TcpStream, request: &[u8], expected: [u8; 2]) -> Option<()> {
    stream.write_all(request).await.ok()?;
    let mut reply = [0; 2];
    stream.read_exact(&mut reply).await.ok()?;
    (reply == expected).then_some(())
}

async fn authenticate(stream: &mut TcpStream, entry: &BridgeEntry) -> Option<()> {
    exchange(stream, &[5, 1, 2], [5, 2]).await?;
    // RFC 1929 lengths count octets. Write credentials only to a process-
    // verified peer that has explicitly selected password authentication.
    let user = entry.username().as_bytes();
    let secret = entry.password().as_bytes();
    let mut request = Vec::with_capacity(user.len() + secret.len() + 3);
    request.extend([1, u8::try_from(user.len()).ok()?]);
    request.extend_from_slice(user);
    request.push(u8::try_from(secret.len()).ok()?);
    request.extend_from_slice(secret);
    exchange(stream, &request, [1, 0]).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn partial_accept_closes_the_batch_without_sending_any_bytes() -> std::io::Result<()> {
        let first = TcpListener::bind("127.0.0.1:0").await?;
        let queued = TcpListener::bind("127.0.0.1:0").await?;
        let entry = |port| BridgeEntry::new(port, "name".into(), "secret".into(), false).unwrap();
        let a = entry(first.local_addr()?.port());
        let b = entry(queued.local_addr()?.port());
        let owner = super::super::linux::identity(std::process::id()).unwrap();
        let entries = [&a, &b];
        timeout_at(Instant::now() + Duration::from_secs(3), async {
            let (result, accepted) =
                tokio::join!(verified_connections(owner, &entries), first.accept());
            assert!(result.is_none());
            for mut peer in [accepted?.0, queued.accept().await?.0] {
                assert_eq!(peer.read(&mut [0]).await?, 0);
            }
            std::io::Result::Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn refuses_downgrade_without_sending_credentials_or_destination() -> std::io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let entry =
            BridgeEntry::new(address.port(), "name".into(), "secret".into(), false).unwrap();
        let mut client = TcpStream::connect(address).await?;
        let (mut peer, _) = listener.accept().await?;
        peer.write_all(&[5, 0]).await?;
        assert!(authenticate(&mut client, &entry).await.is_none());
        drop(client);
        let mut received = Vec::new();
        peer.read_to_end(&mut received).await?;
        assert_eq!(received, [5, 1, 2]);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires ZEPHYR_RELEASE_DIR containing the pinned host archive"]
    async fn official_helper_proves_each_mapping_without_dialing(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use super::super::{RunRef, Supervisor};
        use std::{fs, path::Path};
        use zephyr_kernel::{
            bridge::BridgeMap, extension::pinned_plan, managed::NativeTrust, KernelKind, Mihomo,
        };
        let root = tempfile::tempdir()?;
        let kind = KernelKind::SingBox;
        let plan = pinned_plan(kind)?;
        let filename = plan.url.path().rsplit('/').next().ok_or("archive")?;
        let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
        let archive = fs::read(Path::new(&releases).join(filename))?;
        let probed =
            zephyr_kernel_install::StagedBuild::pinned(root.path(), kind, &archive)?.install()?;
        let source = format!("proxies:\n  - {{name: a, type: x-native, kernel: {0}, outbound: {{type: http, server: 192.0.2.1, server_port: 80}}}}\n  - {{name: b, type: x-native, kernel: {0}, outbound: {{type: http, server: 192.0.2.2, server_port: 80}}}}\nrules: ['NETWORK,UDP,REJECT','MATCH,b']\n", kind.id());
        let mut held = Vec::new();
        let mut entries = Vec::new();
        for index in 0..2 {
            let socket = TcpListener::bind("127.0.0.1:0").await?;
            let port = socket.local_addr()?.port();
            held.push(socket);
            let entry = BridgeEntry::new(
                port,
                format!("entry{index}"),
                uuid::Uuid::new_v4().to_string(),
                false,
            )
            .ok_or("entry")?;
            entries.push((index, entry));
        }
        let bindings = BridgeMap::new(kind, entries).ok_or("bindings")?;
        let delivery = BridgePlan::compile(
            &source,
            Mihomo::default(),
            probed.evidence.features(),
            true,
            NativeTrust::ApprovedSnapshot,
            bindings,
        )
        .map_err(|_issue| "compile")?;
        let checked = probed.build.check_helper(&delivery, &source, &|| true)?;
        let (supervisor, mut exits) = Supervisor::channel();
        let owner = ProcessOwner {
            role: ProcessRole::Helper,
            operation: 10,
            run: RunRef::new(1, 2),
        };
        drop(held);
        let child = supervisor.start_checked(checked, owner)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        for wrong in [
            ProcessOwner {
                role: ProcessRole::Primary,
                ..owner
            },
            ProcessOwner {
                operation: 11,
                ..owner
            },
        ] {
            assert!(child
                .confirm_helper(wrong, &delivery, deadline)
                .await
                .is_none());
        }
        child
            .confirm_helper(owner, &delivery, deadline)
            .await
            .ok_or("authentication")?;
        child.terminate()?;
        let exit = exits.try_recv()?.report;
        assert_eq!(exit.owner, owner);
        assert!(exit.requested);
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod supervised {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../bench/kernel/supervised.rs"
    ));
}
