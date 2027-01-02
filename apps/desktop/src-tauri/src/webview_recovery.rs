//! `WebView2` crash detection, OS-level browser health probing, and deadlock watchdog.
//!
//! ## Architecture
//!
//! This module implements **Layer 1** (event-driven `ProcessFailed` callbacks)
//! and **Layer 1.5** (Windows OS-level health probing & deadlock-breaking watchdog):
//!
//! 1. **Layer 1 (`ProcessFailed` COM callback)**:
//!    - `RenderProcessExited` → `reload()` (escalates to full recreation after 3 exits in 10 s).
//!    - `RenderProcessUnresponsive` → force `reload()` after 3 consecutive events in 30 s.
//!    - `GpuProcessExited` → normally auto-recovered by `WebView2`; escalates to full
//!      recreation if 5 exits happen within 60 s.
//!    - `BrowserProcessExited` → destroys and recreates the main window asynchronously.
//!
//! 2. **Layer 1.5 (OS-level probe & watchdog — catches "immortal zombie" `WebView2`)**:
//!    If `msedgewebview2.exe` crashes under low commit memory and its `crashpad-handler`
//!    dies mid-dump before calling `ResumeThread`, all threads of the browser process
//!    remain permanently stuck at `SuspendCount = 1`. Because the browser process never
//!    exits, `BrowserProcessExited` never fires, and calling `ShowWindow` /
//!    `SetForegroundWindow` on the host HWND deadlocks `Zephyr.exe`'s main UI thread in
//!    `win32k` forever.
//!    - **Generation-consistent identity tracking**: tracks `(generation, main_hwnd,
//!      browser_pid, browser_creation_time)` as one coherent state so a newly built
//!      window can never be paired with a stale browser PID, and a recycled Windows PID
//!      can never match or terminate an unrelated `msedgewebview2.exe` process.
//!    - **Pre-show OS health probe (`probe_browser_health`)**: runs off the main UI thread
//!      before `window.show()` / `window.set_focus()`.
//!    - **Background watchdog**: checks every 5 s.
//!      - *Deadlock breaker*: if `Zephyr.exe`'s own main HWND stops answering `WM_NULL`
//!        for 2 consecutive ticks while the tracked `WebView2` browser is all-threads-
//!        suspended (`BrowserAllThreadsSuspended`), or 4 consecutive ticks (~20 s) while
//!        an unsuspended browser child window is hung (`BrowserWindowHung`), terminates
//!        the verified zombie browser so `win32k` unblocks the UI.
//!      - *Proactive zombie cleanup*: if the tracked `WebView2` browser stays all-threads-
//!        suspended + unresponsive for 3 consecutive ticks (~15 s) even while the host HWND
//!        still responds (whether hidden in tray or visible), terminates the zombie
//!        proactively so the window recovers automatically.
//!
//! ## Platform scope
//!
//! This module is Windows-only (`#[cfg(target_os = "windows")]`).
//! On macOS/Linux, the heartbeat mechanism in `lib.rs` (Layer 2) provides
//! the equivalent fallback.

#![cfg(target_os = "windows")]

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager as _, WebviewWindow};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2, COREWEBVIEW2_PROCESS_FAILED_KIND,
    COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
};
use webview2_com::ProcessFailedEventHandler;
use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, SetLastError, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES,
    ERROR_TIMEOUT, FALSE, FILETIME, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, GetProcessIdOfThread, GetProcessTimes, OpenProcess, OpenThread,
    QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    THREAD_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GetWindowThreadProcessId, IsHungAppWindow, IsWindow, IsWindowVisible,
    SendMessageTimeoutW, SMTO_ABORTIFHUNG, SMTO_BLOCK, WM_NULL,
};

/// Consecutive `RenderProcessUnresponsive` events `(generation, count, last_ms)`.
/// Resets whenever `generation` changes or the gap between consecutive events
/// reaches `UNRESPONSIVE_MAX_GAP_MS` (30 s), so `WebView2`'s 15 s cadence
/// reliably hits `UNRESPONSIVE_THRESHOLD` (3) at 0 s -> 15 s -> 30 s.
static UNRESPONSIVE_STATE: Mutex<(u64, u32, i64)> = Mutex::new((0, 0, 0));
const UNRESPONSIVE_MAX_GAP_MS: i64 = 30_000;
const UNRESPONSIVE_THRESHOLD: u32 = 3;

/// Escalate repeated render process crashes to full window recreation
/// (true rolling 10 s window scoped to a single active window generation).
static RENDER_EXIT_TIMESTAMPS: Mutex<(u64, Vec<i64>)> = Mutex::new((0, Vec::new()));
const RENDER_EXIT_THRESHOLD: usize = 3;
const RENDER_EXIT_TIME_WINDOW_MS: i64 = 10_000;

/// Escalate repeated GPU process crashes to full window recreation
/// (true rolling 60 s window scoped to a single active window generation).
static GPU_EXIT_TIMESTAMPS: Mutex<(u64, Vec<i64>)> = Mutex::new((0, Vec::new()));
const GPU_EXIT_THRESHOLD: usize = 5;
const GPU_EXIT_TIME_WINDOW_MS: i64 = 60_000;

/// Monotonic generation counter for tracked main windows.
static WINDOW_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Generation-consistent snapshot of the currently active main window and its
/// `WebView2` browser process identity (`pid` + Win32 `creation_time` FILETIME).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TrackedBrowser {
    generation: u64,
    main_hwnd: isize,
    browser_pid: u32,
    browser_creation_time: u64,
}

static TRACKED_BROWSER: Mutex<Option<TrackedBrowser>> = Mutex::new(None);

/// Verified browser process identity safe to pass to `terminate_zombie_browser_if_needed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ZombieBrowserTarget {
    pub pid: u32,
    pub creation_time: u64,
}

/// Fast lock-free flag set whenever confirmed OS probing or the watchdog detects
/// that the tracked `WebView2` browser process is dead, suspended, or hung.
static BROWSER_KNOWN_UNHEALTHY: AtomicBool = AtomicBool::new(false);

/// Singleton guard and shutdown flag for the background deadlock/zombie watchdog thread.
static WATCHDOG_STARTED: AtomicBool = AtomicBool::new(false);
static WATCHDOG_SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Bounded timeout per probe attempt for the pre-show OS probe (`SendMessageTimeoutW`).
/// Healthy browsers answer in < 1 ms; all-suspended zombies fail fast on the first
/// timeout; non-suspended timeouts get one confirmation retry to avoid false-positive
/// kills during brief CPU spikes.
pub(crate) const PRE_SHOW_PROBE_TIMEOUT_MS: u32 = 1_000;

/// Bounded timeout for the pre-destroy OS probe inside recreation paths.
pub(crate) const PRE_DESTROY_PROBE_TIMEOUT_MS: u32 = 800;

/// Watchdog polling cadence and streak thresholds.
const WATCHDOG_TICK_SLEEP: Duration = Duration::from_millis(500);
const WATCHDOG_TICKS_PER_PROBE: u32 = 10; // 10 * 500ms = 5 s
const WATCHDOG_MAIN_HWND_TIMEOUT_MS: u32 = 3_000;
const WATCHDOG_BROWSER_PROBE_TIMEOUT_MS: u32 = 1_500;
const WATCHDOG_MAIN_HANG_THRESHOLD: u32 = 2; // ~8-10 s sustained deadlock with all-suspended zombie
const WATCHDOG_MAIN_HANG_UNSUSPENDED_THRESHOLD: u32 = 4; // ~25-30 s sustained dual-hang without suspension
const WATCHDOG_PROACTIVE_SUSPENDED_THRESHOLD: u32 = 3; // ~15 s continuously all-suspended

/// Windows 10/11 `THREADINFOCLASS::ThreadSuspendCount` value.
const THREAD_SUSPEND_COUNT_INFO_CLASS: u32 = 35;

type NtQueryInformationThreadFn =
    unsafe extern "system" fn(HANDLE, u32, *mut c_void, u32, *mut u32) -> i32;

/// Result of an OS-level health check on the tracked `WebView2` browser process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WebviewOsHealth {
    /// No tracked browser PID yet (e.g. cold startup before arming).
    Unknown,
    /// Browser process is alive, not all-suspended, and its child HWND (if present) answered.
    Healthy,
    /// Browser process already exited or PID was recycled to another process instance.
    BrowserExited { pid: u32 },
    /// Every queried thread of the browser process has `SuspendCount > 0`.
    BrowserAllThreadsSuspended {
        target: ZombieBrowserTarget,
        thread_count: usize,
    },
    /// A child HWND owned by the browser process timed out on `WM_NULL`.
    BrowserWindowHung { target: ZombieBrowserTarget },
}

impl WebviewOsHealth {
    /// Returns `true` when the browser is confirmed dead, suspended, or hung
    /// and must NOT be handed to synchronous `ShowWindow` / `SetForegroundWindow`.
    #[must_use]
    pub(crate) const fn is_unhealthy(self) -> bool {
        matches!(
            self,
            Self::BrowserExited { .. }
                | Self::BrowserAllThreadsSuspended { .. }
                | Self::BrowserWindowHung { .. }
        )
    }

    /// Returns the verified process identity if the browser process is still
    /// alive as a zombie and needs `TerminateProcess` before destroying/recreating.
    #[must_use]
    pub(crate) const fn zombie_target_to_terminate(self) -> Option<ZombieBrowserTarget> {
        match self {
            Self::BrowserAllThreadsSuspended { target, .. }
            | Self::BrowserWindowHung { target } => Some(target),
            Self::Unknown | Self::Healthy | Self::BrowserExited { .. } => None,
        }
    }
}

/// RAII wrapper ensuring Win32 `HANDLE` values are always closed on drop.
struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn from_raw(raw: HANDLE) -> Option<Self> {
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(raw))
        }
    }

    const fn as_raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid owned Win32 kernel handle checked on construction
        // and closed exactly once here.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// Pure streak state machine for the background watchdog, extracted for unit testing.
///
/// Streaks are bound to `(generation, browser_pid, browser_creation_time)` via
/// [`WatchdogTracker::sync_identity`] so a newly created replacement window
/// never inherits hang/suspension streaks from a previous window generation.
/// Maximum automatic exited-browser recovery dispatches per window generation
/// from the watchdog loop (prevents infinite 5 s retry loops if window creation
/// fails persistently).
const WATCHDOG_MAX_EXITED_RECOVERIES_PER_GEN: u8 = 2;

#[derive(Debug, Default)]
struct WatchdogTracker {
    tracked_identity: Option<(u64, u32, u64)>,
    /// Consecutive ticks where the host main HWND missed its probe, whatever the browser state.
    host_timeouts: u32,
    /// Total consecutive ticks where host main HWND hung alongside an unhealthy browser.
    main_hang_streak: u32,
    /// Consecutive ticks where host main HWND hung AND browser was confirmed all-threads-suspended.
    main_suspended_hang_streak: u32,
    proactive_suspended_streak: u32,
    /// Bounded `(generation, count)` cap for watchdog-scheduled `BrowserExited` recoveries.
    exited_recovery_attempts: Option<(u64, u8)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchdogAction {
    None,
    /// Host main UI thread is hung while `WebView2` browser is suspended/hung — kill zombie to unblock UI.
    BreakMainDeadlock {
        target: ZombieBrowserTarget,
        health: WebviewOsHealth,
    },
    /// Host main UI thread is fine, but `WebView2` browser has been continuously all-suspended — kill proactively.
    CleanSuspendedZombie {
        target: ZombieBrowserTarget,
        thread_count: usize,
    },
}

impl WatchdogTracker {
    const fn reset(&mut self) {
        self.host_timeouts = 0;
        self.tracked_identity = None;
        self.main_hang_streak = 0;
        self.main_suspended_hang_streak = 0;
        self.proactive_suspended_streak = 0;
    }

