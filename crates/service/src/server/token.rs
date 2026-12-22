//! Access tokens: who the caller is, acting as the caller, and the caller's
//! elevated token.

use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use windows_sys::Win32::Foundation::{LocalFree, HANDLE, HLOCAL};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{
    GetTokenInformation, ImpersonateLoggedOnUser, RevertToSelf, TokenElevationType,
    TokenElevationTypeLimited, TokenLinkedToken, TokenUser, TOKEN_DUPLICATE, TOKEN_ELEVATION_TYPE,
    TOKEN_IMPERSONATE, TOKEN_LINKED_TOKEN, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::System::Pipes::ImpersonateNamedPipeClient;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken,
};
use zephyr_service::win::last_error;

/// Wrap a handle a Win32 call just returned; `None` for a null one.
pub fn owned(handle: HANDLE) -> Option<OwnedHandle> {
    // SAFETY: a non-null handle fresh from a Win32 call is owned by the
    // caller and not owned by anything else yet.
    (!handle.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// The raw handle of `handle`, for Win32 calls.
pub fn raw(handle: &OwnedHandle) -> HANDLE {
    handle.as_raw_handle()
}

/// Read a fixed-size token information class.
fn token_info<T>(token: HANDLE, class: i32, value: &mut T) -> Result<(), String> {
    let size = u32::try_from(std::mem::size_of::<T>()).map_err(|e| e.to_string())?;
    let mut returned = 0_u32;
    // SAFETY: `value` is a writable buffer of exactly `size` bytes of the
    // structure `class` returns; `token` was opened with TOKEN_QUERY.
    let ok = unsafe {
        GetTokenInformation(
            token,
            class,
            std::ptr::from_mut(value).cast::<core::ffi::c_void>(),
            size,
            &mut returned,
        )
    };
    if ok == 0 {
        return Err(format!(
            "GetTokenInformation({class}) failed: {}",
            last_error()
        ));
    }
    Ok(())
}

/// The user SID of `token`, as a string.
pub fn user_sid(token: HANDLE) -> Result<String, String> {
    // TOKEN_USER is followed by the SID itself; 256 bytes hold any SID.
    let mut buffer = [0_u64; 32];
    let mut returned = 0_u32;
    let size = u32::try_from(std::mem::size_of_val(&buffer)).map_err(|e| e.to_string())?;
    // SAFETY: `buffer` is writable, 8-byte aligned (enough for TOKEN_USER)
    // and `size` bytes long; `token` was opened with TOKEN_QUERY.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast::<core::ffi::c_void>(),
            size,
            &mut returned,
        )
    };
    if ok == 0 {
        return Err(format!(
            "GetTokenInformation(TokenUser) failed: {}",
            last_error()
        ));
    }
    // SAFETY: the call above filled the buffer with a TOKEN_USER header.
    let user: TOKEN_USER = unsafe { std::ptr::read(buffer.as_ptr().cast::<TOKEN_USER>()) };
    let mut text: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: `user.User.Sid` points into `buffer`, which is alive; `text` is
    // a valid out-pointer.
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) } == 0 || text.is_null() {
        return Err(format!("ConvertSidToStringSidW failed: {}", last_error()));
    }
    // SAFETY: `text` is a NUL-terminated string allocated by the call above.
    let sid = unsafe { wide_ptr_to_string(text) };
    // SAFETY: `text` was allocated with LocalAlloc and is freed exactly once.
    unsafe { LocalFree(text as HLOCAL) };
    Ok(sid)
}

/// Read a NUL-terminated UTF-16 string.
///
/// # Safety
/// `text` must point to a NUL-terminated UTF-16 string.
pub unsafe fn wide_ptr_to_string(text: *const u16) -> String {
    let mut len = 0_usize;
    loop {
        // SAFETY: the caller guarantees a terminator, so every unit up to it
        // lies within the string.
        let unit = unsafe { text.add(len) };
        // SAFETY: as above, `unit` is readable.
        if unsafe { unit.read() } == 0 {
            break;
        }
        len += 1;
    }
    // SAFETY: the `len` units before the terminator were just read.
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) })
}

/// The SID of the account this process runs as.
pub fn process_user_sid() -> Result<String, String> {
    let token = open_process_token(TOKEN_QUERY)?;
    user_sid(raw(&token))
}

