//! macOS network event listener.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::network_coordinator::types::NetworkChangeReason;
use tokio::sync::mpsc::Sender;

/// Start macOS network state change listener.
pub fn start_macos_listener(_event_tx: Sender<NetworkChangeReason>, _shutdown: Arc<AtomicBool>) {
    // macOS polling fallback is active by default; SCDynamicStore hook can be integrated here.
}
