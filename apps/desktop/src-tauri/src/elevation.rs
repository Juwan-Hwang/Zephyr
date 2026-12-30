//! Windows token checks, single-instance forwarding and service installation.
//! Device handoffs never relaunch the desktop with administrator rights.

/// `SW_SHOWNORMAL` (the constant lives behind an unused `windows-sys` feature).
#[cfg(target_os = "windows")]
const SW_SHOWNORMAL: i32 = 1;

#[cfg(target_os = "windows")]
fn to_wide(value: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt as _;
    value.encode_wide().chain(std::iter::once(0)).collect()
}

/// Whether this process runs with an elevated (administrator) token. A
/// process keeps its token for life, and the tray status poll asks on every
/// tick, so the answer is read once.
#[cfg(target_os = "windows")]
#[must_use]
pub fn is_elevated() -> bool {
    static ELEVATED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ELEVATED.get_or_init(query_elevation)
}

#[cfg(target_os = "windows")]
fn query_elevation() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // SAFETY: returns a pseudo-handle for the current process; it needs no closing.
    let process = unsafe { GetCurrentProcess() };
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: `process` is valid and `token` is a writable out-pointer.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }

    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let size = u32::try_from(std::mem::size_of::<TOKEN_ELEVATION>()).unwrap_or(0);
    let mut returned: u32 = 0;
    // SAFETY: `token` was opened with TOKEN_QUERY, and the buffer is a
    // `TOKEN_ELEVATION` of exactly `size` bytes, as `TokenElevation` expects.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            std::ptr::from_mut(&mut elevation).cast::<core::ffi::c_void>(),
            size,
            &mut returned,
        )
    };
    // SAFETY: `token` is a valid handle opened above and closed exactly once.
    unsafe { CloseHandle(token) };
    ok != 0 && elevation.TokenIsElevated != 0
}

/// An elevated (high-integrity) process does not receive `WM_COPYDATA` from
/// normal launches unless it says so (UIPI), and the single-instance plugin
/// forwards a second launch's arguments, `clash://` links included, that way:
/// without this, opening Zephyr again while it runs elevated does nothing.
/// Only the plugin's own message window takes them; the rest of the process
/// keeps the default filter. Call after the plugin created that window
/// (in `setup`).
#[cfg(target_os = "windows")]
pub fn allow_forwarding_from_unelevated() {
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        ChangeWindowMessageFilterEx, FindWindowW, GetWindowThreadProcessId, MSGFLT_ALLOW,
        WM_COPYDATA,
    };

    if !is_elevated() {
        return;
    }
    let wide = |s: String| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let class = wide(format!("{APP_IDENTIFIER}-sic"));
    let title = wide(format!("{APP_IDENTIFIER}-siw"));
    // SAFETY: both strings are NUL-terminated UTF-16 and outlive the call.
    let hwnd = unsafe { FindWindowW(class.as_ptr(), title.as_ptr()) };
    let mut owner = 0_u32;
    if !hwnd.is_null() {
        // SAFETY: `hwnd` came from FindWindowW; `owner` is a valid out pointer.
        unsafe { GetWindowThreadProcessId(hwnd, &raw mut owner) };
    }
    // SAFETY: no preconditions.
    if hwnd.is_null() || owner != unsafe { GetCurrentProcessId() } {
        crate::emit_warn!(
            System,
            SYS_INSTANCE_FORWARDING,
            "Single-instance window not found: later launches cannot reach this elevated instance"
        );
        return;
    }
    // SAFETY: `hwnd` is this process's window; a null info pointer is allowed.
    if unsafe { ChangeWindowMessageFilterEx(hwnd, WM_COPYDATA, MSGFLT_ALLOW, std::ptr::null_mut()) }
        == 0
    {
        crate::emit_warn!(
            System,
            SYS_INSTANCE_FORWARDING,
            "Failed to allow WM_COPYDATA from unelevated processes"
        );
    }
}

/// The app identifier (`tauri.conf.json`), which the single-instance plugin
/// (2.x, without its `semver` feature) builds its names from: mutex
/// `{id}-sim`, message window class `{id}-sic` and title `{id}-siw`.
#[cfg(any(target_os = "windows", test))]
const APP_IDENTIFIER: &str = "com.zephyr.desktop";

/// `dwData` the plugin tags its `WM_COPYDATA` with.
#[cfg(target_os = "windows")]
const SINGLE_INSTANCE_DATA: usize = 1542;

