//! An authenticated start can create addresses before the first OS sample.
//! Hold only its candidate notifications until that sample identifies the
//! adapter. An abandoned or mismatched sample revokes readiness as usual.
#[cfg(any(windows, test))]
use super::IpAddr;
use super::{Addresses, Device, TunPlan};
use std::{io, sync::Mutex};

#[cfg(any(windows, test))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    Add,
    Update,
    Delete,
}

struct Expected {
    #[cfg(any(windows, test))]
    addresses: [IpAddr; 2],
    #[cfg(any(target_os = "macos", test))]
    interface: Option<String>,
    retiring: Option<Device>,
    seen: Option<(Device, Box<dyn FnOnce() + Send>)>,
}

#[derive(Default)]
struct Events(Mutex<Option<Expected>>);

pub(crate) struct Pending<'a> {
    events: &'a Events,
    active: bool,
}

impl Events {
    fn opening(&self, plan: &TunPlan, before: Option<&Addresses>) -> io::Result<Pending<'_>> {
        let Some(Addresses { v4: None, v6: None }) = before else {
            return Err(io::ErrorKind::AddrInUse.into());
        };
        self.begin(plan, None)
    }

    fn begin(&self, plan: &TunPlan, retiring: Option<Device>) -> io::Result<Pending<'_>> {
        let mut slot = self.0.lock().map_err(|_lock| io::ErrorKind::Interrupted)?;
        if slot.is_some() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        *slot = Some(Expected {
            #[cfg(any(windows, test))]
            addresses: [plan.ipv4.0.into(), plan.ipv6.0.into()],
            #[cfg(any(target_os = "macos", test))]
            interface: plan.interface.clone(),
            retiring,
            seen: None,
        });
        drop(slot);
        Ok(Pending {
            events: self,
            active: true,
        })
    }

    // No OS calls or waiting on the IP Helper callback thread. In particular,
    // a reused interface index does not match the old adapter's LUID.
    #[cfg(any(windows, test))]
    fn defer(
        &self,
        device: Device,
        ip: IpAddr,
        change: Change,
        replay: impl FnOnce() + Send + 'static,
    ) -> bool {
        let Ok(mut slot) = self.0.try_lock() else {
            return false;
        };
        let Some(expected) = slot.as_mut() else {
            return false;
        };
        if device.index == 0
            || device.token == 0
            || (change == Change::Delete) != expected.retiring.is_some()
            || expected
                .retiring
                .or_else(|| expected.seen.as_ref().map(|(id, _)| *id))
                .is_some_and(|id| id != device)
            || !(expected.addresses.contains(&ip)
                || matches!(ip, IpAddr::V6(addr) if addr.is_unicast_link_local()))
        {
            return false;
        }
        expected
            .seen
            .get_or_insert_with(|| (device, Box::new(replay)));
        true
    }

    #[cfg(any(target_os = "macos", test))]
    fn darwin(
        &self,
        keys: impl IntoIterator<Item = impl AsRef<str>>,
        lookup: impl FnOnce(&str) -> Option<u32>,
        replay: impl FnOnce() + Send + 'static,
    ) -> bool {
        // configd can coalesce unrelated changes. Only a batch entirely
        // about one utun is a candidate; global and service keys never are.
        let mut candidate = None;
        for key in keys {
            let Some((suffix, "IPv4" | "IPv6" | "Link")) = key
                .as_ref()
                .strip_prefix("State:/Network/Interface/utun")
                .and_then(|s| s.split_once('/'))
            else {
                return false;
            };
            let Ok(n) = suffix.parse::<u32>() else {
                return false;
            };
            if suffix != n.to_string() || candidate.replace(n).is_some_and(|prev| prev != n) {
                return false;
            }
        }
        let Some(unit) = candidate else { return false };
        let name = format!("utun{unit}");
        let token = u64::from(unit) + 1;
        let Some(index) = lookup(&name) else {
            return false;
        };
        let Ok(mut slot) = self.0.try_lock() else {
            return false;
        };
        let Some(expected) = slot.as_mut() else {
            return false;
        };
        let device = match expected.retiring {
            Some(old) if old.token == token && index == 0 => old,
            None if index != 0 => Device { index, token },
            _ => return false,
        };
        if expected.interface.as_ref().is_some_and(|id| id != &name)
            || expected.seen.as_ref().is_some_and(|(id, _)| *id != device)
        {
            return false;
        }
        expected
            .seen
            .get_or_insert_with(|| (device, Box::new(replay)));
        true
    }
}

