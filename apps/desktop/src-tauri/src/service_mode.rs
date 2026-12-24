//! Windows TUN service ("service mode").
//!
//! TUN needs an elevated core on Windows. Instead of relaunching the whole
//! app as administrator, the user can install the `zephyr-service` binary
//! (shipped next to the app) as a Windows service, once, through one UAC
//! prompt. While it is installed for this user and this process is not
//! elevated, every core start goes through it: the service starts the core
//! with this user's elevated token and hands back a handle to it, so the core
//! is watched and ended like a child process. The protocol, the service and
//! its trust model are in the `zephyr-service` crate.
//!
//! The connection a core was started on stays open as long as the core is
//! tracked here; the service stops the core when it closes, so a crash of the
//! app never leaves an elevated core behind.
//!
//! An elevated process (the "restart as administrator" fallback, still
//! offered) never uses the service: it runs the core itself as before.
//!
//! Every call on the pipe is bounded (`zephyr_service::timeouts`: about 2 s
//! to connect, 5 s for an answer, 8 s for `StopCore` and 20 s for
//! `StartCore`, which may wait for the service to copy the core). A service
//! that does not answer in time, or cannot be reached, is treated as not
//! ready: that is logged, remembered (the next starts run the core without
//! it, and TUN offers the service install or the administrator relaunch
//! again), and a start that needs no administrator rights runs the core
//! locally at once (see `core_process`). Nothing that can wait on the service
//! runs on the main thread, except bounded calls at startup and exit.

use serde::Serialize;

/// The service as the settings page and the TUN switch see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TunServiceStatus {
    /// `unsupported` (not Windows, or a portable build), `not_installed`,
    /// `not_authorized` (installed by another account: installing adds this
    /// one), `outdated` (another protocol version: installing replaces it),
    /// `unavailable` (installed but not answering), or `ready`.
    pub state: &'static str,
    /// The service's build version, when it answered.
    pub version: Option<String>,
    /// What went wrong, for `unavailable`.
    pub detail: Option<String>,
    /// After an install: the core ran in the service, which the install
    /// stopped, so the caller starts it again. Left out otherwise.
    #[serde(rename = "coreStopped", skip_serializing_if = "std::ops::Not::not")]
    pub core_stopped: bool,
}

/// What asking the service gave.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum Probe {
    Ready { version: String },
    NotInstalled,
    NotAuthorized,
    Outdated,
    Unavailable(String),
}

#[cfg(any(target_os = "windows", test))]
impl Probe {
    fn status(self) -> TunServiceStatus {
        let (state, version, detail) = match self {
            Self::Ready { version } => ("ready", Some(version), None),
            Self::NotInstalled => ("not_installed", None, None),
            Self::NotAuthorized => ("not_authorized", None, None),
            Self::Outdated => ("outdated", None, None),
            Self::Unavailable(detail) => ("unavailable", None, Some(detail)),
        };
        TunServiceStatus {
            state,
            version,
            detail,
            core_stopped: false,
        }
    }
}

/// Prefix of a start error that says the service could not be reached or
/// did not answer in time (as opposed to refusing the start): the start may
/// then run the core locally instead.
pub const TUN_SERVICE_UNREACHABLE: &str = "tun_service_unreachable";

#[cfg(any(target_os = "windows", test))]
use zephyr_service::client_error::ClientError;

/// What a failed connection says about the service.
#[cfg(any(target_os = "windows", test))]
fn probe_error(error: ClientError) -> Probe {
    use zephyr_service::protocol::ErrorCode;
    match error {
        ClientError::NotInstalled => Probe::NotInstalled,
        ClientError::AccessDenied
        | ClientError::Service {
            code: ErrorCode::NotAuthorized,
            ..
        } => Probe::NotAuthorized,
        ClientError::Outdated { .. }
        | ClientError::Service {
            code: ErrorCode::ProtocolMismatch,
            ..
        } => Probe::Outdated,
        other @ (ClientError::NotRunning
        | ClientError::UntrustedServer
        | ClientError::Service { .. }
        | ClientError::TimedOut { .. }
        | ClientError::Io(_)) => Probe::Unavailable(other.to_string()),
    }
}

/// The error a start through the service gives for `error`: marked with
/// [`TUN_SERVICE_UNREACHABLE`] when the service did not answer (the caller
/// then stops using it and may run the core locally), the service's own
/// answer otherwise.
#[cfg(any(target_os = "windows", test))]
fn start_error(error: &ClientError) -> String {
    if error.is_unreachable() {
        format!("{TUN_SERVICE_UNREACHABLE}: TUN service: {error}")
    } else {
        format!("TUN service: {error}")
    }
}

