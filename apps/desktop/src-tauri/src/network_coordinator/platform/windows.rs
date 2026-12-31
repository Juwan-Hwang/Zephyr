//! Windows native network change listener using the Vista+ IP Helper callback API
//! (`NotifyUnicastIpAddressChange` + `CancelMibChangeNotify2`) so shutdown
//! synchronously cancels notifications and exits cleanly without overlapped stack
//! lifetime hazards or blocking channel sends.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::Sender;
use windows_sys::Win32::Foundation::{
    CloseHandle, FALSE, HANDLE, INVALID_HANDLE_VALUE, NO_ERROR, TRUE,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    CancelMibChangeNotify2, NotifyUnicastIpAddressChange, MIB_NOTIFICATION_TYPE,
    MIB_UNICASTIPADDRESS_ROW,
};
use windows_sys::Win32::Networking::WinSock::AF_UNSPEC;
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

use crate::kernel::supervisor::network;
use crate::network_coordinator::types::NetworkChangeReason;

mod power;

/// Prevents multiple watcher threads from being spawned if `start_windows_listener`
/// is called more than once.
static WATCHER_STARTED: AtomicBool = AtomicBool::new(false);

/// RAII wrapper around a Win32 manual-reset event `HANDLE` safe to share across threads.
struct SharedWinEvent(HANDLE);

// SAFETY: Win32 Event kernel handles are thread-safe kernel objects (`SetEvent`
// and `WaitForSingleObject` synchronize internally in the Windows kernel).
unsafe impl Send for SharedWinEvent {}
// SAFETY: Same as `Send` above.
unsafe impl Sync for SharedWinEvent {}

