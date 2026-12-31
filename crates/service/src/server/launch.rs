//! Fixed executable and command line in a host-only run directory.
use super::{
    runtime::Runtime,
    token::{owned, raw},
};
use std::{os::windows::io::OwnedHandle, sync::Arc};
use windows_sys::Win32::{
    Foundation::{DuplicateHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        },
        Threading::{
            CreateProcessAsUserW, GetCurrentProcess, ResumeThread, TerminateProcess,
            WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
            PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
        },
    },
};
use zephyr_service::{
    protocol::ErrorCode,
    session::Process,
    win::{last_error, wide},
};
const SYNCHRONIZE: u32 = 0x0010_0000;

/// A Job Object that ends every core when the service process ends, however
/// it ends: a core never outlives the service that manages it.
pub fn create_kill_on_close_job() -> Result<OwnedHandle, String> {
    // SAFETY: no security attributes and no name: a private, unnamed job.
    let job = owned(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) })
        .ok_or_else(|| format!("CreateJobObjectW failed: {}", last_error()))?;
    // SAFETY: the structure is plain integers; all-zero means no limits.
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let size = u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
        .map_err(|e| e.to_string())?;
    // SAFETY: `job` is a valid job handle and `info` is the structure the
    // information class expects, `size` bytes long.
    let ok = unsafe {
        SetInformationJobObject(
            raw(&job),
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&info).cast(),
            size,
        )
    };
    if ok == 0 {
        return Err(format!("SetInformationJobObject failed: {}", last_error()));
    }
    Ok(job)
}

pub struct Core {
    guard: super::wfp::Launch,
    process: OwnedHandle,
    pid: u32,
    client: Arc<OwnedHandle>,
    _snapshot: super::snapshot::Snapshot,
}

impl Process for Core {
    fn guard(
        action: zephyr_service::protocol::GuardAction,
        active: Option<&Self>,
        sid: Option<&str>,
    ) -> Result<bool, ErrorCode> {
        super::wfp::control(
            action,
            active.map(|core| &core.guard),
            sid.ok_or(ErrorCode::NotAuthorized)?,
        )
    }
    fn pid(&self) -> u32 {
        self.pid
    }
    fn running(&self) -> Result<bool, ErrorCode> {
        // SAFETY: the retained process handle has synchronization access.
        match unsafe { WaitForSingleObject(raw(&self.process), 0) } {
            WAIT_OBJECT_0 => Ok(false),
            WAIT_TIMEOUT => Ok(true),
            _ => Err(ErrorCode::Internal),
        }
    }
    fn stop_and_wait(&self) -> Result<(), ErrorCode> {
        // SAFETY: only the original process handle can be terminated here.
        unsafe { TerminateProcess(raw(&self.process), 1) };
        // SAFETY: the handle remains owned through the wait.
        if unsafe { WaitForSingleObject(raw(&self.process), 5000) } == WAIT_OBJECT_0 {
            Ok(())
        } else {
            Err(ErrorCode::Internal)
        }
    }
    fn duplicate_for_client(&self) -> Result<u64, ErrorCode> {
        let mut target: HANDLE = std::ptr::null_mut();
        // SAFETY: returns the calling process's pseudo-handle.
        let current = unsafe { GetCurrentProcess() };
        // SAFETY: both processes are pinned by handle. The client only receives
        // query and wait rights. Stopping always requires the instance guard.
        if unsafe {
            DuplicateHandle(
                current,
                raw(&self.process),
                raw(&self.client),
                &mut target,
                SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                0,
            )
        } == 0
            || target.is_null()
        {
            return Err(ErrorCode::Internal);
        }
        Ok(target as usize as u64)
    }
}

