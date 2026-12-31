use super::{Addresses, BTreeSet, Defaults, Device, IpAddr, TunPlan};
use std::{ffi::CStr, mem::size_of, ptr};

struct Interfaces(*mut libc::ifaddrs);

pub(super) fn interface_index(name: &str) -> Option<u32> {
    let name = std::ffi::CString::new(name).ok()?;
    // SAFETY: the NUL-terminated name stays alive through the lookup.
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    (index != 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::ENXIO))
        .then_some(index)
}

impl Drop for Interfaces {
    fn drop(&mut self) {
        // SAFETY: the guard owns the unmodified head returned by getifaddrs.
        unsafe { libc::freeifaddrs(self.0) };
    }
}

fn decode(bytes: &[u8]) -> Option<IpAddr> {
    match i32::from(*bytes.get(1)?) {
        libc::AF_INET => Some((*bytes.get(4..)?.first_chunk::<4>()?).into()),
        libc::AF_INET6 => Some((*bytes.get(8..)?.first_chunk::<16>()?).into()),
        _ => None,
    }
}

// XNU omits trailing zero bytes in routing masks, including the whole
// sockaddr for a default. Never count a non-contiguous mask as a prefix.
fn prefix(mask: &[u8], ip: IpAddr) -> Option<u8> {
    let (offset, width) = if ip.is_ipv4() { (4, 4) } else { (8, 16) };
    let mut value = [0; 16];
    if let Some(data) = mask.get(offset..) {
        let len = data.len().min(width);
        value[..len].copy_from_slice(&data[..len]);
    }
    let word = u128::from_be_bytes(value);
    let bits = word.leading_ones();
    (bits == word.count_ones()).then_some(bits as u8)
}

pub(super) fn addresses(plan: &TunPlan) -> Option<Addresses> {
    let mut head = ptr::null_mut();
    // SAFETY: getifaddrs writes one owned list to the output pointer.
    if unsafe { libc::getifaddrs(&mut head) } != 0 || head.is_null() {
        return None;
    }
    let list = Interfaces(head);
    let mut next = list.0;
    let mut found = Addresses::default();
    // SAFETY: the links and their pointees remain valid until list drops.
    while let Some(row) = unsafe { next.as_ref() } {
        next = row.ifa_next;
        if row.ifa_addr.is_null() {
            continue;
        }
        // SAFETY: the first byte is the size of this BSD sockaddr.
        let len = unsafe { (*row.ifa_addr).sa_len };
        // SAFETY: getifaddrs supplies sa_len readable bytes for this address.
        let bytes = unsafe { std::slice::from_raw_parts(row.ifa_addr.cast(), usize::from(len)) };
        let Some(ip) = decode(bytes) else { continue };
        if ip != plan.ipv4.0 && ip != plan.ipv6.0 {
            continue;
        }
        let flags = (libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_POINTOPOINT) as u32;
        if row.ifa_flags & flags != flags || row.ifa_netmask.is_null() || row.ifa_name.is_null() {
            return None;
        }
        // SAFETY: the list supplies a NUL-terminated name for this entry.
        let name = unsafe { CStr::from_ptr(row.ifa_name) }.to_str().ok()?;
        let unit = name.strip_prefix("utun")?.parse::<u32>().ok()?;
        if plan
            .interface
            .as_deref()
            .is_some_and(|expected| expected != name)
        {
            return None;
        }
        // SAFETY: use the same NUL-terminated name while the list is live.
        let index = unsafe { libc::if_nametoindex(row.ifa_name) };
        // SAFETY: the netmask is a BSD sockaddr in the same list.
        let size = unsafe { (*row.ifa_netmask).sa_len };
        // SAFETY: sa_len bounds this borrowed netmask, including short masks.
        let mask = unsafe { std::slice::from_raw_parts(row.ifa_netmask.cast(), usize::from(size)) };
        found.record(
            plan,
            ip,
            prefix(mask, ip)?,
            Device {
                index,
                token: u64::from(unit) + 1,
            },
        )?;
    }
    Some(found)
}

fn take<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
    let size = usize::from(*rest.first()?);
    let (row, tail) = rest.split_at_checked(size.max(1).next_multiple_of(4))?;
    *rest = tail;
    row.get(..size)
}

