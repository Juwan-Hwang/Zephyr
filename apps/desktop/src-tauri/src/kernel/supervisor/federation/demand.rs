//! Per-primary request queue. Only a real selection or an intercepted business
//! request acquires a permit. The owner must hold it until the operation or
//! flow ends. There is no timer, probe or listener on the ordinary kernel path.
use super::super::{
    network, ManagedChild, PrimaryPeer, Process, ProcessOwner, ProcessRole, Supervisor,
};
use crate::kernel::state::AppliedConfig;
use std::{
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{sleep_until, timeout_at, Instant},
};
use zephyr_kernel::bridge::{
    Assignment, BridgeLifecycle, BridgePlan, Demand, HelperStopStatus, ReclaimOutcome,
    SessionToken, SourceId,
};
use zephyr_kernel_install::VerifiedBuild;

/// Dropping the owner revokes outstanding admissions. No caller-supplied
/// address, credentials, command line or controller request reaches this API.
pub struct HelperQueue {
    requests: mpsc::Sender<Request>,
}

struct Request {
    source: SourceId,
    deadline: Instant,
    reply: oneshot::Sender<HelperPermit>,
}

/// Neither a launch receipt nor a general-purpose proxy. The route belongs to
/// one plan. Check the permit again immediately before committing a selection.
pub struct HelperPermit {
    scope: Weak<Scope>,
    process: Weak<Mutex<Process>>,
    owner: ProcessOwner,
    closed: mpsc::UnboundedSender<SessionToken>,
    session: SessionToken,
}

impl HelperPermit {
    #[must_use]
    pub fn current(&self) -> bool {
        self.scope.upgrade().is_some_and(|scope| scope.current())
            && self
                .process
                .upgrade()
                .is_some_and(|process| ManagedChild(process).owns_helper(self.owner))
    }
}

impl Drop for HelperPermit {
    fn drop(&mut self) {
        let _ = self.closed.send(self.session);
    }
}

struct Scope {
    primary: PrimaryPeer,
    plan: Arc<BridgePlan>,
    source: Arc<str>,
    build: VerifiedBuild,
    grant: watch::Receiver<()>,
    network: watch::Receiver<u64>,
    queue: mpsc::WeakSender<Request>,
}

impl Scope {
    fn current(&self) -> bool {
        self.queue.strong_count() > 0
            && matches!(self.grant.has_changed(), Ok(false))
            && matches!(self.network.has_changed(), Ok(false))
            && self.primary.current()
    }

    async fn launch(self: &Arc<Self>, generation: u64, deadline: Instant) -> Option<Running> {
        let owner = ProcessOwner {
            run: self.primary.run,
            role: ProcessRole::Helper,
            operation: generation,
        };
        let scope = Arc::clone(self);
        let launch = tokio::task::spawn_blocking(move || {
            let active = || Instant::now() < deadline && scope.current();
            if !active() {
                return None;
            }
            let mut checked = scope
                .build
                .recheck_helper(&scope.plan, &scope.source, &active)
                .ok()?;
            checked.verify_for_admission().ok()?;
            if !active() {
                return None;
            }
            let child = Supervisor::spawn_checked(checked, owner).ok()?;
            active().then_some(child)
        });
        // If the caller times out, an unclaimed result owns and reaps any
        // late child. The exclusive descriptor prevents overlapping starts.
        let child = timeout_at(deadline, launch).await.ok()?.ok()??;
        child.confirm_helper(owner, &self.plan, deadline).await?;
        self.current().then_some(Running { child, owner })
    }
}

struct Running {
    child: ManagedChild,
    owner: ProcessOwner,
}

impl HelperQueue {
    /// Bind once to a confirmed bundled primary. The caller owns the grant
    /// sender and must invalidate it on profile, mode or authorization change.
    /// No helper process is launched during binding.
    #[must_use]
    pub fn bind(
        primary: &ManagedChild,
        applied: &AppliedConfig,
        plan: Arc<BridgePlan>,
        build: VerifiedBuild,
        grant: watch::Receiver<()>,
    ) -> Option<Self> {
        let run = applied.run;
        let source = applied.text.effective();
        if !primary.bundled_current(run)
            || build.identity() != &plan.build().identity
            || applied.text.delivered().as_bytes() != plan.primary()
            || !plan.matches(source, plan.build())
        {
            return None;
        }
        let (requests, inbox) = mpsc::channel(128);
        let scope = Arc::new(Scope {
            primary: primary.primary_peer(run),
            plan,
            source: Arc::from(source),
            build,
            grant,
            network: network::observe(),
            queue: requests.downgrade(),
        });
        if !scope.current() {
            return None;
        }
        tokio::spawn(serve(scope, inbox));
        Some(Self { requests })
    }

    /// The bounded queue holds concurrent first hits behind one checked
    /// launch. A cancelled caller cannot retain a pending or active lease.
    pub async fn acquire(&self, source: SourceId, deadline: Instant) -> Option<HelperPermit> {
        if deadline <= Instant::now() {
            return None;
        }
        let (reply, result) = oneshot::channel();
        timeout_at(deadline, async {
            self.requests
                .send(Request {
                    source,
                    deadline,
                    reply,
                })
                .await
                .ok()?;
            let permit = result.await.ok()?;
            (Instant::now() < deadline && permit.current()).then_some(permit)
        })
        .await
        .ok()
        .flatten()
    }
}

struct Worker {
    scope: Arc<Scope>,
    lifecycle: BridgeLifecycle,
    running: Option<Running>,
    epoch: Instant,
    idle: Option<Instant>,
    confirmed_idle: bool,
    closed: mpsc::UnboundedSender<SessionToken>,
}

