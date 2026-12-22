//! Starting the core with the caller's elevated token.

use super::token::{owned, raw, Impersonation};
use std::io::Read as _;
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::{AsRawHandle as _, OwnedHandle};
use std::path::Path;
use windows_sys::Win32::Foundation::{
    DuplicateHandle, SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessAsUserW, DeleteProcThreadAttributeList, GetCurrentProcess,
    InitializeProcThreadAttributeList, OpenProcess, ResumeThread, TerminateProcess,
    UpdateProcThreadAttribute, CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
    EXTENDED_STARTUPINFO_PRESENT, PROCESS_DUP_HANDLE, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    STARTF_USESTDHANDLES, STARTUPINFOEXW,
};
use zephyr_service::copy::MAX_CORE_BYTES;
use zephyr_service::win::{last_error, wide};

/// `SYNCHRONIZE`: wait on the process.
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

/// Read the caller's core while acting as the caller, so nothing the caller
/// could not read is ever copied.
pub fn read_core_as_caller(caller: &OwnedHandle, core: &Path) -> Result<Vec<u8>, String> {
    let _as_caller = Impersonation::begin(caller)?;
    let file = std::fs::File::open(core).map_err(|e| format!("{}: {e}", core.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_CORE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{}: {e}", core.display()))?;
    Ok(bytes)
}

/// Open the log file for appending while acting as the caller (it is created
/// if missing), as a handle the core can inherit.
pub fn open_log_as_caller(caller: &OwnedHandle, path: &str) -> Result<std::fs::File, String> {
    let file = {
        let _as_caller = Impersonation::begin(caller)?;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            // No FILE_SHARE_DELETE, as the app opens it for a local core: a
            // cleaner cannot unlink the log of a running core.
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(path)
            .map_err(|e| format!("{path}: {e}"))?
    };
    // SAFETY: `file` holds a valid handle; only its inherit flag changes.
    if unsafe {
        SetHandleInformation(
            file.as_raw_handle(),
            HANDLE_FLAG_INHERIT,
            HANDLE_FLAG_INHERIT,
        )
    } == 0
    {
        return Err(format!("SetHandleInformation failed: {}", last_error()));
    }
    Ok(file)
}

/// A started core.
pub struct Started {
    pub process: OwnedHandle,
    pub pid: u32,
}

/// Start `exe` with `command_line` as the user of `primary_token` (the
/// caller's elevated token), in `working_dir`, with its output going to
/// `log`. It joins `job` before it runs a single instruction.
pub fn spawn_core(
    primary_token: &OwnedHandle,
    job: &OwnedHandle,
    exe: &Path,
    command_line: &str,
    working_dir: &str,
    log: Option<&std::fs::File>,
) -> Result<Started, String> {
    // Same session as the service, so the log handle can be inherited.
    let session_token = super::token::in_service_session(primary_token)?;
    let primary_token = &session_token;
    let environment = Environment::for_token(primary_token)?;
    let log_handle: Option<HANDLE> = log.map(std::os::windows::io::AsRawHandle::as_raw_handle);
    // Only the log handle is inherited, never another handle of the service.
    let attributes = log_handle.map(HandleList::new).transpose()?;

    let application = wide(exe.as_os_str());
    let mut command = wide(command_line);
    let directory = wide(working_dir);

    // SAFETY: STARTUPINFOEXW is a plain C struct; all-zero means "not set".
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb =
        u32::try_from(std::mem::size_of::<STARTUPINFOEXW>()).map_err(|e| e.to_string())?;
    // An empty desktop name (not none, which would inherit the service's
    // SYSTEM-only desktop and fail user32 start-up): Windows gives the core a
    // non-interactive desktop of its own logon session; it shows no window.
    let mut desktop: [u16; 1] = [0];
    startup.StartupInfo.lpDesktop = desktop.as_mut_ptr();
    let mut flags = CREATE_SUSPENDED | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT;
    if let (Some(handle), Some(list)) = (log_handle, attributes.as_ref()) {
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdOutput = handle;
        startup.StartupInfo.hStdError = handle;
        startup.lpAttributeList = list.as_ptr();
        flags |= EXTENDED_STARTUPINFO_PRESENT;
    }
    // SAFETY: PROCESS_INFORMATION is plain handles and integers.
    let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: every string is NUL-terminated and outlives the call (`command`
    // is writable, as the API requires); `startup` is initialised and its
    // attribute list, when set, holds only the inheritable log handle;
    // `environment` is a block for `primary_token`, a primary token.
    let ok = unsafe {
        CreateProcessAsUserW(
            raw(primary_token),
            application.as_ptr(),
            command.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            i32::from(log_handle.is_some()),
            flags,
            environment.as_ptr(),
            directory.as_ptr(),
            std::ptr::from_ref(&startup.StartupInfo),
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
    // SAFETY: `thread` is the suspended main thread of the new process.
    if unsafe { ResumeThread(raw(&thread)) } == u32::MAX {
        let err = last_error();
        // SAFETY: as above.
        unsafe { TerminateProcess(raw(&process), 1) };
        return Err(format!("ResumeThread failed: {err}"));
    }
    Ok(Started {
        process,
        pid: info.dwProcessId,
    })
}

/// Give the client process `client_pid` its own handle to `process`, with
/// the rights the app needs to watch the core and end it: synchronize, query
/// and terminate. Returns the handle's value in the client.
pub fn duplicate_into_client(process: &OwnedHandle, client_pid: u32) -> Result<u64, String> {
    // SAFETY: plain value arguments; a null handle is checked below.
    let client = owned(unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, client_pid) })
        .ok_or_else(|| format!("OpenProcess(client) failed: {}", last_error()))?;
    let mut target: HANDLE = std::ptr::null_mut();
    // SAFETY: returns this process's pseudo-handle; no preconditions.
    let this_process = unsafe { GetCurrentProcess() };
    // SAFETY: the source is this process's valid handle, the target process
    // was opened with PROCESS_DUP_HANDLE, and `target` is a valid out-pointer.
    let ok = unsafe {
        DuplicateHandle(
            this_process,
            raw(process),
            raw(&client),
            &mut target,
            SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
            0,
            0,
        )
    };
    if ok == 0 {
        return Err(format!("DuplicateHandle failed: {}", last_error()));
    }
    Ok(target as usize as u64)
}

/// End `process` and wait (up to `timeout_ms`) until it is gone; whether it
/// is gone.
pub fn terminate(process: &OwnedHandle, timeout_ms: u32) -> bool {
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;
    // SAFETY: `process` has full access, as returned by CreateProcess.
    unsafe { TerminateProcess(raw(process), 1) };
    // SAFETY: as above; a wait on a process handle.
    unsafe { WaitForSingleObject(raw(process), timeout_ms) == WAIT_OBJECT_0 }
}

/// Whether `process` still runs.
pub fn is_running(process: &OwnedHandle) -> bool {
    use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;
    // SAFETY: a zero-timeout wait on a valid process handle.
    unsafe { WaitForSingleObject(raw(process), 0) == WAIT_TIMEOUT }
}

/// The environment block of a user, freed on drop.
struct Environment(*mut core::ffi::c_void);

impl Environment {
    fn for_token(token: &OwnedHandle) -> Result<Self, String> {
        let mut block: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: `token` is a valid primary token; `block` is a valid out-pointer.
        if unsafe { CreateEnvironmentBlock(&mut block, raw(token), 0) } == 0 {
            return Err(format!("CreateEnvironmentBlock failed: {}", last_error()));
        }
        Ok(Self(block))
    }

    const fn as_ptr(&self) -> *const core::ffi::c_void {
        self.0
    }
}

impl Drop for Environment {
    fn drop(&mut self) {
        // SAFETY: the block came from CreateEnvironmentBlock and is freed once.
        unsafe { DestroyEnvironmentBlock(self.0) };
    }
}

/// A process attribute list naming the one handle a child may inherit.
struct HandleList {
    /// The initialised list (8-byte aligned storage).
    buffer: Vec<u64>,
    /// The handle array the list points at; boxed so it never moves.
    _handles: Box<[HANDLE; 1]>,
}

impl HandleList {
    fn new(handle: HANDLE) -> Result<Self, String> {
        let mut size = 0_usize;
        // SAFETY: a null list asks for the size needed; this call "fails"
        // with ERROR_INSUFFICIENT_BUFFER by design.
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
        if size == 0 {
            return Err(format!(
                "InitializeProcThreadAttributeList failed: {}",
                last_error()
            ));
        }
        let mut buffer = vec![0_u64; size.div_ceil(8)];
        let handles = Box::new([handle]);
        let list: *mut core::ffi::c_void = buffer.as_mut_ptr().cast();
        // SAFETY: the buffer is at least `size` bytes and 8-byte aligned.
        if unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut size) } == 0 {
            return Err(format!(
                "InitializeProcThreadAttributeList failed: {}",
                last_error()
            ));
        }
        // SAFETY: the list was initialised for one attribute; the value is an
        // array of one handle that lives (boxed, unmoved) as long as the list.
        let ok = unsafe {
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                std::mem::size_of::<HANDLE>(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if ok == 0 {
            let err = last_error();
            // SAFETY: the list was initialised above and is deleted once.
            unsafe { DeleteProcThreadAttributeList(list) };
            return Err(format!("UpdateProcThreadAttribute failed: {err}"));
        }
        Ok(Self {
            buffer,
            _handles: handles,
        })
    }

    const fn as_ptr(&self) -> *mut core::ffi::c_void {
        self.buffer.as_ptr().cast_mut().cast()
    }
}

impl Drop for HandleList {
    fn drop(&mut self) {
        // SAFETY: the list was initialised in `new` and is deleted once.
        unsafe { DeleteProcThreadAttributeList(self.as_ptr()) };
    }
}