/// Prefix of a start error that says the core a service already started is
/// not the file this app hashed (an older service that ignores the expected
/// hash ran a file replaced in between): the app tries to end that core, and
/// the message says whether ending it could be confirmed. A newer service
/// refuses such a file before starting anything, with its own
/// `TUN service: core_changed: ` error instead. Neither is retried locally.
pub const TUN_SERVICE_CORE_CHANGED: &str = "tun_service_core_changed";

/// Check the hash the service reports for the core it started against the
/// one this app computed before asking: `Err` (to end that core) when they
/// differ, as when a service that predates the expected hash in the request
/// ran a core replaced after the app's check. The caller ends the core and
/// adds to the message whether that worked.
#[cfg(any(target_os = "windows", test))]
fn check_started_core(expected: &str, reported: &str) -> Result<(), String> {
    if zephyr_service::copy::same_sha256(expected, reported) {
        Ok(())
    } else {
        Err(format!(
            "{TUN_SERVICE_CORE_CHANGED}: TUN service: the core changed after the app checked it \
             (expected sha256 {expected}, the service ran {reported})"
        ))
    }
}

const fn unsupported() -> TunServiceStatus {
    TunServiceStatus {
        state: "unsupported",
        version: None,
        detail: None,
        core_stopped: false,
    }
}

#[cfg(target_os = "windows")]
pub use windows::{
    hash_core, launcher_for, note_core_started, note_core_stopped, running_core_privileged,
    running_core_tun_capable, serves, spawn_core, stop_core, tun_capable, ServiceCore,
};