    const fn claim_exited_recovery(&mut self, generation: u64) -> bool {
        match self.exited_recovery_attempts {
            Some((gen, count)) if gen == generation => {
                if count >= WATCHDOG_MAX_EXITED_RECOVERIES_PER_GEN {
                    return false;
                }
                self.exited_recovery_attempts = Some((generation, count + 1));
            }
            _ => {
                self.exited_recovery_attempts = Some((generation, 1));
            }
        }
        true
    }

    fn sync_identity(&mut self, tracked: TrackedBrowser) {
        let identity = (
            tracked.generation,
            tracked.browser_pid,
            tracked.browser_creation_time,
        );
        if self.tracked_identity != Some(identity) {
            self.host_timeouts = 0;
            self.tracked_identity = Some(identity);
            self.main_hang_streak = 0;
            self.main_suspended_hang_streak = 0;
            self.proactive_suspended_streak = 0;
        }
    }

    const fn record_main_hung(&mut self, browser_health: WebviewOsHealth) -> WatchdogAction {
        self.proactive_suspended_streak = 0;
        let (target, is_suspended) = match browser_health {
            WebviewOsHealth::BrowserAllThreadsSuspended { target, .. } => (target, true),
            WebviewOsHealth::BrowserWindowHung { target } => (target, false),
            WebviewOsHealth::Unknown
            | WebviewOsHealth::Healthy
            | WebviewOsHealth::BrowserExited { .. } => {
                self.main_hang_streak = 0;
                self.main_suspended_hang_streak = 0;
                return WatchdogAction::None;
            }
        };
        self.main_hang_streak = self.main_hang_streak.saturating_add(1);
        if is_suspended {
            self.main_suspended_hang_streak = self.main_suspended_hang_streak.saturating_add(1);
        } else {
            self.main_suspended_hang_streak = 0;
        }
        if self.main_suspended_hang_streak >= WATCHDOG_MAIN_HANG_THRESHOLD
            || self.main_hang_streak >= WATCHDOG_MAIN_HANG_UNSUSPENDED_THRESHOLD
        {
            self.main_hang_streak = 0;
            self.main_suspended_hang_streak = 0;
            WatchdogAction::BreakMainDeadlock {
                target,
                health: browser_health,
            }
        } else {
            WatchdogAction::None
        }
    }

    const fn record_main_responsive(
        &mut self,
        proactive_suspended: Option<(ZombieBrowserTarget, usize)>,
    ) -> WatchdogAction {
        self.main_hang_streak = 0;
        self.main_suspended_hang_streak = 0;
        let Some((target, thread_count)) = proactive_suspended else {
            self.proactive_suspended_streak = 0;
            return WatchdogAction::None;
        };
        self.proactive_suspended_streak = self.proactive_suspended_streak.saturating_add(1);
        if self.proactive_suspended_streak >= WATCHDOG_PROACTIVE_SUSPENDED_THRESHOLD {
            self.proactive_suspended_streak = 0;
            WatchdogAction::CleanSuspendedZombie {
                target,
                thread_count,
            }
        } else {
            WatchdogAction::None
        }
    }
}

fn read_tracked_browser() -> Option<TrackedBrowser> {
    *TRACKED_BROWSER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[allow(clippy::significant_drop_tightening)]
fn begin_tracked_window_generation(main_hwnd: isize) -> u64 {
    let generation = WINDOW_GENERATION
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1);
    let mut guard = TRACKED_BROWSER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *guard = Some(TrackedBrowser {
        generation,
        main_hwnd,
        browser_pid: 0,
        browser_creation_time: 0,
    });
    // Updated under `TRACKED_BROWSER` lock so a stale probe for an older
    // generation cannot race and overwrite the fresh generation's health flag.
    BROWSER_KNOWN_UNHEALTHY.store(false, Ordering::Release);
    generation
}

#[allow(clippy::significant_drop_tightening)]
fn attach_browser_identity_for_generation(generation: u64, target: ZombieBrowserTarget) {
    let mut guard = TRACKED_BROWSER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(tracked) = guard.as_mut() {
        if tracked.generation == generation {
            tracked.browser_pid = target.pid;
            tracked.browser_creation_time = target.creation_time;
            BROWSER_KNOWN_UNHEALTHY.store(false, Ordering::Release);
        }
    }
}

/// Update `BROWSER_KNOWN_UNHEALTHY` ONLY if `generation` is still the active
/// tracked window generation. Returns `true` if `generation` matched.
#[allow(clippy::significant_drop_tightening)]
fn set_browser_unhealthy_if_generation(generation: u64, unhealthy: bool) -> bool {
    let guard = TRACKED_BROWSER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let matches = guard
        .as_ref()
        .is_some_and(|tracked| tracked.generation == generation);
    if matches {
        BROWSER_KNOWN_UNHEALTHY.store(unhealthy, Ordering::Release);
    }
    matches
}

/// Atomically verify that `generation` is still active under `TRACKED_BROWSER`,
/// flag `BROWSER_KNOWN_UNHEALTHY`, and invalidate the frontend heartbeat.
///
/// Running the invalidation under the same lock that advances generations
/// (`begin_tracked_window_generation`) prevents an older generation's watchdog
/// or `ProcessFailed` callback from overwriting a replacement window's fresh
/// heartbeat. (`invalidate_heartbeat` is a single lock-free atomic store.)
#[allow(clippy::significant_drop_tightening)]
pub(crate) fn mark_generation_unhealthy_and_invalidate_heartbeat(
    app: &AppHandle,
    generation: u64,
) -> bool {
    let guard = TRACKED_BROWSER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let matches = guard
        .as_ref()
        .is_some_and(|tracked| tracked.generation == generation);
    if matches {
        BROWSER_KNOWN_UNHEALTHY.store(true, Ordering::Release);
        crate::invalidate_heartbeat(app);
    }
    matches
}

/// Returns `true` when `generation` is still the currently tracked main window.
#[must_use]
pub(crate) fn is_generation_current(generation: u64) -> bool {
    current_generation() == Some(generation)
}

/// Returns the currently tracked main window's generation, if any.
#[must_use]
pub(crate) fn current_generation() -> Option<u64> {
    TRACKED_BROWSER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .map(|tracked| tracked.generation)
}

/// Non-blocking Win32 visibility check for the currently tracked `"main"` HWND.
///
/// Used by background liveness checks (`is_webview_alive`) so they never block
/// on Tauri's UI event loop if the main thread is currently hung.
#[must_use]
pub(crate) fn is_tracked_main_window_visible() -> Option<bool> {
    let hwnd = read_tracked_browser()?.main_hwnd;
    if hwnd == 0 {
        return None;
    }
    Some(is_hwnd_visible_nonblocking(hwnd))
}

fn clear_tracked_browser_if_target_matches(target: ZombieBrowserTarget) {
    let mut guard = TRACKED_BROWSER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(tracked) = guard.as_mut() {
        if tracked.browser_pid == target.pid
            && tracked.browser_creation_time == target.creation_time
        {
            tracked.browser_pid = 0;
            tracked.browser_creation_time = 0;
        }
    }
}

/// Fast lock-free check used by `is_webview_alive()` so callers like tray TUN toggle
/// immediately see when the watchdog/probe has confirmed the browser unhealthy.
#[must_use]
pub(crate) fn is_browser_known_unhealthy() -> bool {
    BROWSER_KNOWN_UNHEALTHY.load(Ordering::Acquire)
}

/// Clear tracked window/browser metadata only if it still belongs to `destroyed_hwnd`.
///
/// Checking the HWND prevents a late asynchronous `WindowEvent::Destroyed` from
/// an old window from wiping tracking for a newly created replacement window.
/// If `destroyed_hwnd == 0` (HWND lookup failed because the native handle was
/// already torn down), only clear when `main_window_absent` confirms no
/// replacement `"main"` window currently exists.
#[allow(clippy::significant_drop_tightening)]
pub(crate) fn clear_tracked_window_for_hwnd(destroyed_hwnd: isize, main_window_absent: bool) {
    let mut guard = TRACKED_BROWSER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let should_clear = guard.as_ref().is_some_and(|tracked| {
        if destroyed_hwnd != 0 {
            tracked.main_hwnd == destroyed_hwnd
        } else {
            main_window_absent
        }
    });
    if should_clear {
        *guard = None;
        BROWSER_KNOWN_UNHEALTHY.store(false, Ordering::Release);
    }
}

/// Signal the background watchdog thread to stop during application exit.
pub(crate) fn stop_watchdog() {
    WATCHDOG_SHUTDOWN.store(true, Ordering::Release);
}

/// Coordinates immediate + `on_page_load` arming for a single recreated window
/// without registering duplicate `ProcessFailed` handlers.
///
/// Handler registration and browser identity capture (`BrowserProcessId` +
/// `CreationTime`) are tracked independently: if immediate arming registers the
/// COM handler before the browser PID can be resolved, `on_page_load` retries
/// ONLY identity capture without adding a second `ProcessFailed` handler.
#[derive(Debug, Default)]
pub(crate) struct CrashRecoveryArmState {
    handler_armed: AtomicBool,
    identity_attached: AtomicBool,
    identity_retry_spawned: AtomicBool,
}

impl CrashRecoveryArmState {
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            handler_armed: AtomicBool::new(false),
            identity_attached: AtomicBool::new(false),
            identity_retry_spawned: AtomicBool::new(false),
        }
    }

    #[must_use]
    pub(crate) fn is_complete(&self) -> bool {
        self.handler_armed.load(Ordering::Acquire) && self.identity_attached.load(Ordering::Acquire)
    }

    #[must_use]
    pub(crate) fn is_handler_armed(&self) -> bool {
        self.handler_armed.load(Ordering::Acquire)
    }

    pub(crate) fn mark_handler_armed(&self) {
        self.handler_armed.store(true, Ordering::Release);
    }

    pub(crate) fn mark_identity_attached(&self) {
        self.identity_attached.store(true, Ordering::Release);
    }

    pub(crate) fn clear_identity_attached(&self) {
        self.identity_attached.store(false, Ordering::Release);
    }

    #[must_use]
    pub(crate) fn try_claim_identity_retry(&self) -> bool {
        self.identity_retry_spawned
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    }

    pub(crate) fn release_identity_retry(&self) {
        self.identity_retry_spawned.store(false, Ordering::Release);
    }
}

/// Register the `ProcessFailed` callback on the webview's `CoreWebView2`,
/// record its host HWND and verified `BrowserProcessId` + `CreationTime`,
/// and ensure the watchdog is running.
///
/// For the initial window (created from `tauri.conf.json`, which has no
/// `on_page_load` fallback), also schedules a bounded retry if initial COM
/// arming (`CoreWebView2()` / `add_ProcessFailed`) did not complete yet.
///
/// # Errors
/// Returns an error if dispatching onto the webview thread fails.
pub fn arm_crash_recovery(window: &WebviewWindow) -> tauri::Result<()> {
    let arm_state = Arc::new(CrashRecoveryArmState::new());
    let main_hwnd = window.hwnd().map_or(0, |hwnd| hwnd.0 as isize);
    let res = arm_crash_recovery_with_state(window, Some(Arc::clone(&arm_state)));
    if !arm_state.is_handler_armed() && main_hwnd != 0 {
        spawn_initial_arm_retry(window.app_handle().clone(), main_hwnd, arm_state);
    }
    res
}

fn spawn_initial_arm_retry(
    app: AppHandle,
    main_hwnd: isize,
    arm_state: Arc<CrashRecoveryArmState>,
) {
    tauri::async_runtime::spawn(async move {
        for delay_ms in [500_u64, 1_500, 3_000] {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            if arm_state.is_handler_armed() {
                return;
            }
            let Some(window) = app.get_webview_window("main") else {
                return;
            };
            let current_hwnd = window.hwnd().map_or(0, |hwnd| hwnd.0 as isize);
            if current_hwnd != main_hwnd {
                return;
            }
            let _ = arm_crash_recovery_with_state(&window, Some(Arc::clone(&arm_state)));
        }
    });
}

