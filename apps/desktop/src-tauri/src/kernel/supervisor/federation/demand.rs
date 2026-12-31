//! Per-primary request queue. Only a real selection or an intercepted business
//! request acquires a permit. The owner must hold it until the operation or
//! flow ends. There is no timer, probe or listener on the ordinary kernel path.
use super::super::{
    network, ManagedChild, PrimaryPeer, Process, ProcessOwner, ProcessRole, Supervisor,
};
use crate::kernel::state::AppliedConfig;
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, Weak,
    },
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
use zephyr_kernel_install::{recovery::Retry, VerifiedBuild};

// The queue-local lifecycle generation starts over after replacement. Never
// reuse it as a process operation or durable retry key in the same GUI session.
fn operation() -> Option<u64> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
}

/// Dropping the owner revokes outstanding admissions. No caller-supplied
/// address, credentials, command line or controller request reaches this API.
pub struct HelperQueue {
    requests: mpsc::Sender<Request>,
}

struct Request {
    created: Instant,
    network: u64,
    source: SourceId,
    deadline: Instant,
    reply: oneshot::Sender<HelperPermit>,
}

/// Neither a launch receipt nor a general-purpose proxy. The route belongs to
/// one plan. Check the permit again immediately before committing a selection.
pub struct HelperPermit {
    scope: Weak<Scope>,
    network: u64,
    process: Weak<Mutex<Process>>,
    owner: ProcessOwner,
    closed: mpsc::UnboundedSender<SessionToken>,
    session: SessionToken,
}

impl HelperPermit {
    #[must_use]
    pub fn current(&self) -> bool {
        network::awake_at(self.network)
            && self.scope.upgrade().is_some_and(|scope| scope.current())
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
    supervisor: Supervisor,
    primary: PrimaryPeer,
    plan: Arc<BridgePlan>,
    source: Arc<str>,
    build: VerifiedBuild,
    checked: zephyr_kernel_install::CheckedConfig,
    grant: watch::Receiver<()>,
    verified_network: AtomicU64,
    queue: mpsc::WeakSender<Request>,
}

impl Scope {
    fn current(&self) -> bool {
        network::awake_at(self.verified_network.load(Ordering::Acquire)) && self.authorized()
    }

    fn authorized(&self) -> bool {
        self.queue.strong_count() > 0
            && matches!(self.grant.has_changed(), Ok(false))
            && self.primary.current()
    }

    /// Only the delivered, immutable projection may supply the credentials.
    /// Never use the latest disk file, a discovered port or a cached success.
    async fn check_primary(&self, revision: u64, until: Instant) -> Option<()> {
        use crate::core_manager::core::core_process::extract_configured_proxy_endpoint_from_yaml;
        use crate::kernel::control::ready;
        use zephyr_kernel::control::{Fact, Mode};

        let plan = Arc::clone(&self.plan);
        let (port, secret, proxy) = tokio::task::spawn_blocking(move || {
            let yaml: serde_yaml::Value = serde_yaml::from_slice(plan.primary()).ok()?;
            let controller = yaml
                .get("external-controller")?
                .as_str()?
                .parse::<std::net::SocketAddrV4>()
                .ok()?;
            let secret = yaml.get("secret")?.as_str()?.to_owned();
            let proxy = extract_configured_proxy_endpoint_from_yaml(&yaml)?;
            (controller.ip().is_loopback() && controller.port() != 0).then_some((
                controller.port(),
                secret,
                proxy,
            ))
        })
        .await
        .ok()??;
        let current = || network::awake_at(revision) && self.authorized();
        let (facts, authentication) = ready::health(
            &secret,
            until,
            || self.primary.connect(port, until),
            current,
        )
        .await?;
        if facts.mode != Fact::Kernel(Mode::Rule)
            || facts.tun_enabled != Fact::Kernel(false)
            || facts.endpoint != Fact::Kernel(Some(proxy))
            || !current()
        {
            return None;
        }
        ready::bundled_handshake(
            self.primary.connect(proxy.port, until).await?,
            proxy.scheme,
            authentication,
        )
        .await
    }