#[cfg(target_os = "windows")]
mod windows {
    use super::{check_started_core, probe_error, start_error, Probe, TunServiceStatus};
    use crate::core_manager::core::core_process::CoreLauncher;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU8, Ordering};
    use tauri::Manager as _;
    use zephyr_service::client::{unexpected, ClientError, Connection};
    use zephyr_service::protocol::{Request, Response, StartCore};

    /// How long installing or removing the service may take.
    const ELEVATED_RUN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
    /// How long a stopped service may take to start again.
    const SERVICE_START_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    const UNKNOWN: u8 = 0;
    const READY: u8 = 1;
    const NOT_READY: u8 = 2;

    /// How long "not ready" holds before a start asks the service again: a
    /// service that missed one answer (restarting for an update, say) is
    /// used again without the user opening anything.
    const NOT_READY_RECHECK: std::time::Duration = std::time::Duration::from_secs(60);

    /// Whether the service is usable, as last asked ([`refresh`]). Read on
    /// every tray status poll, so it is cached; it changes only when the
    /// service is installed or removed (both through this app) or stops.
    struct Readiness {
        value: u8,
        /// When `value` was set.
        at: Option<std::time::Instant>,
        /// Bumped by every probe that begins and every direct change: a probe
        /// keeps its answer only when nothing newer happened meanwhile.
        epoch: u64,
    }

    static READINESS: std::sync::Mutex<Readiness> = std::sync::Mutex::new(Readiness {
        value: UNKNOWN,
        at: None,
        epoch: 0,
    });

    fn lock_readiness() -> std::sync::MutexGuard<'static, Readiness> {
        READINESS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The cached readiness; "not ready" turns unknown again after
    /// [`NOT_READY_RECHECK`].
    fn readiness() -> u8 {
        let state = lock_readiness();
        if state.value == NOT_READY && state.at.is_some_and(|at| at.elapsed() >= NOT_READY_RECHECK)
        {
            UNKNOWN
        } else {
            state.value
        }
    }

    fn set_readiness(value: u8) {
        let mut state = lock_readiness();
        state.value = value;
        state.at = Some(std::time::Instant::now());
        state.epoch = state.epoch.wrapping_add(1);
    }

    /// Ask the service and remember whether it is usable, unless something
    /// newer (an install, a removal, a failed start, a later probe) set it
    /// while this one waited.
    fn refresh() -> Probe {
        let ticket = {
            let mut state = lock_readiness();
            state.epoch = state.epoch.wrapping_add(1);
            state.epoch
        };
        let probe = probe();
        let ready = matches!(probe, Probe::Ready { .. });
        let mut state = lock_readiness();
        if state.epoch == ticket {
            state.value = if ready { READY } else { NOT_READY };
            state.at = Some(std::time::Instant::now());
        }
        probe
    }

    /// The service did not answer in time or could not be reached: log it,
    /// and treat it as not ready until it is asked again (the settings page,
    /// the TUN switch's offer, or a start after [`NOT_READY_RECHECK`]).
    fn mark_unreachable(during: &str, error: &ClientError) {
        set_readiness(NOT_READY);
        crate::emit_warn!(
            Core,
            CORE_SERVICE_UNREACHABLE,
            "TUN service unreachable during {during}, running without it: {error}"
        );
    }

    /// Whether the core running now has administrator rights (it runs
    /// through the service, or this process is elevated); unknown before a
    /// core started. Set by every start ([`note_core_started`]).
    static RUNNING_CORE_PRIVILEGED: AtomicU8 = AtomicU8::new(UNKNOWN);

    /// Record how the core that just started runs.
    pub fn note_core_started(privileged: bool) {
        RUNNING_CORE_PRIVILEGED.store(
            if privileged { READY } else { NOT_READY },
            Ordering::Relaxed,
        );
    }

    /// The core stopped or exited: until the next start, TUN capability is
    /// that of the next launch ([`tun_capable`]).
    pub fn note_core_stopped() {
        RUNNING_CORE_PRIVILEGED.store(UNKNOWN, Ordering::Relaxed);
    }

    /// Whether a core runs now with administrator rights (known to have
    /// started that way); false when none runs.
    #[must_use]
    pub fn running_core_privileged() -> bool {
        RUNNING_CORE_PRIVILEGED.load(Ordering::Relaxed) == READY
    }

    /// Whether the running core can run TUN: a core started without
    /// administrator rights cannot, even once the service is installed (it
    /// gets them only when it is started again). With no core running, as
    /// [`tun_capable`] (the next launch). Never waits on the service.
    #[must_use]
    pub fn running_core_tun_capable() -> bool {
        match RUNNING_CORE_PRIVILEGED.load(Ordering::Relaxed) {
            READY => true,
            NOT_READY => false,
            _ => tun_capable(),
        }
    }

    /// Whether the service is usable, asking it the first time. Blocks while
    /// it asks (up to the service's start timeout): off the main thread only.
    fn ready_asking() -> bool {
        match readiness() {
            READY => true,
            NOT_READY => false,
            _ => matches!(refresh(), Probe::Ready { .. }),
        }
    }

    /// Whether the service is usable, as last asked, without waiting: the
    /// settings save and the tray read this on the main thread. Not asked
    /// yet, it counts as not ready and is asked in the background, so the
    /// next read knows. (A start asks first anyway, in [`launcher_for`].)
    fn ready() -> bool {
        static ASKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        match readiness() {
            READY => true,
            NOT_READY => false,
            _ => {
                if !ASKING.swap(true, Ordering::Relaxed) {
                    let spawned = std::thread::Builder::new()
                        .name("tun-service-probe".to_owned())
                        .spawn(|| {
                            let _ = refresh();
                            ASKING.store(false, Ordering::Relaxed);
                        });
                    if spawned.is_err() {
                        ASKING.store(false, Ordering::Relaxed);
                    }
                }
                false
            }
        }
    }

    /// Whether the service would run this installation's core, as last seen
    /// by [`note_core_exe`]; not seen yet, it counts as yes.
    static CORE_SERVED: AtomicU8 = AtomicU8::new(UNKNOWN);

    /// Record whether the service would run the core `exe` (see [`serves`]),
    /// so the capability checks that have no path at hand know it too.
    pub fn note_core_exe(exe: &Path) -> bool {
        let served = serves(exe);
        CORE_SERVED.store(if served { READY } else { NOT_READY }, Ordering::Relaxed);
        served
    }

    fn core_served() -> bool {
        CORE_SERVED.load(Ordering::Relaxed) != NOT_READY
    }

    /// Whether this process can run the core in TUN mode: elevated itself,
    /// or with the service installed for this user and able to run this
    /// installation's core (not a legacy core name or a network-share core
    /// folder, which a start runs locally). Without either, a saved TUN
    /// preference is not applied (see `Settings::to_global_prefs`).
    /// Never waits on the service (see [`ready`]).
    #[must_use]
    pub fn tun_capable() -> bool {
        crate::elevation::is_elevated()
            || (!portable() && core_served() && admin_account() && ready())
    }

    /// [`tun_capable`], asking the service first when it was not asked yet.
    /// Blocks: call it off the main thread.
    #[must_use]
    pub fn tun_capable_asking() -> bool {
        crate::elevation::is_elevated()
            || (!portable() && core_served() && admin_account() && ready_asking())
    }

    /// Whether this sign-in still has a linked administrator token, which the
    /// service needs to start the core: an account that installed the service
    /// and later lost administrator rights still passes the service's
    /// handshake, but its starts are refused (`NotAdmin`). Such a start runs
    /// locally with TUN off, as it did before the service.
    fn admin_account() -> bool {
        crate::elevation::can_elevate_as_self()
    }

    /// How a start in this process runs the core `exe`: through the service
    /// when this process is not elevated but its account is an administrator
    /// (see [`admin_account`]), the service is ready, and `exe` is the
    /// managed core (the service runs nothing else).
    ///
    /// Asks the service again (bounded) unless it is already known not to be
    /// ready, so a service that stopped answering is found out *before* the
    /// start writes its run config: the config then leaves TUN off
    /// (`Settings::to_global_prefs` reads the same readiness) and the core
    /// runs locally. Blocks: call it off the main thread.
    #[must_use]
    pub fn launcher_for(exe: &Path) -> CoreLauncher {
        if !note_core_exe(exe)
            || crate::elevation::is_elevated()
            || portable()
            || !admin_account()
            || readiness() == NOT_READY
        {
            return CoreLauncher::Local;
        }
        match refresh() {
            Probe::Ready { .. } => CoreLauncher::Service,
            Probe::Unavailable(detail) => {
                crate::emit_warn!(
                    Core,
                    CORE_SERVICE_UNREACHABLE,
                    "TUN service unavailable, starting the core without it: {detail}"
                );
                CoreLauncher::Local
            }
            Probe::NotInstalled | Probe::NotAuthorized | Probe::Outdated => CoreLauncher::Local,
        }
    }

    /// Whether the service would run the core `exe`: the managed core (by
    /// its name), in a core directory on a local drive (not a roaming folder
    /// redirected to a network share). Says nothing about the service itself.
    #[must_use]
    pub fn serves(exe: &Path) -> bool {
        exe.file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(zephyr_service::protocol::CORE_BINARY))
            && exe.parent().is_some_and(|dir| {
                zephyr_service::validate::is_plain_drive_path(
                    zephyr_service::validate::without_verbatim_prefix(&dir.to_string_lossy()),
                )
            })
    }

    /// A portable build keeps its data next to the executable, which the
    /// service does not serve (it only runs the core of `%APPDATA%`).
    fn portable() -> bool {
        crate::core_manager::core::core_process::is_portable_mode()
    }

    fn probe() -> Probe {
        if portable() {
            return Probe::NotInstalled;
        }
        match Connection::open() {
            Ok(connection) => Probe::Ready {
                version: connection.version().to_owned(),
            },
            // Installed but stopped: users may start it (no prompt).
            Err(ClientError::NotRunning) => {
                match zephyr_service::win::start_service(SERVICE_START_TIMEOUT) {
                    Ok(_) => {
                        Connection::open().map_or_else(probe_error, |connection| Probe::Ready {
                            version: connection.version().to_owned(),
                        })
                    }
                    Err(code) => {
                        Probe::Unavailable(format!("the service did not start (error {code})"))
                    }
                }
            }
            Err(e) => probe_error(e),
        }
    }

    /// A core the service runs for this app. Watched and ended through the
    /// process handle the service gave this process; dropping it closes the
    /// connection, and the service then stops the core.
    pub struct ServiceCore {
        process: OwnedHandle,
        pid: u32,
        /// Boxed: the core state keeps a `CoreChild` inline.
        connection: Option<Box<Connection>>,
    }

    impl ServiceCore {
        #[must_use]
        pub const fn id(&self) -> u32 {
            self.pid
        }

        pub fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
            self.wait_for(0)
        }

        pub fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
            use windows_sys::Win32::System::Threading::INFINITE;
            self.wait_for(INFINITE)?
                .ok_or_else(|| std::io::Error::other("the core did not exit"))
        }

        /// End the core: right away through its handle, then the service is
        /// told so it lets go of it too.
        pub fn kill(&mut self) -> std::io::Result<()> {
            use windows_sys::Win32::System::Threading::TerminateProcess;
            if self.try_wait()?.is_none() {
                // SAFETY: the handle carries PROCESS_TERMINATE (the service
                // duplicated it with that right).
                if unsafe { TerminateProcess(self.process.as_raw_handle(), 1) } == 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            // The core is gone already. Closing its connection lets the
            // service let go of it: the service then stops only the core
            // this connection started, never a replacement a restart has
            // started since (an account-wide `StopCore` could). Closing a
            // handle never waits on the service.
            drop(self.connection.take());
            Ok(())
        }

        fn wait_for(&self, timeout_ms: u32) -> std::io::Result<Option<std::process::ExitStatus>> {
            use std::os::windows::process::ExitStatusExt as _;
            use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
            use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
            let handle = self.process.as_raw_handle();
            // SAFETY: the handle carries SYNCHRONIZE.
            match unsafe { WaitForSingleObject(handle, timeout_ms) } {
                WAIT_OBJECT_0 => {
                    let mut code = 0_u32;
                    // SAFETY: the handle carries PROCESS_QUERY_LIMITED_INFORMATION.
                    if unsafe { GetExitCodeProcess(handle, &mut code) } == 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(Some(std::process::ExitStatus::from_raw(code)))
                }
                WAIT_TIMEOUT => Ok(None),
                _ => Err(std::io::Error::last_os_error()),
            }
        }
    }

    /// How long to wait for a core that was ended to exit before saying so.
    const KILL_CONFIRM_MS: u32 = 2_000;

    /// The SHA-256 of the core at `exe`, read on a worker of its own so a
    /// stalled read (an antivirus scan, a hung disk) cannot hold up the start
    /// past `HASH_TIMEOUT`. A worker left behind only finishes its read; it
    /// never sends anything to the service. One read runs at a time, so a
    /// hung read cannot leave a thread behind per start attempt. Call it on a
    /// blocking worker.
    ///
    /// # Errors
    /// The core could not be read, or not within `HASH_TIMEOUT`, or the
    /// previous read is still running.
    pub fn hash_core(exe: &Path) -> Result<String, String> {
        use zephyr_service::timeouts::HASH_TIMEOUT;
        static HASHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if HASHING.swap(true, std::sync::atomic::Ordering::Relaxed) {
            return Err(
                "TUN service: the previous read of the core is still running; \
                 try again once it finishes, or restart Zephyr"
                    .to_owned(),
            );
        }
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let path = exe.to_path_buf();
        let spawned = std::thread::Builder::new()
            .name("core-hash".to_owned())
            .spawn(move || {
                let result = zephyr_service::copy::sha256_file_hex(&path);
                HASHING.store(false, std::sync::atomic::Ordering::Relaxed);
                let _ = tx.send(result);
            });
        if let Err(e) = spawned {
            HASHING.store(false, std::sync::atomic::Ordering::Relaxed);
            return Err(format!("TUN service: could not hash the core: {e}"));
        }
        match rx.recv_timeout(HASH_TIMEOUT) {
            Ok(Ok(hash)) => Ok(hash),
            Ok(Err(e)) => Err(format!(
                "TUN service: could not hash the core {}: {e}",
                exe.display()
            )),
            Err(_) => Err(format!(
                "TUN service: reading the core {} took longer than {} s \
                 (an antivirus scan?); try again later, or restart Zephyr",
                exe.display(),
                HASH_TIMEOUT.as_secs()
            )),
        }
    }

    /// Have the service start the core in `core_dir` with `args`, its output
    /// appended to `log_path`. `expected` is the core's SHA-256 from
    /// [`hash_core`], read by the caller before it asks (so a stop made while
    /// the read ran can still cancel the start): the service refuses a file
    /// that differs, and the hash it answers with is checked too. Blocks, at
    /// most about `CONNECT_TIMEOUT + REQUEST_TIMEOUT + START_TIMEOUT`.
    ///
    /// # Errors
    /// The service's refusal, or (prefixed with
    /// [`super::TUN_SERVICE_UNREACHABLE`]) that it could not be reached or
    /// did not answer in time; the service is then treated as not ready.
    pub fn spawn_core(
        core_dir: &Path,
        args: &[String],
        log_path: Option<&Path>,
        expected: &str,
    ) -> Result<ServiceCore, String> {
        let fail = |during: &str, error: &ClientError| {
            if error.is_unreachable() {
                mark_unreachable(during, error);
            }
            start_error(error)
        };
        let mut connection = Connection::open().map_err(|e| fail("connect", &e))?;
        // Paths from `canonicalize` carry the `\\?\` prefix; sent plain.
        let plain = |path: &Path| {
            zephyr_service::validate::without_verbatim_prefix(&path.to_string_lossy()).to_owned()
        };
        let request = Request::StartCore(StartCore {
            core_dir: plain(core_dir),
            args: args.to_vec(),
            log_path: log_path.map(plain),
            expected_core_sha256: Some(expected.to_owned()),
        });
        match connection.request(&request) {
            Ok(Response::Started {
                pid,
                process_handle,
                core_sha256,
            }) => {
                let raw = usize::try_from(process_handle)
                    .ok()
                    .filter(|&raw| raw != 0)
                    .ok_or_else(|| "TUN service: no process handle".to_owned())?;
                // SAFETY: the service duplicated this handle into this process
                // for it to own; nothing else holds it.
                let process =
                    unsafe { OwnedHandle::from_raw_handle(raw as *mut core::ffi::c_void) };
                let mut core = ServiceCore {
                    process,
                    pid,
                    connection: Some(Box::new(connection)),
                };
                if let Err(changed) = check_started_core(expected, &core_sha256) {
                    // End it through its handle at once; closing the
                    // connection (in `kill`, or on drop) has the service let
                    // go of it as well.
                    return Err(match core.kill() {
                        // Ending a process is asynchronous: "stopped" only
                        // once it has exited.
                        Ok(()) => match core.wait_for(KILL_CONFIRM_MS) {
                            Ok(Some(_)) => format!("{changed}; it was stopped"),
                            _ => format!("{changed}; it was told to stop"),
                        },
                        Err(e) => {
                            crate::emit_warn!(
                                Core,
                                CORE_STOP_FAILED,
                                "Could not end core {pid} that is not the checked core: {e}"
                            );
                            format!("{changed}; stopping it was not confirmed: {e}")
                        }
                    });
                }
                Ok(core)
            }
            Ok(other) => Err(format!("TUN service: {}", unexpected(&other))),
            // A start that timed out: dropping the connection makes the
            // service stop a core it may still start for it.
            Err(e) => Err(fail("start", &e)),
        }
    }

    /// Ask the service to stop this user's core, if the service is in use.
    /// Blocks, at most about `CONNECT_TIMEOUT + REQUEST_TIMEOUT + STOP_TIMEOUT`.
    pub fn stop_core() {
        if readiness() != READY {
            return;
        }
        let stopped = Connection::open()
            .and_then(|mut connection| connection.request(&Request::StopCore).map(|_| ()));
        if let Err(e) = stopped {
            if e.is_unreachable() {
                mark_unreachable("stop", &e);
            }
        }
    }

    /// The service binary shipped with the app (`service\zephyr-service.exe`
    /// among the resources), or one next to the executable (development).
    fn bundled_service_exe(app: &tauri::AppHandle) -> Option<PathBuf> {
        let name = zephyr_service::layout::SERVICE_BINARY;
        let bundled = app
            .path()
            .resource_dir()
            .ok()
            .map(|dir| dir.join("service").join(name));
        let beside = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join(name)));
        bundled
            .into_iter()
            .chain(beside)
            .find(|path| path.is_file())
    }

    /// Run the service binary's `command` through UAC, on a worker thread.
    async fn run_elevated(exe: PathBuf, command: &'static str) -> Result<(), String> {
        let code = tokio::task::spawn_blocking(move || {
            crate::elevation::run_elevated_and_wait(&exe, command, ELEVATED_RUN_TIMEOUT)
        })
        .await
        .map_err(|e| format!("{command}_failed: {e}"))??;
        if code == 0 {
            Ok(())
        } else {
            Err(format!("{command}_failed: exit code {code}"))
        }
    }

    pub async fn status() -> TunServiceStatus {
        if portable() {
            return super::unsupported();
        }
        tokio::task::spawn_blocking(|| refresh().status())
            .await
            .unwrap_or_else(|e| Probe::Unavailable(e.to_string()).status())
    }

    pub async fn install(app: &tauri::AppHandle) -> Result<TunServiceStatus, String> {
        if portable() {
            return Err("unsupported".to_owned());
        }
        if !crate::elevation::is_elevated() && !crate::elevation::can_elevate_as_self() {
            return Err("not_admin_user".to_owned());
        }
        let exe = bundled_service_exe(app).ok_or_else(|| "service_missing".to_owned())?;
        let ran_core = runs_service_core(app);
        let ran = run_elevated(exe, "install").await;
        // Installing stops the service and with it the core it ran, also
        // when a later step fails (but not when the prompt was declined or
        // the helper failed before it stopped anything).
        let core_stopped = service_core_stopped(app, ran_core);
        if let Err(e) = ran {
            return Err(super::with_core_stopped(e, core_stopped));
        }
        let mut status = status().await;
        status.core_stopped = core_stopped;
        if status.state == "ready" {
            Ok(status)
        } else {
            Err(super::with_core_stopped(
                format!(
                    "install_failed: {}",
                    status.detail.as_deref().unwrap_or(status.state)
                ),
                core_stopped,
            ))
        }
    }

    pub async fn uninstall(app: &tauri::AppHandle) -> Result<bool, String> {
        // Only the binary the app ships is run elevated, never one found
        // elsewhere.
        let exe = bundled_service_exe(app).ok_or_else(|| "service_missing".to_owned())?;
        let ran_core = runs_service_core(app);
        let ran = run_elevated(exe, "uninstall").await;
        // A declined prompt changed nothing: the service stays as ready as it
        // was. Any other outcome may have removed it (or part of it).
        if !matches!(&ran, Err(e) if e == "canceled") {
            set_readiness(NOT_READY);
        }
        // Asked again afterwards too: a start during the UAC prompt ran in
        // the service, which stopped it.
        let core_stopped = service_core_stopped(app, ran_core);
        ran.map_err(|e| super::with_core_stopped(e, core_stopped))?;
        Ok(core_stopped)
    }

    /// Whether a core the service ran has stopped after a service change:
    /// the tracked service core has exited, or it was cleared after
    /// `ran_core` saw one. A service core still running (the helper failed
    /// or was refused before it got that far), one whose state could not be
    /// read, or a local core that already replaced it (resume recovery) was
    /// not stopped, so the app must not restart it.
    fn service_core_stopped(app: &tauri::AppHandle, ran_core: bool) -> bool {
        let state = app.state::<crate::core_manager::MihomoState>();
        let mut lock = crate::backend_event::lock_best_effort(&state.0);
        match lock.process_mut() {
            Some(crate::core_manager::core::CoreChild::Service(core)) => {
                matches!(core.try_wait(), Ok(Some(_)))
            }
            Some(crate::core_manager::core::CoreChild::Local(_)) => false,
            None => ran_core,
        }
    }

    /// Whether the tracked core runs in the service.
    fn runs_service_core(app: &tauri::AppHandle) -> bool {
        let state = app.state::<crate::core_manager::MihomoState>();
        let lock = crate::backend_event::lock_best_effort(&state.0);
        matches!(
            lock.process(),
            Some(crate::core_manager::core::CoreChild::Service(_))
        )
    }
}