/// Same as [`arm_crash_recovery`], optionally coordinating with a shared
/// [`CrashRecoveryArmState`] so `on_page_load` retries COM registration or
/// missing browser-identity capture without ever registering duplicate handlers.
///
/// # Errors
/// Returns an error if dispatching onto the webview thread fails.
pub(crate) fn arm_crash_recovery_with_state(
    window: &WebviewWindow,
    arm_state: Option<Arc<CrashRecoveryArmState>>,
) -> tauri::Result<()> {
    if arm_state.as_ref().is_some_and(|state| state.is_complete()) {
        return Ok(());
    }

    let app = window.app_handle().clone();
    let main_hwnd = window.hwnd().map_or(0, |hwnd| hwnd.0 as isize);
    ensure_watchdog_started(&app);

    window.with_webview(move |wv| {
        if arm_state.as_ref().is_some_and(|state| state.is_complete()) {
            return;
        }
        let controller = wv.controller();
        // SAFETY: `CoreWebView2()` is a COM getter that returns a
        // reference-counted interface. The controller is valid for the
        // lifetime of the webview.
        let core = match unsafe { controller.CoreWebView2() } {
            Ok(c) => c,
            Err(e) => {
                crate::emit_error!(
                    System,
                    SYS_WEBVIEW2_COM_INIT_FAILED,
                    "Failed to get CoreWebView2 COM interface: {e}"
                );
                return;
            }
        };
        arm_core_webview_on_sta(&app, &core, main_hwnd, arm_state.as_ref());
    })?;
    Ok(())
}

fn arm_core_webview_on_sta(
    app: &AppHandle,
    core: &ICoreWebView2,
    main_hwnd: isize,
    arm_state: Option<&Arc<CrashRecoveryArmState>>,
) {
    let resolved_target = resolve_webview_browser_target(core);

    // If the COM handler is already registered on this window, only retry
    // attaching the missing browser identity to the active generation.
    if arm_state.is_some_and(|state| state.is_handler_armed()) {
        if let Some(target) = resolved_target {
            if attach_identity_for_hwnd(main_hwnd, target) {
                if let Some(state) = arm_state {
                    state.mark_identity_attached();
                }
            }
        } else if let Some(generation) =
            read_tracked_browser().and_then(|t| (t.main_hwnd == main_hwnd).then_some(t.generation))
        {
            maybe_spawn_identity_retry(app, generation, main_hwnd, arm_state);
        }
        return;
    }

    // Advance tracked generation INSIDE the serialized STA `with_webview`
    // callback after confirming handler registration is still needed. Clear
    // `identity_attached` first so a prior failed-handler attempt can never
    // leave `is_complete()` true for this new generation without a PID.
    if let Some(state) = arm_state {
        state.clear_identity_attached();
    }
    let generation = begin_tracked_window_generation(main_hwnd);
    if let Some(target) = resolved_target {
        attach_browser_identity_for_generation(generation, target);
        if let Some(state) = arm_state {
            state.mark_identity_attached();
        }
    }

    if register_process_failed_handler(app, core, generation) {
        if let Some(state) = arm_state {
            state.mark_handler_armed();
        }
        if resolved_target.is_none() {
            maybe_spawn_identity_retry(app, generation, main_hwnd, arm_state);
        }
    }
}

fn maybe_spawn_identity_retry(
    app: &AppHandle,
    generation: u64,
    main_hwnd: isize,
    arm_state: Option<&Arc<CrashRecoveryArmState>>,
) {
    if arm_state.is_some_and(|state| !state.try_claim_identity_retry()) {
        return;
    }
    spawn_identity_retry(app.clone(), generation, main_hwnd, arm_state.cloned());
}

fn spawn_identity_retry(
    app: AppHandle,
    generation: u64,
    main_hwnd: isize,
    arm_state: Option<Arc<CrashRecoveryArmState>>,
) {
    tauri::async_runtime::spawn(async move {
        for delay_ms in [500_u64, 1_500, 3_000] {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            let still_missing = read_tracked_browser().is_some_and(|tracked| {
                tracked.generation == generation
                    && tracked.main_hwnd == main_hwnd
                    && tracked.browser_pid == 0
            });
            if !still_missing {
                return;
            }
            if let Some(window) = app.get_webview_window("main") {
                let arm_for_cb = arm_state.clone();
                let _ = window.with_webview(move |wv| {
                    // SAFETY: `CoreWebView2()` is a COM getter returning a reference-counted interface.
                    let Ok(core) = (unsafe { wv.controller().CoreWebView2() }) else {
                        return;
                    };
                    if let Some(target) = resolve_webview_browser_target(&core) {
                        attach_browser_identity_for_generation(generation, target);
                        if let Some(state) = arm_for_cb {
                            state.mark_identity_attached();
                        }
                    }
                });
            }
        }
        // Release the in-flight claim after exhausting this bounded retry burst
        // so a subsequent `PageLoadEvent::Finished` can still retry if identity
        // remained unavailable.
        if let Some(state) = arm_state {
            state.release_identity_retry();
        }
    });
}

fn resolve_webview_browser_target(core: &ICoreWebView2) -> Option<ZombieBrowserTarget> {
    let mut browser_pid: u32 = 0;
    // SAFETY: `BrowserProcessId` is a standard COM getter writing a `u32`
    // PID into the provided stack pointer.
    let ok = unsafe { core.BrowserProcessId(&mut browser_pid) }.is_ok();
    if ok && browser_pid != 0 {
        resolve_verified_browser_target(browser_pid)
    } else {
        None
    }
}

fn attach_identity_for_hwnd(main_hwnd: isize, target: ZombieBrowserTarget) -> bool {
    let Some(tracked) = read_tracked_browser() else {
        return false;
    };
    if tracked.main_hwnd != main_hwnd {
        return false;
    }
    attach_browser_identity_for_generation(tracked.generation, target);
    true
}

fn register_process_failed_handler(app: &AppHandle, core: &ICoreWebView2, generation: u64) -> bool {
    let app_handle = app.clone();
    let handler = ProcessFailedEventHandler::create(Box::new(move |_, args| {
        handle_process_failed(&app_handle, generation, args.as_ref());
        Ok(())
    }));
    let mut token: i64 = 0;
    // SAFETY: `add_ProcessFailed` is a standard COM method that stores
    // the handler and returns an event token. The handler is reference-counted
    // by COM for the lifetime of the registration.
    if let Err(e) = unsafe { core.add_ProcessFailed(&handler, &mut token) } {
        crate::emit_error!(
            System,
            SYS_WEBVIEW2_HANDLER_FAILED,
            "Failed to register ProcessFailed event handler: {e}"
        );
        return false;
    }
    true
}

/// Probe the currently tracked `WebView2` browser process from a non-UI thread.
///
/// Returns `(tracked_generation, health)`. Updates `BROWSER_KNOWN_UNHEALTHY`
/// ONLY if `tracked_generation` is still active when the probe finishes, so a
/// slow probe for a destroyed window cannot poison a newly created replacement.
///
/// Must NOT be called on the main UI thread when `timeout_ms > 0` because
/// `SendMessageTimeoutW` can block up to `timeout_ms` if the browser is hung.
#[must_use]
pub(crate) fn probe_browser_health(timeout_ms: u32) -> (Option<u64>, WebviewOsHealth) {
    let Some(tracked) = read_tracked_browser() else {
        return (None, WebviewOsHealth::Unknown);
    };
    let health = probe_tracked_browser_health(tracked, timeout_ms);
    match health {
        WebviewOsHealth::Healthy => {
            let _ = set_browser_unhealthy_if_generation(tracked.generation, false);
        }
        WebviewOsHealth::BrowserExited { .. }
        | WebviewOsHealth::BrowserAllThreadsSuspended { .. }
        | WebviewOsHealth::BrowserWindowHung { .. } => {
            let _ = set_browser_unhealthy_if_generation(tracked.generation, true);
        }
        WebviewOsHealth::Unknown => {}
    }
    (Some(tracked.generation), health)
}

/// Outcome of attempting to terminate a verified zombie `WebView2` browser process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ZombieTerminationResult {
    /// Target was refused (zero/self PID), already exited, identity-mismatched,
    /// or `TerminateProcess` + `WaitForSingleObject` confirmed kernel exit.
    /// Safe to proceed with `window.destroy()`.
    SafeToDestroy,
    /// The verified zombie browser process is still alive (either `TerminateProcess`
    /// succeeded but `WaitForSingleObject(2s)` timed out, `TerminateProcess` failed,
    /// or `OpenProcess(PROCESS_TERMINATE)` failed while read-only verification
    /// confirmed the target is still live). Callers should NOT immediately block
    /// the UI thread inside `DestroyWindow`.
    StillAlive,
    /// Process handle/identity could not be inspected (e.g. AV denied `OpenProcess`
    /// with no live verification). Callers may fall back to bounded teardown.
    Inconclusive,
}

/// Terminate a confirmed zombie `WebView2` browser process.
///
/// Safe against PID recycling even across multiple `msedgewebview2.exe` apps:
/// verifies BOTH the executable image name AND the exact OS process
/// `CreationTime` on the same open `HANDLE` right before `TerminateProcess`.
pub(crate) fn terminate_zombie_browser_if_needed(
    target: ZombieBrowserTarget,
) -> ZombieTerminationResult {
    if target.pid == 0 || target.creation_time == 0 {
        return ZombieTerminationResult::SafeToDestroy;
    }
    // SAFETY: `GetCurrentProcessId` has no preconditions and returns the caller's PID.
    let self_pid = unsafe { GetCurrentProcessId() };
    if target.pid == self_pid {
        return ZombieTerminationResult::SafeToDestroy;
    }

    // SAFETY: Standard Win32 `OpenProcess`; handle is validated and closed by `OwnedHandle`.
    let Some(proc_handle) = OwnedHandle::from_raw(unsafe {
        OpenProcess(
            PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            FALSE,
            target.pid,
        )
    }) else {
        // Distinguish a confirmed-exited target from a confirmed-live target
        // whose `PROCESS_TERMINATE` handle was denied.
        return match check_matching_webview2_pid(target) {
            BrowserProcessMatch::ExitedOrMismatched => {
                clear_tracked_browser_if_target_matches(target);
                ZombieTerminationResult::SafeToDestroy
            }
            BrowserProcessMatch::LiveMatch => ZombieTerminationResult::StillAlive,
            BrowserProcessMatch::Inconclusive => ZombieTerminationResult::Inconclusive,
        };
    };

    match check_matching_webview2_handle(proc_handle.as_raw(), target.creation_time) {
        BrowserProcessMatch::LiveMatch => {}
        BrowserProcessMatch::ExitedOrMismatched => {
            clear_tracked_browser_if_target_matches(target);
            return ZombieTerminationResult::SafeToDestroy;
        }
        BrowserProcessMatch::Inconclusive => {
            return ZombieTerminationResult::Inconclusive;
        }
    }

    // SAFETY: `proc_handle` has `PROCESS_TERMINATE` and was verified on this exact
    // handle to be the original live `msedgewebview2.exe` process instance.
    let terminated = unsafe { TerminateProcess(proc_handle.as_raw(), 1) } != 0;
    if terminated {
        // Wait briefly for the kernel to tear down child HWNDs and release `EBWebView\lockfile`.
        // Clear tracking ONLY when termination is confirmed signaled (`WAIT_OBJECT_0`);
        // if it times out, keep tracking so callers/watchdog know it is still exiting.
        // SAFETY: `proc_handle` has `PROCESS_SYNCHRONIZE`.
        let wait_status = unsafe { WaitForSingleObject(proc_handle.as_raw(), 2_000) };
        if wait_status == WAIT_OBJECT_0 {
            clear_tracked_browser_if_target_matches(target);
            return ZombieTerminationResult::SafeToDestroy;
        }
        return ZombieTerminationResult::StillAlive;
    }
    if check_matching_webview2_handle(proc_handle.as_raw(), target.creation_time)
        == BrowserProcessMatch::ExitedOrMismatched
    {
        clear_tracked_browser_if_target_matches(target);
        return ZombieTerminationResult::SafeToDestroy;
    }
    ZombieTerminationResult::StillAlive
}

