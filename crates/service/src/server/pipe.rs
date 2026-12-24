//! The pipe server: one thread per connection, synchronous I/O.
//!
//! A connection lives as long as the app holds it. A core started on it is
//! stopped when it closes, which the kernel does for the app however it ends
//! (quit, crash, killed from Task Manager): no core keeps running for an app
//! that is gone.

use super::launch;
use super::runtime::{runtime, Core, Runtime};
use super::token;
use std::io::{BufReader, Write as _};
use std::os::windows::io::{AsRawHandle as _, OwnedHandle};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use windows_sys::Win32::Foundation::ERROR_PIPE_CONNECTED;
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    FlushFileBuffers, FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
    PIPE_WAIT,
};
use zephyr_service::copy::{install_core_copy, verify_core, CopyError};
use zephyr_service::protocol::{
    decode_request, encode, read_frame, ErrorCode, Request, Response, StartCore, CORE_BINARY,
    MAX_FRAME_BYTES, PIPE_NAME, PROTOCOL_VERSION,
};
use zephyr_service::security::pipe_sddl;
use zephyr_service::validate::{core_command_line, expected_core_dir, validate_start};
use zephyr_service::win::{last_error, wide, SecurityDescriptor};

/// Numbers connections, so a closing one stops only the core it started.
static NEXT_CONNECTION: AtomicU64 = AtomicU64::new(1);

/// Start accepting connections from `users` (and administrators). The first
/// pipe instance is created before this returns, so a pipe someone else
/// already created (squatting the name) fails the service start.
pub fn listen(users: &[String]) -> Result<(), String> {
    let descriptor = SecurityDescriptor::from_sddl(&pipe_sddl(users))
        .map_err(|e| format!("pipe security descriptor: {e}"))?;
    let first = create_instance(&descriptor, true)?;
    std::thread::spawn(move || accept_loop(&descriptor, first));
    Ok(())
}

fn create_instance(descriptor: &SecurityDescriptor, first: bool) -> Result<OwnedHandle, String> {
    let name = wide(PIPE_NAME);
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
        lpSecurityDescriptor: descriptor.as_ptr(),
        bInheritHandle: 0,
    };
    let buffer = u32::try_from(MAX_FRAME_BYTES).unwrap_or(u32::MAX);
    let open_mode = PIPE_ACCESS_DUPLEX
        | if first {
            FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            0
        };
    // SAFETY: `name` is NUL-terminated and `attributes` points at a valid
    // descriptor; both outlive the call.
    let pipe = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            buffer,
            buffer,
            0,
            &attributes,
        )
    };
    if pipe == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
        return Err(format!("CreateNamedPipeW failed: {}", last_error()));
    }
    token::owned(pipe).ok_or_else(|| "CreateNamedPipeW returned no pipe".to_owned())
}

fn accept_loop(descriptor: &SecurityDescriptor, first: OwnedHandle) {
    let mut next = Some(first);
    loop {
        let pipe = match next
            .take()
            .map_or_else(|| create_instance(descriptor, false), Ok)
        {
            Ok(pipe) => pipe,
            Err(e) => {
                super::log::write(&e);
                std::thread::sleep(std::time::Duration::from_secs(1));
                continue;
            }
        };
        // SAFETY: `pipe` is a server end created without overlapped I/O.
        let connected = unsafe { ConnectNamedPipe(token::raw(&pipe), std::ptr::null_mut()) } != 0
            || last_error() == ERROR_PIPE_CONNECTED;
        if !connected {
            continue;
        }
        // Listen again before serving this client: once its worker finishes
        // and closes this instance, a client must still find one listening
        // (else its open fails as if the service were not running). If this
        // fails, the next pass retries it.
        next = create_instance(descriptor, false)
            .inspect_err(|e| super::log::write(e))
            .ok();
        let connection = NEXT_CONNECTION.fetch_add(1, Ordering::Relaxed);
        std::thread::spawn(move || serve(pipe, connection));
    }
}

/// Who is on the other end, once it said hello.
struct Caller {
    sid: String,
    token: OwnedHandle,
    pid: u32,
}