/// The TUN service's status (`unsupported` off Windows).
#[tauri::command]
pub async fn get_tun_service_status() -> TunServiceStatus {
    #[cfg(target_os = "windows")]
    {
        windows::status().await
    }
    #[cfg(not(target_os = "windows"))]
    {
        unsupported()
    }
}

/// Prefix of an install or removal error after which the core that ran in
/// the service is stopped: the caller starts it again (now locally).
pub const CORE_STOPPED_PREFIX: &str = "core_stopped: ";

/// `error`, marked with [`CORE_STOPPED_PREFIX`] when the core stopped. A
/// declined prompt ran nothing, so it stopped nothing.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn with_core_stopped(error: String, core_stopped: bool) -> String {
    if core_stopped && error != "canceled" {
        format!("{CORE_STOPPED_PREFIX}{error}")
    } else {
        error
    }
}

/// Install (or upgrade) the TUN service through one UAC prompt and allow this
/// account to use it. Errors: `canceled` (prompt declined), `not_admin_user`,
/// `service_missing` (no service binary shipped), `unsupported`, or
/// `install_failed: …`; any of these after the core stopped (an update that
/// failed half way) starts with [`CORE_STOPPED_PREFIX`].
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub async fn install_tun_service(app: tauri::AppHandle) -> Result<TunServiceStatus, String> {
    #[cfg(target_os = "windows")]
    {
        windows::install(&app).await
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = app;
        Err("unsupported".to_owned())
    }
}