pub fn start(
    state: &Runtime,
    client: Arc<OwnedHandle>,
    primary_token: &OwnedHandle,
    snapshot: super::snapshot::Snapshot,
    primary: OwnedHandle,
) -> Result<Core, String> {
    if state.stopping() {
        return Err("stopping".to_owned());
    }
    let spec = snapshot.launch();
    let sid = super::token::user_sid(raw(primary_token))?;
    let guard = super::wfp::Launch::prepare(&spec.program, sid).map_err(ErrorCode::as_str)?;
    let application = wide(&spec.program);
    let mut line = std::ffi::OsString::from("\"");
    line.push(&spec.program);
    line.push("\"");
    // All current privileged flags are fixed ASCII words. A new adapter
    // requiring quoting needs its own contract test before it is accepted.
    for argument in &spec.args {
        let word = argument.to_str().ok_or("argument")?;
        if word.is_empty()
            || !word
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
        {
            return Err("argument".to_owned());
        }
        line.push(" ");
        line.push(word);
    }
    let mut command = wide(line);
    let directory = wide(spec.cwd.as_ref().ok_or("missing home")?);
    // No user-controlled DLL search paths, debug options or proxy settings.
    let system = std::env::var_os("SystemRoot").ok_or("system directory")?;
    let mut entry = std::ffi::OsString::from("SystemRoot=");
    entry.push(system);
    let mut environment = wide(entry);
    environment.push(0);
    // SAFETY: all fields are optional pointers or integers, initially unset.
    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = u32::try_from(std::mem::size_of::<STARTUPINFOW>()).map_err(|e| e.to_string())?;
    let mut desktop = [0u16];
    startup.lpDesktop = desktop.as_mut_ptr();
    let job = &state.job;
    // SAFETY: PROCESS_INFORMATION is plain handles and integers.
    let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: every string is NUL-terminated and outlives the call (`command`
    // is writable, as the API requires). No service handles are inherited.
    // handles are not inherited and the environment is a private UTF-16 block;
    // `environment` is a block for `primary_token`, a primary token.
    let ok = unsafe {
        CreateProcessAsUserW(
            raw(primary_token),
            application.as_ptr(),
            command.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_SUSPENDED | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            environment.as_ptr().cast(),
            directory.as_ptr(),
            std::ptr::from_ref(&startup),
            &mut info,
        )
    };
    if ok == 0 {
        return Err(format!("CreateProcessAsUserW failed: {}", last_error()));
    }
    let process = owned(info.hProcess).ok_or("CreateProcessAsUserW returned no process")?;
    let thread = owned(info.hThread).ok_or("CreateProcessAsUserW returned no thread")?;
    // SAFETY: both handles are valid; the process has not run yet.
    if unsafe { AssignProcessToJobObject(raw(job), raw(&process)) } == 0 {
        let err = last_error();
        // An unmanaged core could outlive the service: never resume one.
        // SAFETY: `process` has full access, as returned by CreateProcess.
        unsafe { TerminateProcess(raw(&process), 1) };
        return Err(format!("AssignProcessToJobObject failed: {err}"));
    }
    {
        let mut remote = std::ptr::null_mut();
        // SAFETY: the current process pseudo-handle is always available.
        let current = unsafe { GetCurrentProcess() };
        // SAFETY: the suspended process is in our kill-on-close job. Only
        // this non-inheritable, wait-only duplicate lives until its exit.
        let copied = unsafe {
            DuplicateHandle(
                current,
                raw(&primary),
                raw(&process),
                &mut remote,
                SYNCHRONIZE,
                0,
                0,
            )
        };
        if copied == 0 || remote.is_null() {
            // SAFETY: the process is still suspended and owned by this call.
            unsafe { TerminateProcess(raw(&process), 1) };
            return Err("primary lease transfer failed".to_owned());
        }
    }
    drop(primary);
    // SAFETY: `thread` is the suspended main thread of the new process.
    if unsafe { ResumeThread(raw(&thread)) } == u32::MAX {
        let err = last_error();
        // SAFETY: as above.
        unsafe { TerminateProcess(raw(&process), 1) };
        return Err(format!("ResumeThread failed: {err}"));
    }
    Ok(Core {
        guard,
        process,
        pid: info.dwProcessId,
        client,
        _snapshot: snapshot,
    })
}
