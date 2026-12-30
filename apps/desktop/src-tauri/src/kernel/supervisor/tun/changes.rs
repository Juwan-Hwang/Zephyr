//! An authenticated start can create addresses before the first OS sample.
//! Hold only its candidate notifications until that sample identifies the
//! adapter. An abandoned or mismatched sample revokes readiness as usual.
use super::{Addresses, Device, IpAddr, TunPlan};
use std::{io, sync::Mutex};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    Add,
    Update,
    Delete,
}

struct Expected {
    addresses: [IpAddr; 2],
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
            addresses: [plan.ipv4.0.into(), plan.ipv6.0.into()],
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

#[cfg(windows)]
static EVENTS: Events = Events(Mutex::new(None));

#[cfg(windows)]
pub(crate) fn opening(plan: &TunPlan) -> io::Result<Pending<'static>> {
    EVENTS.opening(plan, super::platform::addresses(plan).as_ref())
}

#[cfg(windows)]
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

#[cfg(windows)]
pub(in crate::kernel::supervisor) fn retiring(
    tunnel: &super::super::delivery::Tunnel,
) -> Option<impl FnOnce()> {
    let device = tunnel.device?;
    let pending = EVENTS.begin(&tunnel.plan, Some(device)).ok()?;
    Some(move || {
        let _ = pending.confirm(device);
    })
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
