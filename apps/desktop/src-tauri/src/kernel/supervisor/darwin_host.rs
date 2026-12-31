//! Only an existing desktop grant can prepare a host launch. The authenticated
//! connection owns the reservation, then the child, through retirement.
use super::{
    delivery, service_confirmed, service_prepared, service_started, ManagedChild, OwnedPid,
    PreparedService, Process, ProcessHandle, ServiceProcess,
};
use std::{
    fs::File,
    io,
    num::NonZeroU64,
    os::unix::process::ExitStatusExt as _,
    path::Path,
    process::ExitStatus,
    sync::{Arc, Mutex},
};
use zephyr_kernel_install::recovery::HostWitness;
use zephyr_service::{
    build::VerifiedInputs,
    darwin::peer::{root_exited, Desktop},
    protocol::{Request, StartCore},
};

impl PreparedService {
    pub(super) fn darwin(
        request: StartCore,
        original: &[u8],
        kernels: &Path,
        exe: &Path,
    ) -> io::Result<Self> {
        let (witness, file) = HostWitness::prepare(kernels)?;
        let connection = Desktop::caller()
            .and_then(Desktop::connect)
            .map_err(io::Error::other)?;
        let mut prepared = Self {
            connection,
            request,
            witness,
            kernels: kernels.to_owned(),
            exe: exe.to_owned(),
        };
        prepared.send(original, None, file)?;
        Ok(prepared)
    }

    pub(super) fn stage(&mut self, text: &str, rollback: Option<NonZeroU64>) -> io::Result<()> {
        let file = self.witness.reopen(&self.kernels)?;
        self.send(text.as_bytes(), rollback, file)
    }

    fn send(
        &mut self,
        original: &[u8],
        rollback: Option<NonZeroU64>,
        file: File,
    ) -> io::Result<()> {
        let inputs = VerifiedInputs::installed(&self.request, original, &self.exe)
            .map_err(|_pin| io::ErrorKind::PermissionDenied)?;
        let request = match rollback {
            Some(ticket) => Request::ReprepareRollback {
                start: self.request.clone(),
                ticket,
            },
            None => Request::PrepareCore(self.request.clone()),
        };
        let reply = self
            .connection
            .stage(&request, &inputs, file)
            .map_err(io::Error::other)?;
        if rollback.is_some() {
            service_confirmed(&self.request, rollback, None, &reply)?;
        } else {
            service_prepared(&self.request, &reply)?;
        }
        self.witness.confirm(&self.kernels)
    }

    pub(super) fn start(mut self) -> io::Result<ManagedChild> {
        self.witness.confirm(&self.kernels)?;
        let mut response = self
            .connection
            .request(&Request::StartCore(self.request.clone()))
            .map_err(io::Error::other)?;
        let (pid, start) = service_started(
            self.request.kernel,
            self.request.instance,
            &mut response,
            |stamp| stamp,
        )?;
        let started_at = u64::try_from(start).map_err(|_range| io::ErrorKind::InvalidData)?;
        let identity = OwnedPid { pid, started_at };
        self.witness.confirm(&self.kernels)?;
        if !identity.current_root() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(ManagedChild(Arc::new(Mutex::new(Process {
            child: ProcessHandle::Service(ServiceProcess {
                connection: self.connection,
                request: self.request,
                pid,
                started_at,
            }),
            identity: Some(identity),
            ordinary: None,
            bridge: None,
            registration: None,
            checked: None,
            routed: None,
            writer: None,
            pool: None,
            recovery_file: None,
            delivery: delivery::Delivery::default(),
            requested: false,
        }))))
    }
}

impl ServiceProcess {
    pub(super) fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        // Only the parent has the wait status. Never attest a clean cache flush.
        Ok(root_exited(self.pid, self.started_at)?.then(|| ExitStatus::from_raw(1 << 8)))
    }
}