/// Spawn the singleton background watchdog thread that breaks UI deadlocks and
/// cleans up permanently suspended `WebView2` browser processes.
fn ensure_watchdog_started(app: &AppHandle) {
    if WATCHDOG_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }

    let app_handle = app.clone();
    let spawn_res = std::thread::Builder::new()
        .name("webview2-watchdog".to_owned())
        .spawn(move || run_watchdog_loop(&app_handle));

    if spawn_res.is_err() {
        WATCHDOG_STARTED.store(false, Ordering::Release);
    }
}

fn sleep_watchdog_interval() -> bool {
    for _ in 0..WATCHDOG_TICKS_PER_PROBE {
        if WATCHDOG_SHUTDOWN.load(Ordering::Acquire) {
            return false;
        }
        std::thread::sleep(WATCHDOG_TICK_SLEEP);
    }
    !WATCHDOG_SHUTDOWN.load(Ordering::Acquire)
}

fn run_watchdog_loop(app: &AppHandle) {
    let mut tracker = WatchdogTracker::default();

    while sleep_watchdog_interval() {
        let Some(tracked) = read_tracked_browser() else {
            tracker.reset();
            continue;
        };
        if tracked.main_hwnd == 0 || tracked.browser_pid == 0 {
            tracker.reset();
            continue;
        }
        tracker.sync_identity(tracked);

        let main_hwnd = tracked.main_hwnd as HWND;
        match probe_hwnd_responsive(main_hwnd, WATCHDOG_MAIN_HWND_TIMEOUT_MS) {
            HwndProbeResult::InvalidOrError => tracker.reset(),
            HwndProbeResult::TimedOut => {
                tracker.host_timeouts = tracker.host_timeouts.saturating_add(1);
                if tracker.host_timeouts == WATCHDOG_MAIN_HANG_THRESHOLD {
                    // Diagnose a stalled host even when the browser is healthy.
                    // A host timeout alone never warrants killing WebView2.
                    crate::emit_warn!(
                        System,
                        SYS_WEBVIEW_HOST_UNRESPONSIVE,
                        "Host window repeatedly missed UI probes (generation {})",
                        tracked.generation
                    );
                }
                handle_watchdog_main_hung(app, &mut tracker, tracked);
            }
            HwndProbeResult::Responsive => {
                tracker.host_timeouts = 0;
                handle_watchdog_main_responsive(app, &mut tracker, tracked);
            }
        }
    }
}

fn schedule_watchdog_exited_recovery(
    app: &AppHandle,
    tracker: &mut WatchdogTracker,
    tracked: TrackedBrowser,
    pid: u32,
    reason: &str,
) {
    tracker.reset();
    if !mark_generation_unhealthy_and_invalidate_heartbeat(app, tracked.generation) {
        return;
    }
    if WATCHDOG_SHUTDOWN.load(Ordering::Acquire)
        || crate::is_reconstructing(app)
        || !tracker.claim_exited_recovery(tracked.generation)
    {
        return;
    }
    crate::emit_warn!(
        System,
        SYS_WEBVIEW_BROWSER_EXITED,
        "Tracked WebView2 browser (PID={pid}) {reason} — scheduling window recreation"
    );
    let was_visible = is_hwnd_visible_nonblocking(tracked.main_hwnd);
    crate::schedule_main_window_recreation_for_failed_generation(
        app,
        was_visible,
        Some(tracked.generation),
    );
}

fn handle_watchdog_main_hung(
    app: &AppHandle,
    tracker: &mut WatchdogTracker,
    tracked: TrackedBrowser,
) {
    let browser_health = probe_tracked_browser_health(tracked, WATCHDOG_BROWSER_PROBE_TIMEOUT_MS);
    if let WebviewOsHealth::BrowserExited { pid } = browser_health {
        // When the host UI thread is hung while the browser has already exited,
        // `ProcessFailed(BROWSER_PROCESS_EXITED)` cannot be delivered on the
        // blocked UI thread — schedule bounded recovery directly from the watchdog.
        schedule_watchdog_exited_recovery(
            app,
            tracker,
            tracked,
            pid,
            "exited while host UI was unresponsive",
        );
        return;
    }

    let WatchdogAction::BreakMainDeadlock { target, health } =
        tracker.record_main_hung(browser_health)
    else {
        return;
    };

    if !mark_generation_unhealthy_and_invalidate_heartbeat(app, tracked.generation) {
        return;
    }
    crate::emit_warn!(
        System,
        SYS_WEBVIEW_BROWSER_FROZEN,
        "Main UI thread unresponsive while WebView2 browser (PID={}) is {health:?} — terminating zombie WebView2 to unblock UI",
        target.pid
    );
    let _ = terminate_zombie_browser_if_needed(target);
    trigger_fallback_recreation_after_kill(app, tracked);
}

fn handle_watchdog_main_responsive(
    app: &AppHandle,
    tracker: &mut WatchdogTracker,
    tracked: TrackedBrowser,
) {
    let target = ZombieBrowserTarget {
        pid: tracked.browser_pid,
        creation_time: tracked.browser_creation_time,
    };
    match check_matching_webview2_pid(target) {
        BrowserProcessMatch::LiveMatch => {}
        BrowserProcessMatch::Inconclusive => {
            // Query failed transiently (e.g. `ERROR_ACCESS_DENIED`) — reset
            // consecutive hang/suspended streaks while preserving tracked
            // identity so the next tick retries cleanly.
            let _ = tracker.record_main_responsive(None);
            return;
        }
        BrowserProcessMatch::ExitedOrMismatched => {
            schedule_watchdog_exited_recovery(
                app,
                tracker,
                tracked,
                target.pid,
                "is no longer running",
            );
            return;
        }
    }

    // Fast path: if any browser child HWND's UI thread (verified to still belong
    // to `target.pid`) has `SuspendCount == 0`, the browser process cannot be
    // all-threads-suspended. Checking one verified TID avoids taking a system-wide
    // `TH32CS_SNAPTHREAD` kernel snapshot every 5 s while the browser is healthy.
    let suspended_candidate =
        if any_browser_child_thread_active(tracked.main_hwnd as HWND, target.pid) {
            None
        } else {
            all_threads_suspended_count(target.pid).and_then(|threads| {
                let confirmed =
                    probe_tracked_browser_health(tracked, WATCHDOG_BROWSER_PROBE_TIMEOUT_MS);
                matches!(
                    confirmed,
                    WebviewOsHealth::BrowserAllThreadsSuspended { .. }
                )
                .then_some((target, threads))
            })
        };

    if suspended_candidate.is_none()
        && is_browser_known_unhealthy()
        && probe_tracked_browser_health(tracked, WATCHDOG_BROWSER_PROBE_TIMEOUT_MS)
            == WebviewOsHealth::Healthy
    {
        let _ = set_browser_unhealthy_if_generation(tracked.generation, false);
    }

    let WatchdogAction::CleanSuspendedZombie {
        target,
        thread_count,
    } = tracker.record_main_responsive(suspended_candidate)
    else {
        return;
    };

    if !mark_generation_unhealthy_and_invalidate_heartbeat(app, tracked.generation) {
        return;
    }
    crate::emit_warn!(
        System,
        SYS_WEBVIEW_BROWSER_FROZEN,
        "WebView2 browser (PID={}) remained suspended across all {thread_count} threads for ~15s — terminating zombie and recreating",
        target.pid
    );
    let _ = terminate_zombie_browser_if_needed(target);
    trigger_fallback_recreation_after_kill(app, tracked);
}

/// Read the native `WS_VISIBLE` style bit directly via Win32 without dispatching
/// onto Tauri's main UI event loop (so a hung UI thread can never stall the watchdog).
fn is_hwnd_visible_nonblocking(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    // SAFETY: `IsWindowVisible` reads kernel window style bits and never sends
    // synchronous messages to or blocks on the window's UI thread.
    unsafe { IsWindowVisible(hwnd as HWND) != 0 }
}

