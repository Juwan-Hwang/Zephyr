//! The app's side of the pipe.
//!
//! Every call is bounded (see [`crate::timeouts`]): connecting waits at most
//! [`CONNECT_TIMEOUT`] for a free instance, and each request at most
//! [`request_timeout`] for its answer. The pipe is opened for overlapped I/O,
//! so a read or write that outlives its deadline is cancelled
//! (`CancelIoEx`) instead of blocking the calling thread: a hung service
//! costs a caller at most that long, never forever. A connection whose
//! request timed out is spent (an answer may still be on its way); drop it.
//!
//! Calls still block for up to their bound: run them off the UI thread and
//! off async workers.

pub use crate::client_error::ClientError;
use crate::protocol::{
    compatibility, decode_response, encode, read_frame, Compatibility, ErrorCode, FrameError,
    Request, Response, MAX_FRAME_BYTES, PIPE_NAME, PROTOCOL_VERSION,
};
use crate::timeouts::{request_timeout, Deadline, CONNECT_TIMEOUT};
use crate::win::{last_error, service_state, wide, ServiceState};
use std::io::{BufReader, Write as _};
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};

/// A connection to the service, past the protocol handshake. Dropping it
/// closes the connection, which stops a core started on it.
pub struct Connection {
    pipe: BufReader<Pipe>,
    version: String,
    /// A request timed out or failed mid-way: what is left on the pipe is
    /// unknown, so no further request is sent on it.
    spent: bool,
}

impl Connection {
    /// Connect and check the service's protocol.
    ///
    /// # Errors
    /// See [`ClientError`]; [`ClientError::TimedOut`] when no pipe instance
    /// came free within [`CONNECT_TIMEOUT`] or `Hello` was not answered in
    /// time.
    pub fn open() -> Result<Self, ClientError> {
        let deadline = Deadline::after(CONNECT_TIMEOUT);
        let file = open_pipe(deadline)?;
        verify_server(&file, deadline)?;
        let mut connection = Self {
            pipe: BufReader::new(Pipe::new(file)?),
            version: String::new(),
            spent: false,
        };
        match connection.exchange(&Request::Hello {
            protocol: PROTOCOL_VERSION,
        })? {
            Response::Hello { protocol, version } => match compatibility(protocol) {
                Compatibility::Current => {
                    connection.version = version;
                    Ok(connection)
                }
                Compatibility::NeedsReinstall => Err(ClientError::Outdated { protocol }),
            },
            // Refused (this account is not authorized, say): keep the reason.
            Response::Error { code } => Err(ClientError::Service { code }),
            other @ (Response::Prepared(_)
            | Response::Confirmed { .. }
            | Response::Started { .. }
            | Response::Stopped { .. }
            | Response::Guard { .. }
            | Response::Status { .. }) => Err(unexpected(&other)),
        }
    }

    /// The service's build version.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Send `request` and read the answer, within [`request_timeout`]; a
    /// [`Response::Error`] becomes [`ClientError::Service`].
    ///
    /// # Errors
    /// See [`ClientError`].
    pub fn request(&mut self, request: &Request) -> Result<Response, ClientError> {
        match self.exchange(request)? {
            Response::Error { code } => Err(ClientError::Service { code }),
            response @ (Response::Hello { .. }
            | Response::Prepared(_)
            | Response::Confirmed { .. }
            | Response::Started { .. }
            | Response::Stopped { .. }
            | Response::Guard { .. }
            | Response::Status { .. }) => Ok(response),
        }
    }

    fn exchange(&mut self, request: &Request) -> Result<Response, ClientError> {
        if self.spent {
            return Err(ClientError::Io(
                "the connection is unusable after an earlier failure".to_owned(),
            ));
        }
        let line = encode(request).map_err(|e| ClientError::Io(e.to_string()))?;
        // The service drops a longer line without an answer, which would look
        // like a broken service: refuse it here, as a request it refuses.
        if line.len() > MAX_FRAME_BYTES + 1 {
            return Err(ClientError::Service {
                code: ErrorCode::InvalidRequest,
            });
        }
        // Spent unless the exchange completes.
        self.spent = true;
        let step = step_name(request);
        self.pipe
            .get_mut()
            .set_deadline(Deadline::after(request_timeout(request)), step);
        let pipe = self.pipe.get_mut();
        pipe.write_all(&line)
            .and_then(|()| pipe.flush())
            .map_err(|e| io_error(&e, step))?;
        let frame = read_frame(&mut self.pipe)
            .map_err(|e| match e {
                FrameError::Io(io) => io_error(&io, step),
                other @ (FrameError::TooLong | FrameError::Malformed) => {
                    ClientError::Io(other.to_string())
                }
            })?
            .ok_or_else(|| ClientError::Io("the service closed the connection".to_owned()))?;
        let response = decode_response(&frame).map_err(|e| ClientError::Io(e.to_string()))?;
        self.spent = false;
        Ok(response)
    }
}