impl Worker {
    fn now(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn arm_idle(&mut self) {
        self.confirmed_idle = false;
        self.idle = (self.running.is_some() && self.lifecycle.active_sessions() == 0)
            .then(|| Instant::now() + Duration::from_secs(1));
    }

    async fn request(&mut self, request: Request) {
        if request.reply.is_closed()
            || request.deadline <= Instant::now()
            || !self.scope.current()
            || !matches!(
                self.scope.plan.assignments().get(&request.source),
                Some(Assignment::Helper { .. })
            )
        {
            return;
        }
        if let Some(running) = &self.running {
            if !running.child.owns_helper(running.owner) {
                self.lifecycle.helper_failed(running.owner.operation);
                self.running = None;
                self.idle = None;
                return;
            }
        }
        let session = match self.lifecycle.demand(self.now()) {
            Demand::StartHelper {
                generation,
                request: pending,
            } => {
                let limit = request
                    .deadline
                    .min(Instant::now() + Duration::from_secs(30));
                let ready = self.scope.launch(generation, limit).await;
                if !self.lifecycle.finish_start(generation, ready.is_some()) {
                    return;
                }
                self.running = ready;
                let Demand::Forward { session } = self.lifecycle.admit_waiter(pending, self.now())
                else {
                    return;
                };
                session
            }
            Demand::Forward { session } => session,
            // This single worker serializes launch and stop. Requests that
            // arrive meanwhile stay in the bounded inbox with their deadlines.
            Demand::WaitForHelper {
                request: pending, ..
            } => {
                self.lifecycle.cancel_waiter(pending);
                return;
            }
            Demand::Blocked => return,
        };
        let Some(running) = &self.running else {
            return;
        };
        self.idle = None;
        let permit = HelperPermit {
            scope: Arc::downgrade(&self.scope),
            process: Arc::downgrade(&running.child.0),
            owner: running.owner,
            closed: self.closed.clone(),
            session,
        };
        let _ = request.reply.send(permit);
    }

    async fn check_sessions(&mut self, inbox: &mpsc::Receiver<Request>) {
        self.idle = None;
        let Some(running) = self.running.as_ref() else {
            return;
        };
        if !running.child.owns_helper(running.owner) {
            self.lifecycle.helper_failed(running.owner.operation);
            self.running = None;
            return;
        }
        let owner = running.child.identity();
        let ports = self
            .scope
            .plan
            .bindings()
            .entries()
            .map(|(_, entry)| entry.port())
            .collect();
        let idle = tokio::task::spawn_blocking(move || super::sessions::idle(owner?, &ports)).await;
        // Never infer inactivity from the DNS connection closing, a read
        // failure, or a quiet stream. Start the clock only on positive proof.
        if !matches!(idle, Ok(Some(true))) || !inbox.is_empty() {
            self.arm_idle();
        } else if !self.confirmed_idle {
            self.confirmed_idle = true;
            self.idle = Some(Instant::now() + Duration::from_secs(60));
        } else if running.child.owns_helper(running.owner) {
            self.retire().await;
        } else {
            self.lifecycle.helper_failed(running.owner.operation);
            self.running = None;
        }
    }

    async fn retire(&mut self) {
        self.idle = None;
        let Some(generation) = self.lifecycle.begin_reclaim(self.now()) else {
            return;
        };
        let Some(running) = self.running.take() else {
            return;
        };
        let stopped = tokio::task::spawn_blocking(move || running.child.terminate()).await;
        let status = if matches!(stopped, Ok(Ok(()))) {
            HelperStopStatus::Stopped
        } else {
            HelperStopStatus::Unknown
        };
        // An uncertain stop is terminal. Only an explicit new authorization
        // can replace the queue and must acquire the same process lease.
        let result = self.lifecycle.finish_reclaim(generation, status);
        debug_assert!(matches!(
            result,
            ReclaimOutcome::Stopped | ReclaimOutcome::Failed
        ));
    }
}

async fn serve(scope: Arc<Scope>, mut inbox: mpsc::Receiver<Request>) {
    let mut grant = scope.grant.clone();
    let mut network_events = scope.network.clone();
    let (closed, mut releases) = mpsc::unbounded_channel();
    let mut worker = Worker {
        scope,
        lifecycle: BridgeLifecycle::default(),
        running: None,
        epoch: Instant::now(),
        idle: None,
        confirmed_idle: false,
        closed,
    };
    loop {
        let idle = worker.idle;
        tokio::select! {
            biased;
            _ = grant.changed() => break,
            _ = network_events.changed() => break,
            Some(session) = releases.recv() => {
                if worker.lifecycle.close_session(session, worker.now()) {
                    worker.arm_idle();
                }
            }
            next = inbox.recv() => {
                let Some(request) = next else { break };
                worker.request(request).await;
            }
            _ = async { if let Some(deadline) = idle { sleep_until(deadline).await; } }, if idle.is_some() => {
                worker.check_sessions(&inbox).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn expired_and_abandoned_waiters_cannot_authorize_a_launch() {
        let (requests, mut inbox) = mpsc::channel(1);
        let queue = HelperQueue { requests };
        let source = SourceId::proxy_slot(0).unwrap();
        assert!(queue
            .acquire(source.clone(), Instant::now())
            .await
            .is_none());
        assert!(inbox.try_recv().is_err());
        let deadline = Instant::now() + Duration::from_secs(30);
        let request = tokio::select! {
            reply = queue.acquire(source, deadline) => panic!("unexpected admission {}", reply.is_some()),
            queued = inbox.recv() => queued.unwrap(),
        };
        assert!(request.reply.is_closed());
    }
}