/// This process's token, opened with `access`.
fn open_process_token(access: u32) -> Result<OwnedHandle, String> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: returns this process's pseudo-handle; no preconditions.
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: `process` is valid and `token` is a valid out-pointer.
    if unsafe { OpenProcessToken(process, access, &mut token) } == 0 {
        return Err(format!("OpenProcessToken failed: {}", last_error()));
    }
    owned(token).ok_or_else(|| "OpenProcessToken returned no token".to_owned())
}

/// The pipe client's token (an impersonation token). The client must have
/// written to the pipe first.
pub fn pipe_client_token(pipe: HANDLE) -> Result<OwnedHandle, String> {
    // SAFETY: `pipe` is a connected server end the client has written to.
    if unsafe { ImpersonateNamedPipeClient(pipe) } == 0 {
        return Err(format!(
            "ImpersonateNamedPipeClient failed: {}",
            last_error()
        ));
    }
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: returns this thread's pseudo-handle; no preconditions.
    let thread = unsafe { GetCurrentThread() };
    // OpenAsSelf: the access check uses the service's own token.
    // SAFETY: `thread` is valid and `token` is a valid out-pointer.
    let ok = unsafe {
        OpenThreadToken(
            thread,
            TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_IMPERSONATE,
            1,
            &mut token,
        )
    };
    let open_error = last_error();
    revert_to_self();
    if ok == 0 {
        return Err(format!("OpenThreadToken failed: {open_error}"));
    }
    owned(token).ok_or_else(|| "OpenThreadToken returned no token".to_owned())
}

/// Stop impersonating. A thread that cannot go back to the service's own
/// identity must not run another line: the process ends instead.
fn revert_to_self() {
    // SAFETY: no preconditions; reverts the calling thread's impersonation.
    if unsafe { RevertToSelf() } == 0 {
        std::process::abort();
    }
}

/// While alive, the calling thread acts as the token it was made with.
pub struct Impersonation(());

impl Impersonation {
    /// Act as `token` (an impersonation or primary token with
    /// `TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_IMPERSONATE`) until dropped.
    pub fn begin(token: &OwnedHandle) -> Result<Self, String> {
        // SAFETY: `token` is a valid token handle with the rights above.
        if unsafe { ImpersonateLoggedOnUser(raw(token)) } == 0 {
            return Err(format!("ImpersonateLoggedOnUser failed: {}", last_error()));
        }
        Ok(Self(()))
    }
}

impl Drop for Impersonation {
    fn drop(&mut self) {
        revert_to_self();
    }
}

/// The elevated token linked to `token`, as a primary token, when `token` is
/// the filtered token of a UAC split-token administrator; `None` otherwise
/// (a standard user, or a token that is already elevated).
///
/// The service runs as `LocalSystem`, which holds `SeTcbPrivilege`, so the
/// linked token comes back as a primary token that can start a process.
pub fn linked_elevated_token(token: &OwnedHandle) -> Result<Option<OwnedHandle>, String> {
    let mut kind: TOKEN_ELEVATION_TYPE = 0;
    token_info(raw(token), TokenElevationType, &mut kind)?;
    if kind != TokenElevationTypeLimited {
        return Ok(None);
    }
    let mut linked = TOKEN_LINKED_TOKEN {
        LinkedToken: std::ptr::null_mut(),
    };
    token_info(raw(token), TokenLinkedToken, &mut linked)?;
    Ok(owned(linked.LinkedToken))
}