/// Killing the browser usually triggers `BROWSER_PROCESS_EXITED` immediately.
/// If the COM callback was already detached, ensure recreation still proceeds
/// after a short grace wait while preserving visibility — using ONLY lock-free
/// atomics and non-blocking Win32 queries so the watchdog thread can never
/// deadlock on a still-hung main UI thread.
fn trigger_fallback_recreation_after_kill(app: &AppHandle, tracked: TrackedBrowser) {
    std::thread::sleep(Duration::from_millis(400));
    let still_stale =
        is_generation_current(tracked.generation) || app.get_webview_window("main").is_none();
    let needs_recovery = crate::is_heartbeat_invalidated(app) || is_browser_known_unhealthy();
    if still_stale
        && needs_recovery
        && !WATCHDOG_SHUTDOWN.load(Ordering::Acquire)
        && !crate::is_reconstructing(app)
    {
        let was_visible = is_hwnd_visible_nonblocking(tracked.main_hwnd);
        crate::schedule_main_window_recreation_for_failed_generation(
            app,
            was_visible,
            Some(tracked.generation),
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HwndProbeResult {
    Responsive,
    TimedOut,
    InvalidOrError,
}

fn probe_hwnd_responsive(hwnd: HWND, timeout_ms: u32) -> HwndProbeResult {
    if hwnd.is_null() {
        return HwndProbeResult::InvalidOrError;
    }
    // SAFETY: `IsWindow` safely validates any HWND value.
    if unsafe { IsWindow(hwnd) } == 0 {
        return HwndProbeResult::InvalidOrError;
    }

    let mut result: usize = 0;
    let started = Instant::now();
    // Clear any stale Win32 last-error value so `GetLastError()` below reflects
    // ONLY this `SendMessageTimeoutW` call.
    // SAFETY: `SetLastError` updates only the calling thread's last-error code.
    unsafe {
        SetLastError(0);
    }
    // SAFETY: `WM_NULL` is a benign no-op message; `SendMessageTimeoutW` bounds
    // blocking to `timeout_ms` and aborts immediately if the target is hung.
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_NULL,
            0,
            0,
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            timeout_ms,
            &mut result,
        )
    };
    if ok != 0 {
        return HwndProbeResult::Responsive;
    }

    // SAFETY: `GetLastError` reads the calling thread's last Win32 error code.
    let err = unsafe { GetLastError() };
    let elapsed = started.elapsed();
    // Re-check `IsWindow` so a window destroyed concurrently isn't misreported as hung.
    // SAFETY: `IsWindow` safely validates any HWND value.
    if unsafe { IsWindow(hwnd) } == 0 {
        return HwndProbeResult::InvalidOrError;
    }
    if err == ERROR_TIMEOUT {
        return HwndProbeResult::TimedOut;
    }
    // `SendMessageTimeoutW` with `SMTO_ABORTIFHUNG` can return 0 with `err == 0`
    // both on generic send failures and when Windows aborted on a hung window;
    // require independent hung/elapsed evidence before classifying as `TimedOut`.
    if err == 0 {
        // SAFETY: `IsHungAppWindow` safely queries the window's OS hung state.
        let os_marked_hung = unsafe { IsHungAppWindow(hwnd) } != 0;
        let min_timeout_elapsed = Duration::from_millis(u64::from(timeout_ms) * 3 / 4);
        if os_marked_hung || (timeout_ms > 0 && elapsed >= min_timeout_elapsed) {
            return HwndProbeResult::TimedOut;
        }
    }
    HwndProbeResult::InvalidOrError
}

fn probe_tracked_browser_health(tracked: TrackedBrowser, timeout_ms: u32) -> WebviewOsHealth {
    if tracked.browser_pid == 0 || tracked.browser_creation_time == 0 {
        return WebviewOsHealth::Unknown;
    }
    // SAFETY: `GetCurrentProcessId` has no preconditions.
    if tracked.browser_pid == unsafe { GetCurrentProcessId() } {
        return WebviewOsHealth::Unknown;
    }

    let target = ZombieBrowserTarget {
        pid: tracked.browser_pid,
        creation_time: tracked.browser_creation_time,
    };
    let process_match = check_matching_webview2_pid(target);
    if process_match == BrowserProcessMatch::ExitedOrMismatched {
        return WebviewOsHealth::BrowserExited { pid: target.pid };
    }

    let child_hwnds = collect_browser_child_hwnds(tracked.main_hwnd as HWND, target.pid);
    if let Some(child_health) = probe_child_hwnds_health(&child_hwnds, target, timeout_ms) {
        return child_health;
    }

    if process_match == BrowserProcessMatch::Inconclusive {
        return WebviewOsHealth::Unknown;
    }

    if let Some(thread_count) = confirm_all_threads_suspended_windowless(target.pid) {
        return WebviewOsHealth::BrowserAllThreadsSuspended {
            target,
            thread_count,
        };
    }

    WebviewOsHealth::Healthy
}

fn probe_child_hwnds_health(
    child_hwnds: &[HWND],
    target: ZombieBrowserTarget,
    timeout_ms: u32,
) -> Option<WebviewOsHealth> {
    if child_hwnds.is_empty() {
        return None;
    }
    let mut any_responsive = false;
    for &child_hwnd in child_hwnds {
        match probe_hwnd_responsive(child_hwnd, timeout_ms) {
            HwndProbeResult::Responsive => any_responsive = true,
            HwndProbeResult::TimedOut => {
                match confirm_child_hwnd_timeout(child_hwnd, target, timeout_ms) {
                    ChildTimeoutDecision::Unhealthy(health) => return Some(health),
                    ChildTimeoutDecision::Recovered => any_responsive = true,
                    ChildTimeoutDecision::Gone => {}
                }
            }
            HwndProbeResult::InvalidOrError => {}
        }
    }
    any_responsive.then_some(WebviewOsHealth::Healthy)
}

enum ChildTimeoutDecision {
    Unhealthy(WebviewOsHealth),
    Recovered,
    Gone,
}

/// Confirm a single `SendMessageTimeoutW` timeout before classifying a live
/// browser as hung.
///
/// - If all threads are already suspended, fail fast as
///   `BrowserAllThreadsSuspended` without waiting for a second timeout.
/// - Otherwise perform one confirmation `WM_NULL` probe so a brief transient
///   CPU spike (~1 s) does not falsely terminate a healthy `WebView2` browser.
fn confirm_child_hwnd_timeout(
    child_hwnd: HWND,
    target: ZombieBrowserTarget,
    timeout_ms: u32,
) -> ChildTimeoutDecision {
    if let Some(thread_count) = all_threads_suspended_count(target.pid) {
        return ChildTimeoutDecision::Unhealthy(WebviewOsHealth::BrowserAllThreadsSuspended {
            target,
            thread_count,
        });
    }
    match probe_hwnd_responsive(child_hwnd, timeout_ms) {
        HwndProbeResult::Responsive => ChildTimeoutDecision::Recovered,
        HwndProbeResult::InvalidOrError => ChildTimeoutDecision::Gone,
        HwndProbeResult::TimedOut => {
            ChildTimeoutDecision::Unhealthy(classify_timed_out_browser(target))
        }
    }
}

fn classify_timed_out_browser(target: ZombieBrowserTarget) -> WebviewOsHealth {
    if let Some(thread_count) = all_threads_suspended_count(target.pid) {
        WebviewOsHealth::BrowserAllThreadsSuspended {
            target,
            thread_count,
        }
    } else {
        WebviewOsHealth::BrowserWindowHung { target }
    }
}

fn confirm_all_threads_suspended_windowless(pid: u32) -> Option<usize> {
    all_threads_suspended_count(pid)?;
    // Re-check after a short wait so a transient non-fatal Crashpad snapshot is not misclassified.
    std::thread::sleep(Duration::from_millis(400));
    all_threads_suspended_count(pid)
}

fn all_threads_suspended_count(pid: u32) -> Option<usize> {
    let (suspended, total) = check_process_threads_suspended(pid)?;
    (total > 0 && suspended == total).then_some(total)
}

fn resolve_verified_browser_target(pid: u32) -> Option<ZombieBrowserTarget> {
    if pid == 0 {
        return None;
    }
    // SAFETY: `GetCurrentProcessId` has no preconditions.
    if pid == unsafe { GetCurrentProcessId() } {
        return None;
    }
    // SAFETY: Standard read-only `OpenProcess` query.
    let proc_handle = OwnedHandle::from_raw(unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            FALSE,
            pid,
        )
    })?;
    if !is_handle_still_running(proc_handle.as_raw())
        || !is_msedgewebview2_handle(proc_handle.as_raw())
    {
        return None;
    }
    let creation_time = process_creation_time(proc_handle.as_raw())?;
    (creation_time != 0).then_some(ZombieBrowserTarget { pid, creation_time })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BrowserProcessMatch {
    /// Verified live `msedgewebview2.exe` with the exact expected `CreationTime`.
    LiveMatch,
    /// Confirmed exited, PID no longer exists (`ERROR_INVALID_PARAMETER`), or
    /// PID now belongs to a different executable or `CreationTime`.
    ExitedOrMismatched,
    /// OS query failed inconclusively (e.g. transient `ERROR_ACCESS_DENIED`).
    Inconclusive,
}

fn check_matching_webview2_pid(target: ZombieBrowserTarget) -> BrowserProcessMatch {
    if target.pid == 0 || target.creation_time == 0 {
        return BrowserProcessMatch::Inconclusive;
    }
    // SAFETY: `SetLastError` updates only the calling thread's last-error code.
    unsafe {
        SetLastError(0);
    }
    // SAFETY: Standard read-only `OpenProcess` query.
    let Some(proc_handle) = OwnedHandle::from_raw(unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            FALSE,
            target.pid,
        )
    }) else {
        // SAFETY: `GetLastError` reads the calling thread's last Win32 error code.
        let err = unsafe { GetLastError() };
        return if err == ERROR_INVALID_PARAMETER {
            BrowserProcessMatch::ExitedOrMismatched
        } else {
            BrowserProcessMatch::Inconclusive
        };
    };
    check_matching_webview2_handle(proc_handle.as_raw(), target.creation_time)
}

fn check_matching_webview2_handle(
    handle: HANDLE,
    expected_creation_time: u64,
) -> BrowserProcessMatch {
    // SAFETY: `handle` has `PROCESS_SYNCHRONIZE`; 0 ms wait is non-blocking.
    let wait_status = unsafe { WaitForSingleObject(handle, 0) };
    if wait_status == WAIT_OBJECT_0 {
        return BrowserProcessMatch::ExitedOrMismatched;
    }
    if wait_status != WAIT_TIMEOUT {
        return BrowserProcessMatch::Inconclusive;
    }
    match query_msedgewebview2_handle(handle) {
        Some(true) => {}
        Some(false) => return BrowserProcessMatch::ExitedOrMismatched,
        None => return BrowserProcessMatch::Inconclusive,
    }
    match process_creation_time(handle) {
        Some(actual) if actual == expected_creation_time => BrowserProcessMatch::LiveMatch,
        Some(_) => BrowserProcessMatch::ExitedOrMismatched,
        None => BrowserProcessMatch::Inconclusive,
    }
}

fn query_msedgewebview2_handle(handle: HANDLE) -> Option<bool> {
    let mut buf = [0u16; 512];
    let mut len = u32::try_from(buf.len()).ok()?;
    // SAFETY: `buf` is valid writable UTF-16 memory of length `len`; `handle` has
    // `PROCESS_QUERY_LIMITED_INFORMATION`.
    let ok = unsafe {
        QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len)
    };
    if ok == 0 {
        return None;
    }
    let slice = buf.get(..len as usize)?;
    let path = String::from_utf16_lossy(slice);
    Some(is_msedgewebview2_image_path(&path))
}