/// Remove the TUN service through one UAC prompt. Returns whether the core
/// ran in it (it stopped with the service, so the caller restarts it); an
/// error after it stopped starts with [`CORE_STOPPED_PREFIX`].
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub async fn uninstall_tun_service(app: tauri::AppHandle) -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    {
        windows::uninstall(&app).await
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = app;
        Err("unsupported".to_owned())
    }
}

/// What the TUN switch's Windows privilege offer needs to know beyond the
/// service's status.
#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TunPrivilege {
    /// The running core already has administrator rights (it runs through
    /// the service): restarting it would not help.
    pub running_core_privileged: bool,
    /// The service would run this installation's core (the managed core name
    /// on a local drive); when not, only an administrator relaunch helps.
    pub service_runs_core: bool,
}

/// See [`TunPrivilege`]; both false off Windows. Async: finding the core
/// prepares the app's storage, which can wait on a roaming folder on a
/// network share, so it never runs on the main thread.
#[tauri::command]
#[cfg_attr(not(target_os = "windows"), allow(clippy::unused_async))]
#[allow(clippy::needless_pass_by_value)]
pub async fn get_tun_privilege(app: tauri::AppHandle) -> TunPrivilege {
    #[cfg(target_os = "windows")]
    {
        let service_runs_core = tokio::task::spawn_blocking(move || {
            crate::core_manager::core::core_process::get_core_exe_path(&app)
                .is_ok_and(|exe| windows::note_core_exe(&exe))
        })
        .await
        .unwrap_or(false);
        TunPrivilege {
            running_core_privileged: windows::running_core_privileged(),
            service_runs_core,
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = app;
        TunPrivilege {
            running_core_privileged: false,
            service_runs_core: false,
        }
    }
}

/// Whether this process can run the core in TUN mode (Windows: elevated, or
/// with the TUN service ready). Always `true` elsewhere, where TUN has its
/// own privilege path.
/// Async, so asking the service the first time (which can wait for it to
/// start) never runs on the main thread.
#[tauri::command]
#[cfg_attr(not(target_os = "windows"), allow(clippy::unused_async))]
pub async fn can_run_tun() -> bool {
    #[cfg(target_os = "windows")]
    {
        tokio::task::spawn_blocking(windows::tun_capable_asking)
            .await
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "windows"))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{
        check_started_core, probe_error, start_error, unsupported, with_core_stopped, Probe,
        TunServiceStatus, CORE_STOPPED_PREFIX, TUN_SERVICE_CORE_CHANGED, TUN_SERVICE_UNREACHABLE,
    };
    use zephyr_service::client_error::ClientError;
    use zephyr_service::protocol::ErrorCode;

    fn status(
        state: &'static str,
        version: Option<&str>,
        detail: Option<&str>,
    ) -> TunServiceStatus {
        TunServiceStatus {
            state,
            version: version.map(str::to_owned),
            detail: detail.map(str::to_owned),
            core_stopped: false,
        }
    }

    #[test]
    fn probes_map_to_the_states_the_frontend_knows() {
        assert_eq!(
            Probe::Ready {
                version: "0.1.0".to_owned()
            }
            .status(),
            status("ready", Some("0.1.0"), None)
        );
        assert_eq!(
            Probe::NotInstalled.status(),
            status("not_installed", None, None)
        );
        assert_eq!(
            Probe::NotAuthorized.status(),
            status("not_authorized", None, None)
        );
        assert_eq!(Probe::Outdated.status(), status("outdated", None, None));
        assert_eq!(
            Probe::Unavailable("pipe".to_owned()).status(),
            status("unavailable", None, Some("pipe"))
        );
        assert_eq!(unsupported(), status("unsupported", None, None));
    }

    #[test]
    fn a_service_that_does_not_answer_in_time_is_unavailable() {
        assert_eq!(
            probe_error(ClientError::TimedOut { step: "hello" }),
            Probe::Unavailable("the TUN service did not answer in time (hello)".to_owned())
        );
        assert_eq!(probe_error(ClientError::NotInstalled), Probe::NotInstalled);
        assert_eq!(probe_error(ClientError::AccessDenied), Probe::NotAuthorized);
        assert_eq!(
            probe_error(ClientError::Outdated { protocol: 2 }),
            Probe::Outdated
        );
        // The settings page offers to reinstall an unavailable service, and
        // the TUN switch offers it or the administrator relaunch.
        assert_eq!(
            probe_error(ClientError::Io("broken pipe".to_owned()))
                .status()
                .state,
            "unavailable"
        );
    }

    #[test]
    fn a_start_that_timed_out_is_marked_for_the_local_fallback() {
        let timed_out = start_error(&ClientError::TimedOut { step: "start_core" });
        assert!(
            timed_out.starts_with(TUN_SERVICE_UNREACHABLE),
            "{timed_out}"
        );
        assert!(start_error(&ClientError::NotRunning).starts_with(TUN_SERVICE_UNREACHABLE));
        let refused = start_error(&ClientError::Service {
            code: ErrorCode::InvalidRequest,
            message: "argument '-d' is not allowed".to_owned(),
        });
        assert_eq!(
            refused,
            "TUN service: invalid_request: argument '-d' is not allowed"
        );
    }

    #[test]
    fn a_core_other_than_the_one_hashed_is_refused_and_not_run_locally() {
        let hash = zephyr_service::copy::sha256_hex(b"MZ core");
        assert_eq!(check_started_core(&hash, &hash), Ok(()));
        assert_eq!(
            check_started_core(&hash, &hash.to_ascii_uppercase()),
            Ok(())
        );
        let other = zephyr_service::copy::sha256_hex(b"MZ swapped");
        let changed = check_started_core(&hash, &other).unwrap_err();
        assert!(changed.starts_with(TUN_SERVICE_CORE_CHANGED), "{changed}");
        assert!(changed.contains(&other), "{changed}");
        // Not the unreachable prefix: the start does not fall back to a
        // local core, and the service stays in use.
        assert!(!changed.starts_with(TUN_SERVICE_UNREACHABLE));
        // An answer without a usable hash never passes.
        assert!(check_started_core(&hash, "").is_err());
        // The service's own refusal is a refusal, not an unreachable service.
        let refused = start_error(&ClientError::Service {
            code: ErrorCode::CoreChanged,
            message: "the core changed after the app checked it".to_owned(),
        });
        assert!(
            refused.starts_with("TUN service: core_changed: "),
            "{refused}"
        );
    }

    #[test]
    fn the_service_serves_the_app_data_directory_of_this_identifier() {
        let conf = include_str!("../tauri.conf.json");
        assert!(conf.contains(&format!(
            "\"identifier\": \"{}\"",
            zephyr_service::protocol::APP_IDENTIFIER
        )));
    }

    #[test]
    fn windows_bundles_the_service_with_every_other_resource() {
        let base: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap_or_default();
        let windows: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.windows.conf.json")).unwrap_or_default();
        let resources = |conf: &serde_json::Value| -> Vec<String> {
            conf.pointer("/bundle/resources")
                .and_then(serde_json::Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(|item| item.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        let windows_resources = resources(&windows);
        // The platform file replaces the list: it must keep every base entry.
        for entry in resources(&base) {
            assert!(windows_resources.contains(&entry), "{entry}");
        }
        assert!(windows_resources.contains(&"service/*".to_owned()));
    }

    #[test]
    fn an_error_after_the_core_stopped_says_so() {
        assert_eq!(
            with_core_stopped("install_failed: exit code 1".to_owned(), true),
            format!("{CORE_STOPPED_PREFIX}install_failed: exit code 1")
        );
        assert_eq!(
            with_core_stopped("install_failed: exit code 1".to_owned(), false),
            "install_failed: exit code 1"
        );
        // A declined prompt ran nothing, so nothing stopped.
        assert_eq!(with_core_stopped("canceled".to_owned(), true), "canceled");
    }
}