fn serve(pipe: OwnedHandle, connection: u64) {
    let raw = token::raw(&pipe);
    let mut reader = BufReader::new(std::fs::File::from(pipe));
    let mut caller: Option<Caller> = None;
    while let Ok(Some(frame)) = read_frame(&mut reader) {
        let (response, keep_open) = match decode_request(&frame) {
            Err(e) => (error(ErrorCode::InvalidRequest, &e.to_string()), false),
            Ok(request) => match &caller {
                None => match hello(raw, &request) {
                    Ok((identified, response, current)) => {
                        caller = Some(identified);
                        (response, current)
                    }
                    Err(response) => (response, false),
                },
                Some(known) => handle(known, request, connection),
            },
        };
        let written = encode(&response)
            .map_err(std::io::Error::other)
            .and_then(|line| reader.get_mut().write_all(&line));
        if written.is_err() || !keep_open {
            break;
        }
    }
    if let (Some(known), Some(state)) = (&caller, runtime()) {
        state.stop_core_of_connection(&known.sid, connection);
    }
    let file = reader.into_inner();
    // SAFETY: `file` holds the server end; flushing lets the client read the
    // last answer before the connection is cut.
    unsafe { FlushFileBuffers(file.as_raw_handle()) };
    // SAFETY: as above.
    unsafe { DisconnectNamedPipe(file.as_raw_handle()) };
}

fn error(code: ErrorCode, message: &str) -> Response {
    Response::Error {
        code,
        message: message.to_owned(),
    }
}

/// The first request: identify the caller and compare protocols. Returns the
/// caller, the answer and whether the connection stays open (same protocol).
fn hello(
    pipe: windows_sys::Win32::Foundation::HANDLE,
    request: &Request,
) -> Result<(Caller, Response, bool), Response> {
    let Request::Hello { protocol } = request else {
        return Err(error(
            ErrorCode::ProtocolMismatch,
            "the first request must be hello",
        ));
    };
    let caller_token =
        token::pipe_client_token(pipe).map_err(|e| error(ErrorCode::Internal, &e))?;
    let sid =
        token::user_sid(token::raw(&caller_token)).map_err(|e| error(ErrorCode::Internal, &e))?;
    if !super::install::authorized_users().contains(&sid) {
        super::log::write(&format!(
            "refused {sid}: not an account that installed the service"
        ));
        return Err(error(
            ErrorCode::NotAuthorized,
            "this account did not install the service",
        ));
    }
    let mut pid = 0_u32;
    // SAFETY: `pipe` is a connected server end; `pid` is a valid out-pointer.
    if unsafe { GetNamedPipeClientProcessId(pipe, &mut pid) } == 0 {
        return Err(error(
            ErrorCode::Internal,
            "could not identify the client process",
        ));
    }
    let response = Response::Hello {
        protocol: PROTOCOL_VERSION,
        version: env!("CARGO_PKG_VERSION").to_owned(),
    };
    Ok((
        Caller {
            sid,
            token: caller_token,
            pid,
        },
        response,
        *protocol == PROTOCOL_VERSION,
    ))
}

/// Answer a request after the handshake; the connection always stays open.
fn handle(caller: &Caller, request: Request, connection: u64) -> (Response, bool) {
    let Some(state) = runtime() else {
        return (
            error(ErrorCode::Internal, "the service is not running"),
            true,
        );
    };
    let response = match request {
        Request::Hello { .. } => error(ErrorCode::ProtocolMismatch, "hello was already said"),
        Request::StartCore(start) => {
            start_core(state, caller, &start, connection).unwrap_or_else(|(code, message)| {
                super::log::write(&format!("start for {} failed: {message}", caller.sid));
                error(code, &message)
            })
        }
        Request::StopCore => {
            // After any start in progress, so its core is stopped too.
            let _no_start = state.lock_starting();
            // A start of this account still reading its core is not wanted any more.
            state.tickets.cancel(&caller.sid);
            match state.stop_core(&caller.sid) {
                Ok(was_running) => Response::Stopped { was_running },
                Err(pid) => error(ErrorCode::Internal, &format!("core {pid} did not exit")),
            }
        }
        Request::Status => {
            let pid = state.running_core(&caller.sid);
            Response::Status {
                running: pid.is_some(),
                pid,
            }
        }
    };
    (response, true)
}

