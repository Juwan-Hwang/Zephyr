//! Read XNU TCP and UDP PCB snapshots. Keep the sample local to one
//! connection or handoff. No process names, addresses or session
//! identifiers leave this module. Unknown layouts cannot authorize a send.
use super::listeners::{Bindings, Evidence};
use zephyr_kernel::NativeTransport::{self, Tcp, Udp};

#[cfg(target_os = "macos")]
fn snapshot(protocol: NativeTransport) -> Option<Vec<u8>> {
    let name = match protocol {
        Tcp => c"net.inet.tcp.pcblist_n",
        Udp => c"net.inet.udp.pcblist_n",
    };
    let mut len = 0;
    // SAFETY: the NUL-terminated sysctl name is static. With null buffers
    // this only queries the required byte count into the writable length.
    let result = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 || !(48..=32 * 1024 * 1024).contains(&len) {
        return None;
    }
    let mut bytes = vec![0_u8; len];
    // SAFETY: the allocation has exactly len writable bytes and remains
    // borrowed for this read. Growth races are retried by the connector.
    let result = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            bytes.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 || len > bytes.len() {
        return None;
    }
    bytes.truncate(len);
    Some(bytes)
}

#[cfg(target_os = "macos")]
pub(super) fn owns_peer(owner: super::OwnedPid, server: u16, client: u16) -> bool {
    owns_peers(owner, &[(server, client)])
}

#[cfg(target_os = "macos")]
pub(super) fn owns_peers(owner: super::OwnedPid, pairs: &[(u16, u16)]) -> bool {
    use super::macos_root::process_info;
    let Some((observed, uid)) = process_info(owner.pid) else {
        return false;
    };
    observed == owner
        && !pairs.is_empty()
        && snapshot(Tcp).is_some_and(|data| {
            pairs
                .iter()
                .all(|&(server, client)| accepted(&data, server, client) == Some((owner.pid, uid)))
        })
        && process_info(owner.pid) == Some((owner, uid))
}

#[cfg(target_os = "macos")]
pub(super) fn idle(ports: &std::collections::BTreeSet<u16>) -> Option<bool> {
    tcp_idle(&snapshot(Tcp)?, ports)
}

fn tcp_idle(bytes: &[u8], ports: &std::collections::BTreeSet<u16>) -> Option<bool> {
    const LISTEN: u32 = 1;
    const TIME_WAIT: u32 = 10;
    if word(bytes, 0)? != 24 {
        return None;
    }
    let mut records = bytes.get(24..)?;
    let mut listeners = std::collections::BTreeSet::new();
    while records.len() > 24 {
        let pcb = take(&mut records, 0x10)?;
        for kind in [1, 2, 4, 8] {
            take(&mut records, kind)?;
        }
        let state = word(take(&mut records, 0x20)?, 36)?;
        let port = u16::from_be_bytes(pcb.get(18..20)?.try_into().ok()?);
        if ports.contains(&port) && pcb.get(76..80)? == [127, 0, 0, 1] {
            match state {
                LISTEN if listeners.insert(port) => (),
                TIME_WAIT => (),
                _ => return Some(false),
            }
        }
    }
    (records.len() == 24 && word(records, 0)? == 24 && listeners == *ports).then_some(true)
}

#[cfg(target_os = "macos")]
pub(super) fn owns_listeners(owner: super::OwnedPid, required: &Bindings) -> bool {
    use super::macos_root::process_info;
    let Some((observed, uid)) = process_info(owner.pid) else {
        return false;
    };
    observed == owner
        && listeners(required, (owner.pid, uid), snapshot).is_some()
        && process_info(owner.pid) == Some((owner, uid))
}

