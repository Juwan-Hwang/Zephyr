use super::{Addresses, BTreeSet, Defaults, Device, IpAddr, TunPlan};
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

pub(super) fn address(raw: &SOCKADDR_INET) -> Option<IpAddr> {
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

pub(super) fn id(index: u32, luid: NET_LUID_LH) -> Device {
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
        if row.ValidLifetime != 0 {
            let prefix = &row.DestinationPrefix;
            defaults.record(
                address(&prefix.Prefix)?,
                prefix.PrefixLength,
                row.Loopback == 0 && id(row.InterfaceIndex, row.InterfaceLuid) == device,
                row.Loopback != 0,
            )?;
        }
    }
    Some(defaults)
}

pub(super) fn resolvers() -> Option<BTreeSet<IpAddr>> {
    use std::mem::{size_of, MaybeUninit};
    use windows_sys::Win32::{
        Foundation::ERROR_BUFFER_OVERFLOW,
        NetworkManagement::IpHelper::{
            GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_MULTICAST,
            GAA_FLAG_SKIP_UNICAST, IP_ADAPTER_ADDRESSES_LH,
        },
        Networking::WinSock::{SOCKADDR_IN, SOCKADDR_IN6},
    };
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_UNICAST;
    let mut size = 0;
    // SAFETY: null output requests the required allocation size.
    if unsafe {
        GetAdaptersAddresses(
            u32::from(AF_UNSPEC),
            flags,
            ptr::null(),
            ptr::null_mut(),
            &mut size,
        )
    } != ERROR_BUFFER_OVERFLOW
        || !(1..=16 * 1024 * 1024).contains(&size)
    {
        return None;
    }
    let rows = (size as usize).div_ceil(size_of::<IP_ADAPTER_ADDRESSES_LH>());
    let mut table = vec![MaybeUninit::<IP_ADAPTER_ADDRESSES_LH>::uninit(); rows];
    let mut next = table.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    // SAFETY: the aligned buffer has at least size bytes. Reject growth races.
    if unsafe { GetAdaptersAddresses(u32::from(AF_UNSPEC), flags, ptr::null(), next, &mut size) }
        != NO_ERROR
    {
        return None;
    }
    let mut servers = BTreeSet::new();
    // SAFETY: the adapter chain belongs to the live table allocation.
    while let Some(adapter) = unsafe { next.as_ref() } {
        next = adapter.Next;
        if adapter.OperStatus != IfOperStatusUp {
            continue;
        }
        let mut current = adapter.FirstDnsServerAddress;
        // SAFETY: the DNS chain is in the same OS-filled allocation.
        while let Some(entry) = unsafe { current.as_ref() } {
            current = entry.Next;
            let raw = entry.Address.lpSockaddr;
            let len = usize::try_from(entry.Address.iSockaddrLength).ok()?;
            if raw.is_null() || len < size_of::<u16>() {
                return None;
            }
            // SAFETY: family is the first two bytes; read only the sized member.
            let ip = unsafe {
                match raw.cast::<u16>().read_unaligned() {
                    AF_INET if len >= size_of::<SOCKADDR_IN>() => IpAddr::from(
                        raw.cast::<SOCKADDR_IN>()
                            .read_unaligned()
                            .sin_addr
                            .S_un
                            .S_addr
                            .to_ne_bytes(),
                    ),
                    AF_INET6 if len >= size_of::<SOCKADDR_IN6>() => {
                        IpAddr::from(raw.cast::<SOCKADDR_IN6>().read_unaligned().sin6_addr.u.Byte)
                    }
                    _ => return None,
                }
            };
            servers.insert(ip);
        }
    }
    Some(servers)
}