fn process_creation_time(handle: HANDLE) -> Option<u64> {
    let mut creation = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exit = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut kernel = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut user = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    // SAFETY: `handle` has `PROCESS_QUERY_LIMITED_INFORMATION` and all four
    // `FILETIME` pointers refer to initialized stack variables.
    let ok = unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
    if ok == 0 {
        return None;
    }
    Some((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
}

fn is_handle_still_running(handle: HANDLE) -> bool {
    // SAFETY: `handle` is an open process handle with `PROCESS_SYNCHRONIZE`; 0 ms wait is non-blocking.
    let status = unsafe { WaitForSingleObject(handle, 0) };
    status == WAIT_TIMEOUT && status != WAIT_OBJECT_0
}

fn is_msedgewebview2_handle(handle: HANDLE) -> bool {
    query_msedgewebview2_handle(handle).unwrap_or(false)
}

#[must_use]
fn is_msedgewebview2_image_path(path: &str) -> bool {
    let file_name = path.rsplit(['\\', '/']).next().unwrap_or(path);
    file_name.eq_ignore_ascii_case("msedgewebview2.exe")
}

struct ChildHwndCollector {
    browser_pid: u32,
    windows: Vec<(HWND, u32)>,
}

/// Maximum number of browser child HWNDs inspected per watchdog tick.
const MAX_BROWSER_CHILD_WINDOWS: usize = 8;

/// Callback for `EnumChildWindows` collecting child `(HWND, owner_tid)` pairs belonging to `browser_pid`.
unsafe extern "system" fn collect_child_hwnd_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if lparam == 0 {
        return 0;
    }
    // SAFETY: `lparam` points to the live `ChildHwndCollector` stack value owned by
    // `collect_browser_child_windows` for the synchronous duration of `EnumChildWindows`.
    let collector = unsafe { &mut *(lparam as *mut ChildHwndCollector) };
    let mut pid: u32 = 0;
    // SAFETY: `GetWindowThreadProcessId` writes the owner PID into `&mut pid` and returns the owner TID.
    let tid = unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    if pid == collector.browser_pid && !collector.windows.iter().any(|&(h, _)| h == hwnd) {
        collector.windows.push((hwnd, tid));
        if collector.windows.len() >= MAX_BROWSER_CHILD_WINDOWS {
            return 0;
        }
    }
    1
}

fn collect_browser_child_windows(main_hwnd: HWND, browser_pid: u32) -> Vec<(HWND, u32)> {
    if main_hwnd.is_null() || browser_pid == 0 {
        return Vec::new();
    }
    // SAFETY: `IsWindow` safely validates any HWND value.
    if unsafe { IsWindow(main_hwnd) } == 0 {
        return Vec::new();
    }
    let mut collector = ChildHwndCollector {
        browser_pid,
        windows: Vec::new(),
    };
    let lparam = std::ptr::from_mut(&mut collector) as LPARAM;
    // SAFETY: `EnumChildWindows` invokes `collect_child_hwnd_cb` synchronously on this
    // thread while `collector` remains alive on the stack.
    let _ = unsafe { EnumChildWindows(main_hwnd, Some(collect_child_hwnd_cb), lparam) };
    collector.windows
}

fn collect_browser_child_hwnds(main_hwnd: HWND, browser_pid: u32) -> Vec<HWND> {
    collect_browser_child_windows(main_hwnd, browser_pid)
        .into_iter()
        .map(|(hwnd, _)| hwnd)
        .collect()
}

/// Bounded check proving that `browser_pid` is NOT all-threads-suspended by
/// inspecting the `SuspendCount` of the UI thread(s) owning its child HWND(s)
/// (at most `MAX_BROWSER_CHILD_WINDOWS` child windows) before falling back to a
/// full system-wide `TH32CS_SNAPTHREAD` snapshot.
///
/// Returns `true` as soon as any child HWND's thread is verified via
/// `GetProcessIdOfThread` to still belong to `browser_pid` AND has
/// `SuspendCount == 0`. Inconclusive queries on individual TIDs are skipped;
/// returns `false` if no child windows exist or no child thread is confirmed
/// active, letting the caller fall back to full thread enumeration.
fn any_browser_child_thread_active(main_hwnd: HWND, browser_pid: u32) -> bool {
    let Some(nt_query) = resolve_nt_query_information_thread() else {
        return false;
    };
    let child_windows = collect_browser_child_windows(main_hwnd, browser_pid);
    if child_windows.is_empty() {
        return false;
    }
    let mut checked_tids: Vec<u32> = Vec::with_capacity(child_windows.len());
    for (_, tid) in child_windows {
        if tid == 0 || checked_tids.contains(&tid) {
            continue;
        }
        checked_tids.push(tid);
        if query_thread_suspended_for_pid(nt_query, tid, browser_pid) == Some(false) {
            return true;
        }
    }
    false
}

fn resolve_nt_query_information_thread() -> Option<NtQueryInformationThreadFn> {
    static FN_PTR: OnceLock<Option<NtQueryInformationThreadFn>> = OnceLock::new();
    *FN_PTR.get_or_init(|| {
        const NTDLL_UTF16: &[u16] = &[
            b'n' as u16,
            b't' as u16,
            b'd' as u16,
            b'l' as u16,
            b'l' as u16,
            b'.' as u16,
            b'd' as u16,
            b'l' as u16,
            b'l' as u16,
            0,
        ];
        // SAFETY: `ntdll.dll` is permanently loaded in every Win32 process; `NTDLL_UTF16`
        // is NUL-terminated.
        let module = unsafe { GetModuleHandleW(NTDLL_UTF16.as_ptr()) };
        if module.is_null() {
            return None;
        }
        // SAFETY: `module` is the loaded `ntdll.dll` handle and symbol name is NUL-terminated.
        let proc = unsafe { GetProcAddress(module, c"NtQueryInformationThread".as_ptr().cast()) }?;
        // SAFETY: `NtQueryInformationThread` in `ntdll.dll` has the exact `system` ABI
        // signature `(HANDLE, u32, *mut c_void, u32, *mut u32) -> NTSTATUS (i32)`.
        let typed: NtQueryInformationThreadFn = unsafe { std::mem::transmute(proc) };
        Some(typed)
    })
}

/// Combine complete thread-enumeration totals into `Some((suspended, total))`
/// ONLY when every thread belonging to the target process was successfully
/// queried. A partial sample due to query failures (`queried != seen_threads`)
/// is treated as inconclusive (`None`) so we never terminate a live browser
/// whose active threads failed `OpenThread`.
///
/// Note: callers that short-circuit on the first confirmed active thread (see
/// [`scan_thread_suspension_entries`]) intentionally return a partial
/// `Some((suspended, queried))` with `suspended < queried` directly, bypassing
/// this function.
#[must_use]
const fn summarize_thread_suspension(
    seen_threads: usize,
    queried: usize,
    suspended: usize,
) -> Option<(usize, usize)> {
    if seen_threads == 0 || queried != seen_threads {
        None
    } else {
        Some((suspended, queried))
    }
}

/// Scan thread-snapshot entries for `pid`, stopping as soon as any thread is
/// confirmed active (`query_suspended(tid) == Some(false)`).
///
/// When an active thread is found early, returns a partial
/// `Some((suspended, queried))` where `suspended < queried` (meaning at least
/// one active thread was confirmed, so `all_threads_suspended_count` returns
/// `None`). Only returns `Some((total, total))` when every thread of `pid` in
/// the snapshot was queried and suspended.
///
/// Also returns `queried_count` so unit tests can assert that scanning
/// short-circuits on the first active thread rather than walking remaining threads.
fn scan_thread_suspension_entries<I, F>(
    entries: I,
    pid: u32,
    mut query_suspended: F,
) -> (Option<(usize, usize)>, usize)
where
    I: IntoIterator<Item = (u32, u32)>,
    F: FnMut(u32) -> Option<bool>,
{
    let mut seen_threads: usize = 0;
    let mut queried: usize = 0;
    let mut suspended: usize = 0;

    for (owner_pid, tid) in entries {
        if owner_pid != pid {
            continue;
        }
        seen_threads += 1;
        let Some(is_suspended) = query_suspended(tid) else {
            return (None, queried);
        };
        queried += 1;
        if is_suspended {
            suspended += 1;
        } else {
            // At least one thread of `pid` is active (`SuspendCount == 0`), so
            // the process is definitively NOT all-threads-suspended. Bail out
            // early instead of walking the remaining system-wide snapshot entries.
            return (Some((suspended, queried)), queried);
        }
    }

    (
        summarize_thread_suspension(seen_threads, queried, suspended),
        queried,
    )
}

/// Returns `Some((suspended_threads, queried_threads))` for `pid`, or `None`
/// if `NtQueryInformationThread(ThreadSuspendCount)` is unavailable or any
/// encountered thread could not be queried.
///
/// Short-circuits as soon as any active thread (`SuspendCount == 0`) is found,
/// returning a partial `Some((suspended, queried))` with `suspended < queried`.
/// `suspended == queried` only occurs when every thread in the snapshot for
/// `pid` was queried and found suspended.
fn check_process_threads_suspended(pid: u32) -> Option<(usize, usize)> {
    let nt_query = resolve_nt_query_information_thread()?;

    // SAFETY: `CreateToolhelp32Snapshot` returns a snapshot handle validated by `OwnedHandle`.
    let snapshot =
        OwnedHandle::from_raw(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) })?;

    let Ok(entry_size) = u32::try_from(std::mem::size_of::<THREADENTRY32>()) else {
        return None;
    };
    let mut entry = THREADENTRY32 {
        dwSize: entry_size,
        cntUsage: 0,
        th32ThreadID: 0,
        th32OwnerProcessID: 0,
        tpBasePri: 0,
        tpDeltaPri: 0,
        dwFlags: 0,
    };

    // SAFETY: `SetLastError` updates only the calling thread's last-error code.
    unsafe {
        SetLastError(0);
    }
    let mut reached_end = false;
    // SAFETY: `snapshot` is valid and `entry.dwSize` is initialized to `size_of::<THREADENTRY32>()`.
    let mut has_next = unsafe { Thread32First(snapshot.as_raw(), &mut entry) } != 0;
    if !has_next {
        // Capture `GetLastError()` immediately before any other Win32 call can overwrite it.
        // SAFETY: Reads the calling thread's last Win32 error code.
        reached_end = unsafe { GetLastError() } == ERROR_NO_MORE_FILES;
    }

    let mut snapshot_iter = std::iter::from_fn(|| {
        if !has_next {
            return None;
        }
        let pair = (entry.th32OwnerProcessID, entry.th32ThreadID);
        // SAFETY: `SetLastError` updates only the calling thread's last-error code.
        unsafe {
            SetLastError(0);
        }
        // SAFETY: `snapshot` is valid and `entry.dwSize` remains set.
        has_next = unsafe { Thread32Next(snapshot.as_raw(), &mut entry) } != 0;
        if !has_next {
            // Confirm enumeration reached the real end (`ERROR_NO_MORE_FILES`) BEFORE
            // yielding `pair`, because probing `pair` invokes Win32 APIs that overwrite
            // the thread-local last-error code.
            // SAFETY: Reads the calling thread's last Win32 error code.
            reached_end = unsafe { GetLastError() } == ERROR_NO_MORE_FILES;
        }
        Some(pair)
    });

    let (result, _) = scan_thread_suspension_entries(&mut snapshot_iter, pid, |tid| {
        query_thread_suspended_for_pid(nt_query, tid, pid)
    });

    // If the scan short-circuited on an active thread (`suspended < total`), return immediately
    // without requiring full traversal of the snapshot. Otherwise require `ERROR_NO_MORE_FILES`.
    match result {
        Some((suspended, total)) if suspended < total => Some((suspended, total)),
        Some(all_suspended) if reached_end => Some(all_suspended),
        _ => None,
    }
}

fn query_thread_suspended_for_pid(
    nt_query: NtQueryInformationThreadFn,
    tid: u32,
    expected_pid: u32,
) -> Option<bool> {
    // SAFETY: Read-only thread open; handle closed by `OwnedHandle`.
    let thread_handle =
        OwnedHandle::from_raw(unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, FALSE, tid) })?;
    // Verify the opened thread still belongs to `expected_pid` so a recycled TID
    // can never be misattributed to the tracked browser process.
    // SAFETY: `thread_handle` has `THREAD_QUERY_LIMITED_INFORMATION`.
    let actual_pid = unsafe { GetProcessIdOfThread(thread_handle.as_raw()) };
    if actual_pid != expected_pid {
        return None;
    }
    let mut suspend_count: u32 = 0;
    let mut ret_len: u32 = 0;
    let count_size = u32::try_from(std::mem::size_of::<u32>()).unwrap_or(4);
    // SAFETY: `thread_handle` has `THREAD_QUERY_LIMITED_INFORMATION` and
    // `suspend_count` is a valid 4-byte writable buffer for `ThreadSuspendCount`.
    let status = unsafe {
        nt_query(
            thread_handle.as_raw(),
            THREAD_SUSPEND_COUNT_INFO_CLASS,
            std::ptr::from_mut(&mut suspend_count).cast::<c_void>(),
            count_size,
            &mut ret_len,
        )
    };
    (status == 0).then_some(suspend_count > 0)
}

/// Dispatch recovery action based on the process failure kind.
fn handle_process_failed(
    app: &AppHandle,
    generation: u64,
    event_args: Option<
        &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2ProcessFailedEventArgs,
    >,
) {
    let Some(a) = event_args else {
        crate::emit_warn!(
            System,
            SYS_WEBVIEW2_HANDLER_FAILED,
            "ProcessFailed callback received no event args"
        );
        return;
    };

    let mut raw_kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
    // SAFETY: `ProcessFailedKind` is a simple getter that writes an i32
    // enum value into the output pointer.
    if let Err(e) = unsafe { a.ProcessFailedKind(&mut raw_kind) } {
        crate::emit_error!(
            System,
            SYS_WEBVIEW2_HANDLER_FAILED,
            "ProcessFailed: could not read failure kind: {e}"
        );
        return;
    }

    // Ignore any late `ProcessFailed` callback emitted by a destroyed older
    // window generation so it cannot reload or mutate counters for the replacement.
    if !is_generation_current(generation) {
        return;
    }

    if raw_kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED {
        if !mark_generation_unhealthy_and_invalidate_heartbeat(app, generation) {
            return;
        }
        crate::emit_info!(
            System,
            SYS_WEBVIEW_BROWSER_EXITED,
            "Browser process exited — recreating window"
        );
        clear_unresponsive_history(generation);
        {
            let mut render = RENDER_EXIT_TIMESTAMPS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            render.0 = generation;
            render.1.clear();
        }
        {
            let mut gpu = GPU_EXIT_TIMESTAMPS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            gpu.0 = generation;
            gpu.1.clear();
        }
        recreate_window_for_generation(app, generation);
    } else if raw_kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED {
        handle_render_process_exited(app, generation);
    } else if raw_kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE {
        handle_render_process_unresponsive(app, generation);
    } else if raw_kind == COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED {
        handle_gpu_process_exited(app, generation);
    } else {
        crate::emit_info!(
            System,
            SYS_WEBVIEW_PROCESS_FAILED_OTHER,
            "ProcessFailed kind: {raw_kind:?} — no action needed (auto-recovered)"
        );
        clear_unresponsive_history(generation);
    }
}

