//! One account slot per authorized SID. A connection can only stop the
//! generation it started. The transport drops the session on EOF or I/O error.
use crate::protocol::{
    compatibility, Compatibility, ErrorCode, Request, Response, Running, StartCore,
    PROTOCOL_VERSION,
};
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Implementations retain the original process handle until exit is confirmed.
pub trait Process {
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

pub struct Account<P>(Mutex<Slot<P>>);

impl<P> Default for Account<P> {
    fn default() -> Self {
        Self(Mutex::new(Slot {
            active: None,
            admission: Arc::new(()),
        }))
    }
}

impl<P: Process> Account<P> {
    fn lock(&self) -> Result<MutexGuard<'_, Slot<P>>, ErrorCode> {
        self.0.lock().map_err(|_poison| ErrorCode::Internal)
    }

    /// Called by the service control manager. Invalidate outstanding preparations
    /// even if there isn't a running child yet.
    pub fn stop_all(&self) -> Result<bool, ErrorCode> {
        let mut slot = self.lock()?;
        slot.admission = Arc::new(());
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
    created: Instant,
    launch: Box<dyn FnOnce() -> Result<P, ErrorCode> + Send>,
}

const PREPARED_TTL: Duration = Duration::from_secs(300);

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
            return Response::Error {
                code: ErrorCode::ProtocolMismatch,
            };
        }
        self.dispatch(request, prepare)
            .unwrap_or_else(|code| Response::Error { code })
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
            Request::PrepareCore(start) => {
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
                let admission = Arc::clone(&slot.admission);
                drop(slot);
                let created = Instant::now();
                let launch = prepare(&start)?;
                let remaining = PREPARED_TTL
                    .checked_sub(created.elapsed())
                    .ok_or(ErrorCode::Occupied)?;
                let consume = expiring(launch, remaining)?;
                if !Arc::ptr_eq(&self.account.lock()?.admission, &admission) {
                    return Err(ErrorCode::Occupied);
                }
                self.prepared = Some(Prepared {
                    request: start.clone(),
                    admission,
                    created,
                    launch: Box::new(move || consume()?()),
                });
                Ok(Response::Prepared(start))
            }
            Request::StartCore(start) => {
                let prepared = self.prepared.take().ok_or(ErrorCode::InvalidRequest)?;
                if prepared.request != start {
                    return Err(ErrorCode::InvalidRequest);
                }
                let mut current = self.account.lock()?;
                current.reap()?;
                if !Arc::ptr_eq(&current.admission, &prepared.admission)
                    || current.active.is_some()
                    || prepared.created.elapsed() >= PREPARED_TTL
                {
                    return Err(ErrorCode::Occupied);
                }
                // Invalidate any other preparations, even if this process exits
                // before those calls reacquire the slot.
                current.admission = Arc::new(());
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