/// The plugin's arguments message: `cwd|arg0|arg1…`, NUL-terminated.
#[cfg(any(target_os = "windows", test))]
fn single_instance_payload(cwd: &str, args: &[String]) -> String {
    format!("{cwd}|{}\0", args.join("|"))
}

/// A normal launch while Zephyr runs elevated: the plugin's mutex belongs to
/// the elevated instance, so opening it fails with `ERROR_ACCESS_DENIED`
/// instead of `ERROR_ALREADY_EXISTS` and the plugin would start a second,
/// full Zephyr (another tray icon and core on the same ports). Hand this
/// launch's arguments (`clash://` links) to that instance the way the plugin
/// does, and exit. Call before the plugin is registered.
#[cfg(target_os = "windows")]
pub fn forward_to_elevated_instance() {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED};
    use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
    use windows_sys::Win32::System::Threading::{OpenMutexW, MUTEX_ALL_ACCESS};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, SendMessageTimeoutW, SMTO_ABORTIFHUNG, WM_COPYDATA,
    };
    /// The elevated instance may hold the mutex before its message window is up,
    /// or have the window before it accepts messages from this level.
    const FIND_WINDOW_FOR: std::time::Duration = std::time::Duration::from_secs(5);
    const FIND_WINDOW_EVERY: std::time::Duration = std::time::Duration::from_millis(100);
    /// A hung instance must not hang this launch too.
    const SEND_TIMEOUT_MS: u32 = 5000;

    if is_elevated() {
        return;
    }
    let wide = |s: String| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let mutex = wide(format!("{APP_IDENTIFIER}-sim"));
    // Whether an elevated instance holds the single-instance mutex. Openable
    // means an instance at this level runs (the plugin forwards to it); not
    // found means none runs. Either way this launch starts normally.
    let elevated_running = || -> bool {
        // SAFETY: `mutex` is NUL-terminated UTF-16 and outlives the call.
        let handle = unsafe { OpenMutexW(MUTEX_ALL_ACCESS, 0, mutex.as_ptr()) };
        if !handle.is_null() {
            // SAFETY: `handle` came from OpenMutexW and is closed exactly once.
            unsafe { CloseHandle(handle) };
            return false;
        }
        // SAFETY: reads this thread's last error; no preconditions.
        let err = unsafe { GetLastError() };
        err == ERROR_ACCESS_DENIED
    };
    if !elevated_running() {
        return;
    }
    let class = wide(format!("{APP_IDENTIFIER}-sic"));
    let title = wide(format!("{APP_IDENTIFIER}-siw"));
    let cwd = std::env::current_dir().unwrap_or_default();
    let args: Vec<String> = std::env::args_os()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let data = single_instance_payload(&cwd.to_string_lossy(), &args);
    let started = std::time::Instant::now();
    let mut delivered = false;
    loop {
        // SAFETY: both strings are NUL-terminated UTF-16 and outlive the call.
        let hwnd = unsafe { FindWindowW(class.as_ptr(), title.as_ptr()) };
        // A refused send (the elevated instance has its window but has not
        // allowed WM_COPYDATA from this level yet) is tried again; a timeout
        // is not, as the message may still arrive.
        if !hwnd.is_null() {
            let Ok(len) = u32::try_from(data.len()) else {
                break;
            };
            let cds = COPYDATASTRUCT {
                dwData: SINGLE_INSTANCE_DATA,
                cbData: len,
                lpData: data.as_ptr().cast_mut().cast(),
            };
            let lparam = std::ptr::from_ref(&cds) as isize;
            let mut reply = 0_usize;
            // SAFETY: `cds` and the bytes it points to live until the call
            // returns, `reply` is a valid out-pointer; the elevated instance
            // accepts WM_COPYDATA from this level (`allow_forwarding_from_unelevated`).
            let sent = unsafe {
                SendMessageTimeoutW(
                    hwnd,
                    WM_COPYDATA,
                    0,
                    lparam,
                    SMTO_ABORTIFHUNG,
                    SEND_TIMEOUT_MS,
                    &mut reply,
                )
            };
            delivered = sent != 0;
            // SAFETY: reads this thread's last error; no preconditions.
            let refused = !delivered && unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
            if !refused {
                break;
            }
        }
        if started.elapsed() >= FIND_WINDOW_FOR || !elevated_running() {
            break;
        }
        std::thread::sleep(FIND_WINDOW_EVERY);
    }
    // The elevated instance may have exited while this launch waited for it:
    // then nothing would take the launch, so start normally instead.
    if !delivered && !elevated_running() {
        eprintln!("The Zephyr instance running as administrator has exited; starting normally");
        return;
    }
    if delivered {
        eprintln!("Zephyr is already running as administrator; handed this launch to it");
    } else {
        eprintln!(
            "Zephyr is already running as administrator but did not take this launch \
             (no window yet or not responding); its arguments were not delivered"
        );
    }
    // That instance runs either way: never start a second one beside it.
    std::process::exit(0);
}