pub(super) fn routes(device: Device) -> Option<Defaults> {
    let mut mib = [
        libc::CTL_NET,
        libc::PF_ROUTE,
        0,
        libc::AF_UNSPEC,
        libc::NET_RT_DUMP2,
        0,
    ];
    let mut len = 0;
    // SAFETY: read-only size query with six initialized selectors.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            6,
            ptr::null_mut(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    } != 0
        || !(size_of::<libc::rt_msghdr2>()..=32 * 1024 * 1024).contains(&len)
    {
        return None;
    }
    let mut data = vec![0_u8; len];
    // SAFETY: the output allocation has exactly len bytes. Reject growth races.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            6,
            data.as_mut_ptr().cast(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    let mut rest = data.get(..len)?;
    let mut found = Defaults::default();
    while !rest.is_empty() {
        let bytes = rest.first_chunk::<{ size_of::<libc::rt_msghdr2>() }>()?;
        // SAFETY: a complete integer-only header; alignment is not assumed.
        let header = unsafe { bytes.as_ptr().cast::<libc::rt_msghdr2>().read_unaligned() };
        if i32::from(header.rtm_version) != libc::RTM_VERSION
            || i32::from(header.rtm_type) != libc::RTM_GET2
        {
            return None;
        }
        let (message, tail) = rest.split_at_checked(usize::from(header.rtm_msglen))?;
        rest = tail;
        let mut payload = message.get(bytes.len()..)?;
        let reject = libc::RTF_IFSCOPE | libc::RTF_DEAD | libc::RTF_CONDEMNED;
        if header.rtm_flags & (reject | libc::RTF_UP) != libc::RTF_UP
            || header.rtm_addrs & libc::RTA_DST == 0
        {
            continue;
        }
        let Some(network) = decode(take(&mut payload)?) else {
            continue;
        };
        if header.rtm_addrs & libc::RTA_GATEWAY != 0 {
            take(&mut payload)?;
        }
        let bits = if header.rtm_flags & libc::RTF_HOST != 0 {
            if network.is_ipv4() {
                32
            } else {
                128
            }
        } else if header.rtm_addrs & libc::RTA_NETMASK != 0 {
            prefix(take(&mut payload)?, network)?
        } else {
            return None;
        };
        let ours = u32::from(header.rtm_index) == device.index
            && header.rtm_flags & (libc::RTF_REJECT | libc::RTF_BLACKHOLE) == 0;
        found.record(network, bits, ours, header.rtm_flags & libc::RTF_LOCAL != 0)?;
    }
    Some(found)
}

pub(super) fn resolvers() -> Option<BTreeSet<IpAddr>> {
    use system_configuration::{
        core_foundation::{
            array::CFArray,
            base::{CFType, TCFType, ToVoid},
            dictionary::CFDictionary,
            string::CFString,
        },
        dynamic_store::SCDynamicStoreBuilder,
    };
    let store = SCDynamicStoreBuilder::new("Zephyr.Tun").build()?;
    let keys = store.get_keys("State:/Network/Service/[^/]+/DNS")?;
    let mut servers = BTreeSet::new();
    let global = CFString::new("State:/Network/Global/DNS");
    for key in std::iter::once(global).chain(keys.iter().map(|key| key.clone())) {
        let settings = store.get(key)?.downcast_into::<CFDictionary>()?;
        let name = CFString::new("ServerAddresses");
        let value = settings.find(name.as_concrete_TypeRef().to_void())?;
        // SAFETY: dynamic store property lists contain retained CF objects.
        let values = unsafe { CFType::wrap_under_get_rule(*value) }.downcast_into::<CFArray>()?;
        if values.is_empty()
            || settings
                .find(CFString::new("ServerPort").as_concrete_TypeRef().to_void())
                .is_some()
        {
            return None;
        }
        for item in &values {
            // SAFETY: values retains each property list object through this read.
            let address =
                unsafe { CFType::wrap_under_get_rule(*item) }.downcast_into::<CFString>()?;
            servers.insert(address.to_string().parse().ok()?);
        }
    }
    Some(servers)
}