fn listeners(
    required: &Bindings,
    owner: (u32, u32),
    sample: impl Fn(NativeTransport) -> Option<Vec<u8>>,
) -> Option<()> {
    use std::net::{IpAddr, SocketAddr};
    let mut evidence = Evidence::new(required);
    for (protocol, kind, number) in [(Tcp, 1_u16, 6), (Udp, 2, 17)] {
        if !required.iter().any(|(_, transport)| *transport == protocol) {
            continue;
        }
        let bytes = sample(protocol)?;
        if word(&bytes, 0)? != 24 {
            return None;
        }
        let mut records = bytes.get(24..)?;
        while records.len() > 24 {
            let pcb = take(&mut records, 0x10)?;
            let socket = take(&mut records, 1)?;
            take(&mut records, 2)?;
            take(&mut records, 4)?;
            take(&mut records, 8)?;
            // Only TCP emits an xtcpcb_n. Established sockets do not
            // prove that the listener is still bound.
            if protocol == Tcp && word(take(&mut records, 0x20)?, 36)? != 1 {
                continue;
            }
            let port = u16::from_be_bytes(pcb.get(18..20)?.try_into().ok()?);
            if port == 0 {
                continue;
            }
            // XNU retains AF_INET6 on IPv4-mapped sockets. inp_vflag
            // determines which part of the address union is meaningful.
            let ip = match (word(socket, 40)?, *pcb.get(44)?) {
                (2, 1) | (30, 5) => IpAddr::from(*pcb.get(76..)?.first_chunk::<4>()?),
                (30, 2) => IpAddr::from(*pcb.get(64..)?.first_chunk::<16>()?),
                (30, 3) if pcb.get(64..80)? == [0; 16] => {
                    // A dual-stack wildcard conflicts with either family,
                    // even when its PID happens to be the retiring process.
                    evidence.observe(([0; 4], port).into(), protocol, false)?;
                    IpAddr::from([0; 16])
                }
                _ => return None,
            };
            let owned = pcb.get(16..18)? == [0, 0]
                && pcb.get(8..16)? == socket.get(28..36)?
                && socket.get(16..18)? == kind.to_ne_bytes()
                && word(socket, 36)? == number
                && (word(socket, 68)?, word(socket, 64)?) == owner;
            evidence.observe(SocketAddr::new(ip, port), protocol, owned)?;
        }
        if records.len() != 24 || word(records, 0)? != 24 {
            return None;
        }
    }
    evidence.complete().then_some(())
}

fn word(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(
        bytes.get(offset..)?.first_chunk().copied()?,
    ))
}

// XNU bsd/netinet/in_pcblist.c emits each object's own packed length and
// rounds the next offset up to 64 bits. Require the entire record sequence.
fn take<'a>(bytes: &mut &'a [u8], kind: u32) -> Option<&'a [u8]> {
    let size = word(bytes, 0)? as usize;
    if size < 8 || word(bytes, 4)? != kind {
        return None;
    }
    let entry = bytes.get(..size)?;
    *bytes = bytes.get(size.checked_next_multiple_of(8)?..)?;
    Some(entry)
}