    async fn retry(self: &Arc<Self>, previous: u64, request: &Request) -> Option<Retry> {
        let mut failed = self.primary.run.durable().ok()?;
        failed.apply = previous;
        let scope = Arc::clone(self);
        let ticket = tokio::task::spawn_blocking(move || scope.build.helper_retry(failed))
            .await
            .ok()?
            .ok()?
            .ok()?;
        let due = Instant::from_std(ticket.due());
        if due >= request.deadline {
            return None;
        }
        sleep_until(due).await;
        (!request.reply.is_closed() && self.current() && Instant::now() < request.deadline)
            .then_some(ticket)
    }

    async fn launch(
        self: &Arc<Self>,
        generation: u64,
        operation: u64,
        ticket: Option<Retry>,
        deadline: Instant,
    ) -> Option<Running> {
        let owner = ProcessOwner {
            run: self.primary.run,
            role: ProcessRole::Helper,
            operation,
        };
        let scope = Arc::clone(self);
        let launch = tokio::task::spawn_blocking(move || {
            let active = || Instant::now() < deadline && scope.current();
            if !active() {
                return None;
            }
            let checked = scope
                .checked
                .renew_helper(&scope.plan, &scope.source, &active)
                .ok()?;
            if !active() {
                return None;
            }
            if let Some(permit) = ticket {
                scope.build.charge_helper_retry(permit).ok()?;
                if !active() {
                    return None;
                }
            }
            let child = scope.supervisor.monitored(checked, owner).ok()?;
            active().then_some(child)
        });
        // If the caller times out, an unclaimed result owns and reaps any
        // late child. The exclusive descriptor prevents overlapping starts.
        let child = timeout_at(deadline, launch).await.ok()?.ok()??;
        #[cfg(all(test, target_os = "linux"))]
        if generation == 1 {
            let _ = self.supervisor.first_helper_spawned.set(Instant::now());
            if let Some(started) = &self.supervisor.stall_first_helper {
                started.notify_one();
                sleep_until(deadline).await;
            }
        }
        child.confirm_helper(owner, &self.plan, deadline).await?;
        self.current().then_some(Running {
            child,
            owner,
            generation,
        })
    }
}

struct Running {
    generation: u64,
    child: ManagedChild,
    owner: ProcessOwner,
}

impl HelperQueue {
    /// Bind once to a confirmed bundled primary. The caller owns the grant
    /// sender and must invalidate it on profile, mode or authorization change.
    /// No helper process is launched during binding.
    #[must_use]
    pub fn bind(
        supervisor: &Supervisor,
        primary: &ManagedChild,
        applied: &AppliedConfig,
        plan: Arc<BridgePlan>,
        build: VerifiedBuild,
        checked: zephyr_kernel_install::CheckedConfig,
        grant: watch::Receiver<()>,
    ) -> Option<Self> {
        let run = applied.run;
        let source = applied.text.effective();
        if !primary.bundled_current(run)
            || !checked.checked_helper(&plan)
            || build.identity() != &plan.build().identity
            || applied.text.delivered().as_bytes() != plan.primary()
            || !plan.matches(source, plan.build())
        {
            return None;
        }
        let (requests, inbox) = mpsc::channel(128);
        let network_events = network::observe();
        let revision = network_events.borrow().revision;
        let scope = Arc::new(Scope {
            supervisor: supervisor.clone(),
            primary: primary.primary_peer(run),
            plan,
            source: Arc::from(source),
            build,
            checked,
            grant,
            verified_network: AtomicU64::new(revision),
            queue: requests.downgrade(),
        });
        if !scope.current() {
            return None;
        }
        tokio::spawn(serve(scope, inbox, network_events));
        Some(Self { requests })
    }

