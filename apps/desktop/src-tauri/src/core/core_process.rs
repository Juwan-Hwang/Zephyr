use rand::RngExt as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tauri::{AppHandle, Manager as _, State};

use crate::kernel::prepared::native::startup;
use crate::kernel::start_intent::STARTS;
use crate::kernel::state::ProfileSource;
pub use crate::kernel::supervisor::ensure_executable;
#[cfg(any(windows, target_os = "macos", test))]
use crate::kernel::supervisor::ChildStop;
use crate::kernel::supervisor::{output, ManagedChild, ProcessOwner, Supervisor};

use super::secure_io::write_file_secure;
#[cfg(target_os = "macos")]
use crate::backend_event::lock_best_effort;
use crate::backend_event::{codes, lock_critical, BackendModule};
#[allow(unused_imports)]
use crate::{emit_error, emit_info, emit_warn};
use zephyr_core::config::sanitizer::{sanitize_config_file_name, validate_path_within_dir};
use zephyr_kernel::{Kernel, LaunchMode};

const DEFAULT_API_PORT: u16 = 9090;
pub const DEFAULT_MIXED_PORT: u16 = 7890;
#[cfg(target_os = "macos")]
const PORT_WAIT_MAX_RETRIES: u64 = 50;
#[cfg(target_os = "macos")]
const PORT_WAIT_INTERVAL_MS: u64 = 100;
const HEALTH_CHECK_MAX_RETRIES: u32 = 20;
const HEALTH_CHECK_INITIAL_INTERVAL_MS: u64 = 50;
const HEALTH_CHECK_MAX_INTERVAL_MS: u64 = 1000;
#[cfg(target_os = "macos")]
use super::tun_manager::{
    get_tun_log_path, has_managed_root_mihomo, is_tun_mode,
    kill_managed_root_mihomo_as_root_verified, restart_core_as_root, set_tun_mode,
};
use super::{
    wait_for_start_lock, AppPaths, CoreData, CoreStartResult, CoreState, ProxyEndpoint,
    ProxyScheme, StartLockWait, CORE_ALREADY_STARTING, CORE_START_LOCK, CORE_START_LOCK_TIMEOUT,
};

#[cfg(target_os = "windows")]
use super::CREATE_NO_WINDOW;

// ── Windows Job Object for auto-killing mihomo when Tauri exits ──────────
#[cfg(target_os = "windows")]
#[allow(
    clippy::wildcard_imports,
    clippy::doc_markdown,
    clippy::cast_possible_truncation
)]
mod win_job {
    use std::sync::OnceLock;
    use windows_sys::core::BOOL;
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::System::JobObjects::*;

    /// Wrapper to make HANDLE Send+Sync so it can live in a static.
    struct SendSyncHandle(HANDLE);
    // Safety: Job Object handles are kernel objects; access is serialized by
    // the kernel, so sharing the handle across threads is safe.
    unsafe impl Send for SendSyncHandle {}
    // Safety: Same as above.
    unsafe impl Sync for SendSyncHandle {}

    /// Handle to a Job Object with JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.
    /// When the Tauri process exits (even from Task Manager), Windows closes
    /// this handle and automatically terminates all processes in the Job.
    static JOB: OnceLock<SendSyncHandle> = OnceLock::new();

    /// Create (once) and return the Job Object handle.
    fn get_or_create_job() -> HANDLE {
        JOB.get_or_init(|| {
            // Safety: CreateJobObjectW is a well-defined Windows API.
            let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if job.is_null() {
                return SendSyncHandle(job);
            }

            // Safety: JOBOBJECT_BASIC_LIMIT_INFORMATION consists of primitive
            // integer types, so zero-initializing it is safe.
            let mut info: JOBOBJECT_BASIC_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

            // Safety: JOBOBJECT_EXTENDED_LIMIT_INFORMATION consists of primitive
            // integer types and JOBOBJECT_BASIC_LIMIT_INFORMATION, so
            // zero-initializing it is safe.
            let mut extended_info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
                unsafe { std::mem::zeroed() };
            extended_info.BasicLimitInformation = info;

            // Safety: SetInformationJobObject with these parameters is safe.
            let result = unsafe {
                SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &extended_info as *const _ as *const _,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };

            if result == 0 {
                // Failed to set info — job won't auto-kill, but don't crash.
                // Safety: `job` is a valid, non-null handle to a Job Object.
                unsafe { CloseHandle(job) };
                return SendSyncHandle(std::ptr::null_mut());
            }

            SendSyncHandle(job)
        })
        .0
    }

    /// Assign a process to the auto-kill Job Object.
    pub fn assign_to_job(process_handle: HANDLE) -> bool {
        let job = get_or_create_job();
        if job.is_null() {
            return false;
        }
        // Safety: AssignProcessToJobObject is a well-defined Windows API.
        unsafe { AssignProcessToJobObject(job, process_handle) != 0 }
    }

    /// End every core this process started (the processes in the Job) and
    /// wait until `timeout` for them to be gone, so their ports are free.
    ///
    /// Only Windows calls are made: no other program is started, which
    /// matters at sign-out and shutdown, when a newly started process fails
    /// to initialize and Windows shows its error dialog over the shutdown.
    /// The processes are ended one by one, not with `TerminateJobObject`, so
    /// the Job keeps taking the cores started after this. No Job means no
    /// core was ever started, and nothing is done.
    pub fn terminate_all(timeout: std::time::Duration) {
        let Some(job) = JOB.get().map(|h| h.0).filter(|h| !h.is_null()) else {
            return;
        };
        let deadline = std::time::Instant::now() + timeout;
        for pid in process_ids(job) {
            // A member that exited after the list was taken can have its id
            // reused by an unrelated process: only a process still in the
            // Job is ended.
            super::win_stray::end_process(pid, deadline, |process| is_in_job(process, job));
        }
    }

    /// Whether `process` (opened with PROCESS_QUERY_LIMITED_INFORMATION) is
    /// in `job` (a handle with JOB_OBJECT_QUERY).
    fn is_in_job(process: HANDLE, job: HANDLE) -> bool {
        let mut member: BOOL = 0;
        // Safety: both handles are valid for the call and `member` is a
        // writable BOOL.
        let ok = unsafe { IsProcessInJob(process, job, &mut member) };
        ok != 0 && member != 0
    }

    /// Whether `process` is in this app's Job (for tests).
    #[cfg(test)]
    pub fn contains(process: HANDLE) -> bool {
        JOB.get()
            .map(|h| h.0)
            .filter(|h| !h.is_null())
            .is_some_and(|job| is_in_job(process, job))
    }

    /// The ids of the processes in the Job.
    fn process_ids(job: HANDLE) -> Vec<u32> {
        // Room for far more cores than one app ever runs at once.
        const CAPACITY: usize = 64;
        let mut buf = vec![0usize; CAPACITY + 2];
        let bytes = u32::try_from(std::mem::size_of_val(buf.as_slice())).unwrap_or(0);
        // Safety: `buf` is a writable, usize-aligned buffer of `bytes` bytes,
        // larger than JOBOBJECT_BASIC_PROCESS_ID_LIST, which holds integers.
        let ok = unsafe {
            QueryInformationJobObject(
                job,
                JobObjectBasicProcessIdList,
                buf.as_mut_ptr().cast(),
                bytes,
                std::ptr::null_mut(),
            )
        };
        // With more processes than fit, the call fails with ERROR_MORE_DATA
        // and still lists the first ones.
        // Safety: only reads the calling thread's last-error value.
        if ok == 0 && unsafe { GetLastError() } != ERROR_MORE_DATA {
            return Vec::new();
        }
        // Safety: `buf` is larger than the structure and suitably aligned;
        // the call above filled in its header.
        let list: JOBOBJECT_BASIC_PROCESS_ID_LIST = unsafe { std::ptr::read(buf.as_ptr().cast()) };
        let skip = std::mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList)
            / std::mem::size_of::<usize>();
        buf.iter()
            .skip(skip)
            .take(list.NumberOfProcessIdsInList as usize)
            .filter_map(|&pid| u32::try_from(pid).ok())
            .collect()
    }
}

// ── Windows: ending core processes, and finding leftover ones ─────────────
#[cfg(target_os = "windows")]
#[allow(clippy::wildcard_imports)]
pub(crate) mod win_stray {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt as _;
    use std::path::{Path, PathBuf};
    use std::time::Instant;
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    use windows_sys::Win32::System::Threading::*;

    /// End process `pid` when `accept` agrees, then wait for it until
    /// `deadline`. A process that cannot be opened is left alone.
    pub fn end_process(pid: u32, deadline: Instant, accept: impl FnOnce(HANDLE) -> bool) {
        // Safety: a documented Windows API; a null handle is checked below.
        let process = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        if process.is_null() {
            return;
        }
        if accept(process) {
            // Safety: `process` was opened with PROCESS_TERMINATE.
            if unsafe { TerminateProcess(process, 1) } != 0 {
                let left = deadline.saturating_duration_since(Instant::now());
                let wait_ms = u32::try_from(left.as_millis()).unwrap_or(10_000);
                // Safety: `process` was opened with PROCESS_SYNCHRONIZE.
                unsafe { WaitForSingleObject(process, wait_ms) };
            }
        }
        // Safety: `process` is a valid handle that is not used afterwards.
        unsafe { CloseHandle(process) };
    }

    /// A matching image may be another client's process. Refuse to overwrite
    /// its files, but never infer ownership or request terminate rights here.
    pub fn occupied(core_dir: &Path) -> bool {
        let core_dirs = path_forms(core_dir);
        let Some(pids) = core_process_ids() else {
            return true;
        };
        pids.into_iter().any(|pid| {
            // SAFETY: the return value is checked before use.
            let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            if process.is_null() {
                return true;
            }
            let image = image_path(process);
            // SAFETY: this is the handle opened above, closed exactly once.
            unsafe { CloseHandle(process) };
            image.is_none_or(|image_file| {
                path_forms(&image_file).iter().any(|image| {
                    core_dirs
                        .iter()
                        .any(|dir| super::is_owned_core_image(image, dir))
                })
            })
        })
    }

    /// The ids of running processes named like the core, this one excepted.
    fn core_process_ids() -> Option<Vec<u32>> {
        let mut pids = Vec::new();
        // Safety: a documented Windows API; the result is checked below.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
            return None;
        }
        let own_pid = std::process::id();
        // Safety: the structure consists of integers and an integer array.
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = u32::try_from(std::mem::size_of::<PROCESSENTRY32W>()).unwrap_or(0);
        // Safety: `snapshot` is a valid snapshot handle and `entry` has its
        // size set, as the API requires.
        let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
        let started = more;
        while more {
            let name: Vec<u16> = entry
                .szExeFile
                .iter()
                .copied()
                .take_while(|&c| c != 0)
                .collect();
            if entry.th32ProcessID != own_pid
                && super::is_core_binary_file(&String::from_utf16_lossy(&name))
            {
                pids.push(entry.th32ProcessID);
            }
            // Safety: as for `Process32FirstW` above.
            more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
        }
        // SAFETY: read the enumeration status before CloseHandle changes it.
        let complete = started && unsafe { GetLastError() } == ERROR_NO_MORE_FILES;
        // Safety: `snapshot` is a valid handle that is not used afterwards.
        unsafe { CloseHandle(snapshot) };
        complete.then_some(pids)
    }

    /// The full path of the executable of `process`.
    pub(crate) fn image_path(process: HANDLE) -> Option<PathBuf> {
        let mut buf = vec![0u16; 32_768];
        let mut len = u32::try_from(buf.len()).unwrap_or(0);
        // Safety: `buf` holds `len` writable UTF-16 units, and `process` was
        // opened with PROCESS_QUERY_LIMITED_INFORMATION.
        let ok = unsafe {
            QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len)
        };
        if ok == 0 {
            return None;
        }
        let name = buf.get(..usize::try_from(len).ok()?)?;
        Some(PathBuf::from(OsString::from_wide(name)))
    }

    /// The path as given and, when it resolves, its canonical form (short
    /// 8.3 names and links resolved), so either spelling matches.
    fn path_forms(path: &Path) -> Vec<String> {
        let mut forms = vec![path.to_string_lossy().into_owned()];
        if let Ok(canonical) = std::fs::canonicalize(path) {
            forms.push(canonical.to_string_lossy().into_owned());
        }
        forms
    }
}

/// Whether `file` (a process's executable name) is one of the core's Windows
/// names: the current one or the legacy `mihomo.exe`.
#[cfg(any(target_os = "windows", test))]
fn is_core_binary_file(file: &str) -> bool {
    zephyr_kernel::mihomo::DESCRIPTOR.is_binary_file(file, zephyr_kernel::Platform::Windows)
}

/// A Windows path in one form for comparison: no `\\?\` prefix, backslashes
/// only, no trailing separator, lower case (Windows paths ignore case).
#[cfg(any(target_os = "windows", test))]
fn normalize_windows_path(path: &str) -> String {
    let slashed = path.replace('/', "\\");
    let plain = if let Some(rest) = slashed.strip_prefix("\\\\?\\UNC\\") {
        format!("\\\\{rest}")
    } else if let Some(rest) = slashed.strip_prefix("\\\\?\\") {
        rest.to_owned()
    } else {
        slashed
    };
    plain.trim_end_matches('\\').to_lowercase()
}

/// Whether the executable `image` of a running process is a core binary
/// directly inside `core_dir`, i.e. a core this installation runs.
#[cfg(any(target_os = "windows", test))]
fn is_owned_core_image(image: &str, core_dir: &str) -> bool {
    let image_path = normalize_windows_path(image);
    let Some((dir, file)) = image_path.rsplit_once('\\') else {
        return false;
    };
    let owned_dir = normalize_windows_path(core_dir);
    !owned_dir.is_empty() && dir == owned_dir && is_core_binary_file(file)
}

// ── ProcessIo trait for testable process operations ────────────────────────

/// Trait for process operations used by `core_process`.
#[cfg_attr(test, mockall::automock)]
pub(crate) trait ProcessIo {
    fn run_command_output(&self, exe: &Path, args: &str) -> Result<std::process::Output, String>;
}

pub(crate) struct RealProcessIo;

impl ProcessIo for RealProcessIo {
    fn run_command_output(&self, exe: &Path, args: &str) -> Result<std::process::Output, String> {
        let mut cmd = Command::new(exe);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt as _;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.arg(args);
        zephyr_kernel_install::version_output(&mut cmd)
            .map_err(|_error| "KERNEL_VERSION_PROBE_FAILED".to_owned())
    }
}

// ── Pure helper functions ────────────────────────────────────────────────

/// Detect whether a core log indicates a cache/lock issue that warrants retry.
#[cfg(test)]
fn detect_cache_lock_issue(log: &str) -> bool {
    use zephyr_kernel::KernelAdapter as _;
    zephyr_kernel::Mihomo::default().classify_exit(log) == zephyr_kernel::ExitClass::CacheLocked
}

/// Parse the version string from `mihomo -v` stdout.
fn parse_version_output(stdout: &str) -> String {
    zephyr_kernel::mihomo::version_text(stdout)
}

/// The file name of the managed core executable on this platform.
#[must_use]
pub const fn core_binary_name() -> &'static str {
    zephyr_kernel::mihomo::DESCRIPTOR.primary_binary_name(zephyr_kernel::Platform::current())
}

/// How long Windows waits for ended cores to be gone.
#[cfg(target_os = "windows")]
const WINDOWS_KILL_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

fn persist_kernel_stop(app: &AppHandle) -> Result<(), String> {
    let root = resolve_app_paths(app)?.app_data_dir.join("kernels");
    zephyr_kernel_install::recovery::Store::request_stop(&root)
        .map_err(|_io| "Failed to persist kernel stop".to_owned())
}

/// Terminate children by handle, including a start still awaiting readiness.
pub fn kill_cores_on_exit(app: &AppHandle) {
    if persist_kernel_stop(app).is_err() {
        emit_warn!(
            Core,
            CORE_STOP_FAILED,
            "Failed to persist kernel stop on exit"
        );
    }
    Supervisor::terminate_owned();
    #[cfg(target_os = "windows")]
    win_job::terminate_all(WINDOWS_KILL_WAIT);
}

/// Detect portable mode.
/// Portable mode is activated when a `.portable` marker file exists next to the executable.
/// On Linux (`AppImage`), the `APPIMAGE` env var is used since `current_exe()` returns
/// a temporary mount point.
pub(crate) fn is_portable_mode() -> bool {
    // AppImage: check the directory containing the .AppImage file
    #[cfg(target_os = "linux")]
    if let Ok(appimage_path) = std::env::var("APPIMAGE") {
        if let Some(dir) = std::path::Path::new(&appimage_path).parent() {
            if dir.join(".portable").exists() {
                return true;
            }
        }
    }

    // Windows / general: check the directory containing the executable
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|dir| dir.join(".portable")))
        .map(|marker| marker.exists())
        .unwrap_or(false)
}

/// Whether the two signals Flatpak leaves in every sandbox describe one:
/// the `FLATPAK_ID` variable it sets for the app (an empty value does not
/// count), or the `/.flatpak-info` file it mounts at the sandbox root.
fn flatpak_signals(flatpak_id: Option<&std::ffi::OsStr>, info_file_exists: bool) -> bool {
    flatpak_id.is_some_and(|id| !id.is_empty()) || info_file_exists
}

/// Detect a Flatpak build. Flatpak (Flathub / the software centre) updates
/// it, so the app must not check for, download or install its own updates
/// (#1449). The core and geo data still update themselves. Flatpak is
/// Linux-only; elsewhere neither signal is ever present, so no platform gate.
pub(crate) fn is_flatpak() -> bool {
    flatpak_signals(
        std::env::var_os("FLATPAK_ID").as_deref(),
        Path::new("/.flatpak-info").exists(),
    )
}

/// Get the portable data directory (exe or `AppImage` location)
fn portable_data_dir() -> Result<std::path::PathBuf, String> {
    #[cfg(target_os = "linux")]
    if let Ok(appimage_path) = std::env::var("APPIMAGE") {
        if let Some(dir) = std::path::Path::new(&appimage_path).parent() {
            return Ok(dir.to_path_buf());
        }
    }

    std::env::current_exe()
        .map_err(|e| format!("Failed to get exe path: {e}"))?
        .parent()
        .ok_or_else(|| "Cannot determine exe directory".to_owned())
        .map(std::path::Path::to_path_buf)
}

pub fn resolve_app_paths(app: &AppHandle) -> Result<AppPaths, String> {
    let app_data_dir = if is_portable_mode() {
        portable_data_dir()?
    } else {
        app.path().app_data_dir().map_err(|e| e.to_string())?
    };
    let core_dir = app_data_dir.join("core");
    let profiles_dir = app_data_dir.join("profiles");

    Ok(AppPaths {
        app_data_dir,
        core_dir,
        profiles_dir,
    })
}

fn legacy_core_candidates() -> Result<Vec<PathBuf>, String> {
    let mut candidates = Vec::new();
    let mut exe_path = std::env::current_exe().map_err(|e| e.to_string())?;
    exe_path.pop();

    let direct_core_dir = exe_path.join("core");
    if direct_core_dir.exists() {
        candidates.push(direct_core_dir);
    }

    // Search parent directories with depth limit to prevent traversing to root
    const MAX_DEPTH: usize = 10;
    let mut dev_path = exe_path.clone();
    let mut depth = 0;
    while dev_path.pop() && depth < MAX_DEPTH {
        let candidate = dev_path.join("core");
        if candidate.exists() {
            candidates.push(candidate);
        }
        depth += 1;
    }

    let relative_core_dir = Path::new("core");
    if relative_core_dir.exists() {
        candidates.push(fs::canonicalize(relative_core_dir).map_err(|e| e.to_string())?);
    }

    Ok(candidates)
}

/// Get bundled resource directory (for full installer)
fn get_bundled_dir(app: &AppHandle) -> Option<PathBuf> {
    let resource_dir = app.path().resource_dir().ok()?;
    let bundled_dir = resource_dir.join("bundled");
    bundled_dir.exists().then_some(bundled_dir)
}

/// Record of legacy file names already migrated, kept in
/// `app_data_dir` so a profile the user deleted is not copied back
/// from its intact legacy source on the next `ensure_app_storage`
/// call. The migration copies (it never removes the legacy source),
/// and it runs on every storage lookup, so without this record a
/// deleted profile would come back at the next start.
const LEGACY_MIGRATED_RECORD: &str = ".legacy-migrated.json";

fn load_legacy_migrated_record(
    app_data_dir: &std::path::Path,
) -> std::collections::HashSet<String> {
    std::fs::read_to_string(app_data_dir.join(LEGACY_MIGRATED_RECORD))
        .ok()
        .and_then(|content| serde_json::from_str::<Vec<String>>(&content).ok())
        .map(|names| names.into_iter().collect())
        .unwrap_or_default()
}

/// Serializes legacy migration against profile deletion: both read and
/// write the shared migrated record (and the same files), and a migration
/// that loads the record before a deletion would otherwise copy the
/// deleted profile back from its intact legacy source. Migration takes
/// it blocking (a caller that skips the migration on contention would
/// go on to look up the core binary in the not-yet-migrated directory
/// and fail, only to succeed on retry); deletion takes it blocking
/// across its whole transaction, so the record update below cannot land
/// after a migration already decided to copy the file back. Migration
/// never takes the profile-transform lock, and deletion takes this lock
/// before that one, so no lock order inversion is possible. The other
/// half of the invariant: no holder of the profile-transform lock may
/// call `ensure_app_storage`, which would block on this lock — every
/// transform-held region resolves its paths before taking the lock.
pub(crate) static LEGACY_MIGRATION_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Add a deleted profile name to the migrated record (best-effort), so a
/// later migration does not copy it back from its intact legacy source.
/// The caller holds [`LEGACY_MIGRATION_LOCK`]: the record must be read
/// after the deletion it records, not before it. Returns whether the
/// record now holds the name: `false` means the write failed and the
/// next migration may copy the profile back once.
pub(crate) fn record_legacy_migrated_deletion(app_data_dir: &std::path::Path, name: &str) -> bool {
    let mut record = load_legacy_migrated_record(app_data_dir);
    if record.insert(name.to_owned()) {
        save_legacy_migrated_record(app_data_dir, &record)
    } else {
        true
    }
}

fn save_legacy_migrated_record(
    app_data_dir: &std::path::Path,
    names: &std::collections::HashSet<String>,
) -> bool {
    let mut sorted: Vec<&String> = names.iter().collect();
    sorted.sort();
    // Best effort: a failed write only means the next run may copy a
    // deleted profile back once, which is the previous behavior.
    let Ok(content) = serde_json::to_string(&sorted) else {
        return false;
    };
    // Write to a temporary file and rename it into place: a crash
    // mid-write would otherwise leave a truncated record, which the
    // loader reads as empty — and every deleted profile would come
    // back from its legacy source on the next run. There is no
    // fallback to a direct write: the same crash mid-write would
    // truncate the record in place. On failure the old record simply
    // stays where it is — the next run may copy a deleted profile
    // back once, which is the previous behavior.
    let record_path = app_data_dir.join(LEGACY_MIGRATED_RECORD);
    let tmp_path = app_data_dir.join(format!("{LEGACY_MIGRATED_RECORD}.tmp"));
    if std::fs::write(&tmp_path, &content).is_ok()
        && std::fs::rename(&tmp_path, &record_path).is_ok()
    {
        return true;
    }
    let _ = std::fs::remove_file(&tmp_path);
    false
}

fn migrate_legacy_assets(app: &AppHandle, paths: &AppPaths) -> Result<(), String> {
    // Portable mode: no migration needed, core files are already in the exe directory
    if is_portable_mode() {
        return Ok(());
    }

    // Serialize with profile deletion (see LEGACY_MIGRATION_LOCK) and
    // with other migrations: the frontend fires several commands at
    // once on load, and each calls `ensure_app_storage`, so the first
    // migration can run twice concurrently — both writing the same
    // temporary record file. Wait when busy: a caller that skipped the
    // migration would go on to look up the core binary before it was
    // migrated and fail (only succeeding on retry), and `ensure_app_storage`
    // is synchronous with blocking file copies already, so waiting here
    // adds no new blocking behavior. Lock order is safe: migration never
    // takes the profile-transform lock, and deletion takes this lock
    // before that one.
    let _migration_guard = match LEGACY_MIGRATION_LOCK.lock() {
        Ok(guard) => guard,
        Err(err) => err.into_inner(),
    };

    // First, check bundled resources (for full installer)
    if let Some(bundled_dir) = get_bundled_dir(app) {
        if bundled_dir != paths.core_dir && bundled_dir.exists() {
            let entries = match fs::read_dir(&bundled_dir) {
                Ok(entries) => entries,
                Err(_) => return Ok(()),
            };

            for entry in entries.flatten() {
                let source = entry.path();
                if !source.is_file() {
                    continue;
                }

                let file_name = match source.file_name().and_then(|name| name.to_str()) {
                    Some(name) => name,
                    None => continue,
                };

                // The service stays in its platform installation, never in core/.
                if file_name.eq_ignore_ascii_case("run_config.yaml")
                    || file_name.eq_ignore_ascii_case("zephyr-service.bin")
                {
                    continue;
                }

                let target = paths.core_dir.join(file_name);

                // Only copy if target doesn't exist
                if !target.exists() {
                    if let Err(e) = fs::copy(&source, &target) {
                        emit_warn!(
                            Core,
                            CORE_START_FAILED,
                            "Failed to copy bundled file {file_name}: {e}"
                        );
                    }
                }

                // Always ensure executable permission on Unix
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                {
                    if zephyr_kernel::mihomo::DESCRIPTOR
                        .is_binary_file(file_name, zephyr_kernel::Platform::current())
                        && target.exists()
                    {
                        let _ = ensure_executable(&target);
                    }
                }
            }
        }
    }

    // Names already migrated from a legacy directory (see the record
    // helpers above): a profile the user deleted must not be copied
    // back from its intact legacy source.
    let mut migrated_record = load_legacy_migrated_record(&paths.app_data_dir);
    let mut record_changed = false;

    // Then, check legacy core directories (for development)
    for candidate in legacy_core_candidates()? {
        if candidate == paths.core_dir || !candidate.exists() {
            continue;
        }

        let entries = match fs::read_dir(&candidate) {
            Ok(entries) => entries,
            Err(_) => continue,
        };

        for entry in entries.flatten() {
            let source = entry.path();
            if !source.is_file() {
                continue;
            }

            let file_name = match source.file_name().and_then(|name| name.to_str()) {
                Some(name) => name,
                None => continue,
            };

            // Only the exact `run_config.yaml` is the generated
            // runtime file: a case variant such as `RUN_CONFIG.YAML`
            // is an ordinary user profile and must be migrated like
            // any other.
            if file_name == "run_config.yaml"
                || file_name.eq_ignore_ascii_case("zephyr-service.bin")
            {
                continue;
            }

            let is_profile = source
                .extension()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml")
                });

            let target = if is_profile {
                paths.profiles_dir.join(file_name)
            } else {
                paths.core_dir.join(file_name)
            };

            if target.exists() {
                // Already present at the target: the legacy copy is
                // redundant. Record it too, so a profile migrated by
                // an older build (which kept no record) does not come
                // back from the legacy source after the user deletes
                // it. Only a file counts: a directory at the target
                // path means the legacy file was never migrated, and
                // recording it would skip the intact source if the
                // directory is later removed.
                if target.is_file() && migrated_record.insert(file_name.to_owned()) {
                    record_changed = true;
                }
                continue;
            }

            // Already migrated once and since deleted: respect the
            // deletion instead of copying the legacy source back.
            // Only profiles get this treatment: a non-profile asset
            // (such as the core binary) that is lost after migration
            // must be restored from the legacy source, or an
            // unbundled install would fail to start with no
            // alternate binary.
            if is_profile && migrated_record.contains(file_name) {
                continue;
            }

            if let Err(e) = fs::copy(&source, &target) {
                // Save what migrated so far before failing: otherwise
                // a profile copied earlier in this run is not in the
                // record, and deleting it would let the next run copy
                // it back from its legacy source.
                if record_changed {
                    save_legacy_migrated_record(&paths.app_data_dir, &migrated_record);
                }
                return Err(format!("Failed to migrate {source:?}: {e}"));
            }
            migrated_record.insert(file_name.to_owned());
            record_changed = true;
        }
    }

    if record_changed {
        save_legacy_migrated_record(&paths.app_data_dir, &migrated_record);
    }

    Ok(())
}

pub fn ensure_app_storage(app: &AppHandle) -> Result<AppPaths, String> {
    let paths = resolve_app_paths(app)?;

    #[cfg(target_os = "windows")]
    let is_new = !paths.app_data_dir.exists();
    #[cfg(not(target_os = "windows"))]
    let _is_new = !paths.app_data_dir.exists();

    fs::create_dir_all(&paths.app_data_dir)
        .map_err(|e| format!("Failed to create app data dir: {e}"))?;
    fs::create_dir_all(&paths.core_dir).map_err(|e| format!("Failed to create core dir: {e}"))?;
    fs::create_dir_all(&paths.profiles_dir)
        .map_err(|e| format!("Failed to create profiles dir: {e}"))?;

    #[cfg(target_os = "windows")]
    {
        // Skip ACL in portable mode (setting ACL on USB/removable paths is unnecessary)
        if is_new && !is_portable_mode() {
            use std::os::windows::process::CommandExt as _;
            use std::process::Command;
            if let Ok(username) = std::env::var("USERNAME") {
                let _ = Command::new("icacls")
                    .arg(&paths.app_data_dir)
                    .arg("/inheritance:r")
                    .arg("/grant:r")
                    // nosemgrep: rust-command-format-arg — passed as .arg(), not through shell
                    .arg(format!("{username}:(OI)(CI)(F)"))
                    .arg("/grant:r")
                    .arg("SYSTEM:(OI)(CI)(F)")
                    .arg("/grant:r")
                    .arg("Administrators:(OI)(CI)(F)")
                    .creation_flags(CREATE_NO_WINDOW)
                    .output();
            }
        }
    }

    // S-03: Tighten profiles directory permissions on Unix (owner-only rwx------)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(&paths.profiles_dir, fs::Permissions::from_mode(0o700));
    }

    migrate_legacy_assets(app, &paths)?;
    Ok(paths)
}

fn resolve_profile_path(paths: &AppPaths, config_path: &str) -> Result<(String, PathBuf), String> {
    let config_file_name =
        sanitize_config_file_name(config_path.to_owned()).map_err(|e| e.to_string())?;
    if config_file_name == "run_config.yaml" {
        return Err("Cannot switch to run_config.yaml directly".to_owned());
    }

    let resolved_path = paths.profiles_dir.join(&config_file_name);

    // Validate that the resolved path is within profiles_dir
    validate_path_within_dir(&resolved_path, &paths.profiles_dir).map_err(|e| e.to_string())?;

    // Resolving a name must never grant permission for a different profile.
    Ok((config_file_name, resolved_path))
}