impl SharedWinEvent {
    fn create_manual_reset() -> Option<Self> {
        // SAFETY: Standard Win32 `CreateEventW` creating an unnamed manual-reset event.
        let raw = unsafe { CreateEventW(std::ptr::null(), TRUE, FALSE, std::ptr::null()) };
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
/// wake the Windows network watcher thread immediately.
#[derive(Clone)]
pub struct WindowsShutdownSignal {
    event: Option<Arc<SharedWinEvent>>,
}

impl WindowsShutdownSignal {
    #[must_use]
    pub fn new() -> Self {
        Self {
            event: SharedWinEvent::create_manual_reset().map(Arc::new),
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

/// Context passed to `NotifyUnicastIpAddressChange`.
///
/// Kept alive on the heap until `CancelMibChangeNotify2` returns, which Windows
/// guarantees is a synchronous barrier after which no callback can execute.
#[derive(Clone)]
struct CallbackContext {
    event_tx: Sender<NetworkChangeReason>,
    shutdown: Arc<AtomicBool>,
    shutdown_signal: WindowsShutdownSignal,
}

fn dispatch_native_ip_change(ctx: &CallbackContext) {
    if ctx.shutdown.load(Ordering::Acquire) {
        return;
    }
    match super::notify_native(&ctx.event_tx, "windows_unicast_ip_change") {
        Ok(()) | Err(TrySendError::Full(_)) => {
            // Non-blocking: when the channel is already full of pending events,
            // the coordinator's debounce loop will reconcile after draining them.
        }
        Err(TrySendError::Closed(_)) => {
            // Do not call `CancelMibChangeNotify2` from inside the callback itself;
            // wake the owning watcher thread so it unregisters cleanly.
            ctx.shutdown_signal.signal();
        }
    }
}

unsafe extern "system" fn unicast_ip_change_callback(
    caller_context: *const c_void,
    row: *const MIB_UNICASTIPADDRESS_ROW,
    notification_type: MIB_NOTIFICATION_TYPE,
) {
    if caller_context.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: `caller_context` points to the heap-allocated `CallbackContext`
        // owned by `run_windows_watcher_loop` until `CancelMibChangeNotify2` returns.
        let ctx = unsafe { &*caller_context.cast::<CallbackContext>() };
        // SAFETY: IP Helper lends a nullable row for this callback only. Use
        // just the address and interface key, never the optional attributes.
        if unsafe { row.as_ref() }.is_some_and(|row| {
            let replay = ctx.clone();
            crate::kernel::supervisor::defer_device_change(row, notification_type, move || {
                dispatch_native_ip_change(&replay);
            })
        }) {
            return;
        }
        dispatch_native_ip_change(ctx);
    }));
}

fn run_windows_watcher_loop(
    event_tx: &Sender<NetworkChangeReason>,
    shutdown: &Arc<AtomicBool>,
    shutdown_signal: &WindowsShutdownSignal,
) {
    run_windows_watcher_loop_with_ready(event_tx, shutdown, shutdown_signal, None);
}

fn run_windows_watcher_loop_with_ready(
    event_tx: &Sender<NetworkChangeReason>,
    shutdown: &Arc<AtomicBool>,
    shutdown_signal: &WindowsShutdownSignal,
    ready_tx: Option<&std::sync::mpsc::SyncSender<()>>,
) {
    if shutdown.load(Ordering::Acquire) || event_tx.is_closed() {
        return;
    }
    let Some(shutdown_handle) = shutdown_signal.raw_handle() else {
        emit_warn!(
            System,
            SYS_NETWORK_COORDINATOR_ERROR,
            "Windows shutdown event unavailable; native network watcher disabled (polling remains active)"
        );
        return;
    };

    let mut power = power::Watch::start();
    let mut backoff_secs: u64 = 2;
    while !shutdown.load(Ordering::Acquire) && !event_tx.is_closed() {
        let ctx_ptr = Box::into_raw(Box::new(CallbackContext {
            event_tx: event_tx.clone(),
            shutdown: Arc::clone(shutdown),
            shutdown_signal: shutdown_signal.clone(),
        }));

        let mut notify_handle: HANDLE = std::ptr::null_mut();
        // SAFETY: `ctx_ptr` remains valid until `CancelMibChangeNotify2` returns below
        // (or is immediately reclaimed on registration error).
        let status = unsafe {
            NotifyUnicastIpAddressChange(
                AF_UNSPEC,
                Some(unicast_ip_change_callback),
                ctx_ptr.cast(),
                0, // InitialNotification = FALSE (BOOLEAN is u8)
                &mut notify_handle,
            )
        };

        if status != NO_ERROR || notify_handle.is_null() {
            // SAFETY: Registration failed so Windows holds no reference to `ctx_ptr`.
            drop(unsafe { Box::from_raw(ctx_ptr) });
            emit_warn!(
                System,
                SYS_NETWORK_COORDINATOR_ERROR,
                "NotifyUnicastIpAddressChange failed (code {status}); retrying in {backoff_secs}s"
            );
            let wait_ms = u32::try_from(backoff_secs.saturating_mul(1000)).unwrap_or(u32::MAX);
            // SAFETY: `shutdown_handle` is a valid manual-reset Event owned by `shutdown_signal`.
            let wait_status = unsafe { WaitForSingleObject(shutdown_handle, wait_ms) };
            if wait_status == windows_sys::Win32::Foundation::WAIT_FAILED {
                // SAFETY: Captures Win32 last error immediately after `WaitForSingleObject` failed.
                let err = unsafe { windows_sys::Win32::Foundation::GetLastError() };
                emit_warn!(
                    System,
                    SYS_NETWORK_COORDINATOR_ERROR,
                    "Windows network watcher backoff wait failed (code {err}); stopping listener"
                );
                return;
            }
            if wait_status == windows_sys::Win32::Foundation::WAIT_OBJECT_0
                || shutdown.load(Ordering::Acquire)
                || event_tx.is_closed()
            {
                return;
            }
            power.poll();
            backoff_secs = (backoff_secs * 2).min(30);
            continue;
        }

        if let Some(ready) = ready_tx {
            let _ = ready.try_send(());
        }

        // Wait on the shutdown event with a bounded 5 s slice so application
        // shutdown wakes immediately while an unexpected receiver drop without
        // explicit shutdown is still observed and cleaned up promptly.
        while !shutdown.load(Ordering::Acquire) && !event_tx.is_closed() {
            // SAFETY: `shutdown_handle` is a valid manual-reset Event owned by `shutdown_signal`.
            let wait_status = unsafe { WaitForSingleObject(shutdown_handle, 5_000) };
            if wait_status == windows_sys::Win32::Foundation::WAIT_OBJECT_0 {
                break;
            }
            if wait_status == windows_sys::Win32::Foundation::WAIT_FAILED {
                // SAFETY: Captures Win32 last error immediately after `WaitForSingleObject` failed.
                let err = unsafe { windows_sys::Win32::Foundation::GetLastError() };
                emit_warn!(
                    System,
                    SYS_NETWORK_COORDINATOR_ERROR,
                    "Windows network watcher shutdown wait failed (code {err}); unregistering listener"
                );
                break;
            }
            power.poll();
        }

        // SAFETY: `notify_handle` was returned by `NotifyUnicastIpAddressChange` above.
        // `CancelMibChangeNotify2` synchronously waits for any in-flight callback to finish.
        let cancel_status = unsafe { CancelMibChangeNotify2(notify_handle) };
        if cancel_status == NO_ERROR {
            // SAFETY: Deregistration succeeded, so no callback can execute after this point.
            drop(unsafe { Box::from_raw(ctx_ptr) });
        } else {
            // Conservatively retain `ctx_ptr` on unexpected cancellation failure rather
            // than risking a use-after-free if Windows still invokes the callback.
            emit_warn!(
                System,
                SYS_NETWORK_COORDINATOR_ERROR,
                "CancelMibChangeNotify2 failed (code {cancel_status}); retaining callback context safely"
            );
        }
        return;
    }
}

/// Spawn a background thread that listens for Windows IPv4/IPv6 unicast address
/// changes via `NotifyUnicastIpAddressChange` and unregisters synchronously on
/// shutdown via `CancelMibChangeNotify2`.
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
            if network::sleeping() {
                network::power(false);
            }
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
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn unknown_address_change_still_revokes_readiness_and_notifies_coordinator() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let ctx = CallbackContext {
            event_tx: tx,
            shutdown: Arc::new(AtomicBool::new(false)),
            shutdown_signal: WindowsShutdownSignal::new(),
        };
        let before = network::revision();
        // SAFETY: the context outlives this synchronous call and the row is optional.
        unsafe {
            unicast_ip_change_callback(
                std::ptr::from_ref(&ctx).cast(),
                std::ptr::null(),
                windows_sys::Win32::NetworkManagement::IpHelper::MibParameterNotification,
            );
        }
        assert_ne!(network::revision(), before);
        assert!(matches!(
            rx.try_recv(),
            Ok(NetworkChangeReason::NativeEvent(_))
        ));
    }