/// The answer for a core that could not be taken.
fn copy_error(e: &CopyError) -> (ErrorCode, String) {
    let code = match e {
        CopyError::NotAnExecutable => ErrorCode::CoreMissing,
        CopyError::HashMismatch { .. } => ErrorCode::CoreChanged,
        CopyError::Io(_) => ErrorCode::Internal,
    };
    (code, e.to_string())
}

/// Start the caller's core (see the trust model in the library docs).
fn start_core(
    state: &Runtime,
    caller: &Caller,
    request: &StartCore,
    connection: u64,
) -> Result<Response, (ErrorCode, String)> {
    // The ticket is taken first: everything before the start lock (finding
    // the account's folders, reading its file, opening its log) can stall,
    // and a stop or a newer start that comes meanwhile must still win.
    let ticket = state.tickets.take(&caller.sid);
    let roaming = token::roaming_app_data(&caller.token).map_err(|e| (ErrorCode::Internal, e))?;
    let valid = validate_start(request, &expected_core_dir(&roaming))
        .map_err(|e| (ErrorCode::InvalidRequest, e.to_string()))?;
    let elevated = token::linked_elevated_token(&caller.token)
        .map_err(|e| (ErrorCode::Internal, e))?
        .ok_or_else(|| {
            (
                ErrorCode::NotAdmin,
                "the account has no administrator token to run the core with".to_owned(),
            )
        })?;
    let dest = super::layout().core_exe(&caller.sid).ok_or_else(|| {
        (
            ErrorCode::Internal,
            "the account SID is malformed".to_owned(),
        )
    })?;

    // Read the caller's file and open its log before taking the start lock:
    // a read or open that stalls then holds up only this connection, never
    // another account's stop or disconnect cleanup. The ticket tells whether
    // a stop or a newer start came meanwhile.
    let source = Path::new(&valid.core_dir).join(CORE_BINARY);
    let bytes = launch::read_core_as_caller(&caller.token, &source)
        .map_err(|e| (ErrorCode::CoreMissing, e))?;
    // Checked before anything acts on it: a core that is not the one the app
    // hashed (replaced between the app's check and this read) is refused
    // here, so it is neither run nor costs the running core its place.
    let core =
        verify_core(bytes, valid.expected_core_sha256.as_deref()).map_err(|e| copy_error(&e))?;
    let log = valid
        .log_path
        .as_deref()
        .map(|path| launch::open_log_as_caller(&caller.token, path))
        .transpose()
        .map_err(|e| (ErrorCode::LaunchFailed, e))?;
    let _one_start = state.lock_starting();
    if !state.tickets.is_current(&caller.sid, ticket) {
        return Err((
            ErrorCode::LaunchFailed,
            "the start was cancelled by a later stop or start".to_owned(),
        ));
    }
    // The running core holds its copy open: stop it before replacing it.
    state.stop_core(&caller.sid).map_err(|pid| {
        (
            ErrorCode::LaunchFailed,
            format!("the running core {pid} did not exit"),
        )
    })?;
    let copy = install_core_copy(&core, &dest).map_err(|e| copy_error(&e))?;
    if copy.copied {
        super::log::write(&format!(
            "copied the core of {} (sha256 {})",
            caller.sid, copy.sha256
        ));
    }
    let command_line = core_command_line(&dest.to_string_lossy(), &valid.args);
    let started = launch::spawn_core(
        &elevated,
        &state.job,
        &dest,
        &command_line,
        &valid.core_dir,
        log.as_ref(),
    )
    .map_err(|e| (ErrorCode::LaunchFailed, e))?;
    let process_handle = match launch::duplicate_into_client(&started.process, caller.pid) {
        Ok(handle) => handle,
        Err(e) => {
            // A core that does not exit stays recorded for this connection,
            // so its disconnect cleanup retries it.
            state.retain_unless_exited(
                &caller.sid,
                Core {
                    process: started.process,
                    pid: started.pid,
                    connection,
                },
            );
            return Err((ErrorCode::LaunchFailed, e));
        }
    };
    super::log::write(&format!("started core {} for {}", started.pid, caller.sid));
    let pid = started.pid;
    state.insert_core(
        &caller.sid,
        Core {
            process: started.process,
            pid,
            connection,
        },
    );
    Ok(Response::Started {
        pid,
        process_handle,
        core_sha256: copy.sha256,
    })
}
