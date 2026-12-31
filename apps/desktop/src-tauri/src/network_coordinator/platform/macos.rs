//! Workspace power and configd notifications share the AppKit run loop.

use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use block2::RcBlock;
use dispatch2::{DispatchQueue, MainThreadBound};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{
    NSWorkspace, NSWorkspaceDidWakeNotification, NSWorkspaceWillSleepNotification,
};
use objc2_foundation::{
    MainThreadMarker, NSNotification, NSNotificationCenter, NSNotificationName, NSObjectProtocol,
    NSOperationQueue,
};
use system_configuration::{
    core_foundation::{
        array::CFArray,
        runloop::{kCFRunLoopCommonModes, CFRunLoop, CFRunLoopSource},
        string::CFString,
    },
    dynamic_store::{SCDynamicStore, SCDynamicStoreBuilder, SCDynamicStoreCallBackContext},
};
use tokio::sync::mpsc::Sender;

use crate::kernel::supervisor::network;
use crate::network_coordinator::types::NetworkChangeReason;

#[derive(Clone)]
struct Events {
    tx: Sender<NetworkChangeReason>,
    shutdown: Arc<AtomicBool>,
}

impl Events {
    fn active(&self) -> bool {
        !self.shutdown.load(Ordering::Acquire) && !self.tx.is_closed()
    }

    fn watch_network(self) -> Option<(SCDynamicStore, CFRunLoopSource)> {
        let store = SCDynamicStoreBuilder::new("Zephyr")
            .callback_context(SCDynamicStoreCallBackContext {
                info: self,
                callout: |_, keys, events| {
                    if events.active() {
                        let tx = events.tx.clone();
                        let deferred = crate::kernel::supervisor::defer_device_change(
                            keys.iter().map(|key| key.to_string()),
                            move || {
                                let _ = super::notify_native(&tx, "macos_network");
                            },
                        );
                        if !deferred {
                            let _ = super::notify_native(&events.tx, "macos_network");
                        }
                    }
                },
            })
            .build()?;
        let keys = [
            "State:/Network/Global/IPv4",
            "State:/Network/Global/IPv6",
            "State:/Network/Global/DNS",
            "State:/Network/Global/Proxies",
        ];
        let patterns = [
            "State:/Network/Interface/[^/]+/(IPv4|IPv6|Link)",
            "State:/Network/Service/[^/]+/(IPv4|IPv6|DNS|Proxies)",
        ];
        if !store.set_notification_keys(
            &CFArray::from_CFTypes(&keys.map(CFString::new)),
            &CFArray::from_CFTypes(&patterns.map(CFString::new)),
        ) {
            return None;
        }
        let source = store.create_run_loop_source()?;
        // SAFETY: the framework owns this process-lifetime mode constant.
        CFRunLoop::get_main().add_source(&source, unsafe { kCFRunLoopCommonModes });
        Some((store, source))
    }
}

type Observer = Retained<ProtocolObject<dyn NSObjectProtocol>>;

struct Listeners {
    center: Retained<NSNotificationCenter>,
    power: [Observer; 2],
    // Retain the session with its source. Polling remains active if configd is unavailable.
    config: Option<(SCDynamicStore, CFRunLoopSource)>,
}

impl Listeners {
    fn install(events: Events) -> Self {
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        let queue = NSOperationQueue::mainQueue();
        let observe = |name: &NSNotificationName, sleeping| {
            let events = events.clone();
            let block = RcBlock::new(move |_: NonNull<NSNotification>| {
                if events.active() {
                    network::power(sleeping);
                }
            });
            // SAFETY: the center copies the block, which owns its captures and ignores the payload.
            unsafe {
                center.addObserverForName_object_queue_usingBlock(
                    Some(name),
                    None,
                    Some(&queue),
                    &block,
                )
            }
        };
        // SAFETY: both names are permanent AppKit constants. Arm wake before accepting sleep.
        let power = unsafe {
            [
                observe(NSWorkspaceDidWakeNotification, false),
                observe(NSWorkspaceWillSleepNotification, true),
            ]
        };
        Self {
            center,
            power,
            config: events.watch_network(),
        }
    }
}

impl Drop for Listeners {
    fn drop(&mut self) {
        if let Some((_, source)) = &self.config {
            // SAFETY: same mode and source as the registration above.
            CFRunLoop::get_main().remove_source(source, unsafe { kCFRunLoopCommonModes });
        }
        for observer in &self.power {
            // SAFETY: each token belongs to this center and is removed exactly once.
            unsafe { self.center.removeObserver(observer.as_ref()) };
        }
        if network::sleeping() {
            network::power(false);
        }
    }
}

// MainThreadBound's default drop can synchronously wait for AppKit during runtime shutdown.
struct Cleanup(Option<MainThreadBound<Listeners>>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let listeners = self.0.take();
        DispatchQueue::main().exec_async(move || drop(listeners));
    }
}

pub fn start_macos_listener(tx: Sender<NetworkChangeReason>, shutdown: Arc<AtomicBool>) {
    let Some(main) = MainThreadMarker::new() else {
        return;
    };
    let listeners = Listeners::install(Events {
        tx: tx.clone(),
        shutdown,
    });
    let cleanup = Cleanup(Some(MainThreadBound::new(listeners, main)));
    tauri::async_runtime::spawn(async move {
        tx.closed().await;
        drop(cleanup);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_queue_keeps_callbacks_active_but_shutdown_or_channel_close_disables_them() {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(NetworkChangeReason::NativeEvent("queued".into()))
            .unwrap();
        let events = Events {
            tx,
            shutdown: Arc::new(AtomicBool::new(false)),
        };
        assert!(events.active());
        events.shutdown.store(true, Ordering::Release);
        assert!(!events.active());
        events.shutdown.store(false, Ordering::Release);
        drop(rx);
        assert!(!events.active());
    }
}