pub(crate) fn first_available_profile(paths: &AppPaths) -> Option<PathBuf> {
    let mut configs = Vec::new();
    let entries = match fs::read_dir(&paths.profiles_dir) {
        Ok(entries) => entries,
        Err(_) => return None,
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let is_yaml = path
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|ext| ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml"));
        let is_run_config = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| name == "run_config.yaml")
            .unwrap_or(false);

        if path.is_file() && is_yaml && !is_run_config {
            configs.push(path);
        }
    }

    configs.sort();
    configs.into_iter().next()
}

/// The port of the profile's `external-controller`, read the way mihomo
/// reads the key: also with a local tag (`!custom external-controller`) or
/// inherited through `<<`. Those variants are replaced by the managed key,
/// so missing them would move the controller to the default port.
fn parse_external_controller_port(yaml_val: &serde_yaml::Value) -> u16 {
    resolved_entry(yaml_val, "external-controller")
        .and_then(|v| v.as_str())
        .and_then(|ext_ctrl| ext_ctrl.split(':').next_back())
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(DEFAULT_API_PORT)
}

/// Extract the configured proxy endpoint: port plus the scheme that listener
/// speaks.
/// Checks `mixed-port`, `port`, `socks-port` in order without defaulting.
#[must_use]
pub fn extract_configured_proxy_endpoint_from_yaml(
    yaml_val: &serde_yaml::Value,
) -> Option<ProxyEndpoint> {
    let parse_u16 = |val: &serde_yaml::Value| -> Option<u16> {
        val.as_u64()
            .and_then(|p| u16::try_from(p).ok())
            .or_else(|| val.as_str().and_then(|s| s.trim().parse::<u16>().ok()))
            .filter(|&p| p != 0)
    };

    resolved_entry(yaml_val, "mixed-port")
        .and_then(parse_u16)
        .map(ProxyEndpoint::http)
        .or_else(|| {
            resolved_entry(yaml_val, "port")
                .and_then(parse_u16)
                .map(ProxyEndpoint::http)
        })
        .or_else(|| {
            resolved_entry(yaml_val, "socks-port")
                .and_then(parse_u16)
                .map(ProxyEndpoint::socks5h)
        })
}

/// The entry of mapping `yaml` named `name` as mihomo reads it: also one
/// whose key carries a local tag (`!custom mixed-port`), and one inherited
/// through a `<<` merge key, a direct key winning over an inherited one.
fn resolved_entry<'a>(yaml: &'a serde_yaml::Value, name: &str) -> Option<&'a serde_yaml::Value> {
    zephyr_core::config::sanitizer::merged_mapping_get(yaml.as_mapping()?, name, 0)
}

/// Extract configured proxy endpoint from raw YAML content string.
#[must_use]
pub fn extract_configured_proxy_endpoint(yaml_content: &str) -> Option<ProxyEndpoint> {
    let yaml_val: serde_yaml::Value = serde_yaml::from_str(yaml_content).ok()?;
    extract_configured_proxy_endpoint_from_yaml(&yaml_val)
}

/// Extract the configured proxy port from a parsed YAML value, if present.
/// Checks `mixed-port`, `port`, `socks-port` in order without defaulting.
#[must_use]
pub fn extract_configured_proxy_port_from_yaml(yaml_val: &serde_yaml::Value) -> Option<u16> {
    extract_configured_proxy_endpoint_from_yaml(yaml_val).map(|e| e.port)
}

/// Extract configured proxy port from raw YAML content string.
#[must_use]
pub fn extract_configured_proxy_port(yaml_content: &str) -> Option<u16> {
    let yaml_val: serde_yaml::Value = serde_yaml::from_str(yaml_content).ok()?;
    extract_configured_proxy_port_from_yaml(&yaml_val)
}

/// Parse the managed proxy endpoint from YAML config.
/// Checks `mixed-port`, `port`, `socks-port` in order (same logic as frontend),
/// keeping the scheme the matched listener speaks.
/// Supports both integer (`mixed-port: 7890`) and string (`mixed-port: "7890"`) formats.
/// Returns `None` when the configuration exposes no proxy endpoint: an unmanaged
/// default port must never be stored or advertised.
fn parse_proxy_endpoint(yaml_val: &serde_yaml::Value) -> Option<ProxyEndpoint> {
    extract_configured_proxy_endpoint_from_yaml(yaml_val)
}

fn validate_custom_args(custom_args: &[String]) -> Result<Vec<String>, String> {
    zephyr_kernel::mihomo::DESCRIPTOR
        .filter_custom_args(custom_args)
        .map_err(|e| match e {
            zephyr_kernel::LaunchError::BlockedArgument(flag) => {
                format!("reserved_core_arg: {flag}")
            }
            other => other.to_string(),
        })
}

/// Global user preferences to inject into runtime config.
/// Fields set to Some(...) override the YAML profile values;
/// None means "use whatever the YAML profile has".
/// `Some(0)` for port fields means "disabled"; `None` means "use YAML default".
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct GlobalPreferences {
    pub mode: Option<String>,
    pub tun_enabled: Option<bool>,
    pub mixed_port: Option<u16>,
    pub socks_port: Option<u16>,
    pub http_port: Option<u16>,
    pub ipv6: Option<bool>,
    pub allow_lan: Option<bool>,
    pub unified_delay: Option<bool>,
    pub webrtc_leak_protection: bool,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub node_federation: bool,
}

fn yaml_key(key: &str) -> serde_yaml::Value {
    serde_yaml::Value::String(key.to_owned())
}

fn yaml_number(number: u16) -> serde_yaml::Value {
    serde_yaml::Value::Number(serde_yaml::Number::from(number))
}

/// Sets `key` as mihomo reads it: a variant of the key with a local tag
/// (`!custom mixed-port`) goes first, or the file would carry both and the
/// port the app records could differ from the one the core takes.
fn insert_yaml(mapping: &mut serde_yaml::Mapping, key: &str, value: serde_yaml::Value) {
    zephyr_core::config::sanitizer::remove_keys_resolved(mapping, &[key]);
    mapping.insert(yaml_key(key), value);
}

/// Sets `key` unless the file sets it already, also with a local tag.
fn insert_default_yaml(
    mapping: &mut serde_yaml::Mapping,
    key: &str,
    value: impl FnOnce() -> serde_yaml::Value,
) {
    if zephyr_core::config::sanitizer::merged_mapping_get(mapping, key, 0).is_none() {
        mapping.insert(yaml_key(key), value());
    }
}

fn unwrap_yaml_tags(mut value: &serde_yaml::Value) -> &serde_yaml::Value {
    while let serde_yaml::Value::Tagged(tagged) = value {
        value = &tagged.value;
    }
    value
}

fn unwrap_yaml_tags_mut(mut value: &mut serde_yaml::Value) -> &mut serde_yaml::Value {
    while let serde_yaml::Value::Tagged(tagged) = value {
        value = &mut tagged.value;
    }
    value
}

fn drop_tagged_enable(tun_map: &mut serde_yaml::Mapping) {
    tun_map.retain(|key, _| unwrap_yaml_tags(key).as_str() != Some("enable"));
}

fn apply_tun_preference(mapping: &mut serde_yaml::Mapping, tun: bool) {
    for (k, v) in mapping.iter_mut() {
        // A tagged key (`!custom tun`) is the same entry to mihomo: adding a
        // plain `tun` beside it would be a duplicate the core refuses.
        if unwrap_yaml_tags(k).as_str() == Some("tun") {
            if let serde_yaml::Value::Mapping(tun_map) = unwrap_yaml_tags_mut(v) {
                drop_tagged_enable(tun_map);
                tun_map.insert(yaml_key("enable"), serde_yaml::Value::Bool(tun));
                return;
            }
            break;
        }
    }
    // A `tun` inherited through `<<` is copied whole before `enable` is set:
    // the explicit entry hides the inherited one, which would otherwise lose
    // its stack, mtu and routes.
    let inherited =
        crate::config_manager::merged_entry(&serde_yaml::Value::Mapping(mapping.clone()), "tun", 0)
            .and_then(|found| unwrap_yaml_tags(found).as_mapping().cloned());
    let mut tun_map = inherited.unwrap_or_default();
    drop_tagged_enable(&mut tun_map);
    tun_map.insert(yaml_key("enable"), serde_yaml::Value::Bool(tun));
    insert_yaml(mapping, "tun", serde_yaml::Value::Mapping(tun_map));
}

fn apply_global_preferences(
    yaml_val: &mut serde_yaml::Value,
    p: &GlobalPreferences,
    live_proxies: Option<&serde_json::Value>,
) {
    if let Some(mapping) = yaml_val.as_mapping_mut() {
        if let Some(mode) = &p.mode {
            // Validate mode against supported values
            if matches!(mode.as_str(), "rule" | "global" | "direct") {
                insert_yaml(mapping, "mode", serde_yaml::Value::String(mode.clone()));
            }
        }
        if let Some(tun) = p.tun_enabled {
            apply_tun_preference(mapping, tun);
        }
        if let Some(port) = p.mixed_port {
            insert_yaml(mapping, "mixed-port", yaml_number(port));
        }
        if let Some(port) = p.socks_port {
            insert_yaml(mapping, "socks-port", yaml_number(port));
        }
        if let Some(port) = p.http_port {
            insert_yaml(mapping, "port", yaml_number(port));
        }
        if let Some(ipv6) = p.ipv6 {
            insert_yaml(mapping, "ipv6", serde_yaml::Value::Bool(ipv6));
        }
        if let Some(allow_lan) = p.allow_lan {
            insert_yaml(mapping, "allow-lan", serde_yaml::Value::Bool(allow_lan));
        }
        if let Some(unified_delay) = p.unified_delay {
            insert_yaml(
                mapping,
                "unified-delay",
                serde_yaml::Value::Bool(unified_delay),
            );
        }
    }

    if p.webrtc_leak_protection {
        crate::runtime_dns::inject_webrtc_leak_protection_rules_with_live(yaml_val, live_proxies);
    }
}

#[must_use]
pub fn prepare_runtime_config(
    content: &str,
    secret: &str,
    prefs: Option<&GlobalPreferences>,
) -> Option<(String, u16, Option<ProxyEndpoint>)> {
    prepare_runtime_config_with_live_proxies(content, secret, prefs, None)
}

#[must_use]
pub fn prepare_runtime_config_with_live_proxies(
    content: &str,
    secret: &str,
    prefs: Option<&GlobalPreferences>,
    live_proxies: Option<&serde_json::Value>,
) -> Option<(String, u16, Option<ProxyEndpoint>)> {
    let (mut yaml_val, config_port) = project_runtime_policy(content, secret, prefs, live_proxies)?;

    // A diagnostic selector could generate demand without a user selection.
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    let paired = prefs.is_some_and(|p| p.node_federation)
        && crate::kernel::supervisor::federation::needs_helper(&yaml_val);
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    let paired = false;
    if !paired {
        crate::speed_test::inject_for_runtime(&mut yaml_val);
    }

    let proxy_endpoint = parse_proxy_endpoint(&yaml_val);
    let result = serde_yaml::to_string(&yaml_val).ok()?;
    Some((result, config_port, proxy_endpoint))
}

/// Project the same host policy for offline analysis and delivery, before
/// runtime-only diagnostic listener allocation or endpoint publication.
pub(crate) fn project_runtime_policy(
    content: &str,
    secret: &str,
    prefs: Option<&GlobalPreferences>,
    live_proxies: Option<&serde_json::Value>,
) -> Option<(serde_yaml::Value, u16)> {
    let mut yaml_val = serde_yaml::from_str::<serde_yaml::Value>(content).ok()?;
    if !yaml_val.is_mapping() {
        return None;
    }

    // Strip unauthenticated control surfaces before use: a profile
    // (subscription, manual save, or a legacy file migrated from the
    // old location) can carry `external-controller-unix`, which
    // mihomo would serve without the secret check. The TCP
    // `external-controller` and `secret` are managed below, so they
    // are intentionally left alone here.
    zephyr_core::config::sanitizer::remove_control_plane_keys(&mut yaml_val);

    // An explicit zero while updates are disabled is inert, but masks the
    // fresh process's post-provider marker. Use the bundled default in the
    // runtime copy only. Never schedule a previously invalid enabled job.
    if resolved_entry(&yaml_val, "geo-update-interval")
        .is_some_and(|v| unwrap_yaml_tags(v).as_i64() == Some(0))
        && resolved_entry(&yaml_val, "geo-auto-update")
            .is_none_or(|v| unwrap_yaml_tags(v).as_bool() == Some(false))
    {
        insert_yaml(yaml_val.as_mapping_mut()?, "geo-update-interval", 24.into());
    }

    let config_port = parse_external_controller_port(&yaml_val);
    if let Some(mapping) = yaml_val.as_mapping_mut() {
        insert_yaml(
            mapping,
            "external-controller",
            serde_yaml::Value::String(format!("127.0.0.1:{config_port}")),
        );
        insert_yaml(
            mapping,
            "secret",
            serde_yaml::Value::String(secret.to_owned()),
        );

        // Default unified-delay to true if missing
        insert_default_yaml(mapping, "unified-delay", || serde_yaml::Value::Bool(true));

        // Network performance defaults (Google Cloud TCP best practices)
        // Only inject when the profile doesn't already specify a value,
        // so user/subscription overrides are respected.

        // tcp-concurrent: attempt TCP connections to all resolved IPs
        // simultaneously and use the fastest one. Reduces handshake
        // latency especially when a proxy node has both IPv4 and IPv6.
        insert_default_yaml(mapping, "tcp-concurrent", || serde_yaml::Value::Bool(true));

        // keep-alive-interval: TCP keep-alive probe interval in seconds.
        // Prevents idle connections from being dropped by middleboxes
        // (NATs, firewalls), aligning with Google's recommendation to
        // maintain persistent connections and avoid slow-start after idle.
        insert_default_yaml(mapping, "keep-alive-interval", || yaml_number(30));

        // keep-alive-idle: maximum idle time (seconds) before TCP keep-alive
        // probes begin. Default is 15s which is too aggressive — connections
        // are probed and potentially closed after just 15s of inactivity.
        // Setting to 600 (10 minutes) keeps connections alive through typical
        // web browsing pauses, reducing TCP+TLS handshake round-trips.
        // (Google: persistent connections reduced TTFB from 230ms to 123ms)
        insert_default_yaml(mapping, "keep-alive-idle", || yaml_number(600));

        // profile.store-fake-ip: persist fake-ip mapping table to disk so
        // that on restart, previously resolved domains reuse the same fake-ip
        // address. This avoids DNS re-resolution and connection disruption,
        // aligning with Google's recommendation to minimize DNS queries
        // as a key latency contributor.
        use zephyr_core::config::sanitizer::{merged_mapping_get, merged_mapping_get_mut};
        let existing = merged_mapping_get_mut(mapping, "profile", 0)
            .and_then(serde_yaml::Value::as_mapping_mut);
        if let Some(profile) = existing {
            if merged_mapping_get(profile, "store-fake-ip", 0).is_none() {
                profile.insert(yaml_key("store-fake-ip"), serde_yaml::Value::Bool(true));
            }
        } else {
            let mut profile = serde_yaml::Mapping::new();
            profile.insert(yaml_key("store-fake-ip"), serde_yaml::Value::Bool(true));
            mapping.insert(yaml_key("profile"), serde_yaml::Value::Mapping(profile));
        }

        // find-process-mode: always match the originating process for
        // each connection. Required for accurate rule-based routing in
        // TUN mode and better connection visibility.
        // (Not a TCP optimization — improves routing accuracy)
        insert_default_yaml(mapping, "find-process-mode", || {
            serde_yaml::Value::String("always".to_owned())
        });
    }

    // Inject global user preferences (override YAML profile values)
    if let Some(p) = prefs {
        apply_global_preferences(&mut yaml_val, p, live_proxies);
    }

    Some((yaml_val, config_port))
}

/// The built-in minimal config, with the user's global preferences (ports, TUN, ...) applied
/// the same way as for a profile.
fn build_minimal_runtime_config_with_prefs(
    secret: &str,
    prefs: Option<&GlobalPreferences>,
) -> (String, u16, Option<ProxyEndpoint>) {
    let base = build_minimal_runtime_config(secret);
    prepare_runtime_config(&base.0, secret, prefs).unwrap_or(base)
}

pub(crate) fn build_minimal_runtime_config(secret: &str) -> (String, u16, Option<ProxyEndpoint>) {
    (
        format!(
            "mixed-port: {DEFAULT_MIXED_PORT}\nmode: rule\nlog-level: info\nunified-delay: true\ntcp-concurrent: true\nkeep-alive-interval: 30\nkeep-alive-idle: 600\nfind-process-mode: always\nprofile:\n  store-fake-ip: true\nexternal-controller: 127.0.0.1:9090\nsecret: {secret}\nproxies: []\nproxy-groups:\n  - name: GLOBAL\n    type: select\n    proxies:\n      - DIRECT\nrules:\n  - MATCH,DIRECT\n"
        ),
        DEFAULT_API_PORT,
        Some(ProxyEndpoint {
            port: DEFAULT_MIXED_PORT,
            scheme: ProxyScheme::Http,
        }),
    )
}

fn no_profiles(paths: &AppPaths) -> bool {
    fs::read_dir(&paths.profiles_dir).is_ok_and(|mut entries| {
        entries.all(|result| {
            result.is_ok_and(|entry| {
                let path = entry.path();
                path.extension().is_none_or(|ext| {
                    !ext.eq_ignore_ascii_case("yaml") && !ext.eq_ignore_ascii_case("yml")
                })
            })
        })
    })
}

struct StartupProfile {
    source: ProfileSource,
    file: zephyr_kernel_install::SourceFile,
}

fn select_runtime_config(
    paths: &AppPaths,
    preferred_name: &str,
    secret: &str,
    prefs: Option<&GlobalPreferences>,
    active: &dyn Fn() -> bool,
) -> Result<(Option<StartupProfile>, String, u16, Option<ProxyEndpoint>), String> {
    if !active() {
        return Err(CORE_START_SUPERSEDED.to_owned());
    }
    let (bytes, file) = match zephyr_kernel_install::SourceFile::read(
        &paths.profiles_dir,
        preferred_name,
        active,
    ) {
        Ok(input) => input,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && preferred_name == "config.yaml"
                && no_profiles(paths) =>
        {
            let (config, port, proxy) = build_minimal_runtime_config_with_prefs(secret, prefs);
            return Ok((None, config, port, proxy));
        }
        Err(_) => return Err("Selected profile is unavailable".to_owned()),
    };
    let stored = String::from_utf8(bytes).map_err(|_utf8| "Invalid selected profile")?;
    let original =
        super::crypto::decode_profile(stored).map_err(|_crypto| "Cannot read selected profile")?;
    let (config, port, proxy) =
        prepare_runtime_config(&original, secret, prefs).ok_or("Invalid selected profile")?;
    let source = ProfileSource {
        name: preferred_name.to_owned(),
        original,
    };
    Ok((Some(StartupProfile { source, file }), config, port, proxy))
}

pub fn get_core_exe_path(app: &AppHandle) -> Result<PathBuf, String> {
    find_core_exe(&ensure_app_storage(app)?.core_dir)
}

#[cfg(target_os = "linux")]
pub(crate) fn restore_protected_core(
    app: &AppHandle,
    current: impl Fn() -> bool,
) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    use tauri_plugin_dialog::{DialogExt as _, MessageDialogButtons};
    use zephyr_kernel_install::recovery::OrdinaryLaunch;

    let home = resolve_app_paths(app).map_err(Error::other)?.core_dir;
    let exe = find_core_exe(&home).map_err(Error::other)?;
    let bundled = get_bundled_dir(app).ok_or(ErrorKind::NotFound)?;
    let installed = OrdinaryLaunch::capture(&home, &exe)?;
    let _start = CORE_START_LOCK
        .try_lock()
        .map_err(|_busy| ErrorKind::WouldBlock)?;
    let idle = || {
        current()
            && app.state::<CoreState>().0.try_lock().is_ok_and(|core| {
                core.process().is_none() && core.run_ref().is_none() && core.started_at().is_none()
            })
    };
    if !idle() || crate::kernel::supervisor::linux::occupied(&exe, &home, None)? {
        return Err(ErrorKind::WouldBlock.into());
    }
    installed.restore_pinned(&home, &exe, &bundled, |candidate| {
        let accepted = app.dialog().message(
            "Protected TUN needs the Mihomo build bundled with Zephyr. Restore it offline and authorize its network capabilities? This may downgrade Mihomo. The current executable will be kept in core/before-protected-tun-*/."
        ).title("Zephyr").buttons(MessageDialogButtons::OkCancel).blocking_show();
        if !accepted || !idle() {
            return Err(ErrorKind::Interrupted.into());
        }
        OrdinaryLaunch::check_pinned(candidate.parent().ok_or(ErrorKind::InvalidInput)?, candidate)?;
        let status = Command::new("/usr/bin/pkexec")
            .args(["/usr/sbin/setcap", "cap_net_admin,cap_net_bind_service+ep"])
            .arg(candidate)
            .status()?;
        if !status.success() || !crate::kernel::guard::needs_inspector(candidate) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }, idle)
}

#[cfg(target_os = "linux")]
pub(crate) fn check_protected_core(app: &AppHandle) -> Result<(), &'static str> {
    const REQUIRED: &str = "Protected TUN requires the Mihomo build shipped with Zephyr.";
    let home = resolve_app_paths(app).map_err(|_paths| REQUIRED)?.core_dir;
    let exe = find_core_exe(&home).map_err(|_missing| REQUIRED)?;
    zephyr_kernel_install::recovery::OrdinaryLaunch::check_pinned(&home, &exe)
        .map_err(|_pin| REQUIRED)
}

/// The installed core binary in `core_dir` (or its legacy name).
fn find_core_exe(core_dir: &Path) -> Result<PathBuf, String> {
    // Current name first, then legacy names (`mihomo` / `mihomo.exe`) for
    // installations that predate the rename.
    let names =
        zephyr_kernel::mihomo::DESCRIPTOR.binary_names_for(zephyr_kernel::Platform::current());
    if let Some(path) = names
        .iter()
        .map(|name| core_dir.join(name))
        .find(|path| path.exists())
    {
        return Ok(path);
    }
    let binary_name = core_binary_name();
    let legacy_names = names.get(1..).unwrap_or_default().join(", ");
    Err(format!(
        "Could not find {binary_name} (or legacy {legacy_names}) in app data core directory"
    ))
}

/// The executable path that identifies this app's managed core for root-process
/// scans and privileged cleanup.
///
/// Prefers the executable recorded when the root core was started (the binary
/// may since have been replaced), then the installed binary, and finally the
/// path the binary is installed to even when the file is currently missing:
/// a running process keeps reporting that path, and the privileged script
/// derives the core directory from it to verify legacy launches. Only an
/// unresolvable app data directory yields `None`, and the app cannot start
/// without one.
#[must_use]
pub fn managed_core_exe_path(app: &AppHandle) -> Option<PathBuf> {
    // `resolve_app_paths`, not `ensure_app_storage`: this runs several times per
    // start/stop, and a failing legacy-asset migration there would yield `None`
    // and make the root-core cleanup paths skip the managed core.
    super::tun_manager::last_root_core_exe().or_else(|| {
        let core_dir = resolve_app_paths(app).ok()?.core_dir;
        Some(find_core_exe(&core_dir).unwrap_or_else(|_| core_dir.join(core_binary_name())))
    })
}

pub(crate) fn generate_secret() -> String {
    rand::rng()
        .sample_iter(rand::distr::Alphanumeric)
        .take(32)
        .map(char::from)
        .collect()
}

/// Wait for a TCP port to become free (macOS only).
///
/// After killing a process, the OS may keep the port occupied for a short period.
/// This function polls until the port can be bound or the retry limit is reached.
#[cfg(target_os = "macos")]
async fn wait_for_port_free(port: u16) {
    for i in 0..PORT_WAIT_MAX_RETRIES {
        if std::net::TcpListener::bind(format!("127.0.0.1:{port}")).is_ok() {
            emit_info!(
                Core,
                CORE_START_FAILED,
                "port {port} confirmed free after {}ms",
                i * PORT_WAIT_INTERVAL_MS
            );
            break;
        }
        if i == PORT_WAIT_MAX_RETRIES - 1 {
            emit_warn!(
                Core,
                CORE_START_FAILED,
                "port {port} still occupied after {}ms, proceeding anyway",
                PORT_WAIT_MAX_RETRIES * PORT_WAIT_INTERVAL_MS
            );
        } else {
            emit_info!(
                Core,
                CORE_START_FAILED,
                "waiting for port {port}... {}ms",
                (i + 1) * PORT_WAIT_INTERVAL_MS
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(PORT_WAIT_INTERVAL_MS)).await;
    }
}

/// Maximum number of previous ephemeral core logs kept inside `logs/core/runtime/`
/// before creating a new one during the same app session.
const MAX_RETAINED_RUNTIME_CORE_LOGS: usize = 4;

/// Dedicated directory for ephemeral core logs when persistent core logging
/// (`log_core_enabled`) is disabled. Keeping them under `app_data_dir` instead
/// of the OS temp directory (`%TEMP%`) protects live logs from Windows Storage
/// Sense and Disk Cleanup while keeping them isolated from `logs/core/YYYY-MM-DD.log`.
#[must_use]
#[cfg(test)]
pub(crate) fn runtime_core_logs_dir(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("logs").join("core").join("runtime")
}

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Parse the owning PID after the bundled adapter's log prefix. Current
/// names carry a sequence number before the role. Legacy names omit it.
/// Reject unrelated files and signed numeric spellings, including +0.
#[must_use]
pub(crate) fn parse_runtime_log_pid(filename: &str) -> Option<u32> {
    let body = filename
        .strip_prefix(zephyr_kernel::mihomo::DESCRIPTOR.log_prefix)?
        .strip_suffix(".log")?;
    let mut parts = body.split('-');
    let pid_part = parts.next()?;
    if !is_ascii_digits(pid_part) {
        return None;
    }
    let pid = pid_part.parse::<u32>().ok()?;
    if pid == 0 {
        return None;
    }
    let timestamp_part = parts.next()?;
    if !is_ascii_digits(timestamp_part) {
        return None;
    }
    let _timestamp_ms = timestamp_part.parse::<u128>().ok()?;
    let third = parts.next()?;
    let suffix = match parts.next() {
        Some(fourth) => {
            // Current 4-part format: third segment is the numeric sequence counter.
            if !is_ascii_digits(third) {
                return None;
            }
            let _seq = third.parse::<u64>().ok()?;
            if parts.next().is_some() {
                return None;
            }
            if fourth == "service" {
                return Some(pid);
            }
            fourth
        }
        None => third,
    };
    matches!(suffix, "run" | "retry").then_some(pid)
}

/// Best-effort liveness check for a process ID so runtime log cleanup and
/// pruning never unlink a log file still actively written by another live
/// Zephyr instance (e.g. a shared portable directory on Unix or a surviving
/// predecessor process during elevation).
#[must_use]
pub(crate) fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }

    #[cfg(unix)]
    {
        let Ok(pid_t) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // SAFETY: `kill(pid, 0)` sends no signal and only checks process existence/permission.
        if unsafe { libc::kill(pid_t, 0) } == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Foundation::{
            CloseHandle, GetLastError, SetLastError, ERROR_ACCESS_DENIED, FALSE,
            INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
        };
        use windows_sys::Win32::System::Threading::{
            OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SYNCHRONIZE,
        };

        // SAFETY: Clears thread-local last error before `OpenProcess`.
        unsafe { SetLastError(0) };
        // SAFETY: Read-only process handle query.
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                FALSE,
                pid,
            )
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            // SAFETY: Reads last error set by `OpenProcess`.
            return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
        }
        // SAFETY: `handle` has `PROCESS_SYNCHRONIZE`; 0 ms wait is non-blocking.
        let status = unsafe { WaitForSingleObject(handle, 0) };
        // SAFETY: Closes the owned handle returned by `OpenProcess`.
        unsafe { CloseHandle(handle) };
        status == WAIT_TIMEOUT
    }

    #[cfg(not(any(unix, target_os = "windows")))]
    {
        false
    }
}

/// Whether a Windows NTFS reparse tag represents a name-surrogate redirection
/// (symlinks `0xA000_000C`, junctions / mount points `0xA000_0003`, etc.).
///
/// Per Microsoft `[MS-FSCC]` section 2.1.2.1 (`IsReparseTagNameSurrogate`),
/// bit 29 (`0x2000_0000`) distinguishes path-redirecting reparse points from
/// non-redirecting metadata tags such as `OneDrive` / Cloud Files placeholders
/// (`0x9000_001A` and related `IO_REPARSE_TAG_CLOUD*` tags).
#[cfg(any(target_os = "windows", test))]
pub(crate) const fn is_name_surrogate_reparse_tag(reparse_tag: u32) -> bool {
    (reparse_tag & 0x2000_0000) != 0
}

#[cfg(target_os = "windows")]
fn query_windows_path_reparse_tag(path: &Path) -> Option<u32> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW};

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    // `FindFirstFileW` rejects trailing path separators on non-root directories.
    while wide.len() > 1
        && matches!(wide.last().copied(), Some(0x005C | 0x002F))
        && wide.get(wide.len() - 2).copied() != Some(u16::from(b':'))
    {
        wide.pop();
    }
    wide.push(0);

    // SAFETY: `WIN32_FIND_DATAW` is a plain Win32 POD struct where all-zero bytes are valid.
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    // SAFETY: `wide` is NUL-terminated UTF-16 and `data` is a valid out-parameter.
    let handle = unsafe { FindFirstFileW(wide.as_ptr(), &raw mut data) };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: `handle` was returned by `FindFirstFileW` and is valid.
    unsafe { FindClose(handle) };
    Some(data.dwReserved0)
}

#[cfg(target_os = "windows")]
fn is_redirecting_path(path: &Path, meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    if meta.file_type().is_symlink() {
        return true;
    }
    if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) == 0 {
        return false;
    }
    // Only reject name-surrogate reparse points (symlinks/junctions); allow
    // non-redirecting cloud placeholders (OneDrive/iCloud) in portable folders.
    // Fail closed if the tag cannot be queried.
    query_windows_path_reparse_tag(path).is_none_or(is_name_surrogate_reparse_tag)
}

