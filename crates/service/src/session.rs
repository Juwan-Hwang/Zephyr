//! One account slot per authorized SID. A connection can only stop the
//! generation it started. The transport drops the session on EOF or I/O error.
use crate::protocol::{
    compatibility, Compatibility, ErrorCode, GuardAction, Request, Response, Running, StartCore,
    PROTOCOL_VERSION, ROLLBACK_STEP,
};
use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

/// Implementations retain the original process handle until exit is confirmed.
pub trait Process {
    fn guard(
        _action: GuardAction,
        _active: Option<&Self>,
        _sid: Option<&str>,
    ) -> Result<bool, ErrorCode> {
        Err(ErrorCode::PolicyDenied)
    }
    fn pid(&self) -> u32;
    fn running(&self) -> Result<bool, ErrorCode>;
    fn stop_and_wait(&self) -> Result<(), ErrorCode>;
    fn duplicate_for_client(&self) -> Result<u64, ErrorCode>;
}

struct Owned<P> {
    connection: Arc<()>,
    identity: Running,
    process: P,
}

struct Slot<P> {
    active: Option<Owned<P>>,
    admission: Arc<()>,
    next: NonZeroU64,
    confirmed: BTreeMap<NonZeroU64, Standby>,
    rollback: Option<NonZeroU64>,
}

// The registry never holds a pipe or its staged resources alive.
struct Standby {
    live: Weak<()>,
    created: Instant,
    instance: NonZeroU64,
}

impl Standby {
    fn available(&self, budget: Duration) -> bool {
        self.live.strong_count() > 0 && covers(self.created, budget)
    }
}

impl<P> Slot<P> {
    fn advance(&mut self, rollback: Option<NonZeroU64>) {
        self.admission = Arc::new(());
        self.confirmed.clear();
        self.rollback = rollback;
    }

    fn check_pair(
        &self,
        ticket: NonZeroU64,
        instance: NonZeroU64,
        budget: Duration,
    ) -> Result<(), ErrorCode> {
        if self.confirmed.get(&ticket).is_some_and(|standby| {
            standby.available(budget)
                && instance.checked_add(ROLLBACK_STEP) == Some(standby.instance)
        }) {
            Ok(())
        } else {
            Err(ErrorCode::Occupied)
        }
    }
}

