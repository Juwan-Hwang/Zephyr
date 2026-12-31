//! A dedicated, bounded TCP DNS listener for the primary's per-slot proxy
//! lookups. It never sees a client destination or forwards application data.
use super::super::{ManagedChild, PrimaryPeer, Supervisor};
use super::{HelperPermit, HelperQueue};
use crate::kernel::state::AppliedConfig;
use std::{net::Ipv4Addr, sync::Arc, time::Duration};
use tokio::{
    io::AsyncReadExt as _,
    net::{TcpListener, TcpStream},
    sync::watch,
    task::{JoinHandle, JoinSet},
    time::{timeout_at, Instant},
};
use zephyr_kernel::bridge::{BridgePlan, SourceId};
use zephyr_kernel_install::VerifiedBuild;

/// The run owns both the resolver and the authority to admit selections.
/// Revocation also cancels in-flight requests, including work on blocking
/// threads which may outlive the task waiting for their result.
pub struct LiveBridge {
    pub(super) assignments: super::NodeAssignments,
    service: JoinHandle<()>,
    grant: watch::Sender<()>,
    pub(super) access: super::selection::Access,
}

impl Drop for LiveBridge {
    fn drop(&mut self) {
        self.grant.send_replace(());
        self.service.abort();
    }
}

impl LiveBridge {
    /// Keep the reserved resolver and probe restrictions until the primary
    /// retires. A revoked delivery answers negatively and cannot start again.
    pub(super) fn revoker(&self) -> impl FnOnce() + 'static {
        let grant = self.grant.clone();
        move || grant.send_replace(())
    }

    /// Consume the very socket reserved before rendering. This does not wake
    /// the helper. The run owner must drop this handle when retiring the run.
    #[must_use]
    pub(super) fn activate(
        supervisor: &Supervisor,
        listener: TcpListener,
        primary: &ManagedChild,
        applied: &AppliedConfig,
        plan: Arc<BridgePlan>,
        build: VerifiedBuild,
        checked: zephyr_kernel_install::CheckedConfig,
    ) -> Option<Self> {
        let address = listener.local_addr().ok()?;
        if address.ip() != Ipv4Addr::LOCALHOST || address.port() != plan.dial_gate()?.port() {
            return None;
        }
        // Paired compilation requires exactly one binding per helper slot.
        // Count once here, never by scanning nodes on session refresh.
        let helper = plan.bindings().entries().count();
        let assignments = super::NodeAssignments {
            primary: plan.assignments().len().checked_sub(helper)?,
            helper,
        };
        let (grant, authorization) = watch::channel(());
        let queue = Arc::new(HelperQueue::bind(
            supervisor,
            primary,
            applied,
            Arc::clone(&plan),
            build,
            checked,
            authorization,
        )?);
        let gate = Arc::new(Gate {
            primary: primary.primary_peer(applied.run),
            plan: Arc::clone(&plan),
            queue: Arc::clone(&queue),
        });
        let service = tokio::spawn(gate.serve(listener));
        Some(Self {
            assignments,
            service,
            grant,
            access: super::selection::Access { plan, queue },
        })
    }

    /// Keep the permit until the controller confirms the actual selection.
    pub async fn select(&self, source: SourceId, deadline: Instant) -> Option<HelperPermit> {
        if self.service.is_finished() {
            return None;
        }
        self.access.queue.acquire(source, deadline).await
    }
}

struct Gate {
    primary: PrimaryPeer,
    plan: Arc<BridgePlan>,
    queue: Arc<HelperQueue>,
}

impl Gate {
    async fn serve(self: Arc<Self>, listener: TcpListener) {
        let mut clients = JoinSet::new();
        loop {
            tokio::select! {
                _ = clients.join_next(), if !clients.is_empty() => {}
                result = listener.accept(), if clients.len() < 128 => {
                    let Ok((socket, peer)) = result else { break };
                    if peer.ip() != Ipv4Addr::LOCALHOST {
                        continue;
                    }
                    let gate = Arc::clone(&self);
                    clients.spawn(async move {
                        let deadline = Instant::now() + Duration::from_secs(5);
                        let _ = timeout_at(deadline, gate.reply(socket, deadline)).await;
                    });
                }
            }
        }
    }

    async fn reply(&self, mut socket: TcpStream, deadline: Instant) -> Option<()> {
        let gate = self.plan.dial_gate()?;
        let mut frame = [0; 96];
        let count = usize::from(socket.read_u16().await.ok()?);
        let request = frame.get_mut(..count)?;
        socket.read_exact(request).await.ok()?;
        let query = gate.query(request)?;
        if !self.primary.current() {
            return None;
        }
        // The held socket pins the four-tuple. Here the primary is the TCP
        // client, so match its *local* port first when looking up the inode.
        let process = self.primary.process.upgrade()?.lock().ok()?.identity?;
        let local = socket.peer_addr().ok()?.port();
        let remote = gate.port();
        let owned =
            tokio::task::spawn_blocking(move || super::sockets::owns_peer(process, local, remote))
                .await
                .ok()?;
        if !owned || !self.primary.current() {
            return None;
        }
        let permit = self.queue.acquire(query.source().clone(), deadline).await;
        let ready = permit.as_ref().is_some_and(HelperPermit::current);
        let answer = query.answer(ready);
        let length = u16::try_from(answer.len()).ok()?;
        let mut response = Vec::with_capacity(2 + answer.len());
        response.extend(length.to_be_bytes());
        response.extend(answer);
        write_response(&socket, &response, usize::MAX, || {
            self.primary.current() && (!ready || permit.as_ref().is_some_and(HelperPermit::current))
        })
        .await
    }
}

async fn write_response(
    socket: &TcpStream,
    response: &[u8],
    max_chunk: usize,
    current: impl Fn() -> bool,
) -> Option<()> {
    let mut offset = 0;
    while offset < response.len() {
        socket.writable().await.ok()?;
        if !current() {
            return None;
        }
        let end = offset.saturating_add(max_chunk.max(1)).min(response.len());
        match socket.try_write(response.get(offset..end)?) {
            Ok(0) => return None,
            Ok(written) => offset += written,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => (),
            Err(_) => return None,
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn completes_a_frame_across_forced_short_writes() -> std::io::Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let mut peer = TcpStream::connect(listener.local_addr()?).await?;
        let (socket, _) = listener.accept().await?;
        let expected = b"\0\x05ready";
        assert!(write_response(&socket, expected, 1, || true)
            .await
            .is_some());
        let mut received = vec![0; expected.len()];
        peer.read_exact(&mut received).await?;
        assert_eq!(received, expected);
        Ok(())
    }
}