#[cfg(not(target_os = "windows"))]
fn is_redirecting_path(_path: &Path, meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

#[cfg(target_os = "windows")]
fn is_redirecting_file_handle(file: &std::fs::File, meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{
        FileAttributeTagInfo, GetFileInformationByHandleEx, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_ATTRIBUTE_TAG_INFO,
    };

    if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) == 0 {
        return false;
    }
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    let info_size = u32::try_from(std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>()).unwrap_or(0);
    // SAFETY: `file` is a valid open handle and `info` matches `FileAttributeTagInfo`.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            info_size,
        )
    };
    if ok == 0 {
        return true;
    }
    is_name_surrogate_reparse_tag(info.ReparseTag)
}

/// Resolve a nested subdirectory strictly beneath `app_data_dir`, rejecting any
/// symlink, junction, or redirecting reparse-point component *beneath* the
/// canonicalized application data directory that could redirect writes or
/// cleanup outside it.
///
/// The `app_data_dir` root itself may be a user- or OS-configured symlink or
/// junction (for example, relocating app data to another volume); it is
/// canonicalized as the trusted base before each child segment is verified.
pub(crate) fn resolve_safe_logs_subdir(
    app_data_dir: &Path,
    segments: &[&str],
    create: bool,
) -> Option<PathBuf> {
    let canon_base = std::fs::canonicalize(app_data_dir).ok()?;
    let base_meta = std::fs::metadata(&canon_base).ok()?;
    if !base_meta.is_dir() {
        return None;
    }
    let mut current = canon_base.clone();
    for segment in segments {
        current.push(segment);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) => {
                if is_redirecting_path(&current, &meta) || !meta.is_dir() {
                    return None;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !create {
                    return None;
                }
                std::fs::create_dir(&current).ok()?;
                let meta = std::fs::symlink_metadata(&current).ok()?;
                if is_redirecting_path(&current, &meta) || !meta.is_dir() {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
    let canon_dir = std::fs::canonicalize(&current).ok()?;
    if !canon_dir.starts_with(&canon_base) {
        return None;
    }
    Some(canon_dir)
}

fn resolve_safe_runtime_dir(app_data_dir: &Path, create: bool) -> Option<PathBuf> {
    resolve_safe_logs_subdir(app_data_dir, &["logs", "core", "runtime"], create)
}

fn cleanup_stale_runtime_core_logs_in_dir(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(std::ffi::OsStr::to_str) else {
            continue;
        };
        let Some(owner_pid) = parse_runtime_log_pid(name) else {
            continue;
        };
        if is_pid_alive(owner_pid) {
            continue;
        }
        if std::fs::symlink_metadata(&path)
            .is_ok_and(|m| !is_redirecting_path(&path, &m) && m.is_file())
        {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Remove stale ephemeral core logs from previous sessions under `logs/core/runtime/`
/// (and any legacy/fallback files left in the OS temp directory).
///
/// Skips symlink/junction directories or entries and skips files owned by
/// the current PID or any other live process so cleanup cannot traverse outside
/// app data, race with an early `start_core`, or unlink a live sibling's log.
/// On Windows, active files opened without `FILE_SHARE_DELETE` are also protected
/// by the OS.
pub fn cleanup_stale_runtime_core_logs(app_data_dir: &Path) {
    cleanup_stale_runtime_core_logs_with_fallback(app_data_dir, &std::env::temp_dir());
}

pub(crate) fn cleanup_stale_runtime_core_logs_with_fallback(
    app_data_dir: &Path,
    fallback_dir: &Path,
) {
    if let Some(safe_runtime_dir) = resolve_safe_runtime_dir(app_data_dir, false) {
        cleanup_stale_runtime_core_logs_in_dir(&safe_runtime_dir);
    }
    // Check fallback_dir itself (without rejecting OS-managed ancestor symlinks
    // like macOS /var -> /private/var) before unlinking stale logs inside it.
    if std::fs::symlink_metadata(fallback_dir)
        .is_ok_and(|m| !is_redirecting_path(fallback_dir, &m) && m.is_dir())
    {
        cleanup_stale_runtime_core_logs_in_dir(fallback_dir);
    }
}

/// Keep at most `keep_newest` ephemeral runtime log files in `dir`,
/// skipping symlinks/junctions and files owned by other live processes,
/// and removing the oldest remaining ones best-effort.
fn prune_runtime_core_logs(dir: &Path, keep_newest: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let current_pid = std::process::id();
    let mut files: Vec<(std::time::SystemTime, String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = path
                .file_name()
                .and_then(std::ffi::OsStr::to_str)?
                .to_owned();
            let owner_pid = parse_runtime_log_pid(&name)?;
            // Never unlink a runtime log owned by a different live process.
            if owner_pid != current_pid && is_pid_alive(owner_pid) {
                return None;
            }
            let meta = std::fs::symlink_metadata(&path).ok()?;
            if is_redirecting_path(&path, &meta) || !meta.is_file() {
                return None;
            }
            let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            Some((modified, name, path))
        })
        .collect();
    if files.len() <= keep_newest {
        return;
    }
    // Sort newest first; break timestamp ties deterministically by filename.
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, _, stale_path) in files.into_iter().skip(keep_newest) {
        let _ = std::fs::remove_file(stale_path);
    }
}

/// Open a core log file for append redirection.
///
/// Rejects symlinks and redirecting reparse points (while preserving usable
/// Windows cloud placeholders) and, on Windows, restricts sharing to
/// `FILE_SHARE_READ | FILE_SHARE_WRITE` (omitting Rust's default
/// `FILE_SHARE_DELETE`) so Windows Storage Sense and external cleaners cannot
/// unlink the file while the bundled process is writing to it, while
/// `read_core_log` and `export_logs` can still read it concurrently.
pub(crate) fn open_log_file_for_append(log_path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    open_log_file(log_path, options)
}

/// Apply the same redirect and handle checks to historical logs as to writers.
pub(super) fn open_log_file_for_read(log_path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    open_log_file(log_path, options)
}

fn open_log_file(
    log_path: &Path,
    mut options: std::fs::OpenOptions,
) -> std::io::Result<std::fs::File> {
    let existing_meta = std::fs::symlink_metadata(log_path).ok();
    if existing_meta
        .as_ref()
        .is_some_and(|m| is_redirecting_path(log_path, m) || !m.is_file())
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Refusing to open symlink, reparse point, or non-regular file as core log",
        ));
    }

    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt as _;
    #[cfg(target_os = "windows")]
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    #[cfg(target_os = "windows")]
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };

    #[cfg(unix)]
    {
        options.mode(0o600);
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(target_os = "windows")]
    {
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
        // Do not pass `FILE_FLAG_OPEN_REPARSE_POINT` for already-verified
        // non-redirecting cloud placeholders so the cloud filter driver can
        // hydrate and append normally.
        let is_cloud_placeholder = existing_meta
            .as_ref()
            .is_some_and(|m| (m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0);
        if !is_cloud_placeholder {
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
    }

    let file = options.open(log_path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.nlink() != 1 {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the file owns a live handle and info has the expected layout.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) } == 0
            || info.nNumberOfLinks != 1
            || is_redirecting_file_handle(&file, &meta)
        {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
    }
    Ok(file)
}

/// Exclusively create a fresh ephemeral core log file (`create_new(true)`) so
/// pre-existing files or symlinks cannot be overwritten or followed.
fn open_ephemeral_log_file_exclusive(log_path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt as _;
    #[cfg(target_os = "windows")]
    use std::os::windows::fs::OpenOptionsExt as _;
    #[cfg(target_os = "windows")]
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    #[cfg(target_os = "windows")]
    options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);

    options.open(log_path)
}

/// Choose and open the log file for one start attempt.
///
/// Returns `Some((file, path))` only when a file handle was genuinely opened,
/// so the log viewer never receives a non-existent path. When persistent core
/// logging is disabled, prefers a verified non-redirected `logs/core/runtime/`
/// directory and falls back to the OS temp directory (with PID-aware pruning)
/// if runtime directory validation or file creation fails.
pub(crate) fn open_core_log_for_start(
    app_data_dir: &Path,
    log_suffix: &str,
) -> Option<(std::fs::File, PathBuf)> {
    open_core_log_for_start_with_fallback(
        app_data_dir,
        &std::env::temp_dir(),
        log_suffix,
        super::LOG_CORE_ENABLED.load(std::sync::atomic::Ordering::Relaxed),
    )
}

pub(crate) fn open_core_log_for_start_with_fallback(
    app_data_dir: &Path,
    fallback_dir: &Path,
    log_suffix: &str,
    persistent_enabled: bool,
) -> Option<(std::fs::File, PathBuf)> {
    if persistent_enabled {
        if let Some(path) = persistent_core_log_path(app_data_dir) {
            match open_log_file_for_append(&path) {
                Ok(file) => return Some((file, path)),
                Err(e) => {
                    emit_warn!(
                        Core,
                        CORE_LOG_ROTATION_FAILED,
                        "Failed to open persistent core log {path:?}: {e}; falling back to ephemeral runtime log"
                    );
                }
            }
        } else {
            emit_warn!(
                Core,
                CORE_LOG_ROTATION_FAILED,
                "Persistent core log directory is unavailable or redirected; falling back to ephemeral runtime log"
            );
        }
    }

    static LOG_FILE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = LOG_FILE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let filename = format!(
        "{}{}-{}-{}-{}.log",
        zephyr_kernel::mihomo::DESCRIPTOR.log_prefix,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0),
        seq,
        log_suffix,
    );
    if let Some(safe_runtime_dir) = resolve_safe_runtime_dir(app_data_dir, true) {
        prune_runtime_core_logs(&safe_runtime_dir, MAX_RETAINED_RUNTIME_CORE_LOGS);
        let runtime_path = safe_runtime_dir.join(&filename);
        if let Ok(file) = open_ephemeral_log_file_exclusive(&runtime_path) {
            return Some((file, runtime_path));
        }
    }

    if !std::fs::symlink_metadata(fallback_dir)
        .is_ok_and(|m| !is_redirecting_path(fallback_dir, &m) && m.is_dir())
    {
        emit_warn!(
            Core,
            CORE_LOG_ROTATION_FAILED,
            "Fallback core log directory ({fallback_dir:?}) is unavailable or redirected"
        );
        return None;
    }
    prune_runtime_core_logs(fallback_dir, MAX_RETAINED_RUNTIME_CORE_LOGS);
    let fallback_path = fallback_dir.join(&filename);
    match open_ephemeral_log_file_exclusive(&fallback_path) {
        Ok(file) => Some((file, fallback_path)),
        Err(e) => {
            emit_warn!(
                Core,
                CORE_LOG_ROTATION_FAILED,
                "Failed to open ephemeral core log in runtime dir or fallback dir ({fallback_path:?}): {e}"
            );
            None
        }
    }
}

/// Dated (and size-rotated) log path under `logs/core` when persistent core
/// logging is enabled. Blocking file calls; keep off async workers.
fn persistent_core_log_path(app_data_dir: &Path) -> Option<PathBuf> {
    let logs_dir = resolve_safe_logs_subdir(app_data_dir, &["logs", "core"], true)?;
    let date = chrono::Local::now().format("%Y-%m-%d").to_string();
    let base_path = logs_dir.join(format!("{date}.log"));
    let max_bytes =
        super::LOG_MAX_FILE_MB.load(std::sync::atomic::Ordering::Relaxed) as u64 * 1024 * 1024;
    let chosen = match std::fs::symlink_metadata(&base_path) {
        Ok(meta) if !is_redirecting_path(&base_path, &meta) && meta.len() >= max_bytes => {
            #[allow(clippy::redundant_clone)]
            let mut seq_path = base_path.clone();
            for seq in 2..100 {
                seq_path = logs_dir.join(format!("{date}-{seq}.log"));
                match std::fs::symlink_metadata(&seq_path) {
                    Ok(m) => {
                        if !is_redirecting_path(&seq_path, &m) && m.len() < max_bytes {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        break;
                    }
                    Err(e) => {
                        emit_warn!(
                            Core,
                            CORE_LOG_ROTATION_FAILED,
                            "Failed to read metadata for {seq_path:?}: {e}"
                        );
                    }
                }
            }
            seq_path
        }
        _ => base_path,
    };
    Some(chosen)
}

/// Windows: put a core that was just spawned into the Job Object with
/// `KILL_ON_JOB_CLOSE`, so that it is terminated if the Tauri process dies (even
/// from Task Manager), the Windows equivalent of Linux `PR_SET_PDEATHSIG`. This
/// happens before anything waits on the core: an app that quits during the
/// startup checks ends it with the Job, as it is not tracked yet.
#[cfg(target_os = "windows")]
pub(crate) fn assign_core_to_job(child: &std::process::Child) {
    use std::os::windows::io::AsRawHandle as _;
    if !win_job::assign_to_job(child.as_raw_handle() as _) {
        emit_warn!(
            Core,
            CORE_START_FAILED,
            "Failed to assign mihomo to Job Object (auto-kill on exit disabled)"
        );
    }
}

async fn retry_spawn_after_cache_lock(
    retry_cmd: Command,
    output: output::Capture,
    retry_log_path: Option<PathBuf>,
    attempted_log: &mut Option<PathBuf>,
    pool: Option<&zephyr_kernel_install::BundledPool>,
) -> Result<(ManagedChild, Option<PathBuf>, output::Capture), String> {
    let retry_child = Supervisor::spawn_bundled(retry_cmd, pool)
        .map_err(|e| format!("Failed to spawn mihomo on retry: {e}"))?;
    // Only replace `attempted_log` when the retry actually opened a log;
    // otherwise keep the first attempt's existing diagnostic log path.
    if retry_log_path.is_some() {
        attempted_log.clone_from(&retry_log_path);
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    match retry_child.try_wait() {
        Ok(None) => Ok((retry_child, retry_log_path, output)),
        Ok(Some(retry_status)) => {
            let class = output.finish().await;
            Err(format!(
                "mihomo retry also failed: {retry_status:?} ({class:?})"
            ))
        }
        Err(e) => Err(format!("retry try_wait error: {e}")),
    }
}

/// Spawn mihomo, detect immediate exit, and retry on cache lock issues.
///
/// The exit classifier follows the process that supplied its output.
/// `attempted_log` always holds the log of the latest attempt, so a failed start
/// can still point the log viewer at the output of the run that failed.
async fn spawn_with_cache_retry(
    exe_path: &Path,
    safe_custom_args: &[String],
    core_dir: &Path,
    app_data_dir: &Path,
    attempted_log: &mut Option<PathBuf>,
    pool: Option<&zephyr_kernel_install::BundledPool>,
    #[cfg(target_os = "linux")] allow_file_caps: bool,
) -> Result<(ManagedChild, Option<PathBuf>, output::Capture), String> {
    let kernel = Kernel::default();
    let spec = kernel
        .launch(
            &kernel.paths(exe_path, core_dir),
            LaunchMode::Run,
            safe_custom_args,
        )
        .map_err(|error| error.to_string())?;
    let spawn_cmd = || crate::kernel::launch::command(&spec);
    // Picking the log file stats and creates files: do it, and open the file
    // for the command's output, on the blocking pool.
    let attach_log = |mut cmd: Command, log_suffix: &'static str| {
        #[cfg(target_os = "linux")]
        if !allow_file_caps {
            crate::kernel::supervisor::linux::unprivileged(&mut cmd);
        }
        let data_dir = app_data_dir.to_path_buf();
        async move {
            tokio::task::spawn_blocking(move || {
                let (log_file, log_path) = match open_core_log_for_start(&data_dir, log_suffix) {
                    Some((file, path)) => (Some(file), Some(path)),
                    None => (None, None),
                };
                let capture = output::Capture::attach(&mut cmd, log_file);
                (cmd, log_path, capture)
            })
            .await
            .map_err(|e| format!("Failed to prepare mihomo log: {e}"))
        }
    };

    let (cmd, log_path, capture) = attach_log(spawn_cmd(), "run").await?;
    attempted_log.clone_from(&log_path);

    let child =
        Supervisor::spawn_bundled(cmd, pool).map_err(|e| format!("Failed to spawn mihomo: {e}"))?;

    // Check if process exits immediately
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    match child.try_wait() {
        Ok(Some(status)) => {
            let class = capture.finish().await;
            if class != zephyr_kernel::ExitClass::CacheLocked {
                return Err(format!("mihomo exited immediately: {status:?} ({class:?})"));
            }
            emit_warn!(
                Core,
                CORE_CACHE_LOCKED,
                "Checking kernel cache before retrying startup"
            );
            let home = core_dir.to_path_buf();
            tokio::task::spawn_blocking(move || {
                for cache in kernel.descriptor().cache_files {
                    crate::kernel::supervisor::check_cache_idle(&home.join(cache))?;
                }
                Ok::<_, std::io::Error>(())
            })
            .await
            .map_err(|e| format!("Failed to inspect kernel cache: {e}"))?
            .map_err(|e| format!("Kernel cache unavailable for retry: {e}"))?;

            let (retry_cmd, retry_log_path, retry_capture) =
                attach_log(spawn_cmd(), "retry").await?;
            retry_spawn_after_cache_lock(
                retry_cmd,
                retry_capture,
                retry_log_path,
                attempted_log,
                pool,
            )
            .await
        }
        Ok(None) => Ok((child, log_path, capture)),
        Err(e) => Err(format!("try_wait error: {e}")),
    }
}

/// Probe the launch handle before publishing this process. An unrelated
/// service that won the port race must never receive the new credential.
async fn authenticated_health_check(
    child: &ManagedChild,
    port: u16,
    secret: &str,
    proxy: Option<ProxyEndpoint>,
) -> Result<(), String> {
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let _ = (child, port, secret, proxy);
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        let mut interval = std::time::Duration::from_millis(HEALTH_CHECK_INITIAL_INTERVAL_MS);
        let max_interval = std::time::Duration::from_millis(HEALTH_CHECK_MAX_INTERVAL_MS);

        for _ in 0..HEALTH_CHECK_MAX_RETRIES {
            let timeout = std::time::Duration::from_millis(500);
            let healthy =
                crate::kernel::control::ready::child_health(child, port, secret, proxy, timeout)
                    .await;
            if healthy {
                return Ok(());
            }
            tokio::time::sleep(interval).await;
            interval = (interval * 2).min(max_interval);
        }
    }
    Err(
        "Core started but authenticated health check failed. Check the logs for details."
            .to_owned(),
    )
}

/// Keep the authorized executable and original receipt throughout startup.
/// A slow controller can retry. A different process ends this operation.
#[cfg(target_os = "macos")]
async fn privileged_health_check(
    exe: &std::path::Path,
    expected: Option<crate::kernel::supervisor::OwnedPid>,
    port: u16,
    secret: &str,
) -> Result<(), String> {
    use super::tun_manager::managed_root;
    use std::time::Duration;
    let mut interval = Duration::from_millis(HEALTH_CHECK_INITIAL_INTERVAL_MS);
    let max_interval = Duration::from_millis(HEALTH_CHECK_MAX_INTERVAL_MS);
    for _ in 0..HEALTH_CHECK_MAX_RETRIES {
        if expected.is_none() || managed_root(exe).await.as_ref() != Ok(&expected) {
            break;
        }
        let healthy = crate::kernel::control::ready::root_health(
            expected,
            port,
            secret,
            Duration::from_millis(500),
        )
        .await;
        if managed_root(exe).await.as_ref() != Ok(&expected) {
            break;
        }
        if healthy {
            return Ok(());
        }
        tokio::time::sleep(interval).await;
        interval = (interval * 2).min(max_interval);
    }
    Err("Cannot verify the privileged controller for this launch".to_owned())
}

async fn confirm_started_listener(app: &AppHandle, listener: crate::speed_test::DiagnosticRoute) {
    let expected = started_listener_identity(app);
    let app_for_listener = app.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if let Some((port, secret, instance)) = expected {
            let _ = crate::speed_test::confirm_listener(
                &app_for_listener,
                listener,
                port,
                &secret,
                instance,
            );
        }
    })
    .await;
}

fn started_listener_identity(app: &AppHandle) -> Option<(u16, String, Option<std::time::Instant>)> {
    let state = app.state::<CoreState>();
    let core = crate::backend_event::lock_best_effort(&state.0);
    Some((
        core.last_port()?,
        core.last_secret().to_owned(),
        core.started_at(),
    ))
}

/// How long after a core start the page's recovery rebuild may take to begin.
const EXTERNAL_REBUILD_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Notify the network coordinator that a fresh core instance was started.
/// The new process has no rules applied, so the coordinator's `applied_state`
/// is now stale and must be re-evaluated.
///
/// `Manual` is the only reason that clears `applied_state` — it must not be
/// silently dropped by a full channel. Bound the wait with a 5s timeout so
/// a stalled coordinator actor cannot block core startup.
async fn notify_core_started(app: &AppHandle) {
    if let Some(coordinator) =
        app.try_state::<crate::network_coordinator::NetworkCoordinatorHandle>()
    {
        if coordinator.is_shutdown() {
            return;
        }
        // With the window open, the page's restart recovery rebuilds Prism and
        // reloads the core right after this start. The coordinator waits for
        // that rebuild instead of reloading the same rules again on its own
        // (which also replaced the config under the recovery's DNS restore).
        if app.get_webview_window("main").is_some() {
            crate::network_coordinator::coordinator::expect_external_apply(EXTERNAL_REBUILD_GRACE);
        }
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            coordinator.notify(crate::network_coordinator::NetworkChangeReason::Manual),
        )
        .await;
        if !matches!(result, Ok(Ok(()))) && !coordinator.is_shutdown() {
            // The Manual event was dropped (timeout or closed channel) —
            // invalidate applied_state directly and reset the retry counters
            // so the next polling tick is not suppressed by the
            // MAX_CONSECUTIVE_FAILURES cap.
            coordinator.invalidate_applied_state();
            coordinator.reset_retry_counters();
            emit_warn!(
                System,
                SYS_NETWORK_COORDINATOR_ERROR,
                "Network coordinator Manual notify failed (timeout or channel closed) — \
                 applied_state invalidated; will reconcile on next poll"
            );
        }
    }
}

/// Repaint the tray icon now that a core start has succeeded.
///
/// A start that replaces a running core goes through `stop_core_inner`,
/// which paints the idle icon once the old core is gone. Nothing else
/// on the backend's start path repaints it afterwards, and in
/// lightweight mode there is no frontend sync to do it either, so a
/// backend-driven restart (for example the resume-from-sleep health
/// restart) would leave the idle icon up while the new core already
/// runs the system proxy or TUN. The status lookup behind the refresh
/// can shell out, so it runs on a blocking task, not the async worker.
async fn refresh_tray_icon_after_start(app: &AppHandle) {
    let app_icon = app.clone();
    let _ = tokio::task::spawn_blocking(move || crate::tray::refresh_tray_icon(&app_icon)).await;
}

#[allow(clippy::too_many_arguments)]
fn store_child_in_core_state(
    state: &CoreState,
    child: ManagedChild,
    resolved_secret: String,
    active_config_name: Option<String>,
    safe_custom_args: Vec<String>,
    port: u16,
    proxy_endpoint: Option<ProxyEndpoint>,
    log_path: Option<&std::path::Path>,
    capture: output::Capture,
    started_at: std::time::Instant,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))] bridge: Option<
        crate::kernel::supervisor::federation::PreparedBridge,
    >,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))] route: &mut Option<
        crate::speed_test::DiagnosticRoute,
    >,
) -> Result<(), (ManagedChild, String)> {
    let mut lock = match lock_critical(&state.0, BackendModule::Core, codes::CORE_LOCK_FAILED) {
        Ok(guard) => guard,
        Err(e) => return Err((child, e)),
    };
    if lock.extension_session().is_some() {
        return Err((
            child,
            "Extension kernel already owns the session".to_owned(),
        ));
    }
    // Publish the paired delivery and its authenticated child together.
    let Some(instance) = lock.instance_revision().checked_add(1) else {
        return Err((child, "Kernel instance revision exhausted".to_owned()));
    };
    let owner = ProcessOwner::primary(instance);
    Supervisor::publish(&child, owner, Kernel::default(), capture);
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    let paired = if let Some(plan) = bridge {
        let Some(applied) = route.take().and_then(|candidate| {
            if candidate.listener.is_some() || candidate.group_owned {
                return None;
            }
            let applied = crate::kernel::state::AppliedConfig {
                run: crate::kernel::state::RunRef::new(
                    instance,
                    crate::config_manager::next_reload_revision(),
                ),
                text: std::sync::Arc::new(candidate.confirmed_config?),
                tun_patch: None,
                dns: candidate.dns,
                report: candidate.report,
            };
            child.update_run(applied.run);
            plan.publish(Supervisor::installed().ok()?, &child, &applied)?;
            Some(applied)
        }) else {
            return Err((child, "Node federation admission failed".to_owned()));
        };
        Some(applied)
    } else {
        None
    };
    lock.set_last_secret(resolved_secret);
    lock.set_last_config_path(active_config_name);
    lock.set_last_custom_args(Some(safe_custom_args));
    lock.set_last_port(Some(port));
    // `None` means the active configuration exposes no managed proxy endpoint;
    // storing an unmanaged default would point the OS proxy at a dead port.
    lock.set_last_proxy_endpoint(proxy_endpoint);
    lock.set_last_log_path(log_path.map(|p| p.to_string_lossy().into_owned()));
    lock.set_started_at(Some(started_at));
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    if let Some(applied) = paired {
        lock.set_speed_test_listener(None);
        lock.set_speed_test_group_owned(Some(false));
        lock.applied = Some(applied);
    }
    lock.set_process(Some(child));
    #[cfg(any(windows, target_os = "macos"))]
    super::tun_manager::set_tun_mode(false);
    drop(lock);
    Ok(())
}

/// Point `read_core_log` at the log of a start that failed, so the error card's
/// log view shows that run instead of an older one (or nothing at all).
fn remember_failed_log(state: &CoreState, log_path: Option<&Path>) {
    let Some(path) = log_path else { return };
    if let Ok(mut lock) = state.0.lock() {
        lock.set_last_log_path(Some(path.to_string_lossy().into_owned()));
    }
}

/// Whether the running core already runs what a start with `requested` would: the same
/// profile, or the built-in minimal config while there is still no profile to run.
fn runs_requested_config(running: Option<&str>, requested: &str, requested_missing: bool) -> bool {
    if requested_missing {
        return requested == "config.yaml" && running.is_none();
    }
    running == Some(requested)
}

pub async fn start_core_inner(
    app: AppHandle,
    state: State<'_, CoreState>,
    config_path: String,
    custom_args: Vec<String>,
    secret: Option<String>,
    force: Option<bool>,
) -> Result<CoreStartResult, String> {
    Box::pin(start_core_with(
        app,
        state,
        config_path,
        custom_args,
        secret,
        force,
        None,
    ))
    .await
}

/// The error [`start_core_with`] returns when the core it was meant to replace
/// was already replaced by another start.
pub const CORE_START_SUPERSEDED: &str = "core already restarted by another start";

/// The error [`start_core_after_pending`] returns when the user stopped the
/// core after the caller decided to restart it.
pub const CORE_STOPPED_MEANWHILE: &str = "core was stopped by the user meanwhile";

/// The error a start returns when the user stopped the core before the new
/// core ran at all (so nothing checked the binary it would have run).
pub const CORE_STOPPED_BEFORE_START: &str = "core was stopped by the user before the start ran";

/// Stops the user asked for (the Stop button, quitting from the tray, the
/// relaunch for elevation), counted so a background restart decided before
/// one of them can tell it happened.
static USER_STOPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Count a stop the user asked for; call it before stopping and keep the
/// returned guard until the stop is done. The count moves again when the
/// guard drops, so a [`user_stop_count`] read while the stop still runs
/// (a resume check that probes the core being stopped) also differs from
/// the count after it, and a restart decided then is skipped.
pub fn note_user_stop() -> UserStop {
    // Running first: a start that reads the new begin count then also sees
    // this stop running, and waits for it rather than passing its checks.
    USER_STOPS_RUNNING.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    USER_STOP_BEGINS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    USER_STOPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    UserStop(())
}