/// A copy of `token` (a primary token) moved into this service's session.
///
/// The core gets its log file as an inherited handle, and Windows does not
/// let a process inherit handles across sessions: started in the user's
/// session from the service's, it could not be given its output. The core
/// has no window, so it runs in the service's session, on a non-interactive
/// desktop, as the same user with the same rights. Changing a token's session
/// needs `SeTcbPrivilege`, which `LocalSystem` holds.
pub fn in_service_session(token: &OwnedHandle) -> Result<OwnedHandle, String> {
    use windows_sys::Win32::Security::{
        DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TokenPrimary, TokenSessionId,
        TOKEN_ALL_ACCESS,
    };
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;

    let _ = enable_privilege("SeTcbPrivilege");
    let mut session = 0_u32;
    // SAFETY: no preconditions.
    let this_process = unsafe { GetCurrentProcessId() };
    // SAFETY: plain value argument and a valid out-pointer.
    if unsafe { ProcessIdToSessionId(this_process, &mut session) } == 0 {
        return Err(format!("ProcessIdToSessionId failed: {}", last_error()));
    }
    let mut raw_duplicate: HANDLE = std::ptr::null_mut();
    // SAFETY: `token` is a valid token; no security attributes; `duplicate`
    // is a valid out-pointer.
    let ok = unsafe {
        DuplicateTokenEx(
            raw(token),
            TOKEN_ALL_ACCESS,
            std::ptr::null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut raw_duplicate,
        )
    };
    if ok == 0 {
        return Err(format!("DuplicateTokenEx failed: {}", last_error()));
    }
    let duplicate = owned(raw_duplicate).ok_or("DuplicateTokenEx returned no token")?;
    let size = u32::try_from(std::mem::size_of::<u32>()).map_err(|e| e.to_string())?;
    // SAFETY: `duplicate` was opened with TOKEN_ALL_ACCESS (TOKEN_ADJUST_SESSIONID)
    // and `session` is the DWORD this class takes.
    let ok = unsafe {
        SetTokenInformation(
            raw(&duplicate),
            TokenSessionId,
            std::ptr::from_ref(&session).cast(),
            size,
        )
    };
    if ok == 0 {
        return Err(format!(
            "SetTokenInformation(TokenSessionId) failed: {}",
            last_error()
        ));
    }
    Ok(duplicate)
}

/// The caller's roaming application data folder, as the caller sees it
/// (folder redirection included).
pub fn roaming_app_data(token: &OwnedHandle) -> Result<String, String> {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{
        FOLDERID_RoamingAppData, SHGetKnownFolderPath, KF_FLAG_DEFAULT,
    };

    let mut path: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: the folder id is a static GUID, `token` is a valid token with
    // TOKEN_QUERY | TOKEN_IMPERSONATE, and `path` is a valid out-pointer.
    let result = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_RoamingAppData,
            KF_FLAG_DEFAULT as u32,
            raw(token),
            &mut path,
        )
    };
    if result < 0 || path.is_null() {
        if !path.is_null() {
            // SAFETY: allocated by the shell with CoTaskMemAlloc; freed once.
            unsafe { CoTaskMemFree(path.cast()) };
        }
        return Err(format!("SHGetKnownFolderPath failed: {result:#x}"));
    }
    // SAFETY: on success `path` is a NUL-terminated string.
    let text = unsafe { wide_ptr_to_string(path) };
    // SAFETY: allocated by the shell with CoTaskMemAlloc; freed once.
    unsafe { CoTaskMemFree(path.cast()) };
    Ok(text)
}

/// Enable a privilege the process holds (installation: taking ownership of a
/// directory someone else created).
pub fn enable_privilege(name: &str) -> Result<(), String> {
    use windows_sys::Win32::Foundation::LUID;
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
    };

    let token = open_process_token(TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY)?;
    let wide_name = zephyr_service::win::wide(name);
    let mut luid = LUID {
        LowPart: 0,
        HighPart: 0,
    };
    // SAFETY: `wide_name` is NUL-terminated and `luid` is a valid out-pointer.
    if unsafe { LookupPrivilegeValueW(std::ptr::null(), wide_name.as_ptr(), &mut luid) } == 0 {
        return Err(format!(
            "LookupPrivilegeValueW({name}) failed: {}",
            last_error()
        ));
    }
    let privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    // SAFETY: `token` has TOKEN_ADJUST_PRIVILEGES and `privileges` is a valid
    // TOKEN_PRIVILEGES with one entry; no previous state is requested.
    let ok = unsafe {
        AdjustTokenPrivileges(
            raw(&token),
            0,
            &privileges,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    // AdjustTokenPrivileges succeeds even when the privilege is not held; the
    // last error then says ERROR_NOT_ALL_ASSIGNED.
    let err = last_error();
    if ok == 0 || err != 0 {
        return Err(format!("AdjustTokenPrivileges({name}) failed: {err}"));
    }
    Ok(())
}