    /// The bounded queue holds concurrent first hits behind one checked
    /// launch. A cancelled caller cannot retain a pending or active lease.
    pub async fn acquire(&self, source: SourceId, deadline: Instant) -> Option<HelperPermit> {
        let network = network::awake_revision()?;
        if deadline <= Instant::now() {
            return None;
        }
        let (reply, result) = oneshot::channel();
        timeout_at(deadline, async {
            self.requests
                .send(Request {
                    created: Instant::now(),
                    network,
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
    failed: Option<(u64, Instant)>,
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

    fn failed(&mut self) {
        if let Some(running) = self.running.take() {
            if self.lifecycle.helper_failed(running.generation) {
                self.failed = Some((running.owner.operation, Instant::now()));
            }
        }
        self.idle = None;
    }

    // Network changes revoke permits, not the delivery. Keep the same queue,
    // process handles, session counts, retry ledger and reserved DNS listener.
    async fn reconcile(&self, revision: u64, deadline: Instant) -> Option<()> {
        if !self.scope.authorized() || !network::awake_at(revision) {
            return None;
        }
        let until = deadline.min(Instant::now() + Duration::from_secs(4));
        let observed = network::observe();
        let proof = async {
            self.scope.check_primary(revision, until).await?;
            if let Some(running) = &self.running {
                running
                    .child
                    .confirm_helper(running.owner, &self.scope.plan, until)
                    .await?;
            }
            Some(())
        };
        let mut grant = self.scope.grant.clone();
        tokio::select! {
            biased;
            _ = grant.changed() => return None,
            result = timeout_at(until, network::sample(&observed, proof)) => result.ok()?.flatten()?,
        }
        if !network::awake_at(revision) || !self.scope.authorized() {
            return None;
        }
        self.scope
            .verified_network
            .store(revision, Ordering::Release);
        Some(())
    }

    async fn request(&mut self, request: Request) {
        if request.reply.is_closed()
            || request.deadline <= Instant::now()
            || !network::awake_at(request.network)
            || !matches!(
                self.scope.plan.assignments().get(&request.source),
                Some(Assignment::Helper { .. })
            )
        {
            return;
        }
        if let Some(running) = &self.running {
            if !running.child.owns_helper(running.owner) {
                self.failed();
                return;
            }
        }
        if self.scope.verified_network.load(Ordering::Acquire) != request.network
            && self
                .reconcile(request.network, request.deadline)
                .await
                .is_none()
        {
            return;
        }
        if !self.scope.current() || request.reply.is_closed() || Instant::now() >= request.deadline
        {
            return;
        }
        self.admit(request).await;
    }

    async fn admit(&mut self, request: Request) {
        let ticket = if let Some((previous, when)) = self.failed {
            // Already queued hits belong to the failed attempt. Only a new
            // selection or business dial can request another admission.
            if request.created <= when {
                return;
            }
            let Some(ticket) = self.scope.retry(previous, &request).await else {
                return;
            };
            if !self.lifecycle.retry_after_revalidation() {
                return;
            }
            self.failed = None;
            Some(ticket)
        } else {
            None
        };
        let session = match self.lifecycle.demand(self.now()) {
            Demand::StartHelper {
                generation,
                request: pending,
            } => {
                let limit = request
                    .deadline
                    .min(Instant::now() + Duration::from_secs(30));
                let Some(operation) = operation() else {
                    self.lifecycle.finish_start(generation, false);
                    return;
                };
                let ready = self
                    .scope
                    .launch(generation, operation, ticket, limit)
                    .await;
                if ready.is_none() {
                    self.failed = Some((operation, Instant::now()));
                }
                #[cfg(all(test, target_os = "linux"))]
                if ready.is_some() && generation == 1 {
                    let _ = self
                        .scope
                        .supervisor
                        .first_helper_ready
                        .set((request.created, Instant::now()));
                }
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
            network: request.network,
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
            self.failed();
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
            self.failed();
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

async fn serve(
    scope: Arc<Scope>,
    mut inbox: mpsc::Receiver<Request>,
    mut network_events: watch::Receiver<network::Network>,
) {
    let mut grant = scope.grant.clone();
    let (closed, mut releases) = mpsc::unbounded_channel();
    let mut worker = Worker {
        scope,
        lifecycle: BridgeLifecycle::default(),
        running: None,
        failed: None,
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
            event = network_events.changed() => {
                if event.is_err() { break; }
                if worker.running.is_some() {
                    let revision = network_events.borrow_and_update().revision;
                    let _ = worker.reconcile(revision, Instant::now() + Duration::from_secs(4)).await;
                }
            }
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

    #[test]
    fn replacement_queues_cannot_reuse_operation_ids() {
        let first = operation().unwrap();
        let second = operation().unwrap();
        assert!(first > 0 && first < second);
    }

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