    #[test]
    fn windows_watcher_exits_promptly_when_shutdown_signaled() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<NetworkChangeReason>(4);
        let shutdown = Arc::new(AtomicBool::new(false));
        let signal = WindowsShutdownSignal::new();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<()>(1);

        let shutdown_bg = Arc::clone(&shutdown);
        let signal_bg = signal.clone();
        let handle = std::thread::spawn(move || {
            run_windows_watcher_loop_with_ready(&tx, &shutdown_bg, &signal_bg, Some(&ready_tx));
            let _ = done_tx.send(());
        });

        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("watcher must register NotifyUnicastIpAddressChange before shutdown");

        assert!(
            done_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "watcher must remain blocked waiting while shutdown has not been signaled"
        );

        let started = Instant::now();
        shutdown.store(true, Ordering::SeqCst);
        signal.signal();
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("watcher thread must unblock within 2s of shutdown signal");
        handle.join().expect("watcher thread must not panic");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "watcher thread must unblock promptly on shutdown signal"
        );
    }

    #[test]
    fn callback_dispatch_is_nonblocking_on_full_channel_and_signals_on_closed() {
        let (tx, rx) = tokio::sync::mpsc::channel::<NetworkChangeReason>(1);
        let shutdown = Arc::new(AtomicBool::new(false));
        let signal = WindowsShutdownSignal::new();
        let ctx = CallbackContext {
            event_tx: tx,
            shutdown: Arc::clone(&shutdown),
            shutdown_signal: signal.clone(),
        };

        // First dispatch fills capacity 1; second dispatch on full channel must not block.
        dispatch_native_ip_change(&ctx);
        dispatch_native_ip_change(&ctx);

        // Closing the receiver makes dispatch signal the shutdown event so the watcher exits.
        drop(rx);
        dispatch_native_ip_change(&ctx);
        let raw = signal.raw_handle().expect("shutdown event must exist");
        // SAFETY: `raw` is a valid Event handle owned by `signal`.
        let wait_status = unsafe { WaitForSingleObject(raw, 0) };
        assert_eq!(
            wait_status,
            windows_sys::Win32::Foundation::WAIT_OBJECT_0,
            "closed receiver must signal shutdown event so watcher unregisters cleanly"
        );
    }
}
