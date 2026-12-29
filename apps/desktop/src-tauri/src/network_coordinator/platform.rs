//! Platform-specific native network event listeners.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::network_coordinator::types::NetworkChangeReason;
use tokio::sync::mpsc::Sender;

/// A route or resolver change can leave the SSID and link state identical.
/// Revoke old readiness even when the debounced actor's queue is already full.
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
pub(crate) fn notify_native(
    tx: &Sender<NetworkChangeReason>,
    source: &'static str,
) -> Result<(), tokio::sync::mpsc::error::TrySendError<NetworkChangeReason>> {
    crate::kernel::supervisor::network::invalidate();
    tx.try_send(NetworkChangeReason::NativeEvent(source.to_owned()))
}

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "linux")]
pub mod linux;

/// Start the native OS network change listener thread (if supported on this platform).
pub fn start_native_listener(
    event_tx: Sender<NetworkChangeReason>,
    shutdown: Arc<AtomicBool>,
    #[cfg(target_os = "windows")] shutdown_signal: windows::WindowsShutdownSignal,
) {
    #[cfg(target_os = "windows")]
    {
        windows::start_windows_listener(event_tx, shutdown, shutdown_signal);
    }

    #[cfg(target_os = "macos")]
    {
        macos::start_macos_listener(event_tx, shutdown);
    }

    #[cfg(target_os = "linux")]
    {
        linux::start_linux_listener(event_tx, shutdown);
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = (event_tx, shutdown);
    }
}
