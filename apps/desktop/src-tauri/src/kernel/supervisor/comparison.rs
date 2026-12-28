//! A probe is never a primary or a helper. It has no production listener,
//! output reader, recovery policy or shared working directory.
use super::{lock, monitor, ManagedChild, ProcessOwner, ProcessRole, Registration, Supervisor};
use crate::kernel::control::ready::get;
use hyper::{body::Bytes, StatusCode};
use std::{io, net::TcpListener, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    sync::Semaphore,
    time::{sleep, timeout_at, Instant},
};
use zephyr_kernel::{
    comparison::{Pair, Report, Scope, MAX_REPLY},
    singbox::comparison::ProbePath,
    ClashRequest, KernelKind,
};
use zephyr_kernel_install::{
    recovery::{BundledLaunch, ProbeLaunch},
    ProbedBuild,
};

static SLOT: Semaphore = Semaphore::const_new(1);
type Permit = Arc<tokio::sync::SemaphorePermit<'static>>;

pub(super) struct Lease {
    _launch: ProbeLaunch,
    _permit: Permit,
}

pub(crate) struct Comparison {
    pub root: PathBuf,
    pub bundled: Arc<BundledLaunch>,
    pub extension: Arc<ProbedBuild>,
    pub path: ProbePath,
    pub scope: Scope,
    pub owner: ProcessOwner,
    pub active: Arc<dyn Fn() -> bool + Send + Sync>,
}

struct Probe {
    child: ManagedChild,
    secret: String,
    port: u16,
}

impl Comparison {
    fn start(&self, kind: KernelKind, permit: Permit) -> io::Result<Probe> {
        let supervisor = Supervisor::installed()?;
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let secret = uuid::Uuid::new_v4().simple().to_string();
        let active = self.active.as_ref();
        let launch = match kind {
            KernelKind::Mihomo => ProbeLaunch::bundled(
                &self.root,
                self.bundled.clone(),
                &self.path,
                port,
                &secret,
                active,
            )?,
            KernelKind::SingBox => ProbeLaunch::extension(
                &self.root,
                self.extension.clone(),
                &self.path,
                port,
                &secret,
                active,
            )?,
            KernelKind::Xray => return Err(io::ErrorKind::Unsupported.into()),
        };
        let command = launch.command(active)?;
        drop(listener);
        let child = Supervisor::spawn(command)?;
        {
            let mut process = lock(&child.0);
            process.probe = Some(Lease {
                _launch: launch,
                _permit: permit,
            });
            process.registration = Some(Registration {
                owner: ProcessOwner {
                    role: ProcessRole::Probe,
                    ..self.owner
                },
                kind,
                output: None,
                exits: supervisor.exits.clone(),
            });
        }
        tauri::async_runtime::spawn(monitor(Arc::downgrade(&child.0)));
        Ok(Probe {
            child,
            secret,
            port,
        })
    }

    pub(crate) async fn run(self: Arc<Self>, tun: bool) -> Option<Report> {
        let permit = Arc::new(SLOT.try_acquire().ok()?);
        let start = Instant::now();
        let mut pair = Pair::new(
            self.scope.clone(),
            self.bundled.identity(),
            self.extension.build.identity(),
        )?;
        while let Some(build) = pair.next_build() {
            if !(self.active)() {
                return None;
            }
            let launch = self.clone();
            let lease = permit.clone();
            let kind = build.kind;
            let probe = tokio::task::spawn_blocking(move || launch.start(kind, lease))
                .await
                .ok()?
                .ok()?;
            let request = pair.request()?;
            let delay = probe.delay(&request, self.scope.timeout_ms, self.active.as_ref());
            let reply = tokio::select! {
                reply = delay => reply,
                () = self.cancelled() => None,
            };
            // Wait for actual exit before opening another home, even on failure.
            tokio::task::spawn_blocking(move || probe.child.terminate())
                .await
                .ok()?
                .ok()?;
            if !(self.active)() {
                return None;
            }
            pair.record_reply(&self.scope, build, reply.as_deref());
        }
        // The two implementations do not attest identical timing boundaries.
        Some(pair.finish(start.elapsed().as_millis().try_into().ok()?, tun, false))
    }

    async fn cancelled(&self) {
        while (self.active)() {
            sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Probe {
    async fn delay(
        &self,
        request: &ClashRequest,
        ms: u32,
        active: &(dyn Fn() -> bool + Send + Sync),
    ) -> Option<Bytes> {
        let ready = Instant::now() + Duration::from_secs(4);
        let current = || active() && matches!(self.child.try_wait(), Ok(None));
        timeout_at(ready, async {
            while current() {
                if let Some(stream) = self.child.connect_loopback(self.port, ready).await {
                    let version = ClashRequest::version();
                    get(
                        stream,
                        "invalid-challenge",
                        &version,
                        StatusCode::UNAUTHORIZED,
                        4096,
                        current,
                    )
                    .await?;
                    let stream = self.child.connect_loopback(self.port, ready).await?;
                    get(
                        stream,
                        &self.secret,
                        &version,
                        StatusCode::OK,
                        4096,
                        current,
                    )
                    .await?;
                    return Some(());
                }
                sleep(Duration::from_millis(30)).await;
            }
            None
        })
        .await
        .ok()??;
        let deadline = Instant::now() + Duration::from_millis(u64::from(ms) + 250);
        timeout_at(deadline, async {
            let stream = self.child.connect_loopback(self.port, deadline).await?;
            get(
                stream,
                &self.secret,
                request,
                StatusCode::OK,
                MAX_REPLY,
                current,
            )
            .await
        })
        .await
        .ok()?
    }
}
