//! Windows native network change listener using overlapped IP Helper API
//! (`NotifyAddrChange` + `CancelIPChangeNotify`) so shutdown wakes the listener
//! thread immediately instead of blocking until the next IP change.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc::Sender;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, FALSE, HANDLE, INVALID_HANDLE_VALUE, TRUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{CancelIPChangeNotify, NotifyAddrChange};
use windows_sys::Win32::System::Threading::{
    CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject, INFINITE,
};
use windows_sys::Win32::System::IO::OVERLAPPED;

use crate::network_coordinator::types::NetworkChangeReason;

/// Prevents multiple watcher threads from being spawned if `start_windows_listener`
/// is called more than once.
static WATCHER_STARTED: AtomicBool = AtomicBool::new(false);

/// RAII wrapper around a Win32 event `HANDLE` safe to share across threads.
struct SharedWinEvent(HANDLE);

// SAFETY: Win32 Event kernel handles are thread-safe kernel objects (`SetEvent`
// and `WaitFor*` synchronize internally in the Windows kernel).
unsafe impl Send for SharedWinEvent {}
// SAFETY: Same as `Send` above.
unsafe impl Sync for SharedWinEvent {}

impl SharedWinEvent {
    fn create(manual_reset: bool) -> Option<Self> {
        let manual = if manual_reset { TRUE } else { FALSE };
        // SAFETY: Standard Win32 `CreateEventW` with unnamed default-security event.
        let raw = unsafe { CreateEventW(std::ptr::null(), manual, FALSE, std::ptr::null()) };
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(raw))
        }
    }

    const fn as_raw(&self) -> HANDLE {
        self.0
    }

    fn signal(&self) {
        // SAFETY: `self.0` is a valid owned Win32 Event handle.
        let _ = unsafe { SetEvent(self.0) };
    }

    fn reset(&self) {
        // SAFETY: `self.0` is a valid owned Win32 Event handle.
        let _ = unsafe { ResetEvent(self.0) };
    }
}

impl Drop for SharedWinEvent {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid owned Win32 Event handle closed once on drop.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// Process-internal handle allowing `NetworkCoordinatorHandle::shutdown()` to
/// wake a blocked `NotifyAddrChange` wait or backoff sleep immediately.
#[derive(Clone)]
pub struct WindowsShutdownSignal {
    event: Option<Arc<SharedWinEvent>>,
}

impl WindowsShutdownSignal {
    #[must_use]
    pub fn new() -> Self {
        Self {
            event: SharedWinEvent::create(true).map(Arc::new),
        }
    }

    pub fn signal(&self) {
        if let Some(ev) = self.event.as_ref() {
            ev.signal();
        }
    }

    fn raw_handle(&self) -> Option<HANDLE> {
        self.event.as_ref().map(|ev| ev.as_raw())
    }
}

impl Default for WindowsShutdownSignal {
    fn default() -> Self {
        Self::new()
    }
}

enum AddrWaitOutcome {
    Changed,
    Shutdown,
    Error(u32),
}

/// Wait up to `duration` unless `shutdown` or `shutdown_signal` fires first.
/// Returns `true` if shutdown was requested during the wait.
fn sleep_or_shutdown(
    duration: Duration,
    shutdown: &AtomicBool,
    shutdown_signal: &WindowsShutdownSignal,
) -> bool {
    if shutdown.load(Ordering::Acquire) {
        return true;
    }
    if let Some(ev) = shutdown_signal.raw_handle() {
        let ms = u32::try_from(duration.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: `ev` is a valid live Win32 Event handle owned by `shutdown_signal`.
        let status = unsafe { WaitForSingleObject(ev, ms) };
        return status == WAIT_OBJECT_0 || shutdown.load(Ordering::Acquire);
    }
    std::thread::sleep(duration);
    shutdown.load(Ordering::Acquire)
}

/// Perform one cancellable overlapped `NotifyAddrChange` wait.
fn wait_for_addr_change_or_shutdown(
    addr_event: &SharedWinEvent,
    shutdown: &AtomicBool,
    shutdown_signal: &WindowsShutdownSignal,
) -> AddrWaitOutcome {
    if shutdown.load(Ordering::Acquire) {
        return AddrWaitOutcome::Shutdown;
    }
    let Some(shutdown_handle) = shutdown_signal.raw_handle() else {
        return wait_synchronous_fallback(shutdown);
    };

    addr_event.reset();
    let mut notify_handle: HANDLE = std::ptr::null_mut();
    // SAFETY: `OVERLAPPED` is a plain Win32 C struct where all-zero is valid.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    overlapped.hEvent = addr_event.as_raw();
    // Use a raw pointer derived from `addr_of_mut!` rather than `&overlapped`
    // because Windows writes completion status into `OVERLAPPED` asynchronously
    // even though `windows-sys` types the parameter as `*const OVERLAPPED`.
    let overlapped_ptr: *const OVERLAPPED = std::ptr::addr_of_mut!(overlapped).cast_const();

    // SAFETY: `notify_handle` and `overlapped` live until either the notification
    // completes or `CancelIPChangeNotify` cancels it below.
    let ret = unsafe { NotifyAddrChange(&mut notify_handle, overlapped_ptr) };
    if ret == 0 {
        return AddrWaitOutcome::Changed;
    }
    if ret != ERROR_IO_PENDING {
        return AddrWaitOutcome::Error(ret);
    }

    let handles = [shutdown_handle, addr_event.as_raw()];
    // SAFETY: Both handles are valid Event handles alive for the duration of the wait.
    let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), FALSE, INFINITE) };
    if wait == WAIT_OBJECT_0 + 1 {
        return if shutdown.load(Ordering::Acquire) {
            AddrWaitOutcome::Shutdown
        } else {
            AddrWaitOutcome::Changed
        };
    }

    // Shutdown fired (or wait failed): cancel the pending overlapped registration
    // before `overlapped` leaves this stack frame.
    // SAFETY: `overlapped_ptr` matches the active `NotifyAddrChange` call above.
    let cancelled = unsafe { CancelIPChangeNotify(overlapped_ptr) } != 0;
    if !cancelled {
        // Notification may have completed concurrently; drain briefly before dropping `overlapped`.
        // SAFETY: `addr_event` is a valid Event handle.
        let _ = unsafe { WaitForSingleObject(addr_event.as_raw(), 100) };
    }
    if wait == WAIT_OBJECT_0 || shutdown.load(Ordering::Acquire) {
        AddrWaitOutcome::Shutdown
    } else {
        AddrWaitOutcome::Error(wait)
    }
}