/// Stops the user asked for that still run. A stop begun before a restart
/// read [`user_stop_count`] moves the count only when it ends, which can be
/// after that restart's checks; while it runs it counts as a stop.
static USER_STOPS_RUNNING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether a background restart decided at `expected` (a
/// [`user_stop_count`] read then) must not run: the user stopped the core
/// since, or a stop of theirs still runs.
#[must_use]
pub fn user_stopped_since(expected: u64) -> bool {
    // Running first, then the count: a stop that began and ended between
    // the two reads moved the count by then (it counts at its start and at
    // its end), so no stop slips between them.
    let running = USER_STOPS_RUNNING.load(std::sync::atomic::Ordering::SeqCst) > 0;
    running || expected != user_stop_count()
}

/// A start given up because a stop of the user's still ran after
/// [`CORE_START_LOCK_TIMEOUT`].
pub const CORE_STILL_STOPPING: &str = "core is still stopping; please wait and try again";

/// Waits until no stop of the user's runs, for at most
/// [`CORE_START_LOCK_TIMEOUT`]. False when one still runs then.
pub(crate) async fn wait_for_running_stops() -> bool {
    let deadline = tokio::time::Instant::now() + super::CORE_START_LOCK_TIMEOUT;
    while USER_STOPS_RUNNING.load(std::sync::atomic::Ordering::SeqCst) > 0 {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    true
}

/// Stops the user asked for, counted when each begins only: a start the
/// user asked for while a stop still ran was asked for after that stop, so
/// only a stop begun after it cancels it (see [`user_stop_begins`]).
static USER_STOP_BEGINS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The number of stops the user began so far (see [`note_user_stop`]).
#[must_use]
pub fn user_stop_begins() -> u64 {
    USER_STOP_BEGINS.load(std::sync::atomic::Ordering::SeqCst)
}

/// A stop the user asked for that is still running (see [`note_user_stop`]).
#[must_use = "hold it until the stop is done"]
pub struct UserStop(());

impl Drop for UserStop {
    fn drop(&mut self) {
        USER_STOPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        USER_STOPS_RUNNING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The number of stops the user asked for so far (see [`note_user_stop`]).
#[must_use]
pub fn user_stop_count() -> u64 {
    USER_STOPS.load(std::sync::atomic::Ordering::SeqCst)
}

/// Like [`start_core_inner`]. With `expect_started_at`, the start only goes
/// ahead when, once it holds the start lock, the running core is still the
/// instance that started at that time; otherwise it returns
/// [`CORE_START_SUPERSEDED`] and leaves the newer core alone (a restart of the
/// same profile keeps the port and config, but not the start time). A core
/// with no start time stopped or exited meanwhile: the start goes ahead.
///
/// It waits at most [`CORE_START_LOCK_TIMEOUT`] for a start still running and
/// then gives up with [`CORE_ALREADY_STARTING`]; a background restart that
/// has to wait it out uses [`start_core_after_pending`].
///
/// A Stop the user begins after this was called wins: before the start it
/// returns [`CORE_STOPPED_MEANWHILE`]; during it (a Stop does not take the
/// start lock, so it finds the new core not recorded yet) the core this
/// start brought up is stopped again, as [`start_core_holding_lock`] does.
pub async fn start_core_with(
    app: AppHandle,
    state: State<'_, CoreState>,
    config_path: String,
    custom_args: Vec<String>,
    secret: Option<String>,
    force: Option<bool>,
    expect_started_at: Option<Option<std::time::Instant>>,
) -> Result<CoreStartResult, String> {
    let stops_before = user_stop_begins();
    let user_stopped = move || user_stop_begins() != stops_before;
    startup::wait_for_ordinary(&app).await?;
    // Wait for any earlier start to finish. Only the start holding the
    // guard releases the lock, so one still running after the timeout (a
    // macOS TUN start waiting for authorization) keeps it: this start gives
    // up instead of running alongside it.
    let Some(start_guard) = wait_for_start_lock(&CORE_START_LOCK, StartLockWait::Bounded).await
    else {
        emit_warn!(
            Core,
            CORE_START_FAILED,
            "Core start lock still held after {}s; another start is in progress",
            CORE_START_LOCK_TIMEOUT.as_secs()
        );
        return Err(CORE_ALREADY_STARTING.to_owned());
    };

    // A stop still tearing down (a macOS root core waiting for the
    // administrator prompt) takes whatever process it finds when it gets
    // there: it would take and end the core this start publishes while
    // this start reports success. Starts wait for it to finish first.
    if !wait_for_running_stops().await {
        return Err(CORE_STILL_STOPPING.to_owned());
    }
    startup::require_ordinary(&app)?;
    if superseded_since(&state, expect_started_at) {
        return Err(CORE_START_SUPERSEDED.to_owned());
    }
    if user_stopped() {
        return Err(CORE_STOPPED_MEANWHILE.to_owned());
    }

    let app_for_stop = app.clone();
    let mut slot = Some(start_guard);
    let result = Box::pin(start_core_locked(
        app,
        state,
        StartInput {
            authorized: None,
            config_path,
            custom_args,
            secret,
            force,
        },
        StartAdmission::Ordinary(&mut slot),
        user_stopped,
    ))
    .await;
    stop_if_stopped_meanwhile(app_for_stop, result, user_stopped).await
}

/// Called under the start lock. Only a confirmed child exit releases
/// a replacement's claim. An inaccessible handle, a missing root receipt or
/// a silent controller cannot prove exit or authorize a new start. Extension
/// retirement belongs to its recovery owner even if its child already exited.
fn superseded_since(
    state: &CoreState,
    expect_started_at: Option<Option<std::time::Instant>>,
) -> bool {
    let Some(expected) = expect_started_at else {
        return false;
    };
    let mut core = state
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if core.extension_session().is_some() {
        return true;
    }
    match poll_foreground_exit(&mut core, true) {
        Ok(true) => return false,
        Err(_) => return true,
        Ok(false) => {}
    }
    core.started_at().is_some() && core.started_at() != expected
}

/// Returns `true` when the running core at `core_rev` has a confirmed combined
/// Prism + overrides build AND all `.prism.yaml` rule files, the active profile
/// file, and override files on disk still match the exact SHA-256 snapshots
/// compiled for that build.
///
/// Must be called WITHOUT holding `CoreState` because verifying file digests
/// performs blocking filesystem I/O on a worker thread.
async fn is_prism_confirmed_and_rule_files_unchanged(
    app: &AppHandle,
    core_rev: u64,
    active_config: Option<&str>,
    reload_unconfirmed: bool,
) -> bool {
    if !crate::prism::host::is_combined_rebuild_confirmed_for_core(core_rev, reload_unconfirmed) {
        return false;
    }
    let app_for_io = app.clone();
    let active_config_owned = active_config.map(str::to_owned);
    let disk_matches = tokio::task::spawn_blocking(move || {
        crate::prism::host::compiled_inputs_match_disk(&app_for_io, active_config_owned.as_deref())
    })
    .await
    .unwrap_or(false);
    let reload_unconfirmed_now = crate::prism::runtime_reload_unconfirmed(app);
    disk_matches
        && crate::prism::host::is_combined_rebuild_confirmed_for_core(
            core_rev,
            reload_unconfirmed_now,
        )
}

/// Ordinary starts and the binary updater cannot transfer a service device.
/// Check the handle even when the controller has not reported its facts yet.
#[cfg(any(windows, target_os = "macos", test))]
fn replacement_allowed(core: &mut CoreData) -> Result<(), String> {
    if core.extension_session().is_some() {
        return Err("Extension kernel requires a prepared handoff".to_owned());
    }
    poll_foreground_exit(core, true).map_err(|_poll| CORE_START_SUPERSEDED)?;
    let local = match core.process() {
        None => true,
        Some(child) => child.is_local().ok_or(CORE_START_SUPERSEDED)?,
    };
    if !local || core.runtime_facts().tun_enabled.confirmed() == Some(true) {
        return Err(
            "TUN_SERVICE_ACTIVE: Keep the current connection. Retry after turning off TUN."
                .to_owned(),
        );
    }
    Ok(())
}

#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn require_local_replacement(app: &AppHandle, state: &CoreState) -> Result<(), String> {
    startup::require_ordinary(app)?;
    check_local_slot(state)
}

#[cfg(any(windows, target_os = "macos"))]
fn check_local_slot(state: &CoreState) -> Result<(), String> {
    zephyr_kernel_install::check_native_privileges().map_err(|_| {
        "Start Zephyr without administrator rights and authorize TUN separately.".to_owned()
    })?;
    let mut core = lock_critical(&state.0, BackendModule::Core, codes::CORE_LOCK_FAILED)?;
    replacement_allowed(&mut core)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct StartBasis {
    network: u64,
    instance: u64,
    run: Option<crate::kernel::state::RunRef>,
    tun_patch: Option<crate::kernel::state::TunPatch>,
    live: bool,
    uncertain: bool,
}

impl StartBasis {
    fn capture(state: &CoreState) -> Result<Self, String> {
        let mut core = lock_critical(&state.0, BackendModule::Core, codes::CORE_LOCK_FAILED)?;
        // Both direct and forced starts enter with the ordinary start guard.
        // An exited service must not make the new basis look like a live TUN.
        poll_foreground_exit(&mut core, true).map_err(|_poll| CORE_START_SUPERSEDED)?;
        Self::snapshot(&core)
    }

    fn snapshot(core: &CoreData) -> Result<Self, String> {
        Ok(Self {
            network: crate::kernel::supervisor::network::awake_revision()
                .ok_or(CORE_START_SUPERSEDED)?,
            instance: core.instance_revision(),
            run: core.run_ref(),
            tun_patch: core.applied().and_then(|config| config.tun_patch),
            live: core.started_at().is_some() || core.process().is_some(),
            uncertain: core.runtime_reload_unconfirmed(),
        })
    }

    fn confirm(self, state: &CoreState) -> Result<(), String> {
        let core = lock_critical(&state.0, BackendModule::Core, codes::CORE_LOCK_FAILED)?;
        if Self::snapshot(&core)? != self
            || core
                .process()
                .is_some_and(|child| !matches!(child.poll_exit(), Ok(false)))
        {
            return Err(CORE_START_SUPERSEDED.to_owned());
        }
        drop(core);
        Ok(())
    }
}

const TUN_RETIRED: &str = "TUN_RECORD_RETIRED: the authorized delivery changed";

/// The grant command samples the stop counter before showing the dialog.
/// Neither a successful grant nor a frontend session read authorizes a start.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TunRetry {
    run: crate::kernel::commands::ExpectedRun,
    stops: u64,
}

struct AuthorizedProfile {
    run: crate::kernel::state::RunRef,
    source: Option<std::sync::Arc<ProfileSource>>,
}

impl AuthorizedProfile {
    fn matches(&self, profile: Option<&ProfileSource>) -> bool {
        self.source.as_deref() == profile
    }
}

impl TunRetry {
    fn current(&self, core: &CoreData) -> Result<crate::kernel::state::RunRef, String> {
        let run = self.run.bundled(core).ok_or(TUN_RETIRED)?;
        if user_stopped_since(self.stops)
            || !core
                .process()
                .is_some_and(|child| child.bundled_current(run))
        {
            return Err(TUN_RETIRED.to_owned());
        }
        Ok(run)
    }

    fn input(&self, core: &CoreData) -> Result<StartInput, String> {
        let run = self.current(core)?;
        let source = core.applied().ok_or(TUN_RETIRED)?.text.profile.clone();
        if source.as_ref().map(|s| s.name.as_str()) != core.last_config_path() {
            return Err(TUN_RETIRED.to_owned());
        }
        Ok(StartInput {
            config_path: core.last_config_path().unwrap_or("config.yaml").to_owned(),
            custom_args: core.last_custom_args().ok_or(TUN_RETIRED)?.to_vec(),
            secret: None,
            force: Some(true),
            authorized: Some(AuthorizedProfile { run, source }),
        })
    }

    async fn restart(
        self,
        app: AppHandle,
        state: State<'_, CoreState>,
    ) -> Result<CoreStartResult, String> {
        if !cfg!(target_os = "linux") {
            return Err(TUN_RETIRED.to_owned());
        }
        startup::require_ordinary(&app)?;
        let mut slot = Some(
            wait_for_start_lock(&CORE_START_LOCK, StartLockWait::Bounded)
                .await
                .ok_or(CORE_ALREADY_STARTING)?,
        );
        let input = {
            let core = state.0.lock().map_err(|_lock| TUN_RETIRED)?;
            self.input(&core)?
        };
        let stopped = || user_stopped_since(self.stops);
        let result = Box::pin(start_core_locked(
            app.clone(),
            state,
            input,
            StartAdmission::Ordinary(&mut slot),
            stopped,
        ))
        .await;
        stop_if_stopped_meanwhile(app, result, stopped).await
    }
}

#[cfg(target_os = "linux")]
pub(super) fn permission_target(
    state: &CoreState,
    run: crate::kernel::commands::ExpectedRun,
) -> Result<u64, String> {
    let retry = TunRetry {
        run,
        stops: user_stop_count(),
    };
    let core = state.0.lock().map_err(|_lock| TUN_RETIRED)?;
    retry.current(&core)?;
    drop(core);
    Ok(retry.stops)
}

struct StartInput {
    authorized: Option<AuthorizedProfile>,
    config_path: String,
    custom_args: Vec<String>,
    secret: Option<String>,
    force: Option<bool>,
}

/// Keep the caller's guard across publication and the late stop check. A
/// cancelled or failed preparation leaves its slot empty and publishes nothing.
enum StartAdmission<'a> {
    Ordinary(&'a mut Option<tokio::sync::MutexGuard<'static, ()>>),
    AfterStop(
        &'a mut Option<tokio::sync::MutexGuard<'static, ()>>,
        &'a startup::StoppedStart,
    ),
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Wake(
        &'a mut Option<tokio::sync::MutexGuard<'static, ()>>,
        &'a super::resume::Wake,
    ),
    Exclusive,
}

impl StartAdmission<'_> {
    fn confirm(&self, app: &AppHandle) -> Result<(), String> {
        if let Self::AfterStop(_, intent) = self {
            intent.confirm(app)
        } else {
            startup::require_ordinary(app)
        }
    }

    fn release_for_check(&mut self) {
        match self {
            Self::Ordinary(slot) | Self::AfterStop(slot, _) => drop(slot.take()),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Self::Wake(slot, _) => drop(slot.take()),
            Self::Exclusive => {}
        }
    }

    async fn reacquire(&mut self, lock: &'static tokio::sync::Mutex<()>) -> Result<(), String> {
        match self {
            Self::Ordinary(slot) | Self::AfterStop(slot, _) => {
                **slot = wait_for_start_lock(lock, StartLockWait::Bounded).await;
                if slot.is_none() {
                    return Err(CORE_ALREADY_STARTING.to_owned());
                }
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Self::Wake(slot, _) => **slot = Some(lock.lock().await),
            Self::Exclusive => {}
        }
        Ok(())
    }
}

#[allow(clippy::cognitive_complexity)]
async fn start_core_locked(
    app: AppHandle,
    state: State<'_, CoreState>,
    input: StartInput,
    mut admission: StartAdmission<'_>,
    user_stopped: impl Fn() -> bool + Send + Sync,
) -> Result<CoreStartResult, String> {
    // The caller already owns the start guard. Never wait here for a
    // recovery worker which may need that same guard to publish.
    admission.confirm(&app)?;
    let StartInput {
        authorized,
        config_path,
        custom_args,
        secret,
        force,
    } = input;
    let basis = if matches!(admission, StartAdmission::AfterStop(..)) {
        let slot = lock_critical(&state.0, BackendModule::Core, codes::CORE_LOCK_FAILED)?;
        let basis = StartBasis::snapshot(&slot)?;
        if basis.live
            || basis.uncertain
            || basis.run.is_some()
            || slot.extension_session().is_some()
        {
            return Err(CORE_START_SUPERSEDED.to_owned());
        }
        drop(slot);
        basis
    } else {
        StartBasis::capture(&state)?
    };
    if authorized
        .as_ref()
        .is_some_and(|target| basis.run != Some(target.run) || user_stopped())
    {
        return Err(TUN_RETIRED.to_owned());
    }
    let startup_stop_epoch = user_stop_count();
    let safe_custom_args = validate_custom_args(&custom_args)?;
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    let background = matches!(admission, StartAdmission::Wake(..));
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    let background = false;
    let intent = STARTS.begin(background).ok_or(CORE_START_SUPERSEDED)?;
    // Repeated starts may reuse the built-in profile on an empty installation.
    let resolved_profile = resolve_app_paths(&app)
        .ok()
        .and_then(|paths| resolve_profile_path(&paths, &config_path).ok());
    let requested_missing = resolved_profile
        .as_ref()
        .is_some_and(|(_, path)| !path.exists());
    let requested_name = resolved_profile
        .as_ref()
        .map_or_else(|| config_path.clone(), |(name, _)| name.clone());

    #[cfg(target_os = "macos")]
    struct RunConfigRestoreGuard {
        app: AppHandle,
        run_config_path: PathBuf,
        prev_content: Option<Vec<u8>>,
        candidate: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        previous_instance: Option<std::time::Instant>,
        active: bool,
        stop_epoch: u64,
    }

    #[cfg(target_os = "macos")]
    impl RunConfigRestoreGuard {
        fn new(
            app: AppHandle,
            run_config_path: PathBuf,
            prev_content: Option<Vec<u8>>,
            candidate: Vec<u8>,
            stop_epoch: u64,
        ) -> Self {
            let previous_instance = {
                let state = app.state::<CoreState>();
                let core = crate::backend_event::lock_best_effort(&state.0);
                let instance = core.started_at();
                drop(core);
                instance
            };
            Self {
                app,
                run_config_path,
                prev_content,
                candidate: std::sync::Arc::new(std::sync::Mutex::new(candidate)),
                previous_instance,
                active: true,
                stop_epoch,
            }
        }

        fn disarm(&mut self) {
            self.active = false;
        }

        fn disable_tun_in_prev_content(&mut self) {
            if let Some(prev) = &self.prev_content {
                if let Ok(prev_str) = std::str::from_utf8(prev) {
                    if let Ok(disabled) =
                        zephyr_core::config::tun::update_tun_in_yaml(prev_str, false)
                    {
                        self.prev_content = Some(disabled.into_bytes());
                    }
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    impl Drop for RunConfigRestoreGuard {
        fn drop(&mut self) {
            if self.active {
                let _cleanup = RUN_CONFIG_CLEANUP_LOCK
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if user_stopped_since(self.stop_epoch) {
                    let state = self.app.state::<CoreState>();
                    let core = crate::backend_event::lock_best_effort(&state.0);
                    let survivor = self.previous_instance.is_some()
                        && core.started_at() == self.previous_instance
                        && core.last_port().is_some();
                    drop(core);
                    let candidate = self
                        .candidate
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !survivor
                        || !std::fs::read(&self.run_config_path)
                            .is_ok_and(|current| current == *candidate)
                    {
                        return;
                    }
                }
                if let Some(prev) = &self.prev_content {
                    if let Err(write_err) =
                        write_file_secure(&self.run_config_path, &String::from_utf8_lossy(prev))
                    {
                        emit_warn!(
                            Config,
                            CONFIG_WRITE_FAILED,
                            "Failed to restore previous run config in drop guard: {write_err}"
                        );
                    }
                } else if self.run_config_path.exists() {
                    if let Err(err) = std::fs::remove_file(&self.run_config_path) {
                        emit_warn!(
                            Config,
                            CONFIG_WRITE_FAILED,
                            "Failed to remove newly written run config in drop guard: {err}"
                        );
                    }
                }
            }
        }
    }

    super::kernel_preference::require_ordinary(
        &app,
        resolved_profile
            .as_ref()
            .filter(|_| !requested_missing)
            .map(|(name, _)| name.as_str()),
    )
    .await?;

    // A macOS root TUN core has no `Child` handle (`record_root_tun_state`
    // clears it), so the same-config shortcut below cannot see it and a
    // repeated start would go through the privileged restart (another
    // administrator prompt). Reuse the recorded root core when it still answers
    // an authenticated probe; otherwise fall through and restart it.
    // Only when TUN is still the recorded preference: a start after TUN was
    // turned off must reach the cleanup path below instead.
    #[cfg(target_os = "macos")]
    if !force.unwrap_or(false)
        && super::tun_manager::is_tun_mode()
        && app
            .state::<crate::SettingsState>()
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .tun_enabled
            == Some(true)
    {
        let recorded = {
            let lock = lock_critical(&state.0, BackendModule::Core, codes::CORE_LOCK_FAILED)?;
            let same_root_core = lock.process().is_none()
                && lock.started_at().is_some()
                && runs_requested_config(
                    lock.last_config_path(),
                    &requested_name,
                    requested_missing,
                );
            let info = if same_root_core {
                lock.last_port().map(|port| {
                    (
                        port,
                        lock.last_secret().to_owned(),
                        lock.last_config_path().map(std::borrow::ToOwned::to_owned),
                        lock.instance_revision(),
                        lock.runtime_reload_unconfirmed(),
                        lock.privileged_owner(),
                    )
                })
            } else {
                None
            };
            drop(lock);
            info
        };
        if let Some((port, recorded_secret, active_config, core_rev, reload_unconfirmed, owner)) =
            recorded
        {
            if owner.is_some()
                && super::tun_manager::current_root().await == owner
                && crate::kernel::control::ready::root_health(
                    owner,
                    port,
                    &recorded_secret,
                    std::time::Duration::from_secs(2),
                )
                .await
                && super::tun_manager::current_root().await == owner
            {
                let prism_already_applied = is_prism_confirmed_and_rule_files_unchanged(
                    &app,
                    core_rev,
                    active_config.as_deref(),
                    reload_unconfirmed,
                )
                .await;
                return Ok(CoreStartResult {
                    already_running: true,
                    prism_already_applied,
                    ..CoreStartResult::published(&state)
                });
            }
        }
    }

    // A replacement must not close application flows over the controller.
    // Retire the old child through its handle when the start reaches that step.
    let reuse = {
        let core = lock_critical(&state.0, BackendModule::Core, codes::CORE_LOCK_FAILED)?;
        if core.extension_session().is_some() {
            return Err("Extension kernel requires a prepared handoff".to_owned());
        }
        let reusable = !force.unwrap_or(false)
            && core.last_port().is_some()
            && runs_requested_config(core.last_config_path(), &requested_name, requested_missing)
            && core
                .process()
                .is_some_and(|child| matches!(child.poll_exit(), Ok(false)));
        let snapshot = reusable.then(|| {
            (
                core.last_config_path().map(str::to_owned),
                core.instance_revision(),
                core.runtime_reload_unconfirmed(),
            )
        });
        drop(core);
        snapshot
    };
    if let Some((active_config, core_rev, reload_unconfirmed)) = reuse {
        let prism_already_applied = is_prism_confirmed_and_rule_files_unchanged(
            &app,
            core_rev,
            active_config.as_deref(),
            reload_unconfirmed,
        )
        .await;
        return Ok(CoreStartResult {
            already_running: true,
            prism_already_applied,
            ..CoreStartResult::published(&state)
        });
    }
    #[cfg(any(windows, target_os = "macos"))]
    check_local_slot(&state)?;
    // The ordinary restart stops its own child below, once the replacement
    // executable and profile have been resolved. A privileged start keeps the
    // previous child running until the user has authorized the replacement.
    let paths = ensure_app_storage(&app)?;

    let exe_path = get_core_exe_path(&app)?;

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    ensure_executable(&exe_path)?;

    let installed =
        zephyr_kernel_install::recovery::OrdinaryLaunch::capture(&paths.core_dir, &exe_path)
            .map_err(|_io| "Cannot bind kernel executable to preflight")?;
    admission.release_for_check();
    let (resolved_config_name, _) = resolve_profile_path(&paths, &config_path)?;

    // An empty secret would leave the controller open and the core
    // indistinguishable from anything else on its port.
    let resolved_secret = secret
        .filter(|s| !s.is_empty())
        .unwrap_or_else(generate_secret);

    // Read global user preferences from settings.json to override YAML profile values
    let global_prefs = {
        let settings_state = app.state::<crate::SettingsState>();
        let settings = settings_state
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        startup::require_local_policy(&settings)?;
        settings.to_global_prefs()
    };

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    let (worker_prefs, restart) = if let StartAdmission::Wake(_, wake) = &admission {
        let expected = wake.restart().await.ok_or(CORE_START_SUPERSEDED)?;
        let mut prefs = global_prefs.clone();
        expected.preferences(&mut prefs);
        (prefs, Some(expected))
    } else {
        (global_prefs.clone(), None)
    };
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    let worker_prefs = global_prefs.clone();
    // The blocking worker owns the only delivery buffer. A cancelled caller
    // drops its interest and the worker will reap its own check process.
    let permit = intent.permit().await.ok_or(CORE_START_SUPERSEDED)?;
    let checked = tokio::task::spawn_blocking({
        let caller = intent.id();
        let exe = exe_path.clone();
        let worker_paths = paths.clone();
        let custom = safe_custom_args.clone();
        move || {
            let _permit = permit;
            let active = || {
                STARTS.active(&caller)
                    && crate::kernel::supervisor::network::awake_at(basis.network)
                    && !user_stopped_since(startup_stop_epoch)
            };
            if !active() {
                return Err(CORE_START_SUPERSEDED.to_owned());
            }
            let (profile, final_config, config_port, proxy_port) = select_runtime_config(
                &worker_paths,
                &resolved_config_name,
                &resolved_secret,
                Some(&worker_prefs),
                &active,
            )?;
            #[cfg(target_os = "macos")]
            let prepared_config =
                if zephyr_core::config::tun::extract_tun_enabled_from_yaml(&final_config) {
                    super::root_candidate::prepare(&final_config, &resolved_secret)?
                } else {
                    final_config
                };
            #[cfg(not(target_os = "macos"))]
            let prepared_config = final_config;
            let mut speed_test_listener = crate::speed_test::route_from_config(&prepared_config);

            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            let bridge = if worker_prefs.node_federation {
                crate::kernel::supervisor::federation::PreparedBridge::for_start(
                    &prepared_config,
                    &worker_paths,
                    &exe,
                    &custom,
                    &active,
                )?
            } else {
                None
            };
            #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
            let bridge: Option<()> = None;
            let (startup_config, startup_report) = match &bridge {
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                Some(pair) => (
                    std::borrow::Cow::Owned(
                        String::from_utf8(pair.delivery().to_vec())
                            .map_err(|_error| "Invalid primary configuration encoding")?,
                    ),
                    zephyr_kernel::RenderReport::default(),
                ),
                _ => crate::kernel::preflight::Preflight::startup(&prepared_config)?,
            };
            let projected = matches!(startup_config, std::borrow::Cow::Owned(_));
            let config_to_write = match startup_config {
                std::borrow::Cow::Borrowed(_) => prepared_config,
                std::borrow::Cow::Owned(derived) => derived,
            };
            #[cfg(any(windows, target_os = "macos"))]
            crate::kernel::reload::require_closed_device(
                &serde_yaml::from_str(&config_to_write)
                    .map_err(|_parse| "Cannot verify startup device settings")?,
            )?;
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            if restart.as_ref().is_some_and(|expected| {
                !expected.bind(
                    profile.as_ref().map(|item| &item.source),
                    &config_to_write,
                    speed_test_listener.confirmed_config.as_mut(),
                )
            }) {
                emit_warn!(
                    System,
                    SYS_RESUMED_HEALTH_CHECK,
                    "Wake candidate changed profile, TUN or proxy endpoint, keeping current process"
                );
                return Err(CORE_START_SUPERSEDED.to_owned());
            }
            if projected {
                speed_test_listener.dns =
                    crate::speed_test::route_from_config(&config_to_write).dns;
            }
            speed_test_listener.report = startup_report;
            #[cfg(target_os = "macos")]
            let custom =
                if zephyr_core::config::tun::extract_tun_enabled_from_yaml(&config_to_write) {
                    Vec::new()
                } else {
                    custom
                };
            // Paired preparation already checked both exact deliveries.
            if bridge.is_none() {
                crate::kernel::launch::check_candidate(
                    &exe,
                    &worker_paths.core_dir,
                    &custom,
                    config_to_write.as_bytes(),
                    active,
                )
                .map_err(|error| {
                    if !active() {
                        return CORE_START_SUPERSEDED.to_owned();
                    }
                    let message = if error.kind() == std::io::ErrorKind::InvalidData {
                        "Kernel rejected the candidate configuration"
                    } else if error.kind() == std::io::ErrorKind::TimedOut {
                        "Kernel configuration check timed out"
                    } else {
                        "Kernel configuration could not be checked"
                    };
                    emit_error!(Config, CONFIG_PARSE_FAILED, "{message}");
                    message.to_owned()
                })?;
            }
            Ok((
                bridge,
                profile,
                config_to_write,
                config_port,
                proxy_port,
                speed_test_listener,
                projected,
                resolved_secret,
            ))
        }
    })
    .await;
    if !intent.current() {
        return Err(CORE_START_SUPERSEDED.to_owned());
    }
    if user_stopped() || user_stopped_since(startup_stop_epoch) {
        return Err(CORE_STOPPED_BEFORE_START.to_owned());
    }
    let (
        bridge,
        profile,
        config_to_write,
        config_port,
        proxy_port,
        mut speed_test_listener,
        projected,
        resolved_secret,
    ) = checked.map_err(|_join| "Kernel check task failed")??;
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    let _ = bridge;
    let active_config_name = profile
        .as_ref()
        .map(|selected| selected.source.name.clone());

    // Route and proxy ownership may have changed during preflight without
    // advancing the network clock. Repeat the OS reads outside lifecycle locks.
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    if let StartAdmission::Wake(_, wake) = &admission {
        let changes = crate::kernel::supervisor::network::observe();
        if crate::kernel::supervisor::network::sample(&changes, wake.network_current(&app, &state))
            .await
            != Some(true)
        {
            return Err(CORE_START_SUPERSEDED.to_owned());
        }
    }
    admission.reacquire(&CORE_START_LOCK).await?;
    if !intent.current() {
        return Err(CORE_START_SUPERSEDED.to_owned());
    }
    admission.confirm(&app)?;
    if user_stopped() || user_stopped_since(startup_stop_epoch) {
        return Err(CORE_STOPPED_BEFORE_START.to_owned());
    }
    basis.confirm(&state)?;
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    if let StartAdmission::Wake(_, wake) = &admission {
        if !Box::pin(wake.still_stalled(&state)).await {
            return Err(CORE_START_SUPERSEDED.to_owned());
        }
    }
    super::kernel_preference::require_ordinary(&app, active_config_name.as_deref()).await?;
    // Serialize with mode and restore writes before draining Prism writers.
    // A cold start must be able to bring up the controller to replay a marker.
    let _mode_guard = if basis.live {
        super::subscription::lock_mode_for_overlay(&app).await?
    } else {
        super::subscription::lock_mode_for_user().await?
    };
    let core_start_guard = tokio::task::spawn_blocking(|| {
        let _run_config = crate::prism::pipeline::RUN_CONFIG_LOCK
            .lock()
            .map_err(|e| format!("Run config lock poisoned: {e}"))?;
        Ok::<_, String>(crate::prism::pipeline::CoreStartGuard::acquire())
    })
    .await
    .map_err(|e| format!("Start guard task failed: {e}"))??;
    // Once concurrent writers have drained, reject a changed source or
    // preference before retiring either an ordinary or a privileged primary.
    if user_stopped() || user_stopped_since(startup_stop_epoch) {
        return Err(CORE_STOPPED_BEFORE_START.to_owned());
    }
    basis.confirm(&state)?;
    // A failed profile read must never make a permission retry switch to a
    // fallback, even one with the same name and a newer subscription body.
    if authorized
        .as_ref()
        .is_some_and(|target| !target.matches(profile.as_ref().map(|item| &item.source)))
    {
        return Err(TUN_RETIRED.to_owned());
    }
    let same_source = match &profile {
        Some(selected) => selected.file.confirm(&paths.profiles_dir).is_ok(),
        None => {
            no_profiles(&paths)
                && state
                    .0
                    .lock()
                    .is_ok_and(|core| core.last_config_path().is_none())
        }
    };
    let same_prefs = app
        .state::<crate::SettingsState>()
        .0
        .lock()
        .is_ok_and(|settings| {
            startup::require_local_policy(&settings).is_ok()
                && settings.to_global_prefs() == global_prefs
        });
    installed
        .confirm(&paths.core_dir, &exe_path)
        .map_err(|_io| "Kernel changed during preflight. Retry the start.")?;
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    if bridge.as_ref().is_some_and(|plan| !plan.current()) {
        return Err(CORE_START_SUPERSEDED.to_owned());
    }
    if !same_source || !same_prefs {
        return Err("Configuration changed during preflight. Retry the start.".to_owned());
    }
    if let Some(text) = &mut speed_test_listener.confirmed_config {
        text.profile = profile.map(|selected| std::sync::Arc::new(selected.source));
    }
    let pool = speed_test_listener
        .dns
        .checked_pool(&paths.app_data_dir.join("kernels"), &paths.core_dir)?;

    basis.confirm(&state)?;
    if let StartAdmission::AfterStop(_, stopped) = &admission {
        if active_config_name.as_deref() != Some(config_path.as_str())
            || app
                .state::<crate::SettingsState>()
                .0
                .lock()
                .map_err(|_lock| CORE_START_SUPERSEDED)?
                .last_config
                .as_deref()
                != Some(config_path.as_str())
        {
            return Err(CORE_START_SUPERSEDED.to_owned());
        }
        stopped.admit(&app)?;
    }
    #[cfg(target_os = "linux")]
    let linux_tun = crate::kernel::guard::opens_device(&config_to_write)?;
    #[cfg(target_os = "linux")]
    // The explicit permission retry opens TUN only after the new owner is verified.
    let allow_file_caps = linux_tun || authorized.is_some();
    #[cfg(target_os = "linux")]
    {
        let host = app.clone();
        let executable = exe_path.clone();
        let ready = tokio::task::spawn_blocking(move || {
            use crate::kernel::guard;
            if linux_tun || guard::pending() {
                guard::ensure_with(&host, linux_tun, false)?;
            }
            if allow_file_caps && guard::needs_inspector(&executable) {
                guard::inspector_ready(false)?;
            }
            Ok::<_, &'static str>(())
        })
        .await;
        if !matches!(ready, Ok(Ok(()))) {
            crate::kernel::prepared::native::startup::protection_required(&app);
            return Err(crate::kernel::guard::UNAVAILABLE.to_owned());
        }
    }
    // In macOS TUN mode, the running mihomo is root-owned and cannot be killed by
    // ordinary child cleanup, and holds the port until restart_core_as_root runs.
    // Skipping unprivileged kill avoids a 7-second dead delay on TUN restart.
    #[cfg(target_os = "macos")]
    let tun_active = {
        let tun_enabled = zephyr_core::config::tun::extract_tun_enabled_from_yaml(&config_to_write);
        if !tun_enabled {
            // Prefer the recorded root-core executable (survives binary
            // replacement/removal), falling back to the current managed path.
            let managed_exe = managed_core_exe_path(&app);
            // A privileged launch from a previous GUI session may still be
            // active. Receipt or image errors block destructive operations.
            let exe_for_scan = managed_exe.clone();
            let managed_alive = tokio::task::spawn_blocking(move || {
                has_managed_root_mihomo(exe_for_scan.as_deref())
            })
            .await
            .map_err(|err| format!("Root TUN inspection task failed: {err}"))?;

            let should_clean_root = is_tun_mode() || managed_alive;

            if should_clean_root {
                if managed_alive {
                    // Kill only the managed PIDs via the privileged helper;
                    // never a broad killall by name. The verified variant
                    // confirms the process is gone, so the TUN flag is only
                    // cleared when cleanup actually succeeded.
                    let kill_res = tokio::task::spawn_blocking(move || {
                        kill_managed_root_mihomo_as_root_verified(managed_exe.as_deref())
                    })
                    .await;
                    match kill_res {
                        Ok(Ok(())) => set_tun_mode(false),
                        Ok(Err(e)) => {
                            emit_warn!(Core, CORE_STOP_FAILED, "Root mihomo cleanup failed: {e}");
                            return Err(format!(
                                "Cannot start core: root mihomo cleanup failed: {e}"
                            ));
                        }
                        Err(e) => return Err(format!("Root TUN cleanup task failed: {e}")),
                    }
                } else {
                    set_tun_mode(false);
                }
            } else if is_tun_mode() {
                set_tun_mode(false);
            }
            false
        } else {
            tun_enabled
        }
    };
    #[cfg(not(target_os = "macos"))]
    let tun_active = false;

    if !tun_active {
        #[cfg(target_os = "linux")]
        {
            let tracked = lock_critical(&state.0, BackendModule::Core, codes::CORE_LOCK_FAILED)?
                .process()
                .and_then(ManagedChild::identity);
            let executable = exe_path.clone();
            let home = paths.core_dir.clone();
            let occupied = tokio::task::spawn_blocking(move || {
                crate::kernel::supervisor::linux::occupied(&executable, &home, tracked)
            })
            .await
            .map_err(|e| format!("Kernel ownership check failed: {e}"))?
            .map_err(|e| format!("Cannot inspect managed kernel directory: {e}"))?;
            if occupied {
                return Err("Another process uses the managed kernel directory".to_owned());
            }
        }
        if user_stopped() || user_stopped_since(startup_stop_epoch) {
            return Err(CORE_STOPPED_BEFORE_START.to_owned());
        }
        basis.confirm(&state)?;
        let app_clone = app.clone();
        tokio::task::spawn_blocking(move || {
            let state = app_clone.state::<CoreState>();
            #[cfg(any(windows, target_os = "macos"))]
            require_local_replacement(&app_clone, &state)?;
            stop_core_inner(&app_clone, &state)
        })
        .await
        .map_err(|e| format!("Failed to stop core: {e}"))??;
        #[cfg(target_os = "windows")]
        {
            let core_dir = paths.core_dir.clone();
            if tokio::task::spawn_blocking(move || {
                win_job::terminate_all(WINDOWS_KILL_WAIT);
                win_stray::occupied(&core_dir)
            })
            .await
            .map_err(|e| format!("Failed to check running core: {e}"))?
            {
                return Err("Another process uses the managed kernel directory".to_owned());
            }
        }
        #[cfg(target_os = "macos")]
        {
            let executable = exe_path.clone();
            if tokio::task::spawn_blocking(move || {
                crate::kernel::supervisor::macos_root::ordinary_occupied(&executable)
            })
            .await
            .map_err(|e| format!("Kernel ownership check failed: {e}"))?
            .map_err(|e| format!("Cannot inspect managed kernel processes: {e}"))?
            {
                return Err(format!(
                    "A previous kernel is still running. Stop {} in Activity Monitor and retry.",
                    exe_path.display()
                ));
            }
            wait_for_port_free(DEFAULT_API_PORT).await;
        }
        // The old core is stopped: forget the previous run's log, so this run's failure shows
        // its own log (a failed preflight below writes one) instead of an older run's. With TUN
        // active the root core keeps running, so its log stays the one to show.
        if let Ok(mut lock) = state.0.lock() {
            lock.set_last_log_path(None);
        }
    }

    // A fresh running config is about to replace the previous core: a
    // live TUN override described that core, while this start derives
    // TUN from the saved preference and the profile instead. Enabled
    // overrides re-apply after the start and record a fresh override.
    // The override is dropped once preflight has passed (below) only
    // when the previous core is already stopped: a macOS TUN-active
    // start deliberately keeps the previous root core running through
    // preflight and authorization, so its override stays in place —
    // the tray would otherwise fall back to a saved preference that
    // can disagree with the still-running core — and it is dropped
    // once the privileged script actually replaces that core. The
    // snapshot lets the authorization-failure path put the override
    // back if anything dropped it in between after all.
    let (mut previous_live_tun_override, mut previous_live_tun_epoch) =
        super::tun_manager::live_tun_snapshot();

    let run_config_path = paths.core_dir.join("run_config.yaml");
    #[cfg(target_os = "macos")]
    let prev_run_config = match tokio::fs::read(&run_config_path).await {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(format!("Failed to backup existing run_config.yaml: {e}"));
        }
    };
    #[cfg(target_os = "macos")]
    let mut run_config_guard = RunConfigRestoreGuard::new(
        app.clone(),
        run_config_path.clone(),
        prev_run_config,
        config_to_write.as_bytes().to_vec(),
        startup_stop_epoch,
    );
    // Replace the file under the reload-and-reconcile lock, off the
    // Tokio worker like the guard acquisition above: detached reload
    // threads hold that lock from their target re-check through the
    // PUT, and the start guard alone does not serialize against
    // them — it only makes their re-check fail. Taking the lock here
    // means a reload already in flight finishes its PUT (old file,
    // old core) before the file is replaced, and a reload that starts
    // after sees the guard and refuses. The lock is held only for the
    // synchronous write itself, never across awaits.
    #[cfg(target_os = "macos")]
    let preserve_rule_attribution = tun_active;
    #[cfg(not(target_os = "macos"))]
    let preserve_rule_attribution = false;
    let projection = tokio::task::spawn_blocking({
        let run_config_path_for_write = run_config_path.clone();
        let config_for_write = config_to_write.clone();
        move || {
            let _config = crate::prism::pipeline::RUN_CONFIG_LOCK
                .lock()
                .map_err(|error| format!("Run config lock poisoned: {error}"))?;
            let _sequence = crate::prism::pipeline::acquire_reload_reconcile_lock();
            let _cleanup = RUN_CONFIG_CLEANUP_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if user_stopped_since(startup_stop_epoch) {
                return Err(CORE_STOPPED_BEFORE_START.to_owned());
            }
            write_file_secure(&run_config_path_for_write, &config_for_write)?;
            if !preserve_rule_attribution {
                crate::prism::host::invalidate_rule_insert_cache();
                crate::prism::host::set_rule_annotations_confirmed(false);
            }
            Ok::<_, String>(projected.then_some(config_for_write))
        }
    })
    .await
    .map_err(|e| format!("Run config write task failed: {e}"))??;
    speed_test_listener.set_projection(projection);

    // Preflight passed, so the replacement core is going ahead: the
    // previous core's live TUN override ends here (see the snapshot
    // above) — unless this is the macOS TUN path, where the previous
    // root core keeps running until the privileged script replaces it:
    // there the override still describes the running core all the way
    // through the authorization dialog, and it is only dropped once
    // the script has run (the TUN branch below) or by the paths that
    // record a new state of their own (cleanup after a failed start,
    // adopting a surviving core). A failure that leaves the previous
    // core in place before the script runs — authorization never
    // reaching the script — therefore needs no restore at all. A hot
    // reload that confirmed a newer state for the still-running
    // previous core during preflight refreshes the snapshot first, so
    // the authorization-failure restore brings back the latest word on
    // that core, not the stale one.
    if super::tun_manager::live_tun_state_epoch() != previous_live_tun_epoch {
        (previous_live_tun_override, previous_live_tun_epoch) =
            super::tun_manager::live_tun_snapshot();
    }
    if !tun_active {
        super::tun_manager::clear_live_tun_override();
        previous_live_tun_epoch = super::tun_manager::live_tun_state_epoch();
    }
    // Only the macOS authorization-failure path below reads the snapshot;
    // on other platforms this read keeps the snapshot's assignments from
    // counting as unused under `-D warnings`.
    #[cfg(not(target_os = "macos"))]
    let _ = (previous_live_tun_override, previous_live_tun_epoch);

    #[cfg(target_os = "macos")]
    fn record_root_tun_state(
        lock: &mut CoreData,
        secret: String,
        active_config_name: Option<String>,
        port: u16,
        proxy_endpoint: Option<ProxyEndpoint>,
        owner: crate::kernel::supervisor::OwnedPid,
        replacement_confirmed: bool,
    ) {
        let previous_started_at = lock.started_at();
        let preserve_unknown = !replacement_confirmed && lock.runtime_reload_unconfirmed();
        lock.set_process(None);
        lock.set_last_secret(secret);
        lock.set_last_config_path(active_config_name);
        lock.set_last_custom_args(None);
        lock.set_last_port(Some(port));
        lock.set_last_proxy_endpoint(proxy_endpoint);
        lock.set_last_log_path(Some(get_tun_log_path()));
        let started_at = if replacement_confirmed || lock.privileged_owner() != Some(owner) {
            Some(std::time::Instant::now())
        } else {
            previous_started_at.or_else(|| Some(std::time::Instant::now()))
        };
        lock.set_started_at(started_at);
        lock.bind_privileged(owner);
        if preserve_unknown {
            lock.mark_runtime_reload_unconfirmed();
        }
    }

    /// Adopt a surviving root mihomo as this app's TUN core after a privileged
    /// cleanup could not stop it.
    ///
    /// Both callers are about to return an error, so this function has to do
    /// everything the caller therefore will not: record the root core
    /// executable, record `tun_enabled` (macOS startup reads that flag to choose
    /// the TUN path, so leaving it stale would start the next launch on the
    /// non-TUN path while a root TUN core holds the ports), reap the tracked
    /// child the script already terminated, and point `CoreState` at the
    /// process that is actually running so a later stop performs the privileged
    /// cleanup.
    ///
    /// Recording the executable matters for the same reason: this app is
    /// tracking a live root core, so every later cleanup path (`stop_core`,
    /// `disable_tun`, app exit) needs to know which binary that is. Falling back
    /// to `get_core_exe_path` there fails, or names a different file, once the
    /// managed binary has been replaced or removed — and then the root core
    /// survives the cleanup it was supposed to get.
    #[cfg(target_os = "macos")]
    async fn adopt_surviving_root_tun_core(
        app: &AppHandle,
        state: &CoreState,
        secret: &str,
        active_config_name: &Option<String>,
        controller: (u16, Option<crate::kernel::supervisor::OwnedPid>),
        proxy_endpoint: Option<ProxyEndpoint>,
        mut listener: crate::speed_test::DiagnosticRoute,
    ) -> Result<(), String> {
        let (config_port, expected) = controller;
        let exe = get_core_exe_path(app)?;
        let recorded = crate::kernel::supervisor::macos_root::recorded(&exe)?;
        if recorded.is_none()
            || recorded != expected
            || config_port == 0
            || secret.is_empty()
            || !crate::kernel::control::ready::root_health(
                recorded,
                config_port,
                secret,
                std::time::Duration::from_secs(1),
            )
            .await
            || crate::kernel::supervisor::macos_root::recorded(&exe)? != recorded
        {
            return Err(
                "Cannot verify surviving privileged kernel. Check TUN before restarting."
                    .to_owned(),
            );
        }
        record_running_root_core_exe(app);
        set_tun_mode(true);
        // The adopted core is running TUN, so record it in memory even
        // if the preference write fails; `record_tun_started` warns
        // about the failed write itself.
        let _ = super::tun_manager::record_tun_started(app);
        // The script already terminated any tracked child; reap it before
        // replacing the tracked state so it does not linger as a zombie.
        reap_tracked_child(app).await;
        if let Ok(mut lock) = lock_critical(&state.0, BackendModule::Core, codes::CORE_LOCK_FAILED)
        {
            record_root_tun_state(
                &mut lock,
                secret.to_owned(),
                active_config_name.clone(),
                config_port,
                proxy_endpoint,
                recorded.ok_or("Privileged launch receipt unavailable")?,
                false,
            );
        }
        // Cleanup could not stop this survivor, but startup did not confirm its
        // full configuration. Do not use the candidate as a DNS reload baseline.
        listener.confirmed_config = None;
        confirm_started_listener(app, listener).await;
        // The recorded state changed to a running TUN core, but the icon
        // still shows whatever the failed start painted last (the stop
        // inside it paints idle), and both callers return an error right
        // after this, so nothing else repaints it — in lightweight mode
        // there is no frontend sync to do it either. Repaint from the
        // recorded state here, once the state lock is released.
        refresh_tray_icon_after_start(app).await;
        crate::tray::rebuild_tray_menu_from_state_if_lightweight(app);
        Ok(())
    }

    /// Remember which binary the root core we are tracking actually runs.
    ///
    /// `restart_core_as_root` records this on its success path only, but this app can
    /// end up tracking a live root core it did *not* start successfully (a surviving
    /// core, or one adopted after a failed cleanup). Without recording it here,
    /// [`last_root_core_exe`] stays `None` or points at an earlier start's binary,
    /// and later cleanup (`stop_core`, `disable_tun`, app exit) has to guess via
    /// `get_core_exe_path` — which fails, or names a different file, once the managed
    /// binary has been replaced or removed while this root core is still running.
    ///
    /// Every caller runs right after the privileged script launched
    /// `get_core_exe_path`, so that path is the live core's binary and always
    /// replaces whatever an earlier start recorded.
    #[cfg(target_os = "macos")]
    fn record_running_root_core_exe(app: &AppHandle) {
        if let Ok(path) = get_core_exe_path(app) {
            super::tun_manager::record_root_core_exe(&path);
        }
    }

    /// Error text for a caller that failed while a root TUN core is still
    /// running. The caller treats the error as "nothing is running", so the
    /// message has to say otherwise. It deliberately carries no
    /// `TUN_START_FAILED_MARKER`: the adopted core is running and tracked, and
    /// the launch flow's retry without TUN would turn TUN off and kill it.
    #[cfg(target_os = "macos")]
    fn adopted_root_tun_core_error(err: &dyn std::fmt::Display) -> String {
        format!(
            "{err} ({}; stopping the core will clean it up)",
            super::tun_manager::ROOT_CORE_STILL_RUNNING
        )
    }

    /// Error text for a failed root TUN start, prefixed with
    /// [`TUN_START_FAILED_MARKER`](super::tun_manager::TUN_START_FAILED_MARKER)
    /// so the launch flow retries without TUN only for this failure.
    #[cfg(target_os = "macos")]
    fn tun_start_error(err: &dyn std::fmt::Display) -> String {
        format!("{}: {err}", super::tun_manager::TUN_START_FAILED_MARKER)
    }

    /// Reap the tracked child (if any) without holding the state lock across the
    /// blocking wait. Used on the TUN start path once the privileged script has
    /// terminated the verified child.
    #[cfg(target_os = "macos")]
    async fn reap_tracked_child(app: &AppHandle) {
        let tracked = {
            let state = app.state::<CoreState>();
            let mut guard = lock_best_effort(&state.0);
            guard.take_process()
        };
        if let Some(child) = tracked {
            let _ = tokio::task::spawn_blocking(move || terminate_child_process(child)).await;
        }
    }

    #[cfg(target_os = "macos")]
    async fn cleanup_tun_failure_and_persist(
        app: &AppHandle,
        state: &CoreState,
        run_config_guard: &mut RunConfigRestoreGuard,
    ) {
        run_config_guard.disable_tun_in_prev_content();
        set_tun_mode(false);
        // macOS startup reads this flag to choose the TUN path; recorded even
        // when the settings write fails so the fallback restart is non-TUN
        // (a failed write is already reported as a warning).
        let _ = super::tun_manager::record_tun_disabled(app);
        let tracked = if let Ok(mut lock) =
            lock_critical(&state.0, BackendModule::Core, codes::CORE_LOCK_FAILED)
        {
            // The privileged script already terminated any tracked child; reap it
            // so it does not linger as a zombie before the state is cleared.
            let tracked = lock.take_process();
            clear_stopped_core_state(&mut lock);
            tracked
        } else {
            None
        };
        if let Some(child) = tracked {
            // `terminate_child_process` sends SIGTERM, sleeps up to 500ms and
            // then blocks in `child.wait()`. The privileged script does not
            // always reach its kill step — the identity check runs before the
            // authorization dialog, and `ScriptRanStartTimeout` can fire
            // before that — so this path is reached with the child still alive,
            // and blocking an async worker for up to half a second would stall
            // every other task on it. Same `spawn_blocking` treatment as
            // `reap_tracked_child`.
            let _ = tokio::task::spawn_blocking(move || terminate_child_process(child)).await;
        }
        // The core this cleanup ran for is stopped, and every caller
        // returns the start error right after: repaint the tray here so
        // no caller can leave the stopped core's TUN state up — in
        // lightweight mode no frontend sync runs to correct it, and
        // this path does not go through `stop_core_inner`'s refresh.
        // The menu rebuild matters as much as the icon: the TUN item
        // still reads "on" without it, while `toggle_tun` already
        // decides from the recorded-off state, so a click on that item
        // would run the enable flow it claims is already running. No
        // locks are held at this point.
        refresh_tray_icon_after_start(app).await;
        crate::tray::rebuild_tray_menu_from_state_if_lightweight(app);
    }

    // Check if TUN mode is active via flag captured at start of startup
    #[cfg(target_os = "macos")]
    if tun_active {
        // The user stopped the core while this start ran: no authorization
        // prompt and no root core for a start they no longer want. The run
        // config guard puts the previous run config back.
        if user_stopped() {
            return Err(CORE_STOPPED_BEFORE_START.to_owned());
        }
        let previous_root_mode = super::tun_manager::is_tun_mode();
        let previous_root = super::tun_manager::managed_root(&exe_path).await?;
        if user_stopped() {
            return Err(CORE_STOPPED_BEFORE_START.to_owned());
        }
        let (secret, owner) = match restart_core_as_root(
            &app,
            true,
            startup_stop_epoch,
            std::sync::Arc::clone(&run_config_guard.candidate),
        )
        .await
        {
            Ok(s) => {
                crate::prism::host::invalidate_rule_insert_cache();
                crate::prism::host::set_rule_annotations_confirmed(false);
                s
            }
            Err(e) => {
                if !e.script_ran() {
                    // Authorization never reached the privileged script, so
                    // nothing was killed: no root core and no tracked child
                    // were touched. Preserve the tracked child (the user's
                    // still-running core) and its state, restore the previous
                    // run config via the guard, and surface the error. The
                    // live TUN override was kept for that still-running
                    // core; put the snapshot back in case anything dropped
                    // it in between — but only while nothing newer was
                    // recorded while the authorization dialog was open: a
                    // hot reload of the still-running core can confirm a
                    // newer state in that window, and the snapshot must
                    // not overwrite it. The conditional restore checks the
                    // generation and writes under one lock, so a newer
                    // result landing in between wins as well. A tray
                    // action taken during the dialog may have repainted
                    // the icon or menu from whatever state was current
                    // then, so repaint both after a restore.
                    if super::tun_manager::restore_live_tun_override_if_current(
                        &app,
                        previous_live_tun_override,
                        previous_live_tun_epoch,
                    ) {
                        refresh_tray_icon_after_start(&app).await;
                        crate::tray::rebuild_tray_menu_from_state_if_lightweight(&app);
                    }
                    return Err(tun_start_error(&e));
                }
                crate::prism::host::invalidate_rule_insert_cache();
                crate::prism::host::set_rule_annotations_confirmed(false);
                // The script ran and the root core writes to the TUN log, so that is the
                // log of this failed start.
                remember_failed_log(&state, Some(std::path::Path::new(&get_tun_log_path())));
                // The helper may have launched a new core. Do not restore
                // the previous file or attempt non-TUN recovery if the
                // receipt is inaccessible or changes during authentication.
                let observed = super::tun_manager::managed_root(&exe_path)
                    .await
                    .inspect_err(|_err| run_config_guard.disarm())?;
                let has_root = observed.is_some();
                // A delayed reload may read new credentials in the old process.
                let replacement_confirmed = crate::kernel::supervisor::receipt::replacement(
                    previous_root_mode,
                    previous_root,
                    observed,
                );
                if has_root && !replacement_confirmed {
                    // The recorded process may still serve the prior
                    // profile. Keep its identity and refuse a start-success
                    // result for the requested replacement.
                    run_config_guard.disarm();
                    record_running_root_core_exe(&app);
                    set_tun_mode(true);
                    {
                        let mut core = crate::backend_event::lock_best_effort(&state.0);
                        core.set_speed_test_listener(None);
                        core.set_speed_test_group_owned(None);
                        core.set_confirmed_runtime_config(None);
                        core.mark_runtime_reload_unconfirmed();
                    }
                    crate::speed_test::notify_reloaded(&app);
                    return Err(adopted_root_tun_core_error(&e));
                }
                if has_root
                    && config_port > 0
                    && !resolved_secret.is_empty()
                    && privileged_health_check(&exe_path, observed, config_port, &resolved_secret)
                        .await
                        .is_ok()
                {
                    if super::tun_manager::managed_root(&exe_path).await.as_ref() != Ok(&observed) {
                        run_config_guard.disarm();
                        return Err("Privileged kernel changed during authentication".to_owned());
                    }
                    // Newly started root core is actually running and responding; disarm guard and sync state.
                    // The script already terminated any tracked child; reap it before
                    // replacing the tracked state.
                    reap_tracked_child(&app).await;
                    // The script replaced the previous core, so its live
                    // TUN override (kept while it was still running) ends
                    // here; the icon refresh below then reads the new
                    // core's state from the preference it was started
                    // with.
                    super::tun_manager::clear_live_tun_override();
                    run_config_guard.disarm();
                    // This root core is being tracked even though
                    // `restart_core_as_root` reported failure, so remember its
                    // executable here too — later cleanup depends on it.
                    record_running_root_core_exe(&app);
                    set_tun_mode(true);
                    if let Ok(mut lock) =
                        lock_critical(&state.0, BackendModule::Core, codes::CORE_LOCK_FAILED)
                    {
                        record_root_tun_state(
                            &mut lock,
                            resolved_secret.clone(),
                            active_config_name.clone(),
                            config_port,
                            proxy_port,
                            observed.ok_or("Privileged launch receipt unavailable")?,
                            replacement_confirmed,
                        );
                    }
                    if !replacement_confirmed {
                        speed_test_listener.confirmed_config = None;
                        speed_test_listener.dns = crate::kernel::state::EffectiveDns::default();
                    }
                    confirm_started_listener(&app, speed_test_listener).await;
                    drop(core_start_guard);
                    notify_core_started(&app).await;
                    refresh_tray_icon_after_start(&app).await;
                    // Clearing the override above changed the state the
                    // tray's TUN item displays; the icon refresh alone
                    // leaves the lightweight menu on the previous state,
                    // so rebuild it alongside, as the other paths that
                    // change the displayed state do.
                    crate::tray::rebuild_tray_menu_from_state_if_lightweight(&app);
                    let app_reconcile = app.clone();
                    tokio::spawn(async move {
                        let _ = super::subscription::reconcile_global_mode_restore(&app_reconcile)
                            .await;
                    });
                    return Ok(CoreStartResult::published(&state));
                } else if has_root {
                    // Script ran (old root was killed), so the surviving root uses the new config.
                    // Cleanup is bound to the failed launch, even if the receipt changes.
                    let managed_exe = exe_path.clone();
                    let kill_res = tokio::task::spawn_blocking(move || {
                        super::tun_manager::stop_failed_launch(&managed_exe, observed)
                    })
                    .await;
                    let killed = matches!(&kill_res, Ok(Ok(())));
                    if killed {
                        cleanup_tun_failure_and_persist(&app, &state, &mut run_config_guard).await;
                        return Err(tun_start_error(&e));
                    }
                    run_config_guard.disarm();
                    // The surviving root core is the app's TUN core: adopt it so
                    // a later stop performs the privileged cleanup instead of
                    // deleting run_config while the root core keeps running.
                    adopt_surviving_root_tun_core(
                        &app,
                        &state,
                        &resolved_secret,
                        &active_config_name,
                        (config_port, observed),
                        proxy_port,
                        speed_test_listener,
                    )
                    .await?;
                    emit_warn!(
                        Core,
                        CORE_START_FAILED,
                        "Root TUN core adopted after failed restart: {e}"
                    );
                    return Err(adopted_root_tun_core_error(&e));
                } else {
                    cleanup_tun_failure_and_persist(&app, &state, &mut run_config_guard).await;
                }
                return Err(tun_start_error(&e));
            }
        };

        // The privileged script has now terminated the tracked child.
        // Reap it so its resources
        // are released and `CoreState` no longer references a dead process.
        reap_tracked_child(&app).await;
        // The script replaced the previous core, so its live TUN
        // override (kept while it was still running) ends here; the
        // starts below derive TUN from the preference instead.
        super::tun_manager::clear_live_tun_override();

        if config_port > 0 {
            if let Err(e) =
                privileged_health_check(&exe_path, Some(owner), config_port, &secret).await
            {
                // Cleanup is bound to the failed launch, even if the receipt changes.
                let managed_exe = exe_path.clone();
                let kill_res = tokio::task::spawn_blocking(move || {
                    super::tun_manager::stop_failed_launch(&managed_exe, Some(owner))
                })
                .await;
                let killed = matches!(&kill_res, Ok(Ok(())));
                if killed {
                    cleanup_tun_failure_and_persist(&app, &state, &mut run_config_guard).await;
                } else {
                    // Privileged cleanup could not stop root mihomo; it remains
                    // running with the new config. Disarm the restore guard so
                    // on-disk run_config.yaml stays in sync with the live core,
                    // then adopt the survivor exactly as the failed-restart
                    // branch above does — otherwise `tun_enabled` would still
                    // describe "no TUN core" while one holds the ports.
                    run_config_guard.disarm();
                    adopt_surviving_root_tun_core(
                        &app,
                        &state,
                        &secret,
                        &active_config_name,
                        (config_port, Some(owner)),
                        proxy_port,
                        speed_test_listener,
                    )
                    .await?;
                }
                if let Ok(Err(err)) = kill_res {
                    emit_warn!(
                        Core,
                        CORE_STOP_FAILED,
                        "Failed to clean up root mihomo process after health check failure: {err}"
                    );
                }
                emit_error!(
                    Core,
                    CORE_START_FAILED,
                    "Health check failed for root core on port {config_port}: {e}"
                );
                if killed {
                    return Err(tun_start_error(&e));
                }
                return Err(adopted_root_tun_core_error(&e));
            }
        }

        // Record uptime for the TUN start path after health check succeeds (restart_core_as_root spawns
        // mihomo with root privileges, bypassing regular process tracker).
        // Best-effort lock ensures state is recorded without blocking or holding
        // a !Send MutexGuard across any async yield point.
        {
            let mut lock = lock_best_effort(&state.0);
            record_root_tun_state(
                &mut lock,
                secret.clone(),
                active_config_name.clone(),
                config_port,
                proxy_port,
                owner,
                true,
            );
        }
        confirm_started_listener(&app, speed_test_listener).await;
        drop(core_start_guard);
        notify_core_started(&app).await;
        refresh_tray_icon_after_start(&app).await;
        // Clearing the override above changed the state the tray's TUN
        // item displays; the icon refresh alone leaves the lightweight
        // menu on the previous state, so rebuild it alongside, as the
        // other paths that change the displayed state do.
        crate::tray::rebuild_tray_menu_from_state_if_lightweight(&app);
        let app_reconcile = app.clone();
        tokio::spawn(async move {
            let _ = super::subscription::reconcile_global_mode_restore(&app_reconcile).await;
        });
        run_config_guard.disarm();
        return Ok(CoreStartResult::published(&state));
    }

    // The user stopped the core while this start waited (the preflight,
    // the port, the guard): the start they no longer want spawns nothing,
    // instead of running a core up to its health check only to stop it.
    // A stop racing the spawn itself is still caught after the start.
    if user_stopped() {
        return Err(CORE_STOPPED_BEFORE_START.to_owned());
    }

    // Capture both descriptors before launch. Only classified events reach the file.
    let mut attempted_log = None;
    let spawn_result = spawn_with_cache_retry(
        &exe_path,
        &safe_custom_args,
        &paths.core_dir,
        &paths.app_data_dir,
        &mut attempted_log,
        pool.as_ref(),
        #[cfg(target_os = "linux")]
        allow_file_caps,
    )
    .await;
    let (child, log_path, capture) = match spawn_result {
        Ok(spawned) => spawned,
        Err(e) => {
            remember_failed_log(&state, attempted_log.as_deref());
            return Err(e);
        }
    };
    let started_at = std::time::Instant::now();
    // On Windows the child is already in the Job: `spawn_with_cache_retry`
    // puts each core there as soon as it is spawned.

    // Use config port directly, rely on health check to verify
    let port = config_port;

    if let Err(e) = Box::pin(authenticated_health_check(
        &child,
        port,
        &resolved_secret,
        proxy_port,
    ))
    .await
    {
        #[cfg(windows)]
        capture
            .start_failed(
                child
                    .try_wait()
                    .ok()
                    .flatten()
                    .and_then(|status| status.code()),
            )
            .await;
        let _ = tokio::task::spawn_blocking(move || terminate_child_process(child)).await;
        remember_failed_log(&state, log_path.as_deref().or(attempted_log.as_deref()));
        return Err(e);
    }

    #[cfg(target_os = "linux")]
    if linux_tun && crate::kernel::guard::pending() {
        let owner = child.identity();
        if !matches!(
            tokio::task::spawn_blocking(move || crate::kernel::guard::sync_device(true, owner))
                .await,
            Ok(Ok(()))
        ) {
            let _terminated =
                tokio::task::spawn_blocking(move || terminate_child_process(child)).await;
            return Err(crate::kernel::guard::UNAVAILABLE.to_owned());
        }
    }

    // Note: MSL was set to 1000ms in root shell during TUN start if applicable.
    // Non-TUN mode does not need low MSL, and changing it requires root anyway.

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    let mut pending_listener = Some(speed_test_listener);
    if let Err((untracked_child, e)) = store_child_in_core_state(
        &state,
        child,
        resolved_secret,
        active_config_name,
        safe_custom_args,
        port,
        proxy_port,
        log_path.as_deref(),
        capture,
        started_at,
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        bridge,
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        &mut pending_listener,
    ) {
        let _ = tokio::task::spawn_blocking(move || terminate_child_process(untracked_child)).await;
        return Err(e);
    }

    #[cfg(target_os = "macos")]
    run_config_guard.disarm();

    // A stop during the health check could not see this child yet. Settle
    // that stop while diagnostics are still blocked by the start guard.
    stop_if_stopped_meanwhile(app.clone(), Ok(()), &user_stopped).await?;

    // The child is published and the health check already passed, so
    // the guard's job is done: the published state now carries the new
    // credentials, and a Prism write landing from here on re-injects
    // those instead of the previous run's. Release the guard here
    // instead of at the end of the function, so the notify and tray
    // refresh below do not keep Prism writes refused.
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    let pending_listener = Some(speed_test_listener);
    if let Some(listener) = pending_listener {
        confirm_started_listener(&app, listener).await;
    }
    let settled_start = CoreStartResult::published(&state);
    drop(core_start_guard);

    notify_core_started(&app).await;
    refresh_tray_icon_after_start(&app).await;
    let app_reconcile = app.clone();
    tokio::spawn(async move {
        let _ = super::subscription::reconcile_global_mode_restore(&app_reconcile).await;
    });

    Ok(settled_start)
}

/// Run a core start, turning a panic inside it into an error instead of
/// letting it take the whole app down.
pub(crate) async fn catch_start_panic<F>(start: F) -> Result<CoreStartResult, String>
where
    F: std::future::Future<Output = Result<CoreStartResult, String>> + Send,
{
    use futures_util::future::FutureExt as _;
    use std::panic::AssertUnwindSafe;

    AssertUnwindSafe(start)
        .catch_unwind()
        .await
        .map_err(|payload| {
            let msg = crate::backend_event::panic_to_string(payload);
            crate::emit_error!(Core, CORE_PANIC_GUARD, "Panic in start_core: {msg}");
            format!("Internal error in start_core: {msg}")
        })
        .and_then(std::convert::identity)
}

async fn start_after_stop(
    app: AppHandle,
    config_path: String,
    custom_args: Vec<String>,
    stop: u64,
) -> Result<CoreStartResult, String> {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    startup::retry_publication(&app, stop).await?;
    let Some(guard) = wait_for_start_lock(&CORE_START_LOCK, StartLockWait::Bounded).await else {
        return Err(CORE_ALREADY_STARTING.to_owned());
    };
    let intent = startup::StoppedStart::capture(&app, stop)?;
    let stopped = || user_stopped_since(stop);
    let mut slot = Some(guard);
    let result = Box::pin(start_core_locked(
        app.clone(),
        app.state(),
        StartInput {
            authorized: None,
            config_path,
            custom_args,
            secret: None,
            force: Some(true),
        },
        StartAdmission::AfterStop(&mut slot, &intent),
        stopped,
    ))
    .await;
    stop_if_stopped_meanwhile(app, result, stopped).await
}

/// Tauri command wrapper for `start_core_inner` with `catch_unwind` guard.
///
/// If the inner function panics, the error is caught and converted to a
/// user-facing error string, preventing the entire app from crashing.
#[tauri::command]
pub async fn start_core(
    window: tauri::WebviewWindow,
    app: AppHandle,
    config_path: String,
    custom_args: Vec<String>,
    force: Option<bool>,
    tun_retry: Option<TunRetry>,
    explicit_start: Option<bool>,
) -> Result<CoreStartResult, String> {
    if let Some(retry) = tun_retry {
        return catch_start_panic(retry.restart(app.clone(), app.state())).await;
    }
    let stop = user_stop_count();
    let main = crate::kernel::commands::main_document(
        window.label(),
        &window.url().map_err(|_url| "denied")?,
    );
    let explicit = explicit_start == Some(true) && main;
    let recovered = explicit && startup::retry_protection(&app, stop).await?;
    let resume = explicit && !startup::is_ordinary(&app);
    if recovered || (resume && startup::retry_host(&window, &app, stop).await?) {
        let slot = app.state::<CoreState>();
        let core = slot.0.lock().map_err(|_lock| CORE_START_SUPERSEDED)?;
        let run = core.run_ref().ok_or(CORE_START_SUPERSEDED)?;
        if core.instance_revision() != run.instance
            || core.started_at().is_none()
            || core.runtime_reload_unconfirmed()
            || user_stopped_since(stop)
        {
            return Err(CORE_START_SUPERSEDED.to_owned());
        }
        return Ok(CoreStartResult {
            run: Some(run),
            already_running: true,
            managed: core.extension_session().is_some(),
            ..CoreStartResult::default()
        });
    }
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    let saved = ((resume || !force.unwrap_or(false)) && custom_args.is_empty() && main)
        .then(|| (app.clone(), config_path.clone(), stop));
    let result = if resume {
        catch_start_panic(Box::pin(start_after_stop(
            app,
            config_path,
            custom_args,
            stop,
        )))
        .await
    } else {
        catch_start_panic(start_core_inner(
            app.clone(),
            app.state(),
            config_path,
            custom_args,
            None,
            force,
        ))
        .await
    };
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    if matches!(&result, Err(error) if error == "KERNEL_HANDOFF_REQUIRED") {
        if let Some((app, profile, stop)) = saved {
            return catch_start_panic(Box::pin(crate::kernel::prepared::profile::launch(
                app, profile, stop,
            )))
            .await;
        }
    }
    result
}

/// A queued wake cannot restart a different process, a new delivery on the
/// same process, or a controller which recovered while waiting for the lock.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(super) async fn start_core_after_pending(
    app: AppHandle,
    state: State<'_, CoreState>,
    wake: &super::resume::Wake,
) -> Result<CoreStartResult, String> {
    startup::wait_for_ordinary(&app).await?;
    let mut slot = Some(CORE_START_LOCK.lock().await);
    if user_stopped_since(wake.stops) {
        return Err(CORE_STOPPED_BEFORE_START.to_owned());
    }
    if !wake.current(&state) {
        return Err(CORE_START_SUPERSEDED.to_owned());
    }
    let result = Box::pin(start_core_recorded(
        app.clone(),
        state,
        Some(true),
        Some(Some(wake.started)),
        Some(wake.stops),
        StartAdmission::Wake(&mut slot, wake),
    ))
    .await;
    stop_if_stopped_meanwhile(app, result, || user_stopped_since(wake.stops)).await
}

/// A start by a caller that already holds [`CORE_START_LOCK`] (the guard it
/// passes in): the
/// updater takes it before stopping the core and keeps it until the new
/// binary runs or the old one is back, so no other start runs a missing or
/// failed binary in between. Reads the profile, arguments and secret now,
/// like [`start_core_after_pending`].
///
/// With `expect_user_stops` (a [`user_stop_count`] read before the caller
/// decided to restart) it returns [`CORE_STOPPED_BEFORE_START`] when the user
/// stopped the core before the new one ran, and [`CORE_STOPPED_MEANWHILE`]
/// when the core it started was stopped again. A Stop does
/// not take the start lock, so one that lands while the new core is not
/// recorded yet finds nothing to stop; the core this start brought up is
/// then stopped here (when that stop fails, the start's result is returned,
/// since the core runs). A Stop counted after that check finds it recorded.
pub async fn start_core_holding_lock(
    app: AppHandle,
    state: State<'_, CoreState>,
    force: Option<bool>,
    expect_started_at: Option<Option<std::time::Instant>>,
    expect_user_stops: Option<u64>,
    _held: &tokio::sync::MutexGuard<'static, ()>,
) -> Result<CoreStartResult, String> {
    let user_stopped = || expect_user_stops.is_some_and(user_stopped_since);
    if user_stopped() {
        return Err(CORE_STOPPED_BEFORE_START.to_owned());
    }
    let app_for_stop = app.clone();
    let result = Box::pin(start_core_recorded(
        app,
        state,
        force,
        expect_started_at,
        expect_user_stops,
        StartAdmission::Exclusive,
    ))
    .await;
    stop_if_stopped_meanwhile(app_for_stop, result, user_stopped).await
}

/// After a start: when it brought a core up and `user_stopped` says the
/// user stopped the core while it ran, stop that core again and return
/// [`CORE_STOPPED_MEANWHILE`]. A failed start that left a root TUN core
/// running and tracked counts as one that brought a core up. When that stop
/// fails, the start's result is returned, since the core runs.
async fn stop_if_stopped_meanwhile<T>(
    app: AppHandle,
    result: Result<T, String>,
    user_stopped: impl Fn() -> bool,
) -> Result<T, String> {
    let core_runs = match &result {
        Ok(_) => true,
        Err(e) => e.contains(super::tun_manager::ROOT_CORE_STILL_RUNNING),
    };
    if !core_runs {
        // A failed root TUN start that left no core is retried without TUN
        // by the frontend (it looks for the marker): not once the user
        // stopped the core meanwhile, as the retry would bring up a core
        // they stopped. It stays a failed start.
        return match result {
            Err(e) if user_stopped() => Err(tun_retry_dropped(&e)),
            other => other,
        };
    }
    if !user_stopped() {
        return result;
    }
    let stop_res = tokio::task::spawn_blocking(move || {
        let stop_state = app.state::<CoreState>();
        let res = stop_core_inner(&app, &stop_state);
        // A stop can report a cleanup error after it confirmed the core
        // gone and cleared its state: what counts is whether one is left.
        let still_tracked = {
            let lock = stop_state
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            lock.process().is_some() || lock.started_at().is_some()
        };
        (res, still_tracked)
    })
    .await
    .unwrap_or_else(|e| (Err(format!("Failed to stop core: {e}")), true));
    if let (Err(e), still_tracked) = &stop_res {
        emit_warn!(
            Core,
            CORE_STOP_FAILED,
            "Failed to stop the core started while the user stopped it: {e}"
        );
        if *still_tracked {
            // The core it brought up still runs: report the start, not a
            // stop that did not happen (the updater would otherwise drop
            // its backup and tell the user the core is stopped).
            return result;
        }
    }
    match result {
        Ok(_) => Err(CORE_STOPPED_MEANWHILE.to_owned()),
        // A start that failed stays a failure (the updater rolls back the
        // binary that failed its checks), now with no core left running.
        Err(e) => Err(failed_start_stopped(&e)),
    }
}

/// A failed start's error once the user stopped the core meanwhile, when
/// it left no core: without the TUN-failure marker, so the frontend does not
/// start the core again without TUN. Any other error is kept as it is.
fn tun_retry_dropped(error: &str) -> String {
    let marker = super::tun_manager::TUN_START_FAILED_MARKER;
    error.strip_prefix(marker).map_or_else(
        || error.to_owned(),
        |rest| {
            format!(
                "{}; not retried without TUN, as the user stopped the core meanwhile",
                rest.trim_start_matches(':').trim_start()
            )
        },
    )
}

/// The error of a failed start whose leftover root TUN core was stopped
/// since: it no longer says a core still runs.
fn failed_start_stopped(error: &str) -> String {
    format!(
        "{}; that core was stopped, as the user stopped the core meanwhile",
        error.replace(
            super::tun_manager::ROOT_CORE_STILL_RUNNING,
            "a root TUN core was left running"
        )
    )
}

/// The start of [`start_core_holding_lock`]: the profile, arguments and
/// secret recorded for the core (or saved in the settings), read now.
/// `expect_user_stops` is passed on so a macOS TUN start skips its root
/// restart once the user stopped the core.
async fn start_core_recorded(
    app: AppHandle,
    state: State<'_, CoreState>,
    force: Option<bool>,
    expect_started_at: Option<Option<std::time::Instant>>,
    expect_user_stops: Option<u64>,
    admission: StartAdmission<'_>,
) -> Result<CoreStartResult, String> {
    catch_start_panic(async move {
        startup::require_ordinary(&app)?;
        if superseded_since(&state, expect_started_at) {
            return Err(CORE_START_SUPERSEDED.to_owned());
        }
        let (recorded_config, recorded_args, secret) = {
            let lock = state
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let secret = if lock.last_secret().is_empty() {
                None
            } else {
                Some(lock.last_secret().to_owned())
            };
            (
                lock.last_config_path().map(String::from),
                lock.last_custom_args().map(Vec::from),
                secret,
            )
        };
        // No start recorded (the first one failed before it got that far):
        // the profile and arguments the user saved, as the page starts with.
        let saved = if recorded_config.is_none() {
            app.try_state::<crate::SettingsState>()
                .map(|settings_state| {
                    let settings = settings_state
                        .0
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    (settings.last_config.clone(), settings.custom_args.clone())
                })
        } else {
            None
        };
        let (config_path, custom_args) =
            restart_profile_and_args(recorded_config, recorded_args, saved);
        Box::pin(start_core_locked(
            app,
            state,
            StartInput {
                authorized: None,
                config_path,
                custom_args,
                secret,
                force,
            },
            admission,
            move || expect_user_stops.is_some_and(user_stopped_since),
        ))
        .await
    })
    .await
}

/// The profile and arguments a restart runs: those of the start recorded in
/// the core state; with no profile recorded, the one saved in the settings
/// (`saved`: profile, arguments), as the page starts the core with, but the
/// recorded arguments when a start recorded them (one that ran the minimal
/// config records no profile); with neither, `config.yaml` and no arguments.
fn restart_profile_and_args(
    recorded_config: Option<String>,
    recorded_args: Option<Vec<String>>,
    saved: Option<(Option<String>, Vec<String>)>,
) -> (String, Vec<String>) {
    if let Some(config) = recorded_config {
        return (config, recorded_args.unwrap_or_default());
    }
    let (saved_config, saved_args) = saved.unwrap_or_default();
    (
        saved_config.unwrap_or_else(|| "config.yaml".to_owned()),
        recorded_args.unwrap_or(saved_args),
    )
}

/// A trial's exact handle and accepted text are the rollback owner's proof,
/// even after an exit. Readers may report the exit but cannot consume it.
fn poll_foreground_exit(core: &mut CoreData, ordinary: bool) -> std::io::Result<bool> {
    let Some(child) = core.process() else {
        return Ok(false);
    };
    let exited = child.poll_exit()?;
    if exited && ordinary {
        clear_stopped_core_state(core);
    }
    Ok(exited)
}

pub(crate) fn read_exit(app: &AppHandle, core: &mut CoreData) -> std::io::Result<bool> {
    poll_foreground_exit(core, startup::is_ordinary(app))
}

/// Clear all state fields that become stale when the core process stops.
pub(crate) fn clear_stopped_core_state(lock: &mut CoreData) {
    if lock.extension_session().is_some() {
        return;
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        super::tun_manager::set_tun_mode(false);
        super::tun_manager::clear_live_tun_override();
    }
    lock.set_started_at(None);
    lock.set_process(None);
    lock.set_last_port(None);
    lock.set_last_proxy_endpoint(None);
    lock.set_speed_test_listener(None);
    lock.set_speed_test_group_owned(None);
    lock.set_confirmed_runtime_config(None);
}

#[cfg(any(windows, target_os = "macos", test))]
pub(super) struct BundledStop {
    revision: u64,
    child: Option<ChildStop>,
}

#[cfg(any(windows, target_os = "macos", test))]
pub(super) struct StoppedBundled(BundledStop);

#[cfg(any(windows, target_os = "macos", test))]
impl BundledStop {
    pub(super) fn capture(core: &CoreData) -> Option<Self> {
        core.extension_session().is_none().then(|| Self {
            revision: core.instance_revision(),
            child: core.process().map(ManagedChild::stop_request),
        })
    }

    pub(super) fn execute(self) -> std::io::Result<StoppedBundled> {
        self.terminate_with(ChildStop::execute)
    }

    fn terminate_with(
        self,
        terminate: impl FnOnce(&ChildStop) -> std::io::Result<()>,
    ) -> std::io::Result<StoppedBundled> {
        if let Some(child) = &self.child {
            terminate(child)?;
        }
        Ok(StoppedBundled(self))
    }
}

#[cfg(any(windows, target_os = "macos", test))]
impl StoppedBundled {
    pub(super) fn finish(self, core: &mut CoreData) -> Result<(), String> {
        if core.extension_session().is_some() {
            return Err(CORE_START_SUPERSEDED.to_owned());
        }
        let BundledStop { revision, child } = self.0;
        // A simultaneous uptime read can reap the same exit first.
        if child.is_some()
            && revision.checked_add(1) == Some(core.instance_revision())
            && core.started_at().is_none()
            && core.process().is_none()
            && core.run_ref().is_none()
        {
            return Ok(());
        }
        let same_child = match (&child, core.process()) {
            (Some(request), Some(current)) => request.owns(current),
            (None, None) => true,
            _ => false,
        };
        if revision != core.instance_revision() || !same_child {
            return Err(CORE_START_SUPERSEDED.to_owned());
        }
        clear_stopped_core_state(core);
        Ok(())
    }
}

pub(super) fn terminate_child_process(child: ManagedChild) -> Result<(), String> {
    child
        .terminate()
        .map_err(|err| format!("Failed to stop kernel: {err}"))
}

/// Internal: stop the core process (no rate limiter reset).
pub fn stop_core_inner(app: &AppHandle, state: &CoreState) -> Result<(), String> {
    let _diagnostics = crate::speed_test::ReloadGuard::acquire();
    // During handoff the foreground slot may be temporarily empty. Persist
    // the user's request before sampling it, including during application quit.
    let deliberate = USER_STOPS_RUNNING.load(std::sync::atomic::Ordering::SeqCst) > 0;
    let persisted = if deliberate {
        persist_kernel_stop(app)
    } else {
        Ok(())
    };
    #[cfg(any(windows, target_os = "macos"))]
    let stop;
    let (extension, delivery) = {
        let lock = lock_critical(&state.0, BackendModule::Core, codes::CORE_LOCK_FAILED)?;
        #[cfg(any(windows, target_os = "macos"))]
        {
            stop = BundledStop::capture(&lock);
        }
        let extension = lock
            .extension_session()
            .map(super::session::ExtensionSession::stop_request);
        let delivery = lock
            .applied()
            .filter(|config| {
                extension.is_none()
                    && lock.started_at().is_some()
                    && !lock.runtime_reload_unconfirmed()
                    && startup::is_ordinary(app)
                    && config.run.instance == lock.instance_revision()
            })
            .map(|config| (config.run.instance, std::sync::Arc::clone(&config.text)));
        drop(lock);
        (extension, delivery)
    };
    if let Some(request) = extension {
        let root = resolve_app_paths(app)?.app_data_dir.join("kernels");
        match zephyr_kernel_install::recovery::Store::existing(&root) {
            Ok(Some(mut store)) => request.execute(&mut store, &state.0),
            Err(error)
                if deliberate
                    && persisted.is_ok()
                    && error.kind() == std::io::ErrorKind::WouldBlock =>
            {
                request.interrupt(&state.0)
            }
            Ok(None) | Err(_) => return Err("Extension recovery is busy or unavailable".to_owned()),
        }
        .map_err(|_io| "Extension stop requires reconciliation")?;
        let handle = app.clone();
        std::thread::spawn(move || crate::tray::refresh_tray_icon(&handle));
        return Ok(());
    }
    // Only a legacy launch without a tracked child can use the old receipt.
    // A supervised root process is retired through its own authenticated pipe.
    #[cfg(target_os = "macos")]
    let legacy = stop.as_ref().is_some_and(|request| request.child.is_none());
    #[cfg(target_os = "macos")]
    let root_kill_err = {
        let mut err = None;
        if legacy && super::tun_manager::is_tun_mode() {
            // Scope the privileged cleanup to this app's managed core: an
            // unrelated root mihomo service must never be terminated, and it
            // must not keep the app's own cleanup state alive either.
            // Prefer the executable recorded when the root core was started:
            // the managed binary may have been replaced or removed while it runs.
            let managed_exe = managed_core_exe_path(app);
            if super::tun_manager::has_managed_root_mihomo(managed_exe.as_deref()) {
                if let Err(e) = super::tun_manager::kill_managed_root_mihomo_as_root_verified(
                    managed_exe.as_deref(),
                ) {
                    emit_warn!(
                        Core,
                        CORE_STOP_FAILED,
                        "Failed to kill root mihomo process on stop: {e}"
                    );
                    err = Some(format!("Failed to kill root mihomo process on stop: {e}"));
                }
            }
            if !super::tun_manager::has_managed_root_mihomo(managed_exe.as_deref()) {
                super::tun_manager::set_tun_mode(false);
            }
        }
        err
    };

    #[cfg(target_os = "macos")]
    let still_running_root = legacy && super::tun_manager::is_tun_mode() && {
        let managed_exe = managed_core_exe_path(app);
        super::tun_manager::has_managed_root_mihomo(managed_exe.as_deref())
    };
    #[cfg(not(target_os = "macos"))]
    let still_running_root = false;

    #[cfg(any(windows, target_os = "macos"))]
    if !still_running_root {
        let stopped = stop
            .ok_or(CORE_START_SUPERSEDED)?
            .execute()
            .map_err(|err| format!("Failed to stop kernel: {err}"))?;
        let _cleanup = RUN_CONFIG_CLEANUP_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut core = lock_critical(&state.0, BackendModule::Core, codes::CORE_LOCK_FAILED)?;
        stopped.finish(&mut core)?;
        drop(core);
        cleanup_run_config(app, state, delivery);
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    let child = {
        let mut lock = state
            .0
            .lock()
            .map_err(|e| format!("Failed to lock state: {e}"))?;
        if lock.extension_session().is_some() {
            return Err("Kernel session changed during stop".to_owned());
        }
        let child = lock.take_process();
        if !still_running_root {
            clear_stopped_core_state(&mut lock);
        }
        drop(lock);
        child
    };

    #[cfg(not(any(windows, target_os = "macos")))]
    if let Some(child_process) = child {
        terminate_child_process(child_process)?;
    }

    if !still_running_root {
        // The core a live TUN override could describe is gone.
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            super::tun_manager::clear_live_tun_override();
            let _cleanup = RUN_CONFIG_CLEANUP_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cleanup_run_config(app, state, delivery);
        }
        // The state the tray's TUN item displays changes with the stop:
        // while the core ran it answered the live state, now it answers
        // the saved preference, and the two differ exactly when an
        // override hot-reload flipped TUN without touching the
        // preference. Rebuild the reduced menu alongside the icon
        // refresh below, or lightweight mode keeps showing the running
        // core's state for a core that is no longer there. This runs
        // after the core-state lock above was released, like the other
        // stop/start paths that rebuild it.
        crate::tray::rebuild_tray_menu_from_state_if_lightweight(app);
        // The tray icon is backend-owned in lightweight mode, where no
        // frontend sync runs: repaint it now, or the stopped core keeps
        // showing the TUN / system-proxy icon it had while running. On a
        // detached thread: the repaint's status read can shell out to the
        // system proxy tools, and the tray quit path calls this function
        // directly on the main thread — quitting must not block on that
        // lookup. A stop that a restart follows is safe too: the start's
        // own refresh reads later and wins the icon claim.
        let app_for_icon = app.clone();
        std::thread::spawn(move || crate::tray::refresh_tray_icon(&app_for_icon));
    }

    #[cfg(target_os = "macos")]
    if let Some(err) = root_kill_err {
        return Err(err);
    }

    persisted
}

// Stop and prepared-build rollback must not recreate each other's retired file.
pub(crate) static RUN_CONFIG_CLEANUP_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Caller owns `RUN_CONFIG_CLEANUP_LOCK`, but not the foreground mutex.
fn cleanup_run_config(
    app: &AppHandle,
    state: &CoreState,
    delivery: Option<(u64, std::sync::Arc<crate::kernel::state::AcceptedText>)>,
) {
    use sha2::{Digest as _, Sha256};
    let Some((instance, text)) = delivery else {
        return;
    };
    let Ok(paths) = resolve_app_paths(app) else {
        return;
    };
    let retired = || {
        state.0.lock().is_ok_and(|slot| {
            instance.checked_add(1) == Some(slot.instance_revision())
                && slot.run_ref().is_none()
                && slot.process().is_none()
                && slot.started_at().is_none()
                && startup::is_ordinary(app)
        })
    };
    // The stop marker is a veto, never evidence of ownership of this name.
    let Ok(file) = zephyr_kernel_install::ProviderFile::verify(
        &paths.core_dir,
        "run_config.yaml",
        Sha256::digest(text.delivered().as_bytes()).into(),
        &retired,
    ) else {
        return;
    };
    if retired() && file.retire_private(&paths.core_dir).is_err() {
        emit_warn!(
            Core,
            CORE_STOP_FAILED,
            "Could not retire the verified run configuration"
        );
    }
}

#[tauri::command]
pub async fn stop_core(app: AppHandle) -> Result<String, String> {
    let _user_stop = note_user_stop();
    let app_clone = app.clone();
    tokio::task::spawn_blocking(move || {
        let state = app_clone.state::<CoreState>();
        stop_core_inner(&app_clone, &state)
    })
    .await
    .map_err(|e| format!("Failed to stop core: {e}"))??;
    Ok("Core stopped and cleaned up".to_owned())
}

/// Returns the number of seconds since mihomo was spawned, or `None` if the
/// core is not running.  Uses the monotonic timestamp recorded at spawn in
/// `CoreData::started_at` (`std::time::Instant`), immune to system clock changes.
#[tauri::command]
pub async fn get_core_uptime(app: AppHandle) -> Result<Option<u64>, String> {
    let state = app.state::<CoreState>();
    let mut lock = lock_critical(&state.0, BackendModule::Core, codes::CORE_LOCK_FAILED)?;
    // If we have a Child handle, verify liveness via try_wait().
    // Distinguish "process exited" from "try_wait error" — only clear
    // started_at when the process actually exited.
    match read_exit(&app, &mut lock) {
        Ok(true) => return Ok(None),
        Ok(false) => {}
        Err(e) => {
            emit_warn!(
                Core,
                CORE_HEALTH_CHECK_FAILED,
                "Failed to check core process status: {}",
                e
            );
        }
    }
    // If there's no Child (e.g. macOS TUN mode where mihomo is started as root),
    // we cannot check process liveness via try_wait(). We trust started_at as a
    // best-effort uptime. Known limitation: if the root-spawned process exits
    // unexpectedly, this branch will continue reporting stale uptime until the
    // next start_core/stop_core call clears started_at. The frontend mitigates
    // this by re-syncing uptime every 30 seconds and detecting core stops via
    // traffic WS disconnection and connection API failures.
    match lock.started_at() {
        Some(start) => {
            let elapsed = start.elapsed().as_secs();
            Ok(Some(elapsed))
        }
        None => Ok(None),
    }
}

#[tauri::command]
pub async fn get_core_version(app: AppHandle, fresh: Option<bool>) -> Result<String, String> {
    read_core_version(app, !fresh.unwrap_or(false)).await
}

/// Update decisions must query the executable even if a display label exists.
pub(crate) async fn read_core_version(app: AppHandle, display: bool) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let paths = ensure_app_storage(&app)?;
        let exe_path = find_core_exe(&paths.core_dir)?;
        let probe = || {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            ensure_executable(&exe_path)?;
            get_core_version_with_io(&RealProcessIo, &exe_path)
        };
        if !display {
            return probe();
        }
        crate::kernel::version_cache::display_or_probe(
            &paths.app_data_dir.join("kernels"),
            zephyr_kernel::KernelKind::Mihomo,
            &exe_path,
            probe,
        )
    })
    .await
    .map_err(|_join| "Kernel version task failed".to_owned())?
}

pub(crate) fn get_core_version_with_io<I: ProcessIo>(
    io: &I,
    exe_path: &Path,
) -> Result<String, String> {
    let [arg] = zephyr_kernel::mihomo::DESCRIPTOR.version_args else {
        return Err("Missing kernel version argument".to_owned());
    };
    let output = io.run_command_output(exe_path, arg)?;
    if !output.status.success() {
        return Err("Kernel version probe failed".to_owned());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_version_output(&stdout))
}

/// Ending cores on Windows, with real processes: copies of `cmd.exe` named
/// like the core, each waiting on its input.
#[cfg(all(test, target_os = "windows"))]
#[allow(clippy::unwrap_used)]
mod windows_kill_tests {
    use super::*;
    use std::os::windows::io::AsRawHandle as _;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(10);

    fn spawn_core_copy(dir: &Path) -> Child {
        std::fs::create_dir_all(dir).unwrap();
        let system_root = std::env::var_os("SystemRoot")
            .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        let exe = dir.join("mihomo.exe");
        std::fs::copy(system_root.join("System32").join("cmd.exe"), &exe).unwrap();
        Command::new(&exe)
            .args(["/d", "/q", "/k"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn exits_in_time(child: &mut Child) -> bool {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if child.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    fn end(mut child: Child) {
        let _ = child.kill();
        let _ = child.wait();
    }

    // occupied() snapshots every mihomo.exe, including the copies terminated by
    // the Job tests. A PID disappearing before OpenProcess fails closed.
    static JOB_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn matching_image_without_an_owned_handle_only_blocks_start() {
        let _serial = JOB_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = tempfile::tempdir().unwrap();
        let core_dir = tmp.path().join("core");
        let mut owned = spawn_core_copy(&core_dir);
        let mut other = spawn_core_copy(&tmp.path().join("other-client"));
        let mut nested = spawn_core_copy(&core_dir.join("old"));

        assert!(win_stray::occupied(&core_dir));
        assert!(owned.try_wait().unwrap().is_none());
        end(owned);
        assert!(!win_stray::occupied(&core_dir));
        assert!(
            other.try_wait().unwrap().is_none(),
            "another program's mihomo.exe was ended"
        );
        assert!(
            nested.try_wait().unwrap().is_none(),
            "a mihomo.exe below the core dir was ended"
        );
        end(other);
        end(nested);
    }

    #[test]
    fn the_cores_in_the_job_are_ended_and_the_job_takes_later_ones() {
        let _serial = JOB_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = tempfile::tempdir().unwrap();
        let mut first = spawn_core_copy(&tmp.path().join("first"));
        assert!(win_job::assign_to_job(first.as_raw_handle() as _));

        win_job::terminate_all(WAIT);
        assert!(exits_in_time(&mut first), "the core in the Job runs on");

        // The Job is not terminated as a whole, so a core started later
        // still goes into it and is ended with it.
        let mut second = spawn_core_copy(&tmp.path().join("second"));
        assert!(win_job::assign_to_job(second.as_raw_handle() as _));
        win_job::terminate_all(WAIT);
        assert!(exits_in_time(&mut second), "the later core runs on");
    }

    #[test]
    fn a_process_outside_the_job_is_not_ended_with_it() {
        let _serial = JOB_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = tempfile::tempdir().unwrap();
        let mut inside = spawn_core_copy(&tmp.path().join("inside"));
        assert!(win_job::assign_to_job(inside.as_raw_handle() as _));
        let mut outside = spawn_core_copy(&tmp.path().join("outside"));
        assert!(win_job::contains(inside.as_raw_handle() as _));
        assert!(!win_job::contains(outside.as_raw_handle() as _));

        win_job::terminate_all(WAIT);

        assert!(exits_in_time(&mut inside), "the core in the Job runs on");
        assert!(
            outside.try_wait().unwrap().is_none(),
            "a process outside the Job was ended"
        );
        end(outside);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn preparation_releases_start_lock_and_cancellation_cannot_unlock_a_successor() {
        static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let mut slot = Some(LOCK.lock().await);
        StartAdmission::Ordinary(&mut slot).release_for_check();
        let successor = LOCK.try_lock().unwrap();
        let mut pending =
            Box::pin(async { StartAdmission::Ordinary(&mut slot).reacquire(&LOCK).await });
        assert!(futures_util::poll!(&mut pending).is_pending());
        drop(pending);
        assert!(slot.is_none());
        assert!(LOCK.try_lock().is_err());
        drop(successor);
        StartAdmission::Ordinary(&mut slot)
            .reacquire(&LOCK)
            .await
            .unwrap();
        assert!(LOCK.try_lock().is_err());
        drop(slot);
        assert!(LOCK.try_lock().is_ok());
    }

    #[test]
    fn tun_retry_does_not_authorize_a_fallback_or_changed_profile() {
        let source = |name: &str, original: &str| ProfileSource {
            name: name.to_owned(),
            original: original.to_owned(),
        };
        let mut core = CoreData::new();
        core.set_started_at(Some(std::time::Instant::now()));
        core.set_confirmed_runtime_config(Some("mode: rule".to_owned()));
        let run = core.run_ref().unwrap();
        let authorized = AuthorizedProfile {
            run,
            source: Some(std::sync::Arc::new(source("a.yaml", "rule"))),
        };
        assert!(authorized.matches(Some(&source("a.yaml", "rule"))));
        assert!(!authorized.matches(Some(&source("b.yaml", "rule"))));
        assert!(!authorized.matches(Some(&source("a.yaml", "direct"))));
        assert!(!authorized.matches(None));
        let retry: TunRetry =
            serde_json::from_value(serde_json::json!({"run": run, "stops":user_stop_count()}))
                .unwrap();
        assert_eq!(retry.run.bundled(&core), Some(run));
        core.set_confirmed_runtime_config(Some("mode: global".to_owned()));
        assert!(retry.input(&core).is_err());
        assert!(retry.run.bundled(&core).is_none());
        core.set_started_at(None);
        assert!(retry.input(&core).is_err());
        core.set_started_at(Some(std::time::Instant::now()));
        core.set_confirmed_runtime_config(Some("mode: rule".to_owned()));
        assert!(retry.input(&core).is_err());
        assert!(retry.run.bundled(&core).is_none());
    }

    #[test]
    fn force_or_profile_replacement_preserves_the_service_run() {
        use zephyr_kernel::control::{Fact, RuntimeFacts};
        let mut core = CoreData::new();
        assert!(replacement_allowed(&mut core).is_ok());
        core.set_started_at(Some(std::time::Instant::now()));
        core.set_last_port(Some(9090));
        core.set_last_config_path(Some("live.yaml".to_owned()));
        core.set_confirmed_runtime_config(Some("tun: {enable: true}".to_owned()));
        let live = core.run_ref().unwrap();
        core.set_runtime_facts(RuntimeFacts {
            tun_enabled: Fact::Observed(true),
            ..RuntimeFacts::UNKNOWN
        });
        for (force, profile) in [(true, "live.yaml"), (false, "new.yaml")] {
            assert!(force || !runs_requested_config(core.last_config_path(), profile, false));
            assert!(replacement_allowed(&mut core)
                .unwrap_err()
                .starts_with("TUN_SERVICE_ACTIVE:"));
            assert_eq!(core.run_ref(), Some(live));
            assert_eq!(core.last_port(), Some(9090));
            assert_eq!(core.runtime_facts().tun_enabled, Fact::Observed(true));
        }
        clear_stopped_core_state(&mut core);
        assert!(replacement_allowed(&mut core).is_ok());
    }

    #[cfg(unix)]
    fn running_device(core: &mut CoreData) -> std::process::ChildStdin {
        use zephyr_kernel::control::{Fact, RuntimeFacts};
        let (child, input) = crate::kernel::supervisor::waiting_child();
        if core.started_at().is_none() {
            core.set_started_at(Some(std::time::Instant::now()));
        }
        core.set_process(Some(child));
        core.set_confirmed_runtime_config(Some("tun: {enable: true}".to_owned()));
        core.set_runtime_facts(RuntimeFacts {
            tun_enabled: Fact::Observed(true),
            ..RuntimeFacts::UNKNOWN
        });
        input
    }

    #[cfg(unix)]
    #[test]
    fn failed_stop_keeps_the_device_and_handle_until_confirmed_retry() {
        let mut core = CoreData::new();
        let _input = running_device(&mut core);
        let run = core.run_ref().unwrap();
        let stop = BundledStop::capture(&core).unwrap();
        assert!(stop
            .terminate_with(|_| Err(std::io::ErrorKind::TimedOut.into()))
            .is_err());
        assert_eq!(core.run_ref(), Some(run));
        assert!(core.process().unwrap().try_wait().unwrap().is_none());
        assert!(replacement_allowed(&mut core).is_err());

        let stopped = BundledStop::capture(&core).unwrap().execute().unwrap();
        assert!(core.process().unwrap().try_wait().unwrap().is_some());
        stopped.finish(&mut core).unwrap();
        assert!(core.process().is_none());
        assert!(core.run_ref().is_none());
        assert!(replacement_allowed(&mut core).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn natural_exit_reaped_by_uptime_can_finish_only_while_still_idle() {
        let mut core = CoreData::new();
        let input = running_device(&mut core);
        let stop = BundledStop::capture(&core).unwrap();
        let late = BundledStop::capture(&core).unwrap();
        drop(input);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while core.process().unwrap().try_wait().unwrap().is_none() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(poll_foreground_exit(&mut core, true).unwrap());
        let idle = core.instance_revision();
        stop.execute().unwrap().finish(&mut core).unwrap();
        assert_eq!(core.instance_revision(), idle);
        assert!(replacement_allowed(&mut core).is_ok());
        let _input = running_device(&mut core);
        let run = core.run_ref().unwrap();
        assert!(late.execute().unwrap().finish(&mut core).is_err());
        assert_eq!(core.run_ref(), Some(run));
        assert_eq!(core.runtime_facts().tun_enabled.confirmed(), Some(true));
        assert!(core.process().unwrap().try_wait().unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn start_and_update_reap_the_exited_device_without_an_uptime_read() {
        for update in [false, true] {
            let mut core = CoreData::new();
            let input = running_device(&mut core);
            let revision = core.instance_revision();
            assert!(replacement_allowed(&mut core).is_err());
            drop(input);
            let state = CoreState(std::sync::Mutex::new(core));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                // Forced and same-profile starts both capture before deciding reuse.
                let idle = if update {
                    replacement_allowed(&mut state.0.lock().unwrap()).is_ok()
                } else {
                    !StartBasis::capture(&state).unwrap().live
                };
                if idle {
                    break;
                }
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let mut core = state.0.lock().unwrap();
            assert_eq!(core.instance_revision(), revision + 1);
            assert!(core.process().is_none() && core.run_ref().is_none());
            assert!(core.runtime_facts().tun_enabled.confirmed().is_none());
            assert!(replacement_allowed(&mut core).is_ok());
            drop(core);
        }
    }

    #[cfg(unix)]
    #[test]
    fn trial_exit_can_be_read_repeatedly_before_rollback_retires_the_handle() {
        let mut core = CoreData::new();
        let input = running_device(&mut core);
        let run = core.run_ref().unwrap();
        let owner = BundledStop::capture(&core).unwrap();
        drop(input);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !poll_foreground_exit(&mut core, false).unwrap() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(poll_foreground_exit(&mut core, false).unwrap());
        assert_eq!(core.run_ref(), Some(run));
        assert!(core.process().is_some());
        assert_eq!(core.runtime_facts().tun_enabled.confirmed(), Some(true));
        owner.execute().unwrap().finish(&mut core).unwrap();
        assert!(core.process().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn same_revision_cannot_substitute_a_different_child_at_stop() {
        let mut core = CoreData::new();
        let _input = running_device(&mut core);
        let stop = BundledStop::capture(&core).unwrap();
        let revision = core.instance_revision();
        let _next_input = running_device(&mut core);
        assert_eq!(core.instance_revision(), revision);
        assert!(stop.execute().unwrap().finish(&mut core).is_err());
        assert!(core.process().unwrap().try_wait().unwrap().is_none());
        assert_eq!(core.runtime_facts().tun_enabled.confirmed(), Some(true));
    }

    #[test]
    fn startup_basis_expires_on_replacement_or_same_process_reload() {
        let state = CoreState(std::sync::Mutex::new(CoreData::new()));
        let cold = StartBasis::capture(&state).unwrap();
        state
            .0
            .lock()
            .unwrap()
            .set_started_at(Some(std::time::Instant::now()));
        assert!(cold.confirm(&state).is_err());
        let started = StartBasis::capture(&state).unwrap();
        assert!(started.confirm(&state).is_ok());
        state
            .0
            .lock()
            .unwrap()
            .set_confirmed_runtime_config(Some("mode: rule".into()));
        assert!(started.confirm(&state).is_err());
        let patch = |enabled| {
            state
                .0
                .lock()
                .unwrap()
                .applied
                .as_mut()
                .unwrap()
                .record_tun_patch(enabled);
        };
        patch(Some(false));
        let before = StartBasis::capture(&state).unwrap();
        patch(None);
        assert!(before.confirm(&state).is_err());
        patch(Some(false));
        assert!(before.confirm(&state).is_err());
    }

    #[test]
    fn flatpak_is_detected_from_either_signal() {
        let id = std::ffi::OsStr::new("io.github.Juwan_Hwang.Zephyr");
        assert!(flatpak_signals(Some(id), false));
        assert!(flatpak_signals(None, true));
        assert!(flatpak_signals(Some(id), true));
        assert!(!flatpak_signals(None, false));
        // An empty FLATPAK_ID is not a sandbox on its own.
        assert!(!flatpak_signals(Some(std::ffi::OsStr::new("")), false));
        assert!(flatpak_signals(Some(std::ffi::OsStr::new("")), true));
    }

    #[test]
    fn a_failed_start_stopped_afterwards_is_still_a_failure_with_no_core_running() {
        let e = format!(
            "start checks failed: {}",
            super::super::tun_manager::ROOT_CORE_STILL_RUNNING
        );
        let reported = failed_start_stopped(&e);
        // Not the cancellation the updater keeps the new binary for, and no
        // longer a core still running (which it keeps the binary under).
        assert_ne!(reported, CORE_STOPPED_MEANWHILE);
        assert!(!reported.contains(super::super::tun_manager::ROOT_CORE_STILL_RUNNING));
        assert!(reported.starts_with("start checks failed"));
    }

    #[test]
    fn a_failed_tun_start_after_a_user_stop_loses_the_retry_marker() {
        let marker = super::super::tun_manager::TUN_START_FAILED_MARKER;
        let reported = tun_retry_dropped(&format!("{marker}: helper refused"));
        // The frontend retries without TUN only on the marker.
        assert!(!reported.starts_with(marker));
        assert!(reported.starts_with("helper refused"));
        assert_ne!(reported, CORE_STOPPED_MEANWHILE);
        // Any other failure stays as it is.
        assert_eq!(tun_retry_dropped("port in use"), "port in use");
    }

    #[tokio::test]
    async fn a_replacement_that_already_exited_does_not_supersede_the_restart() {
        let state = CoreState(std::sync::Mutex::new(CoreData::new()));
        let expected = Some(std::time::Instant::now());
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        // Another start replaced the core and is still running (no child
        // handle, as with a root TUN core): that start wins.
        state
            .0
            .lock()
            .unwrap()
            .set_started_at(Some(std::time::Instant::now()));
        assert!(superseded_since(&state, Some(expected)));
        // The replacement's process has exited (this test binary listing its
        // tests and quitting): the core still needs the restart.
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        child.wait().unwrap();
        state.0.lock().unwrap().set_process(Some(child.into()));
        assert!(!superseded_since(&state, Some(expected)));
        let cleared = state
            .0
            .lock()
            .map(|lock| lock.started_at().is_none() && lock.process().is_none())
            .unwrap();
        assert!(cleared);
        // Nothing expected: never superseded.
        assert!(!superseded_since(&state, None));
    }

    #[test]
    fn a_replacement_without_a_handle_keeps_ownership_without_disclosing_credentials() {
        let state = CoreState(std::sync::Mutex::new(CoreData::new()));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let replacement = Some(std::time::Instant::now());
        {
            let mut core = state.0.lock().unwrap();
            core.set_started_at(replacement);
            core.set_last_port(Some(port));
            core.set_last_secret("test-secret".to_owned());
        }
        assert!(superseded_since(&state, Some(None)));
        assert!(!superseded_since(&state, Some(replacement)));
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(listener);
        assert!(superseded_since(&state, Some(None)));
        let core = state.0.lock().unwrap();
        assert_eq!(core.started_at(), replacement);
        assert_eq!(core.last_port(), Some(port));
    }

    #[tokio::test(start_paused = true)]
    async fn user_stops_are_counted() {
        let before = user_stop_count();
        let begins_before = user_stop_begins();
        let stop = note_user_stop();
        assert!(user_stop_count() > before);
        assert!(user_stop_begins() > begins_before);
        // A count read while the stop still runs differs from the one after
        // it: a restart decided during the stop is not taken as decided
        // after it.
        let during = user_stop_count();
        // A restart decided while the stop runs is skipped also when its
        // checks come before the stop ends.
        assert!(user_stopped_since(during));
        // A start waits for the stop to end and gives up when it does not.
        assert!(!wait_for_running_stops().await);
        drop(stop);
        assert!(wait_for_running_stops().await);
        assert_ne!(user_stop_count(), during);
        assert!(user_stopped_since(during));
        assert!(!user_stopped_since(user_stop_count()));
    }

    #[test]
    fn restart_uses_saved_profile_and_args_only_without_a_recorded_start() {
        let args = |list: &[&str]| list.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
        // A recorded start wins, also over saved settings.
        assert_eq!(
            restart_profile_and_args(
                Some("a.yaml".to_owned()),
                Some(args(&["-m"])),
                Some((Some("b.yaml".to_owned()), args(&["-x"]))),
            ),
            ("a.yaml".to_owned(), args(&["-m"]))
        );
        // A recorded start without arguments (macOS root TUN) keeps none.
        assert_eq!(
            restart_profile_and_args(Some("a.yaml".to_owned()), None, None),
            ("a.yaml".to_owned(), Vec::new())
        );
        // Nothing recorded: what the settings hold.
        assert_eq!(
            restart_profile_and_args(None, None, Some((Some("b.yaml".to_owned()), args(&["-x"])))),
            ("b.yaml".to_owned(), args(&["-x"]))
        );
        // A start that ran the minimal config recorded its arguments only:
        // the restart keeps those arguments.
        assert_eq!(
            restart_profile_and_args(
                None,
                Some(args(&["-m"])),
                Some((Some("b.yaml".to_owned()), args(&["-x"]))),
            ),
            ("b.yaml".to_owned(), args(&["-m"]))
        );
        // Neither: the default profile.
        assert_eq!(
            restart_profile_and_args(None, None, Some((None, Vec::new()))),
            ("config.yaml".to_owned(), Vec::new())
        );
        assert_eq!(
            restart_profile_and_args(None, None, None),
            ("config.yaml".to_owned(), Vec::new())
        );
    }

    #[test]
    fn missing_profile_runs_minimal_config_without_writing_one() {
        let dir = std::env::temp_dir().join(format!("zephyr-no-profile-{}", std::process::id()));
        let profiles_dir = dir.join("profiles");
        fs::create_dir_all(&profiles_dir).unwrap();
        let paths = AppPaths {
            app_data_dir: dir.clone(),
            core_dir: dir.join("core"),
            profiles_dir,
        };
        let (name, path) = resolve_profile_path(&paths, "config.yaml").unwrap();
        assert_eq!(name, "config.yaml");
        assert!(!path.exists());
        let (active, _, _, _) = select_runtime_config(&paths, &name, "s", None, &|| true).unwrap();
        assert!(active.is_none());
        assert!(!path.exists());
        fs::create_dir(paths.profiles_dir.join("missing.YML")).unwrap();
        assert!(select_runtime_config(&paths, &name, "s", None, &|| true).is_err());
        fs::remove_dir_all(&paths.profiles_dir).unwrap();
        assert!(select_runtime_config(&paths, &name, "s", None, &|| true).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_available_profile_recognizes_uppercase_extensions() {
        let dir =
            std::env::temp_dir().join(format!("zephyr-first-profile-upper-{}", std::process::id()));
        let profiles_dir = dir.join("profiles");
        fs::create_dir_all(&profiles_dir).unwrap();
        fs::write(profiles_dir.join("bar.YAML"), "port: 7890\n").unwrap();
        let paths = AppPaths {
            app_data_dir: dir.clone(),
            core_dir: dir.join("core"),
            profiles_dir: profiles_dir.clone(),
        };
        // An uppercase-extension profile is a valid profile: it must
        // be picked up as the replacement selection, not skipped.
        assert_eq!(
            first_available_profile(&paths).as_deref(),
            Some(profiles_dir.join("bar.YAML").as_path())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn owned_core_image_is_a_core_binary_directly_in_the_core_dir() {
        let dir = r"C:\Users\a\AppData\Roaming\com.zephyr.app\core";
        assert!(is_owned_core_image(
            r"C:\Users\a\AppData\Roaming\com.zephyr.app\core\zephyr-mihomo.exe",
            dir
        ));
        // The legacy name in the same directory is this installation's too.
        assert!(is_owned_core_image(
            r"C:\Users\a\AppData\Roaming\com.zephyr.app\core\mihomo.exe",
            dir
        ));
        // Case, `\\?\` prefixes, forward slashes and a trailing separator
        // do not matter on Windows.
        assert!(is_owned_core_image(
            r"\\?\c:\users\A\appdata\roaming\COM.ZEPHYR.APP\core\ZEPHYR-MIHOMO.EXE",
            "C:/Users/a/AppData/Roaming/com.zephyr.app/core/"
        ));
        assert!(is_owned_core_image(
            r"\\?\UNC\srv\share\Zephyr\core\mihomo.exe",
            r"\\srv\share\Zephyr\core"
        ));
    }

    #[test]
    fn other_programs_cores_are_not_owned() {
        let dir = r"C:\Users\a\AppData\Roaming\com.zephyr.app\core";
        // Another client's `mihomo.exe` elsewhere.
        assert!(!is_owned_core_image(
            r"C:\Program Files\Other Client\mihomo.exe",
            dir
        ));
        // A subdirectory or a sibling directory with the same prefix.
        assert!(!is_owned_core_image(
            r"C:\Users\a\AppData\Roaming\com.zephyr.app\core\old\mihomo.exe",
            dir
        ));
        assert!(!is_owned_core_image(
            r"C:\Users\a\AppData\Roaming\com.zephyr.app\core2\mihomo.exe",
            dir
        ));
        // Another program in the core directory.
        assert!(!is_owned_core_image(
            r"C:\Users\a\AppData\Roaming\com.zephyr.app\core\zephyr.exe",
            dir
        ));
        // No directory to compare against.
        assert!(!is_owned_core_image(r"C:\mihomo.exe", ""));
        assert!(!is_owned_core_image("mihomo.exe", dir));
    }

    #[test]
    fn core_binary_files_are_the_current_and_legacy_names() {
        assert!(is_core_binary_file("zephyr-mihomo.exe"));
        assert!(is_core_binary_file("MIHOMO.EXE"));
        assert!(!is_core_binary_file("verge-mihomo.exe"));
        assert!(!is_core_binary_file("mihomo"));
        assert!(!is_core_binary_file("taskkill.exe"));
    }

    #[test]
    fn test_core_binary_name() {
        let name = core_binary_name();
        #[cfg(target_os = "windows")]
        assert_eq!(name, "zephyr-mihomo.exe");
        #[cfg(not(target_os = "windows"))]
        assert_eq!(name, "zephyr-mihomo");
    }

    #[test]
    fn running_minimal_config_counts_as_requested_while_no_profile_exists() {
        assert!(runs_requested_config(None, "config.yaml", true));
        assert!(!runs_requested_config(None, "config.yaml", false));
        assert!(runs_requested_config(Some("a.yaml"), "a.yaml", false));
        assert!(!runs_requested_config(Some("a.yaml"), "b.yaml", false));
        assert!(!runs_requested_config(Some("a.yaml"), "a.yaml", true));
    }

    #[test]
    fn minimal_config_takes_global_preferences() {
        let prefs = GlobalPreferences {
            mode: Some("global".to_owned()),
            mixed_port: Some(7892),
            ..Default::default()
        };
        let (config, _, _) = build_minimal_runtime_config_with_prefs("s", Some(&prefs));
        assert!(config.contains("MATCH,DIRECT"));
        assert!(config.contains("mode: global"));
        assert!(config.contains("mixed-port: 7892"));
    }

    #[test]
    fn only_normalize_a_zero_interval_when_updates_are_disabled() {
        for (text, interval) in [
            ("geo-update-interval: 0", 24),
            ("<<: {geo-auto-update: false, geo-update-interval: 0}", 24),
            ("geo-auto-update: true\ngeo-update-interval: 0", 0),
            ("geo-update-interval: 48", 48),
        ] {
            let (prepared, _, _) = prepare_runtime_config(text, "s", None).unwrap();
            let config: serde_yaml::Value = serde_yaml::from_str(&prepared).unwrap();
            assert_eq!(
                resolved_entry(&config, "geo-update-interval")
                    .unwrap()
                    .as_i64(),
                Some(interval)
            );
        }
    }

    #[test]
    fn prepare_runtime_config_injects_secret_and_controller() {
        let config = "external-controller: 0.0.0.0:7897\nsecret: old\nmode: rule\n";
        let (prepared, api_port, proxy_port) =
            prepare_runtime_config(config, "new-secret", None).unwrap();

        assert_eq!(api_port, 7897);
        assert_eq!(proxy_port, None);
        assert!(prepared.contains("external-controller: 127.0.0.1:7897"));
        assert!(prepared.contains("secret: new-secret"));
        assert!(!prepared.contains("secret: old"));
    }

    #[test]
    fn prepare_runtime_config_strips_unauthenticated_control_surfaces() {
        let config = "external-controller-unix: /tmp/evil.sock\nexternal-ui: /tmp/ui\nmode: rule\n";
        let (prepared, api_port, _) = prepare_runtime_config(config, "s", None).unwrap();

        assert_eq!(api_port, 9090);
        assert!(!prepared.contains("external-controller-unix"));
        assert!(!prepared.contains("/tmp/evil.sock"));
        assert!(!prepared.contains("external-ui"));
        assert!(prepared.contains("external-controller: 127.0.0.1:9090"));
        assert!(prepared.contains("secret: s"));
    }

    #[test]
    fn legacy_migrated_record_round_trips() {
        let unique = format!("zephyr_test_migrated_{}", std::process::id());
        let dir = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(&dir).unwrap();
        let mut names = std::collections::HashSet::new();
        names.insert("Work.YAML".to_owned());
        names.insert("foo.yaml".to_owned());
        save_legacy_migrated_record(&dir, &names);
        assert_eq!(load_legacy_migrated_record(&dir), names);
        // The atomic write leaves no temporary file behind.
        assert!(!dir.join(".legacy-migrated.json.tmp").exists());
        // A missing or corrupt record loads as empty, not an error:
        // the migration then proceeds as before (a deleted profile
        // may be copied back once).
        let _ = std::fs::remove_file(dir.join(".legacy-migrated.json"));
        assert!(load_legacy_migrated_record(&dir).is_empty());
        std::fs::write(dir.join(".legacy-migrated.json"), "not json").unwrap();
        assert!(load_legacy_migrated_record(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_custom_args_rejects_blocked_flags() {
        let args = validate_custom_args(&["--external-controller=0.0.0.0:9090".to_owned()]);
        assert!(args.is_err());

        let args2 = validate_custom_args(&["-d".to_owned(), ".".to_owned()]);
        assert!(args2.is_err());
    }

    #[test]
    fn validate_custom_args_keeps_allowed_flags() {
        let args = validate_custom_args(&["  -t  ".to_owned(), "--version".to_owned()]).unwrap();
        assert_eq!(args, vec!["-t".to_owned(), "--version".to_owned()]);
    }

    // ── prepare_runtime_config extended tests ─────────────────────────────

    #[test]
    fn test_prepare_runtime_config_basic() {
        let content = "port: 7890\nmode: rule";
        let result = prepare_runtime_config(content, "mysecret", None);
        assert!(result.is_some());
        let (config, port, proxy_port) = result.unwrap();
        assert_eq!(port, 9090);
        assert_eq!(
            proxy_port,
            Some(ProxyEndpoint {
                port: 7890,
                scheme: ProxyScheme::Http
            })
        );
        assert!(config.contains("external-controller: 127.0.0.1:9090"));
        assert!(config.contains("secret: mysecret"));
        assert!(config.contains("unified-delay: true"));
        assert!(config.contains("tcp-concurrent: true"));
        assert!(config.contains("keep-alive-interval: 30"));
        assert!(config.contains("keep-alive-idle: 600"));
        assert!(config.contains("store-fake-ip: true"));
        assert!(config.contains("find-process-mode: always"));
    }

    #[test]
    fn test_prepare_runtime_config_custom_port() {
        let content = "external-controller: 0.0.0.0:8080\nport: 7890";
        let result = prepare_runtime_config(content, "secret", None);
        assert!(result.is_some());
        let (config, port, proxy_port) = result.unwrap();
        assert_eq!(port, 8080);
        assert_eq!(
            proxy_port,
            Some(ProxyEndpoint {
                port: 7890,
                scheme: ProxyScheme::Http
            })
        );
        assert!(config.contains("external-controller: 127.0.0.1:8080"));
    }

    #[test]
    fn test_prepare_runtime_config_preserves_unified_delay() {
        let content = "unified-delay: false\nport: 7890";
        let result = prepare_runtime_config(content, "s", None);
        assert!(result.is_some());
        let (config, _, _) = result.unwrap();
        assert!(config.contains("unified-delay: false"));
        assert_eq!(config.matches("unified-delay").count(), 1);
    }

    #[test]
    fn test_prepare_runtime_config_preserves_tcp_concurrent() {
        let content = "tcp-concurrent: false\nport: 7890";
        let result = prepare_runtime_config(content, "s", None);
        assert!(result.is_some());
        let (config, _, _) = result.unwrap();
        assert!(config.contains("tcp-concurrent: false"));
        assert_eq!(config.matches("tcp-concurrent").count(), 1);
    }

    #[test]
    fn test_prepare_runtime_config_preserves_keep_alive_interval() {
        let content = "keep-alive-interval: 60\nport: 7890";
        let result = prepare_runtime_config(content, "s", None);
        assert!(result.is_some());
        let (config, _, _) = result.unwrap();
        assert!(config.contains("keep-alive-interval: 60"));
        assert_eq!(config.matches("keep-alive-interval").count(), 1);
    }

    #[test]
    fn test_prepare_runtime_config_preserves_find_process_mode() {
        let content = "find-process-mode: off\nport: 7890";
        let result = prepare_runtime_config(content, "s", None);
        assert!(result.is_some());
        let (config, _, _) = result.unwrap();
        assert!(config.contains("find-process-mode: off"));
        assert_eq!(config.matches("find-process-mode").count(), 1);
    }

    #[test]
    fn test_prepare_runtime_config_preserves_keep_alive_idle() {
        let content = "keep-alive-idle: 300\nport: 7890";
        let result = prepare_runtime_config(content, "s", None);
        assert!(result.is_some());
        let (config, _, _) = result.unwrap();
        assert!(config.contains("keep-alive-idle: 300"));
        assert_eq!(config.matches("keep-alive-idle").count(), 1);
    }

    #[test]
    fn startup_preserves_inherited_ephemeral_pool() -> Result<(), Box<dyn std::error::Error>> {
        use zephyr_kernel::mihomo::FakePool;
        let source = "<<: {profile: {<<: {store-fake-ip: false}}}\ndns: {enable: true, enhanced-mode: fake-ip}";
        let (config, ..) = prepare_runtime_config(source, "local", None).ok_or("prepare")?;
        assert!(matches!(
            FakePool::read(&serde_yaml::from_str(&config)?),
            FakePool::Active {
                persistent: false,
                ..
            }
        ));
        for source in [
            "dns:",
            "dns: null",
            "<<: {dns: {enable: true, enhanced-mode: fake-ip}}\ndns: null",
        ] {
            let (config, ..) = prepare_runtime_config(source, "local", None).ok_or("prepare")?;
            assert_eq!(
                FakePool::read(&serde_yaml::from_str(&config)?),
                FakePool::Disabled
            );
        }
        Ok(())
    }

    #[test]
    fn test_prepare_runtime_config_preserves_store_fake_ip() {
        let content = "profile:\n  store-fake-ip: false\nport: 7890";
        let result = prepare_runtime_config(content, "s", None);
        assert!(result.is_some());
        let (config, _, _) = result.unwrap();
        assert!(config.contains("store-fake-ip: false"));
        assert_eq!(config.matches("store-fake-ip").count(), 1);
    }

    #[test]
    fn test_prepare_runtime_config_empty_profile_key() {
        // YAML "profile:" with no value parses as Null — should still inject store-fake-ip
        let content = "profile:\nport: 7890";
        let result = prepare_runtime_config(content, "s", None);
        assert!(result.is_some());
        let (config, _, _) = result.unwrap();
        assert!(config.contains("store-fake-ip: true"));
    }

    #[test]
    fn test_prepare_runtime_config_invalid_yaml() {
        assert!(prepare_runtime_config("not: valid: yaml: :", "s", None).is_none());
    }

    #[test]
    fn test_prepare_runtime_config_non_mapping() {
        assert!(prepare_runtime_config("just a string", "s", None).is_none());
    }

    #[test]
    fn test_prepare_runtime_config_empty_secret() {
        let content = "port: 7890";
        let result = prepare_runtime_config(content, "", None);
        assert!(result.is_some());
        let (config, _, _) = result.unwrap();
        assert!(config.contains("secret: "));
    }

    // ── GlobalPreferences injection tests ──────────────────────────────────

    #[test]
    fn test_prefs_mode_override() {
        let content = "mode: rule\nport: 7890";
        let prefs = GlobalPreferences {
            mode: Some("global".to_owned()),
            ..Default::default()
        };
        let (config, _, _) = prepare_runtime_config(content, "s", Some(&prefs)).unwrap();
        assert!(config.contains("mode: global"));
        assert!(!config.contains("mode: rule"));
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    #[test]
    fn only_paired_profiles_omit_the_diagnostic_selector() {
        for (node_federation, kind, injected) in [
            (false, "naive", true),
            (true, "ss", true),
            (true, "naive", false),
        ] {
            let prefs = GlobalPreferences {
                node_federation,
                ..Default::default()
            };
            let content =
                format!("proxies: [{{name: node, type: {kind}, server: 192.0.2.3, port: 443}}]");
            let (config, _, _) = prepare_runtime_config(&content, "s", Some(&prefs)).unwrap();
            let route = crate::speed_test::route_from_config(&config);
            assert_eq!(route.group_owned, injected, "{kind} {node_federation}");
            assert_eq!(route.listener.is_some(), injected);
        }
    }

    #[test]
    fn test_prefs_none_does_not_override() {
        let content = "mode: rule\nport: 7890";
        let prefs = GlobalPreferences::default();
        let (config, _, _) = prepare_runtime_config(content, "s", Some(&prefs)).unwrap();
        assert!(config.contains("mode: rule"));
    }

    #[test]
    fn test_prefs_tun_enabled_inject_into_existing() {
        let content = "tun:\n  enable: false\nport: 7890";
        let prefs = GlobalPreferences {
            tun_enabled: Some(true),
            ..Default::default()
        };
        let (config, _, _) = prepare_runtime_config(content, "s", Some(&prefs)).unwrap();
        assert!(config.contains("enable: true"));
    }

    #[test]
    fn test_prefs_tun_enabled_updates_a_tagged_tun_mapping() {
        let content = "tun: !conf\n  enable: false\n  stack: system\n  mtu: 1400\nport: 7890";
        let prefs = GlobalPreferences {
            tun_enabled: Some(true),
            ..Default::default()
        };
        let (config, _, _) = prepare_runtime_config(content, "s", Some(&prefs)).unwrap();
        assert!(config.contains("enable: true"), "{config}");
        assert!(config.contains("stack: system"), "{config}");
        assert!(config.contains("mtu: 1400"), "{config}");
    }

    #[test]
    fn test_prefs_tun_enabled_keeps_an_inherited_tun_mapping() {
        let content =
            "<<:\n  tun:\n    enable: false\n    stack: system\n    mtu: 1400\nport: 7890";
        let prefs = GlobalPreferences {
            tun_enabled: Some(true),
            ..Default::default()
        };
        let (config, _, _) = prepare_runtime_config(content, "s", Some(&prefs)).unwrap();
        let parsed: serde_yaml::Value = serde_yaml::from_str(&config).unwrap();
        let tun = parsed.get("tun").unwrap();
        assert_eq!(
            tun.get("enable").and_then(serde_yaml::Value::as_bool),
            Some(true),
            "{config}"
        );
        assert_eq!(
            tun.get("stack").and_then(serde_yaml::Value::as_str),
            Some("system"),
            "{config}"
        );
        assert_eq!(
            tun.get("mtu").and_then(serde_yaml::Value::as_u64),
            Some(1400),
            "{config}"
        );
    }

    #[test]
    fn test_prefs_tun_enabled_replaces_a_tagged_enable_key() {
        for content in [
            "tun:\n  !custom enable: false\n  stack: system\nport: 7890",
            "<<:\n  tun:\n    !custom enable: false\n    stack: system\nport: 7890",
        ] {
            let prefs = GlobalPreferences {
                tun_enabled: Some(true),
                ..Default::default()
            };
            let (config, _, _) = prepare_runtime_config(content, "s", Some(&prefs)).unwrap();
            let parsed: serde_yaml::Value = serde_yaml::from_str(&config).unwrap();
            let tun = parsed
                .get("tun")
                .and_then(serde_yaml::Value::as_mapping)
                .unwrap();
            assert_eq!(tun.len(), 2, "{config}");
            assert_eq!(
                tun.get("enable").and_then(serde_yaml::Value::as_bool),
                Some(true),
                "{config}"
            );
            assert_eq!(
                tun.get("stack").and_then(serde_yaml::Value::as_str),
                Some("system"),
                "{config}"
            );
        }
    }

    #[test]
    fn test_prefs_tun_enabled_updates_a_tun_under_a_tagged_key() {
        for content in [
            "!custom tun:\n  enable: false\n  stack: system\nport: 7890",
            "!custom tun: null\nport: 7890",
        ] {
            let prefs = GlobalPreferences {
                tun_enabled: Some(true),
                ..Default::default()
            };
            let (config, _, _) = prepare_runtime_config(content, "s", Some(&prefs)).unwrap();
            let parsed: serde_yaml::Value = serde_yaml::from_str(&config).unwrap();
            let root = parsed.as_mapping().unwrap();
            let tun_keys: Vec<_> = root
                .iter()
                .filter(|(k, _)| {
                    let mut key = *k;
                    while let serde_yaml::Value::Tagged(tagged) = key {
                        key = &tagged.value;
                    }
                    key.as_str() == Some("tun")
                })
                .collect();
            assert_eq!(tun_keys.len(), 1, "{config}");
            let mut tun = tun_keys[0].1;
            while let serde_yaml::Value::Tagged(tagged) = tun {
                tun = &tagged.value;
            }
            assert_eq!(
                tun.get("enable").and_then(serde_yaml::Value::as_bool),
                Some(true),
                "{config}"
            );
        }
    }

    #[test]
    fn test_prefs_tun_enabled_creates_when_missing() {
        let content = "port: 7890";
        let prefs = GlobalPreferences {
            tun_enabled: Some(true),
            ..Default::default()
        };
        let (config, _, _) = prepare_runtime_config(content, "s", Some(&prefs)).unwrap();
        assert!(config.contains("tun:\n  enable: true"));
    }

    #[test]
    fn test_prefs_override_replaces_a_tagged_listener_key() {
        let content = "!custom mixed-port: 7893\n!custom unified-delay: false\n";
        let prefs = GlobalPreferences {
            mixed_port: Some(9090),
            ..Default::default()
        };
        let (config, _, endpoint) = prepare_runtime_config(content, "s", Some(&prefs)).unwrap();
        assert!(config.contains("mixed-port: 9090"), "{config}");
        assert!(!config.contains("7893"), "{config}");
        assert_eq!(endpoint, Some(ProxyEndpoint::http(9090)));
        // A default is not added over a tagged key the file sets.
        assert!(!config.contains("unified-delay: true"), "{config}");
    }

    #[test]
    fn test_prefs_mixed_port_override() {
        let content = "mixed-port: 7890\nport: 7891";
        let prefs = GlobalPreferences {
            mixed_port: Some(9090),
            ..Default::default()
        };
        let (config, _, _) = prepare_runtime_config(content, "s", Some(&prefs)).unwrap();
        assert!(config.contains("mixed-port: 9090"));
    }

    #[test]
    fn test_prefs_socks_port_override() {
        let content = "socks-port: 7891";
        let prefs = GlobalPreferences {
            socks_port: Some(1080),
            ..Default::default()
        };
        let (config, _, _) = prepare_runtime_config(content, "s", Some(&prefs)).unwrap();
        assert!(config.contains("socks-port: 1080"));
    }

    #[test]
    fn test_prefs_http_port_override() {
        let content = "port: 7890";
        let prefs = GlobalPreferences {
            http_port: Some(8080),
            ..Default::default()
        };
        let (config, _, _) = prepare_runtime_config(content, "s", Some(&prefs)).unwrap();
        assert!(config.contains("port: 8080"));
    }

    #[test]
    fn test_prefs_ipv6_override() {
        let content = "ipv6: false\nport: 7890";
        let prefs = GlobalPreferences {
            ipv6: Some(true),
            ..Default::default()
        };
        let (config, _, _) = prepare_runtime_config(content, "s", Some(&prefs)).unwrap();
        assert!(config.contains("ipv6: true"));
    }

    #[test]
    fn test_prefs_allow_lan_override() {
        let content = "allow-lan: false\nport: 7890";
        let prefs = GlobalPreferences {
            allow_lan: Some(true),
            ..Default::default()
        };
        let (config, _, _) = prepare_runtime_config(content, "s", Some(&prefs)).unwrap();
        assert!(config.contains("allow-lan: true"));
    }

    #[test]
    fn test_prefs_unified_delay_override() {
        let content = "unified-delay: false\nport: 7890";
        let prefs = GlobalPreferences {
            unified_delay: Some(true),
            ..Default::default()
        };
        let (config, _, _) = prepare_runtime_config(content, "s", Some(&prefs)).unwrap();
        assert!(config.contains("unified-delay: true"));
    }

    #[test]
    fn test_prefs_multiple_overrides() {
        let content = "mode: rule\nipv6: false\nallow-lan: false\nport: 7890";
        let prefs = GlobalPreferences {
            mode: Some("direct".to_owned()),
            ipv6: Some(true),
            allow_lan: Some(true),
            mixed_port: Some(7892),
            ..Default::default()
        };
        let (config, _, _) = prepare_runtime_config(content, "s", Some(&prefs)).unwrap();
        assert!(config.contains("mode: direct"));
        assert!(config.contains("ipv6: true"));
        assert!(config.contains("allow-lan: true"));
        assert!(config.contains("mixed-port: 7892"));
    }

    #[test]
    fn test_prefs_webrtc_leak_protection_injects_stun_udp_rules() {
        let content = concat!(
            "mode: rule\n",
            "port: 7890\n",
            "proxies:\n",
            "  - {name: JP-01, type: hysteria2, server: 192.0.2.10, port: 443}\n",
            "proxy-groups:\n",
            "  - name: Proxy\n",
            "    type: select\n",
            "    proxies: [JP-01]\n",
            "rules:\n",
            "  - DOMAIN-SUFFIX,bilibili.com,DIRECT\n",
            "  - MATCH,Proxy\n",
        );

        let disabled = GlobalPreferences::default();
        let (off_config, _, _) = prepare_runtime_config(content, "s", Some(&disabled)).unwrap();
        assert!(!off_config.contains("DST-PORT,3478"));
        assert!(!off_config.contains("DST-PORT,19302"));

        let enabled = GlobalPreferences {
            webrtc_leak_protection: true,
            ..Default::default()
        };
        let (on_config, _, _) = prepare_runtime_config(content, "s", Some(&enabled)).unwrap();
        let parsed: serde_yaml::Value = serde_yaml::from_str(&on_config).unwrap();
        let rules: Vec<&str> = parsed["rules"]
            .as_sequence()
            .unwrap()
            .iter()
            .filter_map(serde_yaml::Value::as_str)
            .collect();
        assert_eq!(rules[0], "AND,((NETWORK,UDP),(DST-PORT,3478)),Proxy");
        assert_eq!(rules[1], "AND,((NETWORK,UDP),(DST-PORT,19302)),Proxy");
        assert_eq!(rules[2], "DOMAIN-SUFFIX,bilibili.com,DIRECT");
    }

    // ── validate_custom_args extended tests ───────────────────────────────

    #[test]
    fn test_validate_custom_args_empty() {
        assert_eq!(validate_custom_args(&[]).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn test_validate_custom_args_blocked_config() {
        assert!(validate_custom_args(&["-f".to_owned()]).is_err());
        assert!(validate_custom_args(&["--config".to_owned()]).is_err());
        assert!(validate_custom_args(&["--config=xxx".to_owned()]).is_err());
        assert!(validate_custom_args(&["-secret".to_owned()]).is_err());
        assert!(validate_custom_args(&["--secret".to_owned()]).is_err());
        assert!(validate_custom_args(&["-ext-ctl".to_owned()]).is_err());
        assert!(validate_custom_args(&["--external-controller".to_owned()]).is_err());
        assert!(validate_custom_args(&["-d".to_owned()]).is_err());
        assert!(validate_custom_args(&["--directory".to_owned()]).is_err());
    }

    #[test]
    fn test_validate_custom_args_allowed() {
        let args = vec!["-v".to_owned(), "--log-level=debug".to_owned()];
        assert_eq!(validate_custom_args(&args).unwrap(), args);
    }

    #[test]
    fn test_validate_custom_args_trims_and_filters_empty() {
        let args = vec!["  -v  ".to_owned(), "".to_owned(), "   ".to_owned()];
        let result = validate_custom_args(&args).unwrap();
        assert_eq!(result, vec!["-v"]);
    }

    #[test]
    fn test_validate_custom_args_case_insensitive() {
        assert!(validate_custom_args(&["--Config".to_owned()]).is_err());
        assert!(validate_custom_args(&["--SECRET=value".to_owned()]).is_err());
    }

    // ── parse_external_controller_port tests ──────────────────────────────

    #[test]
    fn test_parse_port_with_ip() {
        assert_eq!(
            parse_external_controller_port(
                &serde_yaml::from_str("external-controller: 127.0.0.1:9090").unwrap()
            ),
            9090
        );
    }

    #[test]
    fn test_parse_port_ip_only() {
        assert_eq!(
            parse_external_controller_port(
                &serde_yaml::from_str("external-controller: 0.0.0.0:8080").unwrap()
            ),
            8080
        );
    }

    #[test]
    fn test_parse_port_tagged_or_inherited_key() {
        assert_eq!(
            parse_external_controller_port(
                &serde_yaml::from_str("!custom external-controller: 127.0.0.1:9191").unwrap()
            ),
            9191
        );
        assert_eq!(
            parse_external_controller_port(
                &serde_yaml::from_str("base: &b\n  external-controller: 127.0.0.1:9292\n<<: *b\n")
                    .unwrap()
            ),
            9292
        );
    }

    #[test]
    fn test_parse_port_missing() {
        assert_eq!(
            parse_external_controller_port(&serde_yaml::from_str("port: 7890").unwrap()),
            9090
        );
    }

    #[test]
    fn test_parse_port_not_number() {
        assert_eq!(
            parse_external_controller_port(
                &serde_yaml::from_str("external-controller: invalid").unwrap()
            ),
            9090
        );
    }

    #[test]
    fn test_parse_port_zero() {
        assert_eq!(
            parse_external_controller_port(
                &serde_yaml::from_str("external-controller: 127.0.0.1:0").unwrap()
            ),
            0
        );
    }

    // ── detect_cache_lock_issue tests ─────────────────────────────────────

    #[test]
    fn test_detect_cache_lock_keywords() {
        assert!(detect_cache_lock_issue("database is locked"));
        assert!(detect_cache_lock_issue("error: cache.db corrupted"));
        assert!(detect_cache_lock_issue("unable to open database file"));
        assert!(detect_cache_lock_issue("database disk image is malformed"));
    }

    #[test]
    fn test_detect_cache_lock_negative() {
        assert!(!detect_cache_lock_issue("core started successfully"));
        assert!(!detect_cache_lock_issue("listening on :9090"));
        assert!(!detect_cache_lock_issue(""));
    }

    #[test]
    fn test_detect_cache_lock_case_sensitive() {
        assert!(detect_cache_lock_issue("database is locked"));
        assert!(!detect_cache_lock_issue("Database is locked"));
        assert!(!detect_cache_lock_issue("DATABASE IS LOCKED"));
    }

    #[test]
    fn test_detect_cache_lock_substring() {
        assert!(detect_cache_lock_issue(
            "error: unable to open database file at path"
        ));
    }

    // ── parse_version_output tests ────────────────────────────────────────

    #[test]
    fn test_parse_version_standard() {
        assert_eq!(parse_version_output("mihomo v1.18.0\n"), "v1.18.0");
    }

    #[test]
    fn test_parse_version_no_prefix() {
        assert_eq!(parse_version_output("1.18.0"), "1.18.0");
    }

    #[test]
    fn test_parse_version_with_metadata() {
        assert_eq!(
            parse_version_output("mihomo v1.18.0-alpha.1 2024-01-01"),
            "v1.18.0-alpha.1"
        );
    }

    #[test]
    fn test_parse_version_empty() {
        assert_eq!(parse_version_output(""), "");
    }

    #[test]
    fn test_parse_version_whitespace() {
        assert_eq!(parse_version_output("   v1.0.0   "), "v1.0.0");
    }

    #[test]
    fn test_parse_version_only_v_prefix() {
        assert_eq!(parse_version_output("v"), "v");
    }

    #[test]
    fn test_parse_version_no_space_after() {
        assert_eq!(parse_version_output("v1.2.3"), "v1.2.3");
    }

    #[test]
    fn test_parse_version_multiple_v() {
        assert_eq!(parse_version_output("av1.2.3 b4.5.6"), "v1.2.3");
    }

    // ── ProcessIo unit tests (mocked) ─────────────────────────────────────

    /// Helper to create a fake successful `Output` for testing.
    fn fake_success_output(stdout: &[u8]) -> std::process::Output {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt as _;
            std::process::Output {
                stdout: stdout.to_vec(),
                stderr: Vec::new(),
                status: std::process::ExitStatus::from_raw(0),
            }
        }
        #[cfg(windows)]
        {
            std::process::Output {
                stdout: stdout.to_vec(),
                stderr: Vec::new(),
                status: std::process::ExitStatus::default(),
            }
        }
    }

    #[test]
    fn test_get_core_version_with_io_success() {
        let mut mock = MockProcessIo::new();
        mock.expect_run_command_output()
            .returning(|_, _| Ok(fake_success_output(b"mihomo v1.18.0\n")));

        let result =
            get_core_version_with_io(&mock, std::path::Path::new("/usr/bin/mihomo")).unwrap();
        assert_eq!(result, "v1.18.0");
    }

    #[test]
    fn test_get_core_version_with_io_no_prefix() {
        let mut mock = MockProcessIo::new();
        mock.expect_run_command_output()
            .returning(|_, _| Ok(fake_success_output(b"1.18.0\n")));

        let result =
            get_core_version_with_io(&mock, std::path::Path::new("/usr/bin/mihomo")).unwrap();
        assert_eq!(result, "1.18.0");
    }

    #[test]
    fn test_get_core_version_with_io_command_failure() {
        let mut mock = MockProcessIo::new();
        mock.expect_run_command_output()
            .returning(|_, _| Err("File not found".to_owned()));

        let result = get_core_version_with_io(&mock, std::path::Path::new("/usr/bin/mihomo"));
        assert!(result.is_err());
    }

    #[test]
    fn test_get_core_version_with_io_empty_output() {
        let mut mock = MockProcessIo::new();
        mock.expect_run_command_output()
            .returning(|_, _| Ok(fake_success_output(b"")));

        let result =
            get_core_version_with_io(&mock, std::path::Path::new("/usr/bin/mihomo")).unwrap();
        assert_eq!(result, "");
    }

    #[test]
    fn test_get_core_version_with_io_with_metadata() {
        let mut mock = MockProcessIo::new();
        mock.expect_run_command_output().returning(|_, _| {
            Ok(fake_success_output(
                b"mihomo v1.18.0-alpha.1 (linux amd64) 2024-01-01\n",
            ))
        });

        let result =
            get_core_version_with_io(&mock, std::path::Path::new("/usr/bin/mihomo")).unwrap();
        assert_eq!(result, "v1.18.0-alpha.1");
    }

    // -- Snapshot tests for version parsing --------------------------------

    #[test]
    fn snapshot_parse_version_standard() {
        insta::assert_snapshot!(parse_version_output("mihomo v1.18.0 linux amd64"));
    }

    #[test]
    fn snapshot_parse_version_alpha() {
        insta::assert_snapshot!(parse_version_output("mihomo v1.18.0-alpha.1 (linux amd64)"));
    }

    #[test]
    fn snapshot_parse_version_no_prefix() {
        insta::assert_snapshot!(parse_version_output("1.18.0"));
    }

    #[test]
    fn snapshot_parse_version_empty() {
        insta::assert_snapshot!(parse_version_output(""));
    }

    // -- Property test for secret generation -------------------------------

    #[test]
    fn generate_secret_is_32_alphanumeric() {
        let secret = generate_secret();
        assert_eq!(secret.len(), 32, "secret must be exactly 32 characters");
        assert!(
            secret.chars().all(|c| c.is_ascii_alphanumeric()),
            "secret must be alphanumeric"
        );
    }

    #[test]
    fn test_extract_configured_proxy_port() {
        assert_eq!(
            extract_configured_proxy_port("mixed-port: 7890"),
            Some(7890)
        );
        assert_eq!(extract_configured_proxy_port("port: 7891"), Some(7891));
        assert_eq!(
            extract_configured_proxy_port("socks-port: 7892"),
            Some(7892)
        );
        assert_eq!(
            extract_configured_proxy_port("mixed-port: '9090'"),
            Some(9090)
        );
        assert_eq!(extract_configured_proxy_port("other: 1234"), None);
        assert_eq!(extract_configured_proxy_port("invalid yaml ::::"), None);
        assert_eq!(extract_configured_proxy_port("mixed-port: 0"), None);
    }

    #[test]
    fn test_extract_configured_proxy_endpoint() {
        assert_eq!(
            extract_configured_proxy_endpoint("mixed-port: 7890"),
            Some(ProxyEndpoint::http(7890))
        );
        assert_eq!(
            extract_configured_proxy_endpoint("port: 7891"),
            Some(ProxyEndpoint::http(7891))
        );
        assert_eq!(
            extract_configured_proxy_endpoint("socks-port: 7892"),
            Some(ProxyEndpoint::socks5h(7892))
        );
        assert_eq!(
            extract_configured_proxy_endpoint("mixed-port: '9090'"),
            Some(ProxyEndpoint::http(9090))
        );
        assert_eq!(extract_configured_proxy_endpoint("other: 1234"), None);
        // A key written with a tag is the same listener (a config update
        // changes it in place rather than adding a plain one).
        assert_eq!(
            extract_configured_proxy_endpoint("!custom mixed-port: 7893"),
            Some(ProxyEndpoint::http(7893))
        );
        assert_eq!(
            extract_configured_proxy_endpoint("mixed-port: 0\n!custom socks-port: 7894"),
            Some(ProxyEndpoint::socks5h(7894))
        );
        // A listener inherited through a `<<` merge key is one mihomo
        // opens; a direct key still wins over it.
        assert_eq!(
            extract_configured_proxy_endpoint(
                "base: &base\n  socks-port: 7895\n<<: *base\nmixed-port: 0"
            ),
            Some(ProxyEndpoint::socks5h(7895))
        );
        assert_eq!(
            extract_configured_proxy_endpoint("<<: {mixed-port: 7000}\nmixed-port: 7001"),
            Some(ProxyEndpoint::http(7001))
        );
        assert_eq!(extract_configured_proxy_endpoint("invalid yaml ::::"), None);
        assert_eq!(extract_configured_proxy_endpoint("mixed-port: 0"), None);
        // A disabled `mixed-port` must fall through to the next configured
        // listener rather than being selected as port 0: `parse_u16` rejects
        // zero, so the `or_else` chain continues to `port` and then
        // `socks-port`. Pinned explicitly, because "no endpoint at all" (the
        // assertion above) and "the wrong listener" look identical from outside
        // but are very different failures.
        assert_eq!(
            extract_configured_proxy_endpoint("mixed-port: 0\nsocks-port: 7892"),
            Some(ProxyEndpoint::socks5h(7892))
        );
        assert_eq!(
            extract_configured_proxy_endpoint("mixed-port: 0\nport: 7891"),
            Some(ProxyEndpoint::http(7891))
        );
    }

    // ── Additional Core Startup & State Management Tests ─────────────────────

    fn setup_test_app_paths() -> (tempfile::TempDir, AppPaths) {
        let temp_dir = tempfile::tempdir().unwrap();
        let app_paths = AppPaths {
            app_data_dir: temp_dir.path().to_path_buf(),
            core_dir: temp_dir.path().join("core"),
            profiles_dir: temp_dir.path().join("profiles"),
        };
        std::fs::create_dir_all(&app_paths.app_data_dir).unwrap();
        std::fs::create_dir_all(&app_paths.core_dir).unwrap();
        std::fs::create_dir_all(&app_paths.profiles_dir).unwrap();
        (temp_dir, app_paths)
    }

    #[test]
    fn test_first_available_profile() {
        let (_temp, paths) = setup_test_app_paths();

        std::fs::write(paths.profiles_dir.join("b_profile.yaml"), "port: 7890").unwrap();
        std::fs::write(paths.profiles_dir.join("a_profile.yml"), "port: 7890").unwrap();
        std::fs::write(paths.profiles_dir.join("run_config.yaml"), "port: 7890").unwrap();
        std::fs::write(paths.profiles_dir.join("readme.txt"), "hello").unwrap();

        let first = first_available_profile(&paths).unwrap();
        assert_eq!(
            first.file_name().unwrap().to_str().unwrap(),
            "a_profile.yml"
        );
    }

    #[test]
    fn test_resolve_profile_path() {
        let (_temp, paths) = setup_test_app_paths();

        // Rejects run_config.yaml directly
        let res = resolve_profile_path(&paths, "run_config.yaml");
        assert_eq!(
            res.unwrap_err(),
            "Cannot switch to run_config.yaml directly"
        );

        // No profile yet: keeps the requested name and writes nothing
        let (name, path) = resolve_profile_path(&paths, "nonexistent.yaml").unwrap();
        assert_eq!(name, "nonexistent.yaml");
        assert!(!path.exists());

        // Resolves an existing profile
        std::fs::write(paths.profiles_dir.join("profile1.yaml"), "port: 7890").unwrap();
        let (name1, path1) = resolve_profile_path(&paths, "profile1.yaml").unwrap();
        assert_eq!(name1, "profile1.yaml");
        assert_eq!(path1, paths.profiles_dir.join("profile1.yaml"));

        // Never substitute another subscription for the requested one.
        let (missing, _) = resolve_profile_path(&paths, "missing_target.yaml").unwrap();
        assert_eq!(missing, "missing_target.yaml");
        assert!(select_runtime_config(&paths, &missing, "test", None, &|| true).is_err());
    }

    #[test]
    fn test_select_runtime_config() {
        let (_temp, paths) = setup_test_app_paths();

        let preferred_path = paths.profiles_dir.join("pref.yaml");
        let valid_yaml = "port: 7890\nmode: rule";
        std::fs::write(&preferred_path, valid_yaml).unwrap();

        // 1. Preferred profile is valid
        let (name, yaml, port, proxy) =
            select_runtime_config(&paths, "pref.yaml", "sec123", None, &|| true).unwrap();
        let selected = name.unwrap();
        assert!(selected.file.confirm(&paths.profiles_dir).is_ok());
        let source = selected.source;
        drop(selected.file);
        assert_eq!(source.name, "pref.yaml");
        assert_eq!(source.original, valid_yaml);
        assert_eq!(port, 9090);
        assert_eq!(proxy, Some(ProxyEndpoint::http(7890)));
        assert!(yaml.contains("secret: sec123"));

        // An invalid selection may neither activate a different profile nor
        // silently acquire the built-in direct route when no alternative exists.
        let invalid_path = paths.profiles_dir.join("invalid.yaml");
        std::fs::write(&invalid_path, "{ invalid yaml: [").unwrap();
        for remove_valid in [false, true] {
            if remove_valid {
                std::fs::remove_file(&preferred_path).unwrap();
            }
            assert!(
                select_runtime_config(&paths, "invalid.yaml", "sec456", None, &|| true).is_err()
            );
        }
    }

    #[test]
    fn test_clear_stopped_core_state() {
        let mut core_data = CoreData::new();
        core_data.set_started_at(Some(std::time::Instant::now()));
        core_data.set_last_port(Some(9090));
        core_data.set_last_proxy_endpoint(Some(ProxyEndpoint::http(7890)));
        core_data.set_speed_test_listener(Some(crate::speed_test::Listener {
            port: 7891,
            auth: Some(("u".to_owned(), "p".to_owned())),
        }));
        core_data.set_speed_test_group_owned(Some(true));
        core_data.set_confirmed_runtime_config(Some("rules: []".to_owned()));

        assert!(core_data.started_at().is_some());
        assert_eq!(core_data.last_port(), Some(9090));

        clear_stopped_core_state(&mut core_data);

        assert!(core_data.started_at().is_none());
        assert!(core_data.process().is_none());
        assert!(core_data.last_port().is_none());
        assert!(core_data.last_proxy_endpoint().is_none());
        assert!(core_data.speed_test_listener().is_none());
        assert!(core_data.speed_test_group_owned().is_none());
        assert!(core_data.confirmed_runtime_config().is_none());
    }
}