fn clear_unresponsive_history(generation: u64) {
    let mut unresponsive = UNRESPONSIVE_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *unresponsive = (generation, 0, 0);
}

/// Count consecutive events scoped to `generation`, resetting only when
/// `generation` changes or the gap since the previous event reaches `max_gap_ms`.
const fn record_generation_consecutive_event(
    state: &mut (u64, u32, i64),
    generation: u64,
    now_ms: i64,
    max_gap_ms: i64,
) -> u32 {
    if state.0 == generation && state.1 > 0 && now_ms.saturating_sub(state.2) < max_gap_ms {
        state.1 = state.1.saturating_add(1);
    } else {
        state.0 = generation;
        state.1 = 1;
    }
    state.2 = now_ms;
    state.1
}

fn handle_render_process_exited(app: &AppHandle, generation: u64) {
    let now = crate::monotonic_ms();
    let count = {
        let mut render = RENDER_EXIT_TIMESTAMPS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let c = record_generation_rolling_window_event(
            &mut render,
            generation,
            now,
            RENDER_EXIT_TIME_WINDOW_MS,
        );
        if c >= RENDER_EXIT_THRESHOLD {
            render.1.clear();
        }
        c
    };

    crate::emit_info!(
        System,
        SYS_WEBVIEW_RENDER_EXITED,
        "Render process exited ({count}/{RENDER_EXIT_THRESHOLD})"
    );
    clear_unresponsive_history(generation);

    if count >= RENDER_EXIT_THRESHOLD {
        if !mark_generation_unhealthy_and_invalidate_heartbeat(app, generation) {
            return;
        }
        crate::emit_warn!(
            System,
            SYS_WEBVIEW_RENDER_CRASH_LOOP,
            "Render process crashing repeatedly — escalating to full window recreation"
        );
        recreate_window_for_generation(app, generation);
    } else {
        reload_webview(app);
    }
}

fn handle_render_process_unresponsive(app: &AppHandle, generation: u64) {
    let now = crate::monotonic_ms();
    let count = {
        let mut unresponsive = UNRESPONSIVE_STATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let c = record_generation_consecutive_event(
            &mut unresponsive,
            generation,
            now,
            UNRESPONSIVE_MAX_GAP_MS,
        );
        if c >= UNRESPONSIVE_THRESHOLD {
            unresponsive.1 = 0;
        }
        c
    };
    crate::emit_info!(
        System,
        SYS_WEBVIEW_UNRESPONSIVE,
        "Render process unresponsive ({count}/{UNRESPONSIVE_THRESHOLD})"
    );
    if count >= UNRESPONSIVE_THRESHOLD {
        crate::emit_warn!(
            System,
            SYS_WEBVIEW_UNRESPONSIVE,
            "Unresponsive threshold reached — force reloading"
        );
        reload_webview(app);
    }
}

/// Record a timestamp in a true rolling window `[now_ms - window_ms + 1, now_ms]`
/// scoped to `generation` (resetting history whenever `generation` changes),
/// evicting expired entries first, and return the count inside the window.
fn record_generation_rolling_window_event(
    state: &mut (u64, Vec<i64>),
    generation: u64,
    now_ms: i64,
    window_ms: i64,
) -> usize {
    if state.0 != generation {
        state.0 = generation;
        state.1.clear();
    }
    state.1.retain(|&ts| now_ms.saturating_sub(ts) < window_ms);
    state.1.push(now_ms);
    state.1.len()
}

fn handle_gpu_process_exited(app: &AppHandle, generation: u64) {
    let now = crate::monotonic_ms();
    let count = {
        let mut gpu = GPU_EXIT_TIMESTAMPS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let c = record_generation_rolling_window_event(
            &mut gpu,
            generation,
            now,
            GPU_EXIT_TIME_WINDOW_MS,
        );
        if c >= GPU_EXIT_THRESHOLD {
            gpu.1.clear();
        }
        c
    };
    clear_unresponsive_history(generation);

    if count >= GPU_EXIT_THRESHOLD {
        if !mark_generation_unhealthy_and_invalidate_heartbeat(app, generation) {
            return;
        }
        crate::emit_warn!(
            System,
            SYS_WEBVIEW_GPU_CRASH_LOOP,
            "GPU process exited repeatedly ({count}/{GPU_EXIT_THRESHOLD} within 60s) — escalating to full window recreation"
        );
        recreate_window_for_generation(app, generation);
    } else {
        crate::emit_info!(
            System,
            SYS_WEBVIEW_PROCESS_FAILED_OTHER,
            "ProcessFailed kind: GPU_PROCESS_EXITED ({count}/{GPU_EXIT_THRESHOLD}) — auto-recovering"
        );
    }
}

/// Reload the webview content. `WebView2` will spawn a new render process.
fn reload_webview(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        if let Err(e) = window.reload() {
            crate::emit_error!(
                System,
                SYS_WEBVIEW_RELOAD_FAILED,
                "WebView reload() failed: {e}"
            );
        }
    }
}