fn wait_synchronous_fallback(shutdown: &AtomicBool) -> AddrWaitOutcome {
    // SAFETY: Synchronous `NotifyAddrChange` with NULL overlapped and handle.
    let ret = unsafe { NotifyAddrChange(std::ptr::null_mut(), std::ptr::null_mut()) };
    if shutdown.load(Ordering::Acquire) {
        AddrWaitOutcome::Shutdown
    } else if ret == 0 {
        AddrWaitOutcome::Changed
    } else {
        AddrWaitOutcome::Error(ret)
    }
}

fn run_windows_watcher_loop(
    event_tx: &Sender<NetworkChangeReason>,
    shutdown: &AtomicBool,
    shutdown_signal: &WindowsShutdownSignal,
) {
    let Some(addr_event) = SharedWinEvent::create(true) else {
        return;
    };
    let mut backoff_secs: u64 = 2;

    while !shutdown.load(Ordering::Acquire) && !event_tx.is_closed() {
        let call_start = Instant::now();
        match wait_for_addr_change_or_shutdown(&addr_event, shutdown, shutdown_signal) {
            AddrWaitOutcome::Shutdown => break,
            AddrWaitOutcome::Changed => {
                backoff_secs = 2;
                let elapsed = call_start.elapsed();
                if elapsed < Duration::from_secs(1)
                    && sleep_or_shutdown(
                        Duration::from_secs(1) - elapsed,
                        shutdown,
                        shutdown_signal,
                    )
                {
                    break;
                }
                let reason =
                    NetworkChangeReason::NativeEvent("windows_notify_addr_change".to_owned());
                if event_tx.blocking_send(reason).is_err() {
                    break;
                }
            }
            AddrWaitOutcome::Error(code) => {
                if event_tx.is_closed() || shutdown.load(Ordering::Acquire) {
                    break;
                }
                emit_warn!(
                    System,
                    SYS_NETWORK_COORDINATOR_ERROR,
                    "NotifyAddrChange failed (code {code}), retrying in {backoff_secs}s"
                );
                if sleep_or_shutdown(Duration::from_secs(backoff_secs), shutdown, shutdown_signal) {
                    break;
                }
                backoff_secs = (backoff_secs * 2).min(30);
            }
        }
    }
}

/// Spawn a background thread that listens for Windows IP / interface events via
/// cancellable overlapped `NotifyAddrChange`.
pub fn start_windows_listener(
    event_tx: Sender<NetworkChangeReason>,
    shutdown: Arc<AtomicBool>,
    shutdown_signal: WindowsShutdownSignal,
) {
    if WATCHER_STARTED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    if let Err(e) = std::thread::Builder::new()
        .name("zephyr-win-net-watcher".to_owned())
        .spawn(move || {
            run_windows_watcher_loop(&event_tx, &shutdown, &shutdown_signal);
            WATCHER_STARTED.store(false, Ordering::SeqCst);
        })
    {
        emit_warn!(
            System,
            SYS_NETWORK_COORDINATOR_ERROR,
            "Failed to spawn Windows network watcher thread: {e}"
        );
        WATCHER_STARTED.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_watcher_exits_promptly_when_shutdown_signaled() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<NetworkChangeReason>(4);
        let shutdown = Arc::new(AtomicBool::new(false));
        let signal = WindowsShutdownSignal::new();

        let shutdown_bg = Arc::clone(&shutdown);
        let signal_bg = signal.clone();
        let handle = std::thread::spawn(move || {
            run_windows_watcher_loop(&tx, &shutdown_bg, &signal_bg);
        });

        // Give the watcher a brief moment to block inside WaitForMultipleObjects,
        // then trigger shutdown and verify prompt thread exit.
        std::thread::sleep(Duration::from_millis(50));
        let started = Instant::now();
        shutdown.store(true, Ordering::SeqCst);
        signal.signal();
        handle.join().expect("watcher thread must not panic");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "watcher thread must unblock promptly on shutdown signal"
        );
    }
}