impl<P: Process> Slot<P> {
    fn reap(&mut self) -> Result<(), ErrorCode> {
        if let Some(core) = &self.active {
            if !core.process.running()? {
                self.active = None;
            }
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<bool, ErrorCode> {
        self.reap()?;
        let Some(core) = &self.active else {
            return Ok(false);
        };
        core.process.stop_and_wait()?;
        // A failed wait or unknown liveness keeps the slot occupied.
        self.reap()?;
        if self.active.is_some() {
            return Err(ErrorCode::Internal);
        }
        Ok(true)
    }
}

pub struct Account<P> {
    slot: Mutex<Slot<P>>,
    sid: Option<String>,
}

impl<P> Default for Account<P> {
    fn default() -> Self {
        Self {
            sid: None,
            slot: Mutex::new(Slot {
                active: None,
                admission: Arc::new(()),
                next: NonZeroU64::MIN,
                confirmed: BTreeMap::new(),
                rollback: None,
            }),
        }
    }
}

impl<P: Process> Account<P> {
    /// The service creates these slots from its authorized user list, never
    /// from a request. Guard operations can precede the first launch.
    #[cfg(windows)]
    #[must_use]
    pub fn for_sid(sid: String) -> Self {
        Self {
            sid: Some(sid),
            ..Self::default()
        }
    }

    /// Darwin clients observe process identity without waiting on the socket.
    /// Reap exited children even if no further request arrives.
    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn reap_idle(&self) {
        if let Ok(mut slot) = self.slot.try_lock() {
            let _result = slot.reap();
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, Slot<P>>, ErrorCode> {
        self.slot.lock().map_err(|_poison| ErrorCode::Internal)
    }

    /// Called by the service control manager. Invalidate outstanding preparations
    /// even if there isn't a running child yet.
    pub fn stop_all(&self) -> Result<bool, ErrorCode> {
        let mut slot = self.lock()?;
        slot.advance(None);
        slot.stop()
    }

    /// The transport must authenticate the caller before granting this session.
    #[must_use]
    pub fn connect(self: &Arc<Self>) -> Session<P> {
        Session {
            account: Arc::clone(self),
            connection: Arc::new(()),
            phase: Phase::Hello,
            last: None,
            prepared: None,
        }
    }
}

#[derive(PartialEq, Eq)]
enum Phase {
    Hello,
    Ready,
    Closed,
}

struct Prepared<P> {
    request: StartCore,
    admission: Arc<()>,
    ticket: NonZeroU64,
    live: Arc<()>,
    fallback: Option<NonZeroU64>,
    state: Preparation,
    created: Instant,
    launch: Box<dyn FnOnce() -> Result<P, ErrorCode> + Send>,
}

#[derive(PartialEq, Eq)]
enum Preparation {
    Initial,
    Confirmed,
    Restaged,
}

const PREPARED_TTL: Duration = Duration::from_secs(300);
// Allow two 20 s launches, two 8 s stops, readiness and the 10 s stability
// window, plus pipe and journal overhead. Confirmation never renews a lease.
const HANDOFF_BUDGET: Duration = Duration::from_secs(120);
const ROLLBACK_BUDGET: Duration = Duration::from_secs(90);

fn covers(created: Instant, budget: Duration) -> bool {
    PREPARED_TTL.saturating_sub(created.elapsed()) > budget
}

impl<P> Prepared<P> {
    fn admitted(&self, slot: &Slot<P>) -> bool {
        Arc::ptr_eq(&slot.admission, &self.admission) || slot.rollback == Some(self.ticket)
    }

    fn current(&self, slot: &Slot<P>) -> bool {
        self.created.elapsed() < PREPARED_TTL && self.admitted(slot)
    }

    fn confirm(
        &mut self,
        slot: &mut Slot<P>,
        start: StartCore,
        fallback: Option<NonZeroU64>,
    ) -> Result<Response, ErrorCode> {
        if self.request != start || self.fallback.is_some() && self.fallback != fallback {
            return Err(ErrorCode::InvalidRequest);
        }
        if !self.current(slot) || !covers(self.created, HANDOFF_BUDGET) {
            return Err(ErrorCode::Occupied);
        }
        slot.confirmed
            .retain(|_, standby| standby.available(Duration::ZERO));
        if let Some(ticket) = fallback {
            // A standby cannot pass the exception on to another generation.
            if self.state == Preparation::Restaged || !Arc::ptr_eq(&slot.admission, &self.admission)
            {
                return Err(ErrorCode::Occupied);
            }
            slot.check_pair(ticket, start.instance, HANDOFF_BUDGET)?;
            slot.confirmed.remove(&self.ticket);
            self.fallback = fallback;
        } else if self.state != Preparation::Restaged
            && Arc::ptr_eq(&slot.admission, &self.admission)
        {
            self.state = Preparation::Confirmed;
            slot.confirmed.insert(
                self.ticket,
                Standby {
                    live: Arc::downgrade(&self.live),
                    created: self.created,
                    instance: start.instance,
                },
            );
        }
        Ok(Response::Confirmed {
            start,
            ticket: self.ticket,
        })
    }
}

// The pipe worker can block indefinitely on a partial next frame. Expire the
// staged directory and token independently; cancellation wakes the timer too.
fn expiring<T: Send + 'static>(
    value: T,
    ttl: Duration,
) -> Result<impl FnOnce() -> Result<T, ErrorCode>, ErrorCode> {
    use std::sync::mpsc::{channel, RecvTimeoutError};
    let pending = Arc::new(Mutex::new(Some(value)));
    let weak = Arc::downgrade(&pending);
    let (cancel, wait) = channel::<()>();
    std::thread::Builder::new()
        .spawn(move || {
            if wait.recv_timeout(ttl) != Err(RecvTimeoutError::Timeout) {
                return;
            }
            let Some(staged) = weak.upgrade() else { return };
            let Ok(mut guard) = staged.lock() else { return };
            let expired = guard.take();
            drop(guard);
            drop(expired);
        })
        .map_err(|_thread| ErrorCode::Internal)?;
    Ok(move || {
        drop(cancel);
        pending
            .lock()
            .map_err(|_lock| ErrorCode::Internal)?
            .take()
            .ok_or(ErrorCode::Occupied)
    })
}

pub struct Session<P: Process> {
    account: Arc<Account<P>>,
    connection: Arc<()>,
    phase: Phase,
    last: Option<NonZeroU64>,
    prepared: Option<Prepared<P>>,
}

impl<P: Process> Session<P> {
    /// Only a running core needs its pipe to survive indefinite silence.
    /// A prepared rollback can remain idle for its full revalidation window.
    #[must_use]
    pub fn idle_timeout(&self) -> Option<Duration> {
        if self.account.lock().is_ok_and(|slot| {
            slot.active
                .as_ref()
                .is_some_and(|core| Arc::ptr_eq(&core.connection, &self.connection))
        }) {
            None
        } else if self.prepared.is_some() {
            Some(PREPARED_TTL)
        } else {
            Some(crate::timeouts::START_TIMEOUT)
        }
    }

    #[must_use]
    pub const fn closed(&self) -> bool {
        matches!(self.phase, Phase::Closed)
    }

    /// Prepare slow inputs outside the admission lock. The returned closure
    /// performs only the final verified launch, once the slot is still free.
    pub fn handle<F>(
        &mut self,
        request: Request,
        prepare: impl FnOnce(&StartCore) -> Result<F, ErrorCode>,
    ) -> Response
    where
        F: FnOnce() -> Result<P, ErrorCode> + Send + 'static,
    {
        if let (Phase::Hello, Request::Hello { protocol }) = (&self.phase, &request) {
            self.phase = match compatibility(*protocol) {
                Compatibility::Current => Phase::Ready,
                Compatibility::NeedsReinstall => Phase::Closed,
            };
            return Response::Hello {
                protocol: PROTOCOL_VERSION,
                version: env!("CARGO_PKG_VERSION").to_owned(),
            };
        }
        if self.phase != Phase::Ready || matches!(request, Request::Hello { .. }) {
            self.phase = Phase::Closed;
            self.prepared = None;
            return Response::Error {
                code: ErrorCode::ProtocolMismatch,
            };
        }
        self.dispatch(request, prepare)
            .unwrap_or_else(|code| Response::Error { code })
    }

    fn prepare<F>(
        &mut self,
        start: StartCore,
        replacement: Option<NonZeroU64>,
        prepare: impl FnOnce(&StartCore) -> Result<F, ErrorCode>,
    ) -> Result<Response, ErrorCode>
    where
        F: FnOnce() -> Result<P, ErrorCode> + Send + 'static,
    {
        let admission = if let Some(ticket) = replacement {
            let prior = self.prepared.as_ref().ok_or(ErrorCode::InvalidRequest)?;
            if prior.ticket != ticket
                || prior.request != start
                || prior.fallback.is_some()
                || prior.state != Preparation::Confirmed
                || covers(prior.created, HANDOFF_BUDGET)
            {
                return Err(ErrorCode::InvalidRequest);
            }
            // Accept the paired standby or the original reservation for a
            // local target. Neither can cross another slot transition.
            let mut slot = self.account.lock()?;
            if !prior.admitted(&slot) {
                return Err(ErrorCode::Occupied);
            }
            slot.confirmed.remove(&ticket);
            Arc::clone(&slot.admission)
        } else {
            // A second attempt revokes the old snapshot even if denied.
            self.prepared = None;
            if self.last.is_some_and(|last| start.instance <= last) {
                return Err(ErrorCode::InvalidRequest);
            }
            self.last = Some(start.instance);
            let mut slot = self.account.lock()?;
            slot.reap()?;
            // Cancellation closes this pipe. It must not own the predecessor.
            if slot
                .active
                .as_ref()
                .is_some_and(|core| Arc::ptr_eq(&core.connection, &self.connection))
            {
                return Err(ErrorCode::Occupied);
            }
            Arc::clone(&slot.admission)
        };
        self.prepared = None;
        let created = Instant::now();
        let launch = prepare(&start)?;
        let remaining = PREPARED_TTL
            .checked_sub(created.elapsed())
            .ok_or(ErrorCode::Occupied)?;
        let consume = expiring(launch, remaining)?;
        let mut current = self.account.lock()?;
        if !Arc::ptr_eq(&admission, &current.admission) {
            return Err(ErrorCode::Occupied);
        }
        let (ticket, state, reply) = if let Some(ticket) = replacement {
            if !covers(created, HANDOFF_BUDGET) {
                return Err(ErrorCode::Occupied);
            }
            (
                ticket,
                Preparation::Restaged,
                Response::Confirmed {
                    start: start.clone(),
                    ticket,
                },
            )
        } else {
            let ticket = current.next;
            current.next = ticket.checked_add(1).ok_or(ErrorCode::Internal)?;
            (
                ticket,
                Preparation::Initial,
                Response::Prepared(start.clone()),
            )
        };
        drop(current);
        self.prepared = Some(Prepared {
            request: start,
            admission,
            ticket,
            live: Arc::new(()),
            fallback: None,
            state,
            created,
            launch: Box::new(move || consume()?()),
        });
        Ok(reply)
    }

    fn dispatch<F>(
        &mut self,
        request: Request,
        prepare: impl FnOnce(&StartCore) -> Result<F, ErrorCode>,
    ) -> Result<Response, ErrorCode>
    where
        F: FnOnce() -> Result<P, ErrorCode> + Send + 'static,
    {
        match request {
            Request::Hello { .. } => Err(ErrorCode::ProtocolMismatch),
            Request::Guard { action } => {
                let mut slot = self.account.lock()?;
                slot.reap()?;
                let active = slot.active.as_ref().map(|owned| &owned.process);
                if matches!(action, GuardAction::Attach { .. }) && active.is_none() {
                    return Err(ErrorCode::InvalidRequest);
                }
                let armed = P::guard(action, active, self.account.sid.as_deref())?;
                drop(slot);
                Ok(Response::Guard { action, armed })
            }
            Request::PrepareCore(start) => self.prepare(start, None, prepare),
            Request::ConfirmCore { start, fallback } => {
                let ready = self.prepared.as_mut().ok_or(ErrorCode::InvalidRequest)?;
                let mut slot = self.account.lock()?;
                ready.confirm(&mut slot, start, fallback)
            }
            Request::ReprepareRollback { start, ticket } => {
                self.prepare(start, Some(ticket), prepare)
            }
            Request::StartCore(start) => {
                let mut current = self.account.lock()?;
                let prepared = self.prepared.take().ok_or(ErrorCode::InvalidRequest)?;
                if prepared.request != start {
                    return Err(ErrorCode::InvalidRequest);
                }
                current.reap()?;
                if current.active.is_some() || !prepared.current(&current) {
                    return Err(ErrorCode::Occupied);
                }
                // Reserve only the immediate successor, even on launch failure.
                if let Some(ticket) = prepared.fallback {
                    current.check_pair(ticket, start.instance, ROLLBACK_BUDGET)?;
                }
                current.advance(prepared.fallback);
                let process = (prepared.launch)()?;
                let pid = process.pid();
                let kernel = start.kernel;
                let instance = start.instance;
                let core = current.active.insert(Owned {
                    connection: Arc::clone(&self.connection),
                    identity: Running {
                        kernel,
                        instance,
                        pid,
                    },
                    process,
                });
                match core.process.duplicate_for_client() {
                    Ok(process_handle) => Ok(Response::Started {
                        kernel,
                        instance,
                        pid,
                        process_handle,
                    }),
                    Err(code) => {
                        current.stop()?;
                        drop(current);
                        Err(code)
                    }
                }
            }
            Request::StopCore { instance } => {
                let mut slot = self.account.lock()?;
                if !slot.active.as_ref().is_some_and(|core| {
                    Arc::ptr_eq(&core.connection, &self.connection)
                        && core.identity.instance == instance
                }) {
                    return Err(ErrorCode::InvalidRequest);
                }
                Ok(Response::Stopped {
                    instance,
                    was_running: slot.stop()?,
                })
            }
            Request::Status {} => {
                let mut slot = self.account.lock()?;
                slot.reap()?;
                Ok(Response::Status {
                    running: slot
                        .active
                        .as_ref()
                        .filter(|core| Arc::ptr_eq(&core.connection, &self.connection))
                        .map(|core| core.identity.clone()),
                })
            }
        }
    }
}

impl<P: Process> Drop for Session<P> {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.account.lock() {
            if slot
                .active
                .as_ref()
                .is_some_and(|core| Arc::ptr_eq(&core.connection, &self.connection))
            {
                let _result = slot.stop();
            }
        }
    }
}

#[cfg(test)]
mod tests;