/// Destroy the failed window generation and recreate it from scratch asynchronously,
/// preserving its current visibility.
fn recreate_window_for_generation(app: &AppHandle, failed_generation: u64) {
    crate::schedule_main_window_recreation_preserving_visibility_for_generation(
        app,
        Some(failed_generation),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_TARGET: ZombieBrowserTarget = ZombieBrowserTarget {
        pid: 3948,
        creation_time: 133_900_000_000_000_000,
    };

    #[test]
    fn test_is_msedgewebview2_image_path_matches_case_insensitively() {
        assert!(is_msedgewebview2_image_path(
            r"C:\Program Files (x86)\Microsoft\EdgeWebView\Application\158.0.4370.45\msedgewebview2.exe"
        ));
        assert!(is_msedgewebview2_image_path(r"C:\Edge\MSEDGEWEBVIEW2.EXE"));
        assert!(is_msedgewebview2_image_path("msedgewebview2.exe"));
        assert!(!is_msedgewebview2_image_path(
            r"C:\Windows\System32\notepad.exe"
        ));
        assert!(!is_msedgewebview2_image_path(
            r"C:\App\msedgewebview2.exe.bak"
        ));
        assert!(!is_msedgewebview2_image_path(""));
    }

    #[test]
    fn test_webview_os_health_classification() {
        assert!(!WebviewOsHealth::Unknown.is_unhealthy());
        assert!(!WebviewOsHealth::Healthy.is_unhealthy());
        assert!(WebviewOsHealth::BrowserExited { pid: 10 }.is_unhealthy());
        assert!(WebviewOsHealth::BrowserAllThreadsSuspended {
            target: TEST_TARGET,
            thread_count: 55,
        }
        .is_unhealthy());
        assert!(WebviewOsHealth::BrowserWindowHung {
            target: TEST_TARGET
        }
        .is_unhealthy());

        assert_eq!(WebviewOsHealth::Unknown.zombie_target_to_terminate(), None);
        assert_eq!(WebviewOsHealth::Healthy.zombie_target_to_terminate(), None);
        assert_eq!(
            WebviewOsHealth::BrowserExited { pid: 10 }.zombie_target_to_terminate(),
            None
        );
        assert_eq!(
            WebviewOsHealth::BrowserAllThreadsSuspended {
                target: TEST_TARGET,
                thread_count: 55,
            }
            .zombie_target_to_terminate(),
            Some(TEST_TARGET)
        );
        assert_eq!(
            WebviewOsHealth::BrowserWindowHung {
                target: TEST_TARGET
            }
            .zombie_target_to_terminate(),
            Some(TEST_TARGET)
        );
    }

    #[test]
    fn test_watchdog_breaks_deadlock_after_two_consecutive_main_hangs() {
        let mut tracker = WatchdogTracker::default();
        let suspended = WebviewOsHealth::BrowserAllThreadsSuspended {
            target: TEST_TARGET,
            thread_count: 55,
        };

        assert_eq!(tracker.record_main_hung(suspended), WatchdogAction::None);
        assert_eq!(
            tracker.record_main_hung(suspended),
            WatchdogAction::BreakMainDeadlock {
                target: TEST_TARGET,
                health: suspended,
            }
        );
        assert_eq!(tracker.record_main_hung(suspended), WatchdogAction::None);
    }

    #[test]
    fn test_watchdog_requires_longer_streak_for_unsuspended_hung_window() {
        let mut tracker = WatchdogTracker::default();
        let hung = WebviewOsHealth::BrowserWindowHung {
            target: TEST_TARGET,
        };

        // Must NOT terminate after 2 or 3 ticks when threads are NOT all suspended.
        assert_eq!(tracker.record_main_hung(hung), WatchdogAction::None);
        assert_eq!(tracker.record_main_hung(hung), WatchdogAction::None);
        assert_eq!(tracker.record_main_hung(hung), WatchdogAction::None);
        assert_eq!(
            tracker.record_main_hung(hung),
            WatchdogAction::BreakMainDeadlock {
                target: TEST_TARGET,
                health: hung,
            }
        );
    }

    #[test]
    fn test_crash_recovery_arm_state_tracks_handler_and_identity_separately() {
        let state = CrashRecoveryArmState::new();
        assert!(!state.is_handler_armed());
        assert!(!state.is_complete());

        // Clearing identity resets completion if a prior arm attempt captured
        // identity before `add_ProcessFailed` failed and a new generation starts.
        state.mark_identity_attached();
        state.clear_identity_attached();
        assert!(!state.is_complete());

        // Handler armed alone is NOT complete, allowing page-load retry of identity capture.
        state.mark_handler_armed();
        assert!(state.is_handler_armed());
        assert!(!state.is_complete());

        // Delayed identity retry can only be claimed once concurrently, and
        // becomes claimable again once released after exhausting a retry burst.
        assert!(state.try_claim_identity_retry());
        assert!(!state.try_claim_identity_retry());
        state.release_identity_retry();
        assert!(state.try_claim_identity_retry());

        state.mark_identity_attached();
        assert!(state.is_complete());
    }

    #[test]
    fn test_watchdog_resets_streaks_when_generation_or_browser_changes() {
        let mut tracker = WatchdogTracker::default();
        let tracked_a = TrackedBrowser {
            generation: 1,
            main_hwnd: 0x1001,
            browser_pid: TEST_TARGET.pid,
            browser_creation_time: TEST_TARGET.creation_time,
        };
        let target_b = ZombieBrowserTarget {
            pid: 4096,
            creation_time: TEST_TARGET.creation_time + 1,
        };
        let tracked_b = TrackedBrowser {
            generation: 2,
            main_hwnd: 0x2002,
            browser_pid: target_b.pid,
            browser_creation_time: target_b.creation_time,
        };

        tracker.sync_identity(tracked_a);
        assert_eq!(
            tracker.record_main_responsive(Some((TEST_TARGET, 55))),
            WatchdogAction::None
        );
        assert_eq!(
            tracker.record_main_responsive(Some((TEST_TARGET, 55))),
            WatchdogAction::None
        );

        // Window B replaces window A: streak must reset to 0 so B is NOT killed on sample 1.
        tracker.sync_identity(tracked_b);
        assert_eq!(
            tracker.record_main_responsive(Some((target_b, 40))),
            WatchdogAction::None
        );
        assert_eq!(
            tracker.record_main_responsive(Some((target_b, 40))),
            WatchdogAction::None
        );
        assert_eq!(
            tracker.record_main_responsive(Some((target_b, 40))),
            WatchdogAction::CleanSuspendedZombie {
                target: target_b,
                thread_count: 40,
            }
        );
    }

    #[test]
    fn test_watchdog_requires_consecutive_suspended_samples_for_fast_kill() {
        let mut tracker = WatchdogTracker::default();
        let hung = WebviewOsHealth::BrowserWindowHung {
            target: TEST_TARGET,
        };
        let suspended = WebviewOsHealth::BrowserAllThreadsSuspended {
            target: TEST_TARGET,
            thread_count: 55,
        };

        // One `Hung` followed by one `Suspended` must NOT trigger the 2-tick suspended fast kill.
        assert_eq!(tracker.record_main_hung(hung), WatchdogAction::None);
        assert_eq!(tracker.record_main_hung(suspended), WatchdogAction::None);
        // A second consecutive `Suspended` tick DOES trigger `BreakMainDeadlock`.
        assert_eq!(
            tracker.record_main_hung(suspended),
            WatchdogAction::BreakMainDeadlock {
                target: TEST_TARGET,
                health: suspended,
            }
        );
    }

    #[test]
    fn test_gpu_exit_rolling_window_evicts_expired_exits() {
        let mut state = (1_u64, Vec::new());
        // Exits spaced 50 s apart never reach 5 within any 60 s rolling window.
        for step in 0..6 {
            let count = record_generation_rolling_window_event(
                &mut state,
                1,
                step * 50_000,
                GPU_EXIT_TIME_WINDOW_MS,
            );
            assert!(count <= 2);
        }

        // Five exits within 40 s for the same generation DO hit the threshold.
        state.1.clear();
        let mut last_count = 0;
        for step in 0..5 {
            last_count = record_generation_rolling_window_event(
                &mut state,
                1,
                1_000_000 + step * 10_000,
                GPU_EXIT_TIME_WINDOW_MS,
            );
            assert_eq!(last_count, usize::try_from(step + 1).unwrap_or(0));
        }
        assert_eq!(last_count, GPU_EXIT_THRESHOLD);

        // Switching to a new window generation resets the rolling history cleanly.
        let count_new_gen = record_generation_rolling_window_event(
            &mut state,
            2,
            1_045_000,
            GPU_EXIT_TIME_WINDOW_MS,
        );
        assert_eq!(count_new_gen, 1);
    }

    #[test]
    fn test_watchdog_does_not_kill_when_browser_is_healthy_or_exited() {
        let mut tracker = WatchdogTracker::default();

        assert_eq!(
            tracker.record_main_hung(WebviewOsHealth::Healthy),
            WatchdogAction::None
        );
        assert_eq!(
            tracker.record_main_hung(WebviewOsHealth::Healthy),
            WatchdogAction::None
        );
        assert_eq!(
            tracker.record_main_hung(WebviewOsHealth::BrowserExited { pid: 99 }),
            WatchdogAction::None
        );
    }

    #[test]
    fn test_watchdog_proactively_cleans_suspended_zombie_after_three_ticks() {
        let mut tracker = WatchdogTracker::default();

        assert_eq!(
            tracker.record_main_responsive(Some((TEST_TARGET, 55))),
            WatchdogAction::None
        );
        assert_eq!(
            tracker.record_main_responsive(Some((TEST_TARGET, 55))),
            WatchdogAction::None
        );
        assert_eq!(
            tracker.record_main_responsive(Some((TEST_TARGET, 55))),
            WatchdogAction::CleanSuspendedZombie {
                target: TEST_TARGET,
                thread_count: 55,
            }
        );

        assert_eq!(
            tracker.record_main_responsive(Some((TEST_TARGET, 55))),
            WatchdogAction::None
        );
        assert_eq!(tracker.record_main_responsive(None), WatchdogAction::None);
        assert_eq!(
            tracker.record_main_responsive(Some((TEST_TARGET, 55))),
            WatchdogAction::None
        );
    }

    #[test]
    fn test_tracked_generation_prevents_stale_browser_and_old_destroy_clobber() {
        let gen1 = begin_tracked_window_generation(0x1001);
        attach_browser_identity_for_generation(gen1, TEST_TARGET);
        assert_eq!(
            read_tracked_browser(),
            Some(TrackedBrowser {
                generation: gen1,
                main_hwnd: 0x1001,
                browser_pid: TEST_TARGET.pid,
                browser_creation_time: TEST_TARGET.creation_time,
            })
        );

        // Starting a new window generation immediately clears the old browser PID.
        let gen2 = begin_tracked_window_generation(0x2002);
        assert_eq!(
            read_tracked_browser(),
            Some(TrackedBrowser {
                generation: gen2,
                main_hwnd: 0x2002,
                browser_pid: 0,
                browser_creation_time: 0,
            })
        );

        // A late browser attachment from gen1 must be ignored.
        attach_browser_identity_for_generation(gen1, TEST_TARGET);
        assert_eq!(read_tracked_browser().map(|t| t.browser_pid), Some(0));

        // A stale probe result from gen1 must NOT mark gen2 unhealthy.
        assert!(!set_browser_unhealthy_if_generation(gen1, true));
        assert!(!is_browser_known_unhealthy());
        assert!(set_browser_unhealthy_if_generation(gen2, true));
        assert!(is_browser_known_unhealthy());
        assert!(set_browser_unhealthy_if_generation(gen2, false));
        assert!(!is_browser_known_unhealthy());

        // A late `WindowEvent::Destroyed` for the old HWND must not wipe gen2,
        // even when its HWND lookup returned `0` while a replacement window exists.
        clear_tracked_window_for_hwnd(0x1001, false);
        assert_eq!(read_tracked_browser().map(|t| t.main_hwnd), Some(0x2002));
        clear_tracked_window_for_hwnd(0, false);
        assert_eq!(read_tracked_browser().map(|t| t.main_hwnd), Some(0x2002));

        // Destroying the current HWND (or `0` when no `"main"` window remains) clears tracking.
        clear_tracked_window_for_hwnd(0x2002, false);
        assert_eq!(read_tracked_browser(), None);

        let gen3 = begin_tracked_window_generation(0x3003);
        assert!(is_generation_current(gen3));
        clear_tracked_window_for_hwnd(0, true);
        assert_eq!(read_tracked_browser(), None);
        assert!(!is_generation_current(gen3));
    }

    #[test]
    fn test_summarize_thread_suspension_rejects_partial_samples() {
        assert_eq!(summarize_thread_suspension(0, 0, 0), None);
        assert_eq!(summarize_thread_suspension(10, 9, 9), None);
        assert_eq!(summarize_thread_suspension(10, 10, 10), Some((10, 10)));
        assert_eq!(summarize_thread_suspension(10, 10, 8), Some((8, 10)));
    }

    #[test]
    fn test_probe_returns_unknown_for_zero_or_current_pid() {
        let zero = TrackedBrowser {
            generation: 1,
            main_hwnd: 0,
            browser_pid: 0,
            browser_creation_time: 0,
        };
        assert_eq!(
            probe_tracked_browser_health(zero, 50),
            WebviewOsHealth::Unknown
        );
        // SAFETY: `GetCurrentProcessId` has no preconditions.
        let self_pid = unsafe { GetCurrentProcessId() };
        let self_tracked = TrackedBrowser {
            generation: 1,
            main_hwnd: 0,
            browser_pid: self_pid,
            browser_creation_time: 123,
        };
        assert_eq!(
            probe_tracked_browser_health(self_tracked, 50),
            WebviewOsHealth::Unknown
        );
    }

    #[test]
    fn test_terminate_refuses_zero_or_current_pid() {
        assert_eq!(
            terminate_zombie_browser_if_needed(ZombieBrowserTarget {
                pid: 0,
                creation_time: 123,
            }),
            ZombieTerminationResult::SafeToDestroy
        );
        assert_eq!(
            terminate_zombie_browser_if_needed(ZombieBrowserTarget {
                pid: 3948,
                creation_time: 0,
            }),
            ZombieTerminationResult::SafeToDestroy
        );
        // SAFETY: `GetCurrentProcessId` has no preconditions.
        let self_pid = unsafe { GetCurrentProcessId() };
        assert_eq!(
            terminate_zombie_browser_if_needed(ZombieBrowserTarget {
                pid: self_pid,
                creation_time: 123,
            }),
            ZombieTerminationResult::SafeToDestroy
        );
    }

    #[test]
    fn test_unresponsive_consecutive_events_allow_15s_cadence_and_reset_on_generation_change() {
        let mut state = (0_u64, 0_u32, 0_i64);
        // WebView2 emits `RenderProcessUnresponsive` every 15 s: 0 s -> 15 s -> 30 s must hit 3.
        assert_eq!(
            record_generation_consecutive_event(&mut state, 1, 100_000, UNRESPONSIVE_MAX_GAP_MS),
            1
        );
        assert_eq!(
            record_generation_consecutive_event(&mut state, 1, 115_000, UNRESPONSIVE_MAX_GAP_MS),
            2
        );
        assert_eq!(
            record_generation_consecutive_event(&mut state, 1, 130_000, UNRESPONSIVE_MAX_GAP_MS),
            UNRESPONSIVE_THRESHOLD
        );

        // Switching to a new window generation resets the counter even within 5 s.
        assert_eq!(
            record_generation_consecutive_event(&mut state, 2, 135_000, UNRESPONSIVE_MAX_GAP_MS),
            1
        );
        // A gap >= 30 s resets the consecutive streak.
        assert_eq!(
            record_generation_consecutive_event(&mut state, 2, 165_000, UNRESPONSIVE_MAX_GAP_MS),
            1
        );
    }

    #[test]
    fn test_watchdog_caps_exited_recovery_attempts_per_generation() {
        let mut tracker = WatchdogTracker::default();
        assert!(tracker.claim_exited_recovery(1));
        tracker.reset();
        assert!(tracker.claim_exited_recovery(1));
        tracker.reset();
        // Third attempt for the same dead generation is capped.
        assert!(!tracker.claim_exited_recovery(1));
        // Advancing to a new generation restores the full per-generation budget.
        assert!(tracker.claim_exited_recovery(2));
    }

    #[test]
    fn test_query_thread_suspended_verifies_pid_and_early_exits_for_active_process() {
        use windows_sys::Win32::System::Threading::GetCurrentThreadId;

        let nt_query = resolve_nt_query_information_thread()
            .expect("NtQueryInformationThread must resolve on Windows");
        // SAFETY: `GetCurrentProcessId` has no preconditions.
        let self_pid = unsafe { GetCurrentProcessId() };
        // SAFETY: `GetCurrentThreadId` has no preconditions.
        let self_tid = unsafe { GetCurrentThreadId() };

        // Current running thread belongs to `self_pid` and is NOT suspended.
        assert_eq!(
            query_thread_suspended_for_pid(nt_query, self_tid, self_pid),
            Some(false)
        );
        // Mismatched PID must be rejected so a recycled TID cannot be misattributed.
        assert_eq!(
            query_thread_suspended_for_pid(nt_query, self_tid, self_pid.wrapping_add(1)),
            None
        );
        // Current running process has an active thread, so `all_threads_suspended_count`
        // must short-circuit and return `None`.
        assert_eq!(all_threads_suspended_count(self_pid), None);

        // Verify the scan helper stops immediately on the first active thread without
        // querying subsequent threads of the same process.
        let entries = [(9999, 1), (42, 10), (42, 11), (42, 12), (42, 13)];
        let (res, queried) = scan_thread_suspension_entries(entries, 42, |tid| Some(tid == 10));
        assert_eq!(res, Some((1, 2)));
        assert_eq!(
            queried, 2,
            "scan must stop immediately after finding the first active thread (tid=11)"
        );
    }
}
