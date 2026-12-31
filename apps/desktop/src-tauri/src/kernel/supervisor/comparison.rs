//! A probe is never a primary or a helper. It has no production listener,
//! output reader, recovery policy or shared working directory.
use super::{lock, monitor, ManagedChild, ProcessOwner, ProcessRole, Registration, Supervisor};
use crate::kernel::control::ready::{child_health, get};
use hyper::{body::Bytes, StatusCode};
use std::{
    io,
    net::TcpListener,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::time::{sleep, timeout_at, Instant};
use zephyr_kernel::{
    comparison::{Pair, ProbePath, Report, Scope, MAX_REPLY},
    ClashRequest, KernelKind,
};
use zephyr_kernel_install::{
    recovery::{BundledLaunch, ProbeLaunch},
    ProbedBuild,
};

static BUSY: AtomicBool = AtomicBool::new(false);

// No queue: the last owner (comparison, launch worker or child) releases
// the slot, including when the caller disappears during a blocking launch.
struct Slot;

impl Slot {
    fn acquire() -> Option<Arc<Self>> {
        BUSY.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Arc::new(Self))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}

pub(super) struct Lease {
    _launch: ProbeLaunch,
    _permit: Arc<Slot>,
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
    kind: KernelKind,
    secret: String,
    port: u16,
}

impl Comparison {
    fn start(&self, kind: KernelKind, permit: Arc<Slot>) -> io::Result<Probe> {
        let supervisor = Supervisor::installed()?;
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let secret = uuid::Uuid::new_v4().simple().to_string();
        let active = self.active.as_ref();
        let launch = match kind {
            KernelKind::Mihomo => ProbeLaunch::bundled(
                &self.root,
                Arc::clone(&self.bundled),
                &self.path,
                port,
                &secret,
                active,
            )?,
            KernelKind::SingBox => ProbeLaunch::extension(
                &self.root,
                Arc::clone(&self.extension),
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
            kind,
            secret,
            port,
        })
    }

    pub(crate) async fn run(self: Arc<Self>, tun: bool) -> Option<Report> {
        let permit = Slot::acquire()?;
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
            let launch = Arc::clone(&self);
            let lease = Arc::clone(&permit);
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
            #[cfg(test)]
            let (retiring, monitor_ref, peak, pss) = {
                let retiring = std::time::Instant::now();
                let owner = probe.child.identity().expect("missing probe identity");
                let (_, peak, pss) = super::memory::sample(owner).expect("probe memory");
                (retiring, Arc::clone(&probe.child.0), peak, pss)
            };
            tokio::task::spawn_blocking(move || probe.child.terminate())
                .await
                .ok()?
                .ok()?;
            #[cfg(test)]
            {
                let mut process = lock(&monitor_ref);
                assert!(process.probe.is_none() && process.child.try_wait().unwrap().is_some());
                drop(process);
                let elapsed = retiring.elapsed();
                assert!(elapsed <= Duration::from_secs(5));
                assert!(peak > 0 && pss > 0);
                println!(
                    "PROBE_SAMPLE {}",
                    serde_json::json!({"kind": kind, "peak_rss_kib": peak,
                        "pss_kib": pss, "retire_us": elapsed.as_micros()})
                );
            }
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

#[test]
fn cancelled_caller_cannot_release_a_launch_workers_slot() {
    let caller = Slot::acquire().unwrap();
    let worker = Arc::clone(&caller);
    drop(caller);
    assert!(Slot::acquire().is_none());
    drop(worker);
    assert!(Slot::acquire().is_some());
}

impl Probe {
    async fn authenticated(
        &self,
        until: Instant,
        current: impl Fn() -> bool + Send + Sync + Copy,
    ) -> Option<()> {
        if self.kind == KernelKind::Mihomo {
            // The version endpoint can answer before the fresh process has
            // loaded the selected path. A probe must have no proxy listener.
            return child_health(
                &self.child,
                self.port,
                &self.secret,
                None,
                until.saturating_duration_since(Instant::now()),
            )
            .await
            .then_some(());
        }
        let version = ClashRequest::version();
        for (secret, status) in [
            ("invalid-challenge", StatusCode::UNAUTHORIZED),
            (self.secret.as_str(), StatusCode::OK),
        ] {
            let stream = self.child.connect_loopback(self.port, until).await?;
            get(stream, secret, &version, status, 4096, current).await?;
        }
        Some(())
    }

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
                if self.authenticated(ready, current).await.is_some() && current() {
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
