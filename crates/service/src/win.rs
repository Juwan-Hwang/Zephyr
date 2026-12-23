//! Win32 helpers shared by the service and the app.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt as _;
use windows_sys::Win32::Foundation::{GetLastError, LocalFree, HLOCAL};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::PSECURITY_DESCRIPTOR;
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, StartServiceW,
    SC_HANDLE, SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS, SERVICE_RUNNING,
    SERVICE_START, SERVICE_STATUS_PROCESS, SERVICE_STOPPED,
};

/// The machine's `%ProgramData%` folder, from the system's known folder
/// rather than the environment, which the calling user can change (the
/// installer runs elevated with that user's environment, and the service
/// binary it registers must not land in a folder that user controls).
#[must_use]
pub fn program_data() -> std::path::PathBuf {
    use std::os::windows::ffi::OsStringExt as _;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{
        FOLDERID_ProgramData, SHGetKnownFolderPath, KF_FLAG_DEFAULT,
    };

    let mut path: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: the folder id is a static GUID, a null token means the
    // machine's folder, and `path` is a valid out-pointer.
    let result = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_ProgramData,
            KF_FLAG_DEFAULT as u32,
            std::ptr::null_mut(),
            &mut path,
        )
    };
    let found = (result >= 0 && !path.is_null()).then(|| {
        let mut len = 0;
        // On success `path` is a NUL-terminated string, read up to its NUL.
        loop {
            // SAFETY: `len` stays within the string, up to its NUL.
            let unit = unsafe { path.add(len) };
            // SAFETY: as above, `unit` points into the string.
            if unsafe { unit.read() } == 0 {
                break;
            }
            len += 1;
        }
        // SAFETY: `path` holds `len` UTF-16 units before its NUL.
        let units = unsafe { std::slice::from_raw_parts(path, len) };
        std::path::PathBuf::from(std::ffi::OsString::from_wide(units))
    });
    if !path.is_null() {
        // SAFETY: allocated by the shell with CoTaskMemAlloc; freed once.
        unsafe { CoTaskMemFree(path.cast()) };
    }
    found
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\ProgramData"))
}

/// `value` as a NUL-terminated UTF-16 string.
#[must_use]
pub fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value
        .as_ref()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// The calling thread's last Win32 error.
#[must_use]
pub fn last_error() -> u32 {
    // SAFETY: reads the calling thread's last-error value; no preconditions.
    unsafe { GetLastError() }
}

/// A security descriptor built from SDDL, freed on drop.
pub struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

// SAFETY: the descriptor is a private heap block that is never changed after
// it is built, so it may be used and freed from any thread.
unsafe impl Send for SecurityDescriptor {}

impl SecurityDescriptor {
    /// Parse `sddl`.
    ///
    /// # Errors
    /// The Win32 error when the string is not valid SDDL.
    pub fn from_sddl(sddl: &str) -> Result<Self, u32> {
        let text = wide(sddl);
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `text` is NUL-terminated and outlives the call; the
        // descriptor out-pointer is valid and the size pointer may be null.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || descriptor.is_null() {
            return Err(last_error());
        }
        Ok(Self(descriptor))
    }

    /// The descriptor, valid while `self` lives.
    #[must_use]
    pub const fn as_ptr(&self) -> PSECURITY_DESCRIPTOR {
        self.0
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: the descriptor was allocated by
        // ConvertStringSecurityDescriptorToSecurityDescriptorW with LocalAlloc
        // and is freed exactly once.
        unsafe { LocalFree(self.0 as HLOCAL) };
    }
}

/// A service control manager handle, closed on drop.
pub struct ScHandle(SC_HANDLE);

impl ScHandle {
    /// Wrap `handle`; `None` (with the error in `last_error`) for a null one.
    #[must_use]
    pub fn new(handle: SC_HANDLE) -> Option<Self> {
        // Built only for a real handle: dropping a wrapped null one would call
        // CloseServiceHandle(NULL) and overwrite the error the caller reads.
        (!handle.is_null()).then(|| Self(handle))
    }

    /// The raw handle, valid while `self` lives.
    #[must_use]
    pub const fn raw(&self) -> SC_HANDLE {
        self.0
    }
}

impl Drop for ScHandle {
    fn drop(&mut self) {
        // SAFETY: the handle is a valid SCM handle closed exactly once.
        unsafe { CloseServiceHandle(self.0) };
    }
}

