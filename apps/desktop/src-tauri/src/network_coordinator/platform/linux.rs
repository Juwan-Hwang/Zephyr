//! Linux network event listener.

use gtk::gio::{
    self,
    prelude::{FileExt as _, FileMonitorExt as _, NetworkMonitorExt as _, ObjectExt as _},
};
use std::cell::RefCell;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::kernel::supervisor::network;
use crate::network_coordinator::types::NetworkChangeReason;
use tokio::sync::mpsc::Sender;

/// Keep GIO registrations on the GTK thread until the coordinator exits.
/// Polling remains active on systems without a native monitor backend.
pub fn start_linux_listener(event_tx: Sender<NetworkChangeReason>, shutdown: Arc<AtomicBool>) {
    gtk::glib::MainContext::default().spawn_local(async move {
        let sender = event_tx.clone();
        let dispatch = move |source| {
            if !shutdown.load(Ordering::Acquire) && !sender.is_closed() {
                let _ = super::notify_native(&sender, source);
            }
        };
        let monitor = gio::NetworkMonitor::default();
        let changed = dispatch.clone();
        let id = monitor.connect_network_changed(move |_, _| changed("linux_network"));
        let resolver = watch_resolver(Path::new("/etc/resolv.conf"), move || {
            dispatch("linux_resolver");
        });
        let power = gio::bus_get_future(gio::BusType::System)
            .await
            .ok()
            .map(|bus| watch_power(&bus, event_tx.clone()));
        event_tx.closed().await;
        if let Some(watcher) = power {
            gio::bus_unwatch_name(watcher);
            if network::sleeping() {
                network::power(false);
            }
        }
        monitor.disconnect(id);
        if let Some(resolver) = resolver {
            resolver.cancel();
        }
    });
}

// Only trust the current system-bus owner. If login1 is replaced during a
// suspend, it cannot deliver the paired wake: discard evidence and resample.
fn watch_power(bus: &gio::DBusConnection, sender: Sender<NetworkChangeReason>) -> gio::WatcherId {
    let subscription = std::rc::Rc::new(RefCell::new(None));
    let active = std::rc::Rc::clone(&subscription);
    gio::bus_watch_name_on_connection(
        bus,
        "org.freedesktop.login1",
        gio::BusNameWatcherFlags::NONE,
        move |connection, _, owner| {
            let sender = sender.clone();
            active.replace(Some(connection.subscribe_to_signal(
                Some(owner),
                Some("org.freedesktop.login1.Manager"),
                Some("PrepareForSleep"),
                Some("/org/freedesktop/login1"),
                None,
                gio::DBusSignalFlags::NONE,
                move |signal| {
                    if let Some((sleeping,)) = signal.parameters.get::<(bool,)>() {
                        network::power(sleeping);
                        if !sleeping {
                            let _ = sender.try_send(NetworkChangeReason::NativeEvent(
                                "linux_resume".to_owned(),
                            ));
                        }
                    }
                },
            )));
        },
        move |_, _| {
            if subscription.take().is_some() && network::sleeping() {
                network::power(false);
            }
        },
    )
}

// Watch both the entry (atomic replacements) and a symlink's current target
// (in-place writes by the resolver). Do not read or report resolver contents.
fn watch_resolver(path: &Path, changed: impl Fn() + Clone + 'static) -> Option<gio::FileMonitor> {
    let monitor = file_monitor(path)?;
    let path = path.to_owned();
    let target = RefCell::new(watch_target(&path, changed.clone()));
    monitor.connect_changed(move |_, _, _, _| {
        changed();
        if let Some(previous) = target.replace(watch_target(&path, changed.clone())) {
            previous.cancel();
        }
    });
    Some(monitor)
}

fn file_monitor(path: &Path) -> Option<gio::FileMonitor> {
    gio::File::for_path(path)
        .monitor_file(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE)
        .ok()
}

fn watch_target(path: &Path, changed: impl Fn() + 'static) -> Option<gio::FileMonitor> {
    let target = path.canonicalize().ok().filter(|target| target != path)?;
    let monitor = file_monitor(&target)?;
    monitor.connect_changed(move |_, _, _, _| changed());
    Some(monitor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        fs,
        os::unix::fs::symlink,
        rc::Rc,
        time::{Duration, Instant},
    };

    #[test]
    fn resolver_watch_follows_replaced_link_and_in_place_writes() {
        let context = gtk::glib::MainContext::new();
        context
            .with_thread_default(|| {
                let dir = tempfile::tempdir().unwrap();
                let link = dir.path().join("resolv.conf");
                let replacement = dir.path().join("new");
                let first = dir.path().join("first");
                let second = dir.path().join("second");
                fs::write(&first, b"").unwrap();
                fs::write(&second, b"").unwrap();
                symlink(&first, &link).unwrap();
                symlink(&second, &replacement).unwrap();
                let changed = Rc::new(Cell::new(false));
                let flag = Rc::clone(&changed);
                let _monitor = watch_resolver(&link, move || flag.set(true)).unwrap();
                let await_event = || {
                    let until = Instant::now() + Duration::from_secs(3);
                    while !changed.get() && Instant::now() < until {
                        context.iteration(false);
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    assert!(changed.replace(false));
                };
                fs::rename(replacement, &link).unwrap();
                await_event();
                fs::write(second, b"changed").unwrap();
                await_event();
            })
            .unwrap();
    }
}
