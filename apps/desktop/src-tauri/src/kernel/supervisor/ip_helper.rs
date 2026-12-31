//! DWORD layouts for IP Helper's `OWNER_PID` tables. The Windows caller
//! checks these widths against the SDK. Ports are in network order.
use super::listeners::{Bindings, Evidence};
use std::net::{IpAddr, SocketAddr};
use zephyr_kernel::NativeTransport::{self, Tcp, Udp};

// Helper inbounds bind IPv4 loopback only. Include queued and half-closed
// connections, even when Windows no longer reports their owner PID.
pub(super) fn idle(
    table: &[u32],
    ports: &std::collections::BTreeSet<u16>,
    time_wait: i32,
) -> Option<bool> {
    let (&count, data) = table.split_first()?;
    let rows = data.get(..(count as usize).checked_mul(6)?)?;
    for &[state, address, raw, _, _, _] in rows.as_chunks::<6>().0 {
        let port = u16::from_be(u16::try_from(raw & 0xffff).ok()?);
        if address.to_ne_bytes() == [127, 0, 0, 1]
            && ports.contains(&port)
            && i32::try_from(state).ok()? != time_wait
        {
            return Some(false);
        }
    }
    Some(true)
}

pub(super) fn verify(
    required: &Bindings,
    pid: u32,
    mut sample: impl FnMut(NativeTransport, bool) -> Option<Vec<u32>>,
) -> Option<()> {
    let mut evidence = Evidence::new(required);
    for (protocol, v6, width) in [
        (Tcp, false, 6),
        (Tcp, true, 14),
        (Udp, false, 3),
        (Udp, true, 7),
    ] {
        if !required
            .iter()
            .any(|(addr, kind)| *kind == protocol && addr.is_ipv6() == v6)
        {
            continue;
        }
        let table = sample(protocol, v6)?;
        let (&count, data) = table.split_first()?;
        let rows = data.get(..(count as usize).checked_mul(width)?)?;
        for row in rows.chunks_exact(width) {
            let (ip, raw_port, owner) = match *row {
                [2, addr, port, _, _, owner] | [addr, port, owner] => {
                    (IpAddr::from(addr.to_ne_bytes()), port, owner)
                }
                [a, b, c, d, scope, port, _, _, _, _, _, _, 2, owner]
                | [a, b, c, d, scope, port, owner] => {
                    let mut octets = [0; 16];
                    for (word, bytes) in [a, b, c, d].into_iter().zip(octets.as_chunks_mut::<4>().0)
                    {
                        bytes.copy_from_slice(&word.to_ne_bytes());
                    }
                    let ip = IpAddr::from(octets);
                    if scope != 0 && ip.is_loopback() {
                        return None;
                    }
                    (ip, port, owner)
                }
                _ => return None,
            };
            let port = u16::from_be(u16::try_from(raw_port & 0xffff).ok()?);
            evidence.observe(SocketAddr::new(ip, port), protocol, owner == pid)?;
        }
    }
    evidence.complete().then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_idle_requires_a_complete_connection_table() {
        let ports = std::collections::BTreeSet::from([9090]);
        let mut table = [
            1,
            5,
            u32::from_ne_bytes([127, 0, 0, 1]),
            u32::from(9090_u16.to_be()),
            0,
            0,
            77,
        ];
        assert_eq!(idle(&table, &ports, 11), Some(false));
        assert_eq!(idle(&table[..6], &ports, 11), None);
        table[1] = 11;
        assert_eq!(idle(&table, &ports, 11), Some(true));
    }

    #[test]
    fn listener_tables_require_each_family_protocol_and_owner() {
        let ip = u32::from_ne_bytes([127, 0, 0, 1]);
        let last = u32::from_ne_bytes([0, 0, 0, 1]);
        let port = u32::from(9090_u16.to_be());
        let v4 = SocketAddr::from(([127, 0, 0, 1], 9090));
        let v6 = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 9090));
        let required = Bindings::from([(v4, Tcp), (v4, Udp), (v6, Tcp), (v6, Udp)]);
        let check = |tcp: &[u32]| {
            verify(&required, 77, |protocol, v6| {
                Some(match (protocol, v6) {
                    (Tcp, false) => tcp.to_vec(),
                    (Tcp, true) => vec![1, 0, 0, 0, last, 0, port, 0, 0, 0, 0, 0, 0, 2, 77],
                    (Udp, false) => vec![1, ip, port, 77],
                    (Udp, true) => vec![1, 0, 0, 0, last, 0, port, 77],
                })
            })
            .is_some()
        };
        assert!(check(&[1, 2, ip, port, 0, 0, 77]));
        assert!(!check(&[0]));
        assert!(!check(&[1, 5, ip, port, 0, 0, 77]));
        assert!(!check(&[1, 2, ip, port, 0, 0, 78]));
        assert!(!check(&[2, 2, ip, port, 0, 0, 77]));
        for address in [ip, 0] {
            assert!(!check(&[
                2, 2, ip, port, 0, 0, 77, 2, address, port, 0, 0, 77
            ]));
        }
    }
}