/// What a request waits on, for [`ClientError::TimedOut`].
const fn step_name(request: &Request) -> &'static str {
    match request {
        Request::Hello { .. } => "hello",
        Request::PrepareCore(_) => "prepare_core",
        Request::ConfirmCore { .. } => "confirm_core",
        Request::ReprepareRollback { .. } => "reprepare_rollback",
        Request::StartCore(_) => "start_core",
        Request::StopCore { .. } => "stop_core",
        Request::Status { .. } => "status",
        Request::Guard { .. } => "guard",
    }
}

fn io_error(error: &std::io::Error, step: &'static str) -> ClientError {
    if error.kind() == std::io::ErrorKind::TimedOut {
        ClientError::TimedOut { step }
    } else {
        ClientError::Io(error.to_string())
    }
}

/// A response that does not fit the request.
#[must_use]
pub fn unexpected(response: &Response) -> ClientError {
    ClientError::Io(format!("unexpected answer from the service: {response:?}"))
}

/// Both ends use overlapped I/O. Reads and writes share an absolute deadline
/// so a peer cannot keep an incomplete frame alive by trickling bytes.
pub struct Pipe {
    file: std::fs::File,
    /// Manual-reset event the overlapped operations signal.
    event: OwnedHandle,
    deadline: Option<Deadline>,
    step: &'static str,
}

impl Pipe {
    pub fn new(file: std::fs::File) -> Result<Self, ClientError> {
        use windows_sys::Win32::System::Threading::CreateEventW;
        // SAFETY: no attributes and no name; a manual-reset event, unsignaled.
        let raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if raw.is_null() {
            return Err(ClientError::Io(format!(
                "could not create an event (error {})",
                last_error()
            )));
        }
        // SAFETY: a fresh event handle that nothing else owns.
        let event = unsafe { OwnedHandle::from_raw_handle(raw) };
        Ok(Self {
            file,
            event,
            deadline: Some(Deadline::after(CONNECT_TIMEOUT)),
            step: "connect",
        })
    }

    /// Only the server waiting for an active owner's first byte can idle
    /// indefinitely. Restore the frame deadline before reading any more.
    pub fn set_idle_timeout(&mut self, timeout: Option<std::time::Duration>) {
        self.deadline = timeout.map(Deadline::after);
        self.step = "idle";
    }

    pub const fn set_deadline(&mut self, deadline: Deadline, step: &'static str) {
        self.deadline = Some(deadline);
        self.step = step;
    }

    fn wait_ms(&self) -> Option<u32> {
        self.deadline.map_or(Some(u32::MAX), |end| end.wait_ms())
    }

    /// Run one overlapped read (`write == None`) or write, waiting until the
    /// deadline at most. A read on a pipe the service closed reads 0 bytes.
    fn transfer(&self, read: Option<&mut [u8]>, write: Option<&[u8]>) -> std::io::Result<usize> {
        use windows_sys::Win32::Foundation::{
            ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_PIPE_NOT_CONNECTED, WAIT_OBJECT_0,
        };
        use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
        use windows_sys::Win32::System::Threading::{ResetEvent, WaitForSingleObject};
        use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

        let handle = self.file.as_raw_handle();
        let event = self.event.as_raw_handle();
        if self.wait_ms().is_none() {
            return Err(timed_out(self.step));
        }
        // SAFETY: resets an event this pipe owns.
        unsafe { ResetEvent(event) };
        let mut overlapped = OVERLAPPED {
            hEvent: event,
            ..OVERLAPPED::default()
        };
        let started = match (read, write) {
            (Some(buffer), _) => {
                let len = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
                // SAFETY: `buffer` and `overlapped` outlive the operation: it
                // completes, or is cancelled and waited for, before this
                // function returns.
                unsafe {
                    ReadFile(
                        handle,
                        buffer.as_mut_ptr(),
                        len,
                        std::ptr::null_mut(),
                        &mut overlapped,
                    )
                }
            }
            (None, Some(buffer)) => {
                let len = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
                // SAFETY: as for the read.
                unsafe {
                    WriteFile(
                        handle,
                        buffer.as_ptr(),
                        len,
                        std::ptr::null_mut(),
                        &mut overlapped,
                    )
                }
            }
            (None, None) => return Ok(0),
        };
        if started == 0 {
            match last_error() {
                ERROR_IO_PENDING => {}
                ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED => return Ok(0),
                code => return Err(win_error(code)),
            }
            // Re-read the deadline: the wait starts now.
            let wait = self.wait_ms().unwrap_or(0);
            // SAFETY: waits on an event this pipe owns.
            if unsafe { WaitForSingleObject(event, wait) } != WAIT_OBJECT_0 {
                // Out of time: cancel, then wait for the cancellation, so the
                // kernel no longer touches `buffer` or `overlapped`.
                // SAFETY: cancels this operation on this pipe's handle.
                unsafe { CancelIoEx(handle, &overlapped) };
                let mut ignored = 0_u32;
                // SAFETY: waits for the cancelled operation to finish.
                unsafe { GetOverlappedResult(handle, &overlapped, &mut ignored, 1) };
                return Err(timed_out(self.step));
            }
        }
        let mut transferred = 0_u32;
        // SAFETY: the operation has completed (the event is signaled).
        if unsafe { GetOverlappedResult(handle, &overlapped, &mut transferred, 0) } == 0 {
            return match last_error() {
                ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED => Ok(0),
                code => Err(win_error(code)),
            };
        }
        Ok(usize::try_from(transferred).unwrap_or(0))
    }
}