/// IPv4 TCP server tuple in a single snapshot. XNU's `xinpcb_n`, `xsocket_n`
/// and `xtcpcb_n` use 4-byte packing even on arm64. Only ports and addresses
/// are in network order. Ignore neither missing records nor duplicate tuples.
fn accepted(bytes: &[u8], server: u16, client: u16) -> Option<(u32, u32)> {
    const XINPGEN: usize = 24;
    const TCPS_ESTABLISHED: u32 = 4;
    const LOOPBACK: [u8; 4] = [127, 0, 0, 1];
    if server == 0 || client == 0 || server == client || word(bytes, 0)? != 24 {
        return None;
    }
    let mut records = bytes.get(XINPGEN..)?;
    let mut found = None;
    while records.len() > XINPGEN {
        let pcb = take(&mut records, 0x10)?;
        let socket = take(&mut records, 1)?;
        take(&mut records, 2)?;
        take(&mut records, 4)?;
        take(&mut records, 8)?;
        let tcp = take(&mut records, 0x20)?;
        if pcb.get(16..18)? != client.to_be_bytes()
            || pcb.get(18..20)? != server.to_be_bytes()
            || pcb.get(60..64)? != LOOPBACK
            || pcb.get(76..80)? != LOOPBACK
            || word(tcp, 36)? != TCPS_ESTABLISHED
        {
            continue;
        }
        if found.is_some()
            || pcb.get(44)? & 1 == 0 // INP_IPV4
            || socket.get(16..18)? != 1_u16.to_ne_bytes() // SOCK_STREAM
            || word(socket, 36)? != 6 // IPPROTO_TCP
            || word(socket, 40)? != 2 // AF_INET
            || pcb.get(8..16)? != socket.get(28..36)?
        {
            return None;
        }
        // Check the last PID on the established socket. Never use
        // so_e_pid (delegation), or the owner of the listening port.
        found = Some((word(socket, 68)?, word(socket, 64)?));
    }
    if records.len() != XINPGEN || word(records, 0)? != 24 {
        return None;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> Vec<u8> {
        let mut bytes = vec![0; 24];
        bytes[..4].copy_from_slice(&24_u32.to_ne_bytes());
        for (kind, size) in [
            (16_u32, 104_u32),
            (1, 104),
            (2, 28),
            (4, 28),
            (8, 136),
            (32, 224),
        ] {
            let start = bytes.len();
            bytes.extend(size.to_ne_bytes());
            bytes.extend(kind.to_ne_bytes());
            bytes.resize(start + (size as usize).next_multiple_of(8), 0);
            let data = &mut bytes[start..];
            match kind {
                16 => {
                    data[8] = 9;
                    data[16..18].copy_from_slice(&51000_u16.to_be_bytes());
                    data[18..20].copy_from_slice(&9090_u16.to_be_bytes());
                    data[44] = 1;
                    data[60..64].copy_from_slice(&[127, 0, 0, 1]);
                    data[76..80].copy_from_slice(&[127, 0, 0, 1]);
                }
                1 => {
                    data[16..18].copy_from_slice(&1_u16.to_ne_bytes());
                    data[28] = 9;
                    data[36..40].copy_from_slice(&6_u32.to_ne_bytes());
                    data[40..44].copy_from_slice(&2_u32.to_ne_bytes());
                    data[64..68].copy_from_slice(&501_u32.to_ne_bytes());
                    data[68..72].copy_from_slice(&42_u32.to_ne_bytes());
                }
                32 => data[36..40].copy_from_slice(&4_u32.to_ne_bytes()),
                _ => (),
            }
        }
        bytes.extend_from_within(..24);
        bytes
    }

    #[test]
    fn helper_idle_needs_the_listener_and_no_sessions() {
        let ports = std::collections::BTreeSet::from([9090]);
        let mut sample = record();
        assert_eq!(tcp_idle(&sample, &ports), Some(false));
        let state = sample.len() - 24 - 224 + 36;
        sample[state..state + 4].copy_from_slice(&1_u32.to_ne_bytes());
        assert_eq!(tcp_idle(&sample, &ports), Some(true));
        sample.pop();
        assert_eq!(tcp_idle(&sample, &ports), None);
    }

    fn udp_record(flags: u8, local: [u8; 16], port: u16) -> Vec<u8> {
        let mut udp = record();
        let end = udp.len() - 24;
        udp.drain(end - 224..end);
        udp[40..42].fill(0);
        udp[42..44].copy_from_slice(&port.to_be_bytes());
        udp[68] = flags;
        udp[88..104].copy_from_slice(&local);
        udp[144..146].copy_from_slice(&2_u16.to_ne_bytes());
        udp[164..168].copy_from_slice(&17_u32.to_ne_bytes());
        udp[168..172].copy_from_slice(&30_u32.to_ne_bytes());
        udp
    }

    #[test]
    fn mapped_udp_and_dual_stack_wildcards_use_the_effective_family() {
        let loopback = std::net::Ipv4Addr::LOCALHOST;
        let mapped = loopback.to_ipv6_mapped().octets();
        let required = Bindings::from([((loopback, 9090).into(), Udp)]);
        let check = |extra: &[u8]| {
            let mut sample = udp_record(5, mapped, 9090);
            sample.splice(24..24, extra[24..extra.len() - 24].iter().copied());
            listeners(&required, (42, 501), |_| Some(sample.clone())).is_some()
        };
        let mut unrelated = udp_record(5, mapped, 9080);
        assert!(check(&unrelated));
        unrelated[40..42].copy_from_slice(&51000_u16.to_be_bytes());
        assert!(check(&unrelated));
        assert!(!check(&udp_record(5, mapped, 9090)));
        assert!(!check(&udp_record(3, [0; 16], 9090)));
        assert!(check(&udp_record(3, [0; 16], 9080)));
        assert!(check(&udp_record(2, [0; 16], 9090)));
        assert!(!check(&udp_record(3, mapped, 9080)));
        assert!(!check(&udp_record(7, [0; 16], 9080)));
    }

    #[test]
    fn listener_evidence_needs_both_protocols_and_the_matching_pid_and_uid() {
        let mut tcp = record();
        tcp[40..42].fill(0);
        let state = tcp.len() - 24 - 224 + 36;
        tcp[state..state + 4].copy_from_slice(&1_u32.to_ne_bytes());
        let mut udp = udp_record(2, std::net::Ipv6Addr::LOCALHOST.octets(), 9090);
        let required = Bindings::from([
            (([127, 0, 0, 1], 9090).into(), Tcp),
            ((std::net::Ipv6Addr::LOCALHOST, 9090).into(), Udp),
        ]);
        let check = |tcp: &[u8], udp: &[u8], owner| {
            listeners(&required, owner, |protocol| {
                Some(if protocol == Tcp { tcp } else { udp }.to_vec())
            })
            .is_some()
        };
        assert!(check(&tcp, &udp, (42, 501)));
        assert!(!check(&tcp, &udp, (43, 501)));
        assert!(!check(&tcp, &udp, (42, 502)));
        assert!(!check(&record(), &udp, (42, 501)));
        assert!(!check(&tcp, &udp[..udp.len() - 1], (42, 501)));
        udp[40] = 1;
        assert!(!check(&tcp, &udp, (42, 501)));
    }

    #[test]
    fn only_one_complete_server_tuple_with_consistent_identity_is_evidence() {
        let sample = record();
        let observe = |bytes: &[u8]| accepted(bytes, 9090, 51000);
        assert_eq!(observe(&sample), Some((42, 501)));
        assert_eq!(accepted(&sample, 51000, 9090), None);
        assert_eq!(accepted(&sample, 9090, 51001), None);
        for size in 0..sample.len() {
            assert_eq!(observe(&sample[..size]), None);
        }
        for at in [
            0,
            24,
            28,
            32,
            68,
            84,
            100,
            132,
            156,
            164,
            168,
            sample.len() - 24,
        ] {
            let mut changed = sample.clone();
            changed[at] ^= 1;
            assert_eq!(observe(&changed), None, "offset {at}");
        }
        let mut duplicate = sample.clone();
        duplicate.splice(24..24, sample[24..sample.len() - 24].iter().copied());
        assert_eq!(observe(&duplicate), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn darwin_confirms_only_the_connected_server_process() -> std::io::Result<()> {
        use std::net::{TcpListener, TcpStream};
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let server = listener.local_addr()?;
        let stream = TcpStream::connect(server)?;
        let (_accepted, client) = listener.accept()?;
        assert_eq!(stream.local_addr()?, client);
        let mut owner = super::super::macos_root::identity(std::process::id()).unwrap();
        assert!(owns_peer(owner, server.port(), client.port()));
        owner.started_at += 1;
        assert!(!owns_peer(owner, server.port(), client.port()));
        Ok(())
    }
}
