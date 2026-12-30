use super::{Addresses, Defaults, Device, IpAddr, TunPlan};
use std::ptr;
use windows_sys::Win32::{
    Foundation::NO_ERROR,
    NetworkManagement::{
        IpHelper::{
            FreeMibTable, GetIfEntry2, GetIpForwardTable2, GetUnicastIpAddressTable,
            IF_TYPE_PROP_VIRTUAL, IF_TYPE_TUNNEL, MIB_IF_ROW2, MIB_IPFORWARD_TABLE2,
            MIB_UNICASTIPADDRESS_TABLE,
        },
        Ndis::{IfOperStatusUp, NET_LUID_LH},
    },
    Networking::WinSock::{IpDadStatePreferred, AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_INET},
};

struct Table<T>(*mut T);

impl<T> Drop for Table<T> {
    fn drop(&mut self) {
        // SAFETY: each successful IP Helper query returns one owned table.
        unsafe { FreeMibTable(self.0.cast()) };
    }
}

fn address(raw: &SOCKADDR_INET) -> Option<IpAddr> {
    // SAFETY: the OS reports the active sockaddr union member in its common header.
    match unsafe { raw.si_family } {
        // SAFETY: AF_INET selects the network-order IPv4 address.
        AF_INET => Some(
            unsafe { raw.Ipv4.sin_addr.S_un.S_addr }
                .to_ne_bytes()
                .into(),
        ),
        // SAFETY: AF_INET6 selects the 16-byte IPv6 address.
        AF_INET6 => Some(unsafe { raw.Ipv6.sin6_addr.u.Byte }.into()),
        _ => None,
    }
}

fn id(index: u32, luid: NET_LUID_LH) -> Device {
    // SAFETY: Value is the scalar view of the entire OS-provided LUID.
    Device {
        index,
        token: unsafe { luid.Value },
    }
}

pub(super) fn addresses(plan: &TunPlan) -> Option<Addresses> {
    let mut raw: *mut MIB_UNICASTIPADDRESS_TABLE = ptr::null_mut();
    // SAFETY: writable pointer receives a system allocation on success.
    if unsafe { GetUnicastIpAddressTable(AF_UNSPEC, &mut raw) } != NO_ERROR || raw.is_null() {
        return None;
    }
    let table = Table(raw);
    // SAFETY: IP Helper owns the sized array until the guard releases it.
    let count = unsafe { (*table.0).NumEntries } as usize;
    // SAFETY: the flexible tail starts at Table, with NumEntries initialized rows.
    let rows = unsafe { std::slice::from_raw_parts((*table.0).Table.as_ptr(), count) };
    let mut found = Addresses::default();
    for row in rows {
        let ip = address(&row.Address)?;
        if ip != plan.ipv4.0 && ip != plan.ipv6.0 {
            continue;
        }
        let mut adapter = MIB_IF_ROW2 {
            InterfaceLuid: row.InterfaceLuid,
            ..Default::default()
        };
        let device = id(row.InterfaceIndex, row.InterfaceLuid);
        // SAFETY: initialized input LUID and writable adapter record.
        if unsafe { GetIfEntry2(&mut adapter) } != NO_ERROR
            || id(adapter.InterfaceIndex, adapter.InterfaceLuid) != device
            || adapter.OperStatus != IfOperStatusUp
            || !matches!(adapter.Type, IF_TYPE_PROP_VIRTUAL | IF_TYPE_TUNNEL)
            || row.DadState != IpDadStatePreferred
            || row.SkipAsSource != 0
            || row.ValidLifetime == 0
        {
            return None;
        }
        let end = adapter.Alias.iter().position(|c| *c == 0)?;
        let name = String::from_utf16(&adapter.Alias[..end]).ok()?;
        if name.is_empty()
            || plan
                .interface
                .as_ref()
                .is_some_and(|expected| *expected != name)
        {
            return None;
        }
        found.record(plan, ip, row.OnLinkPrefixLength, device)?;
    }
    Some(found)
}

pub(super) fn routes(device: Device) -> Option<Defaults> {
    let mut raw: *mut MIB_IPFORWARD_TABLE2 = ptr::null_mut();
    // SAFETY: writable pointer receives one table for both families.
    if unsafe { GetIpForwardTable2(AF_UNSPEC, &mut raw) } != NO_ERROR || raw.is_null() {
        return None;
    }
    let table = Table(raw);
    // SAFETY: the allocated header stays live until the guard drops.
    let count = unsafe { (*table.0).NumEntries } as usize;
    // SAFETY: IP Helper initializes NumEntries rows starting at Table.
    let rows = unsafe { std::slice::from_raw_parts((*table.0).Table.as_ptr(), count) };
    let mut defaults = Defaults::default();
    for row in rows {
        if row.Loopback == 0
            && row.ValidLifetime != 0
            && id(row.InterfaceIndex, row.InterfaceLuid) == device
        {
            let prefix = &row.DestinationPrefix;
            defaults.route(address(&prefix.Prefix)?, prefix.PrefixLength);
        }
    }
    Some(defaults)
}