/// The service's state as the service control manager reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceState {
    /// No such service.
    NotInstalled,
    /// Installed but not running.
    Stopped,
    /// Starting or stopping.
    Pending,
    /// Running in the process with this ID.
    Running { pid: u32 },
}

/// Open the service with `access` (rights users have, see
/// `security::service_sddl`).
///
/// # Errors
/// The Win32 error; `ERROR_SERVICE_DOES_NOT_EXIST` when it is not installed.
pub fn open_service(access: u32) -> Result<ScHandle, u32> {
    // SAFETY: null machine and database names select the local, active database.
    let manager = ScHandle::new(unsafe {
        OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT)
    })
    .ok_or_else(last_error)?;
    let name = wide(crate::protocol::SERVICE_NAME);
    // SAFETY: `manager` is valid and `name` is NUL-terminated.
    ScHandle::new(unsafe { OpenServiceW(manager.raw(), name.as_ptr(), access) })
        .ok_or_else(last_error)
}

/// The state of `service` (opened with `SERVICE_QUERY_STATUS`).
///
/// # Errors
/// The Win32 error when the query failed.
pub fn query_state(service: &ScHandle) -> Result<ServiceState, u32> {
    // SAFETY: SERVICE_STATUS_PROCESS is plain integers; all-zero is valid.
    let mut status: SERVICE_STATUS_PROCESS = unsafe { std::mem::zeroed() };
    let size = u32::try_from(std::mem::size_of::<SERVICE_STATUS_PROCESS>()).unwrap_or(0);
    let mut needed = 0_u32;
    // SAFETY: `service` was opened with SERVICE_QUERY_STATUS and the buffer is
    // a SERVICE_STATUS_PROCESS of `size` bytes, as SC_STATUS_PROCESS_INFO expects.
    let ok = unsafe {
        QueryServiceStatusEx(
            service.raw(),
            SC_STATUS_PROCESS_INFO,
            std::ptr::from_mut(&mut status).cast::<u8>(),
            size,
            &mut needed,
        )
    };
    if ok == 0 {
        return Err(last_error());
    }
    Ok(match status.dwCurrentState {
        SERVICE_RUNNING => ServiceState::Running {
            pid: status.dwProcessId,
        },
        SERVICE_STOPPED => ServiceState::Stopped,
        _ => ServiceState::Pending,
    })
}

/// The installed service's state.
#[must_use]
pub fn service_state() -> ServiceState {
    use windows_sys::Win32::Foundation::ERROR_SERVICE_DOES_NOT_EXIST;
    match open_service(SERVICE_QUERY_STATUS) {
        Ok(service) => query_state(&service).unwrap_or(ServiceState::Pending),
        Err(ERROR_SERVICE_DOES_NOT_EXIST) => ServiceState::NotInstalled,
        // Installed, but this account may not even query it: treat it as
        // installed and let the pipe tell what this account may do.
        Err(_) => ServiceState::Pending,
    }
}

/// Start the installed service and wait up to `timeout` for it to run.
/// Interactive users may start it (see `security::service_sddl`).
///
/// # Errors
/// The Win32 error when it could not be started, or `ERROR_TIMEOUT`.
pub fn start_service(timeout: std::time::Duration) -> Result<u32, u32> {
    use windows_sys::Win32::Foundation::{ERROR_SERVICE_ALREADY_RUNNING, ERROR_TIMEOUT};
    let service = open_service(SERVICE_START | SERVICE_QUERY_STATUS)?;
    // SAFETY: `service` was opened with SERVICE_START; no arguments are passed.
    if unsafe { StartServiceW(service.raw(), 0, std::ptr::null()) } == 0 {
        let err = last_error();
        if err != ERROR_SERVICE_ALREADY_RUNNING {
            return Err(err);
        }
    }
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match query_state(&service)? {
            ServiceState::Running { pid } => return Ok(pid),
            ServiceState::Stopped | ServiceState::NotInstalled => {
                return Err(windows_sys::Win32::Foundation::ERROR_SERVICE_NOT_ACTIVE)
            }
            ServiceState::Pending => {}
        }
        if std::time::Instant::now() >= deadline {
            return Err(ERROR_TIMEOUT);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}
