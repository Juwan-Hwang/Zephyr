//! The running service: its status with the service control manager, and the
//! cores it runs, at most one per account.

use super::launch;
use std::collections::HashMap;
use std::os::windows::io::OwnedHandle;
use std::sync::{Condvar, Mutex, OnceLock, PoisonError};
use windows_sys::Win32::Foundation::{ERROR_CALL_NOT_IMPLEMENTED, NO_ERROR};
use windows_sys::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
    SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE,
    SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_START_PENDING,
    SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STOPPED,
    SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
};
use zephyr_service::protocol::{CONTROL_STOP_CORES, SERVICE_NAME};
use zephyr_service::start_tickets::StartTickets;
use zephyr_service::win::{last_error, wide};

/// How long a stopped core may take to be gone.
const CORE_EXIT_WAIT_MS: u32 = 5000;

/// A core the service runs for an account.
pub struct Core {
    pub process: OwnedHandle,
    pub pid: u32,
    /// The connection that started it; the core stops when it closes.
    pub connection: u64,
}

/// The service's state, set up once in `service_main`.
pub struct Runtime {
    /// The service status handle (an opaque value, kept as an integer).
    status: usize,
    /// Every core joins this Job Object: they all end with the service.
    pub job: OwnedHandle,
    /// The running cores by account SID.
    cores: Mutex<HashMap<String, Core>>,
    /// Held for a whole start, so two starts never overlap.
    pub starting: Mutex<()>,
    /// Which pending starts are still wanted (see `StartTickets`).
    pub tickets: StartTickets,
    stop: (Mutex<bool>, Condvar),
}

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

/// The running service's state (set before the pipe accepts anything).
pub fn runtime() -> Option<&'static Runtime> {
    RUNTIME.get()
}

impl Runtime {
    /// Record `core` as `sid`'s core.
    pub fn insert_core(&self, sid: &str, core: Core) {
        let replaced = self.lock_cores().insert(sid.to_owned(), core);
        if let Some(old) = replaced {
            launch::terminate(&old.process, CORE_EXIT_WAIT_MS);
        }
    }

    /// Stop `sid`'s core; whether one was running. A core that does not exit
    /// in time stays recorded and its PID is the error, so nothing replaces
    /// it while it still runs. Call with `starting` held, so a start in
    /// progress is not missed.
    pub fn stop_core(&self, sid: &str) -> Result<bool, u32> {
        let Some(core) = self.lock_cores().remove(sid) else {
            return Ok(false);
        };
        let running = launch::is_running(&core.process);
        if launch::terminate(&core.process, CORE_EXIT_WAIT_MS) {
            return Ok(running);
        }
        let pid = core.pid;
        self.lock_cores().entry(sid.to_owned()).or_insert(core);
        Err(pid)
    }

    /// Stop `sid`'s core when `connection` started it (that connection closed).
    /// Waits for a start in progress, and a new start waits for this: a
    /// replacement never starts while the old core is still exiting.
    pub fn stop_core_of_connection(&self, sid: &str, connection: u64) {
        let _no_start = self.lock_starting();
        let owned_by_connection = {
            let mut cores = self.lock_cores();
            if cores
                .get(sid)
                .is_some_and(|core| core.connection == connection)
            {
                cores.remove(sid)
            } else {
                None
            }
        };
        if let Some(core) = owned_by_connection {
            super::log::write(&format!(
                "client of {sid} disconnected; stopping core {}",
                core.pid
            ));
            self.retain_unless_exited(sid, core);
        }
    }

    /// Terminate `core`; one that does not exit in time stays recorded as
    /// `sid`'s core, so status still shows it and a later stop or start
    /// retries it instead of running a second core beside it.
    pub fn retain_unless_exited(&self, sid: &str, core: Core) -> bool {
        if launch::terminate(&core.process, CORE_EXIT_WAIT_MS) {
            return true;
        }
        super::log::write(&format!("core {} of {sid} did not exit", core.pid));
        self.lock_cores().entry(sid.to_owned()).or_insert(core);
        false
    }

    /// `sid`'s core's PID, while it runs.
    pub fn running_core(&self, sid: &str) -> Option<u32> {
        self.lock_cores()
            .get(sid)
            .filter(|core| launch::is_running(&core.process))
            .map(|core| core.pid)
    }

    /// Stop every core, including one being started right now (it waits for
    /// that start to finish), and cancel the starts still reading their core. A core that does not exit in time stays
    /// recorded (see `retain_unless_exited`).
    pub fn stop_all_cores(&self) {
        let _no_start = self.lock_starting();
        self.tickets.cancel_all();
        let cores: Vec<(String, Core)> = self.lock_cores().drain().collect();
        for (sid, core) in cores {
            self.retain_unless_exited(&sid, core);
        }
    }

    /// Hold off starts (see `starting`).
    pub fn lock_starting(&self) -> std::sync::MutexGuard<'_, ()> {
        self.starting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_cores(&self) -> std::sync::MutexGuard<'_, HashMap<String, Core>> {
        self.cores.lock().unwrap_or_else(PoisonError::into_inner)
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
        super::log::write(&format!(
            "RegisterServiceCtrlHandlerExW failed: {}",
            last_error()
        ));
        return;
    }
    let job = match launch::create_kill_on_close_job() {
        Ok(job) => job,
        Err(e) => {
            super::log::write(&e);
            report_early_stop(status);
            return;
        }
    };
    let runtime = RUNTIME.get_or_init(|| Runtime {
        status: status as usize,
        job,
        cores: Mutex::new(HashMap::new()),
        starting: Mutex::new(()),
        tickets: StartTickets::default(),
        stop: (Mutex::new(false), Condvar::new()),
    });
    runtime.set_status(SERVICE_START_PENDING, NO_ERROR);
    if let Err(e) = super::pipe::listen(&super::install::authorized_users()) {
        super::log::write(&format!("cannot listen: {e}"));
        runtime.set_status(
            SERVICE_STOPPED,
            windows_sys::Win32::Foundation::ERROR_SERVICE_SPECIFIC_ERROR,
        );
        return;
    }
    runtime.set_status(SERVICE_RUNNING, NO_ERROR);
    super::log::write(&format!("service {} running", env!("CARGO_PKG_VERSION")));
    runtime.wait_for_stop();
    runtime.stop_all_cores();
    super::log::write("service stopped");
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
            super::log::write("stop requested through the service control manager");
            runtime.stop_all_cores();
            NO_ERROR
        }
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}