/// Run a bundled helper through UAC and wait for its exit code.
#[cfg(target_os = "windows")]
pub fn run_elevated_and_wait(
    exe: &std::path::Path,
    args: &str,
    timeout: std::time::Duration,
) -> Result<u32, String> {
    use std::ffi::OsStr;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_CANCELLED, HANDLE, WAIT_FAILED, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, TerminateProcess, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    };

    let verb = to_wide(OsStr::new("runas"));
    let file = to_wide(exe.as_os_str());
    let params = to_wide(OsStr::new(args));
    let cwd = exe.parent().map(|path| to_wide(path.as_os_str()));
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = u32::try_from(std::mem::size_of::<SHELLEXECUTEINFOW>())
        .map_err(|error| format!("SHELLEXECUTEINFOW size: {error}"))?;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = params.as_ptr();
    info.lpDirectory = cwd.as_ref().map_or(std::ptr::null(), Vec::as_ptr);
    info.nShow = SW_SHOWNORMAL;
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        let error = unsafe { GetLastError() };
        return if error == ERROR_CANCELLED {
            Err("canceled".to_owned())
        } else {
            Err(format!("Elevated helper failed to start (error {error})"))
        };
    }
    let process: HANDLE = info.hProcess;
    if process.is_null() {
        return Err("Elevated helper returned no process handle".to_owned());
    }
    let wait = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
    let wait_status = unsafe { WaitForSingleObject(process, wait) };
    let result = match wait_status {
        WAIT_OBJECT_0 => {
            let mut code = 1_u32;
            if unsafe { GetExitCodeProcess(process, &mut code) } == 0 {
                Err(format!(
                    "Elevated helper exit code unavailable (error {})",
                    unsafe { GetLastError() }
                ))
            } else {
                Ok(code)
            }
        }
        WAIT_TIMEOUT => {
            // Do not leave an install/uninstall helper detached from the UI.
            // The process handle comes from ShellExecuteExW with no inherited
            // caller state; terminate it, then wait for the kernel object to
            // signal before reporting the operation as failed.
            if unsafe { TerminateProcess(process, 1) } != 0 {
                let stopped = unsafe { WaitForSingleObject(process, 5_000) } == WAIT_OBJECT_0;
                if stopped {
                    Err("Elevated helper timed out and was terminated".to_owned())
                } else {
                    Err("Elevated helper timed out and did not terminate".to_owned())
                }
            } else {
                Err(format!(
                    "Elevated helper timed out and could not be terminated (error {})",
                    unsafe { GetLastError() }
                ))
            }
        }
        WAIT_FAILED => Err(format!("Elevated helper wait failed (error {})", unsafe {
            GetLastError()
        })),
        other => Err(format!(
            "Elevated helper returned unexpected wait status {other}"
        )),
    };
    unsafe { CloseHandle(process) };
    result
}

/// Whether the Windows desktop itself runs elevated, independent of its core.
#[tauri::command]
#[cfg(target_os = "windows")]
#[must_use]
pub fn is_process_elevated() -> bool {
    is_elevated()
}

/// On non-Windows platforms TUN has its own privilege path; reports `false`.
#[tauri::command]
#[cfg(not(target_os = "windows"))]
#[must_use]
pub const fn is_process_elevated() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::{single_instance_payload, APP_IDENTIFIER};

    #[test]
    fn plugin_names_use_the_app_identifier() {
        let conf = include_str!("../tauri.conf.json");
        assert!(conf.contains(&format!("\"identifier\": \"{APP_IDENTIFIER}\"")));
    }

    #[test]
    fn forwarded_arguments_match_the_plugin_format() {
        let args = [
            "zephyr.exe".to_owned(),
            "clash://install-config?url=x".to_owned(),
        ];
        assert_eq!(
            single_instance_payload("C:\\Users\\me", &args),
            "C:\\Users\\me|zephyr.exe|clash://install-config?url=x\0"
        );
    }
}
