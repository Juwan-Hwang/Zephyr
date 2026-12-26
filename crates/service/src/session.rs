//! One account slot per authorized SID. A connection can only stop the
//! generation it started. The transport drops the session on EOF or I/O error.
use crate::protocol::{
    compatibility, Compatibility, ErrorCode, Request, Response, Running, StartCore,
    PROTOCOL_VERSION,
};
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, MutexGuard};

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
        }
    }
}

#[derive(PartialEq, Eq)]
enum Phase {
    Hello,
    Ready,
    Closed,
}

pub struct Session<P: Process> {
    account: Arc<Account<P>>,
    connection: Arc<()>,
    phase: Phase,
    last: Option<NonZeroU64>,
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
        F: FnOnce() -> Result<P, ErrorCode>,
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
        F: FnOnce() -> Result<P, ErrorCode>,
    {
        let mut slot = self.account.lock()?;
        match request {
            Request::Hello { .. } => Err(ErrorCode::ProtocolMismatch),
            Request::StartCore(start) => {
                if self.last.is_some_and(|last| start.instance <= last) {
                    return Err(ErrorCode::InvalidRequest);
                }
                self.last = Some(start.instance);
                slot.reap()?;
                if slot.active.is_some() {
                    return Err(ErrorCode::Occupied);
                }
                let admission = Arc::clone(&slot.admission);
                drop(slot);
                let launch = prepare(&start)?;
                let mut current = self.account.lock()?;
                if !Arc::ptr_eq(&current.admission, &admission) || current.active.is_some() {
                    return Err(ErrorCode::Occupied);
                }
                // Invalidate any other preparations, even if this process exits
                // before those calls reacquire the slot.
                current.admission = Arc::new(());
                let process = launch()?;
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