impl Pending<'_> {
    fn finish(&mut self, confirmed: Option<Device>) -> io::Result<()> {
        let pending = self
            .events
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        self.active = false;
        let expected = pending.ok_or(io::ErrorKind::Interrupted)?;
        if let Some((device, replay)) = expected.seen {
            if Some(device) != confirmed {
                replay();
                return Err(io::ErrorKind::Interrupted.into());
            }
        }
        Ok(())
    }

    fn confirm(mut self, device: Device) -> io::Result<()> {
        self.finish(Some(device))
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.finish(None);
        }
    }
}

#[cfg(any(windows, target_os = "macos"))]
static EVENTS: Events = Events(Mutex::new(None));

#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn opening(plan: &TunPlan) -> io::Result<Pending<'static>> {
    EVENTS.opening(plan, super::platform::addresses(plan).as_ref())
}

#[cfg(any(windows, target_os = "macos"))]
impl Pending<'_> {
    pub(crate) fn opened(self, child: &super::super::ManagedChild) -> io::Result<()> {
        let device = {
            let process = child.0.lock().map_err(|_| io::ErrorKind::Interrupted)?;
            let tunnel = process
                .delivery
                .tun
                .as_ref()
                .ok_or(io::ErrorKind::NotFound)?;
            if process.requested
                || process
                    .registration
                    .as_ref()
                    .is_none_or(|r| r.owner != tunnel.owner)
            {
                return Err(io::ErrorKind::Interrupted.into());
            }
            tunnel.device.ok_or(io::ErrorKind::NotFound)?
        };
        self.confirm(device)
    }
}

#[cfg(any(windows, target_os = "macos"))]
pub(in crate::kernel::supervisor) fn retiring(
    tunnel: &super::super::delivery::Tunnel,
) -> Option<impl FnOnce()> {
    let device = tunnel.device?;
    let pending = EVENTS.begin(&tunnel.plan, Some(device)).ok()?;
    Some(move || {
        let _ = pending.confirm(device);
    })
}

#[cfg(target_os = "macos")]
pub(crate) fn defer(
    keys: impl Iterator<Item = String>,
    replay: impl FnOnce() + Send + 'static,
) -> bool {
    EVENTS.darwin(keys, super::platform::interface_index, replay)
}

