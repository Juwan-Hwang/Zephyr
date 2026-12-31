//! Local pipe authenticated by the Windows access token and SCM account list.
use super::{launch, runtime::runtime, snapshot::Snapshot, token};
use std::{
    io::{BufRead as _, BufReader, Write as _},
    os::windows::io::OwnedHandle,
    sync::Arc,
};
use windows_sys::Win32::{
    Foundation::{ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, HANDLE, WAIT_TIMEOUT},
    Security::{SECURITY_ATTRIBUTES, TOKEN_QUERY},
    Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
    },
    System::{
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, PIPE_READMODE_BYTE,
            PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
        },
        Threading::{
            OpenProcess, OpenProcessToken, WaitForSingleObject, PROCESS_DUP_HANDLE,
            PROCESS_QUERY_LIMITED_INFORMATION,
        },
        IO::{GetOverlappedResult, OVERLAPPED},
    },
};
use zephyr_service::{
    client::Pipe,
    protocol::{
        decode_request, encode, read_frame, ErrorCode, Response, MAX_FRAME_BYTES, PIPE_NAME,
    },
    security::pipe_sddl,
    timeouts::{Deadline, REQUEST_TIMEOUT},
    win::{last_error, wide, SecurityDescriptor},
};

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
        | FILE_FLAG_OVERLAPPED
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
            32,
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

fn accept(pipe: &OwnedHandle) -> bool {
    let handle = token::raw(pipe);
    // Connect is the sole pending operation, so the pipe itself signals it.
    let mut operation = OVERLAPPED::default();
    // SAFETY: the pipe and operation remain live through completion below.
    if unsafe { ConnectNamedPipe(handle, &mut operation) } != 0 {
        return true;
    }
    match last_error() {
        ERROR_PIPE_CONNECTED => true,
        ERROR_IO_PENDING => {
            let mut ignored = 0;
            // SAFETY: wait for this connect before handing the pipe to a worker.
            unsafe { GetOverlappedResult(handle, &operation, &mut ignored, 1) != 0 }
        }
        _ => false,
    }
}

fn accept_loop(descriptor: &SecurityDescriptor, first: OwnedHandle) {
    let mut next = Some(first);
    loop {
        let pipe = match next
            .take()
            .map_or_else(|| create_instance(descriptor, false), Ok)
        {
            Ok(pipe) => pipe,
            Err(_error) => {
                std::thread::sleep(std::time::Duration::from_secs(1));
                continue;
            }
        };
        if !accept(&pipe) {
            continue;
        }
        // Listen again before serving this client: once its worker finishes
        // and closes this instance, a client must still find one listening
        // (else its open fails as if the service were not running). If this
        // fails, the next pass retries it.
        next = create_instance(descriptor, false).ok();
        std::thread::spawn(move || serve(pipe));
    }
}

fn client(pipe: HANDLE, sid: &str) -> Option<OwnedHandle> {
    let mut pid = 0;
    // SAFETY: the connected pipe remains owned by the worker.
    if unsafe { GetNamedPipeClientProcessId(pipe, &mut pid) } == 0 || pid == 0 {
        return None;
    }
    // SAFETY: open only the peer, retaining this exact handle until disconnect.
    let process = token::owned(unsafe {
        OpenProcess(
            PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION | 0x0010_0000,
            0,
            pid,
        )
    })?;
    let mut primary_token_handle = std::ptr::null_mut();
    // SAFETY: process has query access and primary is a writable output pointer.
    if unsafe { OpenProcessToken(token::raw(&process), TOKEN_QUERY, &mut primary_token_handle) }
        == 0
    {
        return None;
    }
    let primary_token = token::owned(primary_token_handle)?;
    if token::user_sid(token::raw(&primary_token)).ok()? != sid {
        return None;
    }
    Some(process)
}

fn serve(handle: OwnedHandle) {
    let raw = token::raw(&handle);
    let Ok(pipe) = Pipe::new(std::fs::File::from(handle)) else {
        return;
    };
    let mut reader = BufReader::new(pipe);
    reader
        .get_mut()
        .set_deadline(Deadline::after(REQUEST_TIMEOUT), "hello");
    let Ok(Some(mut frame)) = read_frame(&mut reader) else {
        return;
    };
    let Ok(caller) = token::pipe_client_token(raw) else {
        return;
    };
    let Ok(sid) = token::user_sid(token::raw(&caller)) else {
        return;
    };
    let Some(state) = runtime() else { return };
    let Some(account) = state.accounts.get(&sid) else {
        return;
    };
    let Some(peer) = client(raw, &sid).map(Arc::new) else {
        return;
    };
    let mut session = account.connect();
    loop {
        if state.stopping() {
            break;
        }
        let reply = match decode_request(&frame) {
            Ok(request) => session.handle(request, |start| {
                let elevated = token::linked_elevated_token(&caller)
                    .map_err(|_error| ErrorCode::Internal)?
                    .ok_or(ErrorCode::NotAdmin)?;
                if token::user_sid(token::raw(&elevated)).as_deref() != Ok(sid.as_str()) {
                    return Err(ErrorCode::NotAuthorized);
                }
                let snapshot = Snapshot::prepare(&caller, &sid, start)?;
                let lease_user = caller.try_clone().map_err(|_io| ErrorCode::Internal)?;
                let client_handle = Arc::clone(&peer);
                Ok(move || {
                    snapshot.validate_policy()?;
                    // SAFETY: the peer process handle includes synchronization rights.
                    if unsafe { WaitForSingleObject(token::raw(&client_handle), 0) } != WAIT_TIMEOUT
                    {
                        return Err(ErrorCode::NotAuthorized);
                    }
                    let primary = snapshot.claim_primary(&lease_user)?;
                    launch::start(state, client_handle, &elevated, snapshot, primary)
                        .map_err(|_error| ErrorCode::LaunchFailed)
                })
            }),
            Err(_malformed) => Response::Error {
                code: ErrorCode::InvalidRequest,
            },
        };
        let Ok(line) = encode(&reply) else { break };
        reader
            .get_mut()
            .set_deadline(Deadline::after(REQUEST_TIMEOUT), "reply");
        if reader.get_mut().write_all(&line).is_err() || session.closed() {
            break;
        }
        reader.get_mut().set_idle_timeout(session.idle_timeout());
        if !reader.fill_buf().is_ok_and(|bytes| !bytes.is_empty()) {
            break;
        }
        reader
            .get_mut()
            .set_deadline(Deadline::after(REQUEST_TIMEOUT), "request");
        let Ok(Some(next)) = read_frame(&mut reader) else {
            break;
        };
        frame = next;
    }
}
