//! The running service: its status with the service control manager, and the
//! cores it runs, at most one per account.

use super::launch;
use std::collections::BTreeMap;
use std::os::windows::io::OwnedHandle;
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use windows_sys::Win32::Foundation::{ERROR_CALL_NOT_IMPLEMENTED, NO_ERROR};
use windows_sys::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
    SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE,
    SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_START_PENDING,
    SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STOPPED,
    SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
};
use zephyr_service::protocol::{CONTROL_STOP_CORES, SERVICE_NAME};
use zephyr_service::session::Account;
use zephyr_service::win::{last_error, wide};

pub struct Runtime {
    status: usize,
    pub job: OwnedHandle,
    pub accounts: BTreeMap<String, Arc<Account<launch::Core>>>,
    stop: (Mutex<bool>, Condvar),
}

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

/// The running service's state (set before the pipe accepts anything).
pub fn runtime() -> Option<&'static Runtime> {
    RUNTIME.get()
}

impl Runtime {
    fn stop_all_cores(&self) {
        for account in self.accounts.values() {
            let _result = account.stop_all();
        }
    }

    pub fn stopping(&self) -> bool {
        *self.stop.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_status(&self, state: SERVICE_STATUS_CURRENT_STATE, exit_code: u32) {
        let accepted = if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        };
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: accepted,
            dwWin32ExitCode: exit_code,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: if state == SERVICE_RUNNING { 0 } else { 10_000 },
        };
        // SAFETY: `status` is the handle RegisterServiceCtrlHandlerExW returned.
        unsafe { SetServiceStatus(self.status as SERVICE_STATUS_HANDLE, &status) };
    }

    fn request_stop(&self) {
        let (flag, signal) = &self.stop;
        *flag.lock().unwrap_or_else(PoisonError::into_inner) = true;
        signal.notify_all();
    }

    fn wait_for_stop(&self) {
        let (flag, signal) = &self.stop;
        let guard = flag.lock().unwrap_or_else(PoisonError::into_inner);
        drop(
            signal
                .wait_while(guard, |stopped| !*stopped)
                .unwrap_or_else(PoisonError::into_inner),
        );
    }
}

/// Hand this process to the service control manager; returns when the
/// service has stopped.
pub fn run_dispatcher() -> Result<(), String> {
    let mut name = wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: std::ptr::null_mut(),
            lpServiceProc: None,
        },
    ];
    // SAFETY: the table is terminated by a null entry and outlives the call,
    // which returns only once the service stopped.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        return Err(format!(
            "StartServiceCtrlDispatcherW failed: {} (run it as a service)",
            last_error()
        ));
    }
    Ok(())
}

/// The service entry point.
unsafe extern "system" fn service_main(_argc: u32, _argv: *mut windows_sys::core::PWSTR) {
    let name = wide(SERVICE_NAME);
    // SAFETY: `name` is NUL-terminated; the handler is a valid function.
    let status = unsafe {
        RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(control_handler), std::ptr::null())
    };
    if status.is_null() {
        return;
    }
    let Ok(job) = launch::create_kill_on_close_job() else {
        report_early_stop(status);
        return;
    };
    let users = super::install::authorized_users();
    let runtime = RUNTIME.get_or_init(|| Runtime {
        status: status as usize,
        job,
        accounts: users
            .iter()
            .map(|sid| (sid.clone(), Arc::new(Account::for_sid(sid.clone()))))
            .collect(),
        stop: (Mutex::new(false), Condvar::new()),
    });
    runtime.set_status(SERVICE_START_PENDING, NO_ERROR);
    if users.is_empty() || super::pipe::listen(&users).is_err() {
        runtime.set_status(
            SERVICE_STOPPED,
            windows_sys::Win32::Foundation::ERROR_SERVICE_SPECIFIC_ERROR,
        );
        return;
    }
    runtime.set_status(SERVICE_RUNNING, NO_ERROR);
    runtime.wait_for_stop();
    runtime.stop_all_cores();
    runtime.set_status(SERVICE_STOPPED, NO_ERROR);
}

/// Report a start that failed before the runtime existed.
fn report_early_stop(status: SERVICE_STATUS_HANDLE) {
    let stopped = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: SERVICE_STOPPED,
        dwControlsAccepted: 0,
        dwWin32ExitCode: windows_sys::Win32::Foundation::ERROR_SERVICE_SPECIFIC_ERROR,
        dwServiceSpecificExitCode: 1,
        dwCheckPoint: 0,
        dwWaitHint: 0,
    };
    // SAFETY: `status` is the handle RegisterServiceCtrlHandlerExW returned.
    unsafe { SetServiceStatus(status, &stopped) };
}

/// Controls from the service control manager (`sc stop`, shutdown, and the
/// installer's `sc control ZephyrService 128`).
unsafe extern "system" fn control_handler(
    control: u32,
    _event_type: u32,
    _event_data: *mut core::ffi::c_void,
    _context: *mut core::ffi::c_void,
) -> u32 {
    let Some(runtime) = runtime() else {
        return ERROR_CALL_NOT_IMPLEMENTED;
    };
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            runtime.set_status(SERVICE_STOP_PENDING, NO_ERROR);
            runtime.request_stop();
            NO_ERROR
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR,
        CONTROL_STOP_CORES => {
            runtime.stop_all_cores();
            NO_ERROR
        }
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}