#[cfg(windows)]
pub(crate) fn defer(
    row: &windows_sys::Win32::NetworkManagement::IpHelper::MIB_UNICASTIPADDRESS_ROW,
    kind: windows_sys::Win32::NetworkManagement::IpHelper::MIB_NOTIFICATION_TYPE,
    replay: impl FnOnce() + Send + 'static,
) -> bool {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        MibAddInstance, MibDeleteInstance, MibParameterNotification,
    };
    let change = if kind == MibAddInstance {
        Change::Add
    } else if kind == MibDeleteInstance {
        Change::Delete
    } else if kind == MibParameterNotification {
        Change::Update
    } else {
        return false;
    };
    let device = super::platform::id(row.InterfaceIndex, row.InterfaceLuid);
    super::platform::address(&row.Address)
        .is_some_and(|ip| EVENTS.defer(device, ip, change, replay))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const FIRST: Device = Device {
        index: 12,
        token: 7,
    };
    const REUSED: Device = Device { token: 8, ..FIRST };

    fn unexpected() {
        panic!("unexpected revocation");
    }

    const V4: &str = "State:/Network/Interface/utun6/IPv4";
    const V6: &str = "State:/Network/Interface/utun6/IPv6";

    #[test]
    fn darwin_never_defers_global_mixed_or_reused_interface_changes() {
        let events = Events::default();
        let plan = super::super::tests::plan();
        let index = |_: &str| Some(FIRST.index);
        assert!(!events.darwin([V4], index, unexpected));
        let pending = events.begin(&plan, None).unwrap();
        for unrelated in [
            "State:/Network/Global/DNS",
            "State:/Network/Service/utun6/IPv4",
            "State:/Network/Interface/utun06/IPv4",
            "State:/Network/Interface/utun7/IPv6",
            "State:/Network/Interface/en0/IPv4",
            "State:/Network/Interface/utun6/Proxies",
        ] {
            assert!(!events.darwin([V4, unrelated], index, unexpected));
        }
        assert!(!events.darwin([V6], |_| None, unexpected));
        assert!(!events.darwin([V6], |_| Some(0), unexpected));
        assert!(events.darwin([V4, V6], index, unexpected));
        assert!(!events.darwin([V4], |_| Some(13), unexpected));
        pending.confirm(FIRST).unwrap();
    }

    #[test]
    fn darwin_requires_matching_sample_or_pinned_interface_removal() {
        let events = Events::default();
        let mut plan = super::super::tests::plan();
        plan.interface = Some("utun6".into());
        let index = |_: &str| Some(FIRST.index);
        for cancel in [true, false] {
            let pending = events.begin(&plan, None).unwrap();
            assert!(!events.darwin(["State:/Network/Interface/utun7/Link"], index, unexpected));
            let (tx, rx) = mpsc::channel();
            assert!(events.darwin([V4], index, move || tx.send(()).unwrap()));
            if cancel {
                drop(pending);
            } else {
                assert!(pending.confirm(REUSED).is_err());
            }
            assert_eq!(rx.try_recv(), Ok(()));
        }
        let pending = events.begin(&plan, Some(FIRST)).unwrap();
        assert!(!events.darwin([V4], index, unexpected));
        assert!(events.darwin([V4, V6], |_| Some(0), unexpected));
        pending.confirm(FIRST).unwrap();
    }

    #[test]
    fn existing_or_unreadable_addresses_cannot_prove_a_new_device() {
        let events = Events::default();
        let plan = super::super::tests::plan();
        assert!(events.opening(&plan, None).is_err());
        for (v4, v6) in [
            (Some(FIRST), None),
            (None, Some(FIRST)),
            (Some(FIRST), Some(FIRST)),
        ] {
            assert!(events.opening(&plan, Some(&Addresses { v4, v6 })).is_err());
        }
        assert!(events.opening(&plan, Some(&Addresses::default())).is_ok());
    }

    #[test]
    fn opening_requires_the_sampled_adapter_and_does_not_mask_other_changes() {
        let events = Events::default();
        let plan = super::super::tests::plan();
        let ip = plan.ipv4.0.into();
        let pending = events.begin(&plan, None).unwrap();
        assert!(events.begin(&plan, None).is_err());
        assert!(events.defer(FIRST, ip, Change::Add, unexpected));
        assert!(events.defer(FIRST, plan.ipv6.0.into(), Change::Update, unexpected));
        assert!(events.defer(FIRST, "fe80::1".parse().unwrap(), Change::Add, unexpected));
        assert!(!events.defer(REUSED, ip, Change::Add, unexpected));
        assert!(!events.defer(FIRST, ip, Change::Delete, unexpected));
        assert!(!events.defer(
            FIRST,
            "192.0.2.1".parse().unwrap(),
            Change::Update,
            unexpected
        ));
        pending.confirm(FIRST).unwrap();
        assert!(!events.defer(FIRST, ip, Change::Update, unexpected));
    }

    #[test]
    fn cancellation_and_wrong_adapter_replay_deferred_invalidation() {
        let events = Events::default();
        let plan = super::super::tests::plan();
        for cancel in [false, true] {
            let (tx, rx) = mpsc::channel();
            let pending = events.begin(&plan, None).unwrap();
            assert!(
                events.defer(FIRST, "fe80::1".parse().unwrap(), Change::Add, move || tx
                    .send(())
                    .unwrap())
            );
            assert!(events.defer(FIRST, plan.ipv4.0.into(), Change::Add, unexpected));
            assert!(rx.try_recv().is_err());
            if cancel {
                drop(pending);
            } else {
                assert!(pending.confirm(REUSED).is_err());
            }
            assert_eq!(rx.try_recv(), Ok(()));
        }
    }

    #[test]
    fn retirement_only_accepts_deletions_for_the_pinned_adapter() {
        let events = Events::default();
        let plan = super::super::tests::plan();
        let ip = plan.ipv4.0.into();
        let pending = events.begin(&plan, Some(FIRST)).unwrap();
        assert!(!events.defer(REUSED, ip, Change::Delete, unexpected));
        assert!(!events.defer(FIRST, ip, Change::Add, unexpected));
        assert!(!events.defer(FIRST, ip, Change::Update, unexpected));
        assert!(events.defer(FIRST, ip, Change::Delete, unexpected));
        pending.confirm(FIRST).unwrap();
        assert!(!events.defer(FIRST, ip, Change::Delete, unexpected));
    }
}