impl std::io::Read for Pipe {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.transfer(Some(buf), None)
    }
}

impl std::io::Write for Pipe {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match self.transfer(None, Some(buf))? {
            0 => Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe)),
            n => Ok(n),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        // Writes complete into the pipe's buffer; the service reads them as
        // they come.
        Ok(())
    }
}

fn timed_out(step: &'static str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, step)
}

fn win_error(code: u32) -> std::io::Error {
    i32::try_from(code).map_or_else(
        |_| std::io::Error::other(format!("error {code}")),
        std::io::Error::from_raw_os_error,
    )
}

/// Open the client end of the pipe, waiting until `deadline` at most when
/// every instance is busy.
fn open_pipe(deadline: Deadline) -> Result<std::fs::File, ClientError> {
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OVERLAPPED, SECURITY_IMPERSONATION};
    use windows_sys::Win32::System::Pipes::WaitNamedPipeW;

    let name = wide(PIPE_NAME);
    loop {
        // Impersonation level: the service opens the caller's files as the
        // caller, and starts the core with the caller's elevated token.
        // Overlapped: every read and write is bounded (see `Pipe`).
        // Explicit rights: `.write(true)` would ask for GENERIC_WRITE, which
        // includes FILE_CREATE_PIPE_INSTANCE, a right the pipe deliberately
        // denies its users (see `security::PIPE_OPEN_RIGHTS`).
        let opened = std::fs::OpenOptions::new()
            .access_mode(crate::security::PIPE_OPEN_RIGHTS)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .security_qos_flags(SECURITY_IMPERSONATION)
            .open(PIPE_NAME);
        let error = match opened {
            Ok(file) => return Ok(file),
            Err(e) => e,
        };
        match error
            .raw_os_error()
            .and_then(|code| u32::try_from(code).ok())
        {
            Some(ERROR_PIPE_BUSY) => {
                let Some(wait) = deadline.wait_ms() else {
                    return Err(ClientError::TimedOut { step: "connect" });
                };
                // SAFETY: `name` is a NUL-terminated pipe name.
                if unsafe { WaitNamedPipeW(name.as_ptr(), wait) } == 0 {
                    match last_error() {
                        ERROR_SEM_TIMEOUT => return Err(ClientError::TimedOut { step: "connect" }),
                        // Gone while waiting: the next open says why.
                        ERROR_FILE_NOT_FOUND => {}
                        code => {
                            return Err(ClientError::Io(format!(
                                "no free pipe instance (error {code})"
                            )))
                        }
                    }
                }
                // An instance came free; another client may take it first,
                // which the next open finds out (until the deadline).
            }
            Some(ERROR_FILE_NOT_FOUND) => {
                return Err(match service_state() {
                    ServiceState::NotInstalled => ClientError::NotInstalled,
                    ServiceState::Stopped
                    | ServiceState::Pending
                    | ServiceState::Running { .. } => ClientError::NotRunning,
                })
            }
            Some(ERROR_ACCESS_DENIED) => return Err(ClientError::AccessDenied),
            _ => return Err(ClientError::Io(error.to_string())),
        }
    }
}

/// Make sure the pipe is served by the installed service before anything is
/// written to it: the service impersonates its clients, so a process posing
/// as it (one that created the pipe while the service was down) must not be
/// handed the connection.
fn verify_server(pipe: &std::fs::File, deadline: Deadline) -> Result<(), ClientError> {
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;

    let mut server_pid = 0_u32;
    // SAFETY: the handle is the open client end of a pipe; the out-pointer is valid.
    let ok = unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut server_pid) };
    if ok == 0 {
        return Err(ClientError::Io(format!(
            "could not identify the pipe server (error {})",
            last_error()
        )));
    }
    loop {
        match service_state() {
            ServiceState::Running { pid } if pid == server_pid && pid != 0 => return Ok(()),
            // A starting service listens just before it reports running:
            // wait for that report (until the deadline) rather than take the
            // pipe as untrusted. The PID is still compared before any write.
            ServiceState::Pending if deadline.wait_ms().is_some() => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            ServiceState::NotInstalled
            | ServiceState::Stopped
            | ServiceState::Pending
            | ServiceState::Running { .. } => return Err(ClientError::UntrustedServer),
        }
    }
}
