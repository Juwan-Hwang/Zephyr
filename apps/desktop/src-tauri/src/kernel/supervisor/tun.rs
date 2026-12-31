//! A controller can confirm a generation, not an OS route. Bind both
//! addresses to one adapter and require actual route selection as well as
//! installed default routes. No probe transmits a packet.
use std::{
    collections::BTreeSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};
use zephyr_kernel::managed::TunPlan;

#[cfg(any(windows, target_os = "macos", test))]
#[path = "tun/changes.rs"]
pub(super) mod changes;

#[cfg(target_os = "macos")]
#[path = "tun/darwin.rs"]
mod platform;
#[cfg(windows)]
#[path = "tun/windows.rs"]
mod platform;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Device {
    index: u32,
    token: u64,
}

#[derive(Default)]
struct Addresses {
    v4: Option<Device>,
    v6: Option<Device>,
}

impl Addresses {
    fn record(&mut self, plan: &TunPlan, ip: IpAddr, bits: u8, device: Device) -> Option<()> {
        let (slot, required) = match ip {
            IpAddr::V4(addr) if addr == plan.ipv4.0 => (&mut self.v4, plan.ipv4.1),
            IpAddr::V6(addr) if addr == plan.ipv6.0 => (&mut self.v6, plan.ipv6.1),
            IpAddr::V4(_) | IpAddr::V6(_) => return Some(()),
        };
        (bits == required
            && device.index != 0
            && device.token != 0
            && slot.replace(device).is_none())
        .then_some(())
    }

    fn device(&self) -> Option<Device> {
        self.v4.filter(|id| self.v6 == Some(*id))
    }
}

#[derive(Default, PartialEq, Eq)]
struct Defaults {
    v4: Family,
    v6: Family,
}

#[derive(Default, PartialEq, Eq)]
struct Family {
    coverage: u8,
    edges: BTreeSet<u128>,
    local: BTreeSet<u128>,
}

impl Family {
    // A more specific route changes the winner only within its own interval.
    // Partition at *both* ends, including host routes and overlapping prefixes.
    fn record(
        &mut self,
        width: u8,
        address: u128,
        bits: u8,
        ours: bool,
        local: bool,
    ) -> Option<()> {
        let shift = width.checked_sub(bits)?;
        if bits != 0 {
            let start = (address >> shift) << shift;
            self.edges.insert(start);
            if let Some(after) = start.checked_add(1 << shift) {
                self.edges.insert(after);
            }
            if local && bits == width {
                self.local.insert(start);
            }
        }
        if ours {
            self.coverage |= match (bits, address) {
                (0, 0) => u8::MAX,
                (1, 0) => 0x7f,
                (1..=8, high) if high == 1 << shift => 1 << (8 - bits),
                _ => 0,
            };
        }
        (self.edges.len() <= 2048).then_some(())
    }

    // sing-tun's Darwin auto-route splits each family into the eight
    // prefixes 128/1, 64/2, ..., 1/8 (excluding the all-zero first byte).
    fn selected(
        &self,
        width: u8,
        end: u128,
        exceptions: &[(u128, u128)],
        test: impl Fn(u128) -> bool,
    ) -> bool {
        if self.coverage != u8::MAX {
            return false;
        }
        let mut edges = self.edges.clone();
        edges.extend((1..=8).map(|bits| 1_u128 << (width - bits)));
        edges.insert(end);
        for &interval in exceptions {
            edges.extend(<[u128; 2]>::from(interval));
        }
        let first = 1_u128 << (width - 8);
        let starts = edges.range(first..=end);
        starts.clone().zip(starts.skip(1)).all(|(&low, &high)| {
            self.local.contains(&low)
                || exceptions.iter().any(|&(a, b)| (a..b).contains(&low))
                || test(low + u128::from(high - low > 2))
        })
    }
}

impl Defaults {
    fn record(&mut self, network: IpAddr, bits: u8, ours: bool, local: bool) -> Option<()> {
        match network {
            IpAddr::V4(ip) => self
                .v4
                .record(32, u128::from(ip.to_bits()), bits, ours, local),
            IpAddr::V6(ip) => self.v6.record(128, ip.to_bits(), bits, ours, local),
        }
    }

    fn selected(
        &self,
        plan: &TunPlan,
        dns: &BTreeSet<IpAddr>,
        source: impl Fn(IpAddr, u16) -> Option<IpAddr>,
    ) -> bool {
        // Exclude only local hosts, loopback, link-local and non-unicast space.
        // In particular, a competing private network is NOT an implicit bypass.
        let v4 = [(127 << 24, 128 << 24), (0xa9fe << 16, 0xa9ff << 16)];
        let v6 = [(0xfe80 << 112, 0xfec0 << 112)];
        !dns.is_empty()
            && dns.len() <= 64
            && dns.iter().all(|&ip| {
                if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() {
                    return false;
                }
                let expected = if ip.is_ipv4() {
                    IpAddr::V4(plan.ipv4.0)
                } else {
                    IpAddr::V6(plan.ipv6.0)
                };
                ip != expected && source(ip, 53) == Some(expected)
            })
            && self.v4.selected(32, 224 << 24, &v4, |word| {
                u32::try_from(word).is_ok_and(|bits| {
                    source(Ipv4Addr::from_bits(bits).into(), 443) == Some(plan.ipv4.0.into())
                })
            })
            && self.v6.selected(128, 255 << 120, &v6, |word| {
                source(Ipv6Addr::from_bits(word).into(), 443) == Some(plan.ipv6.0.into())
            })
    }
}

#[cfg(any(windows, target_os = "macos"))]
pub(super) fn observe(plan: &TunPlan) -> Option<Device> {
    use std::net::UdpSocket;
    let device = platform::addresses(plan)?.device()?;
    crate::kernel::guard::attach(device.index)?;
    let routes = platform::routes(device)?;
    let resolvers = platform::resolvers()?;
    let selected = routes.selected(plan, &resolvers, |target, port| {
        let socket = match target {
            IpAddr::V4(_) => UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)),
            IpAddr::V6(_) => UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)),
        }
        .ok()?;
        socket.connect((target, port)).ok()?;
        Some(socket.local_addr().ok()?.ip())
    });
    (selected
        && platform::addresses(plan)?.device() == Some(device)
        && platform::routes(device)? == routes
        && platform::resolvers()? == resolvers)
        .then_some(device)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dns() -> BTreeSet<IpAddr> {
        [
            Ipv4Addr::new(172, 19, 0, 2).into(),
            Ipv6Addr::new(0xfdfe, 0xdcba, 0x9876, 0, 0, 0, 0, 2).into(),
        ]
        .into()
    }

    impl Defaults {
        fn route(&mut self, ip: IpAddr, bits: u8) {
            assert!(self.record(ip, bits, true, false).is_some());
        }
    }

    pub(super) fn plan() -> TunPlan {
        TunPlan {
            controller: (Ipv4Addr::LOCALHOST, 9090).into(),
            interface: None,
            ipv4: ([172, 19, 0, 1].into(), 30),
            ipv6: ([0xfdfe, 0xdcba, 0x9876, 0, 0, 0, 0, 1].into(), 126),
            strict_route: true,
        }
    }

    #[test]
    fn both_unique_prefixes_must_belong_to_one_generation() {
        let plan = plan();
        let first = Device {
            index: 11,
            token: 42,
        };
        let reused = Device { token: 99, ..first };
        let mut rows = Addresses::default();
        let ip = plan.ipv4.0.into();
        assert!(rows.record(&plan, ip, 29, first).is_none());
        assert!(rows.record(&plan, ip, 30, first).is_some());
        assert!(rows.device().is_none());
        assert!(rows
            .record(&plan, plan.ipv6.0.into(), 126, reused)
            .is_some());
        assert!(rows.device().is_none());
        assert!(rows.record(&plan, ip, 30, reused).is_none());
    }

    #[test]
    fn darwin_auto_routes_need_all_eight_prefixes_per_family() {
        let plan = plan();
        for missing in 0..=8 {
            let mut routes = Defaults::default();
            for bits in 1..=8 {
                if bits != missing {
                    routes.route(Ipv4Addr::from_bits(1 << (32 - bits)).into(), bits);
                    routes.route(Ipv6Addr::from_bits(1 << (128 - bits)).into(), bits);
                }
            }
            assert_eq!(
                routes.selected(&plan, &dns(), |ip, _| Some(if ip.is_ipv4() {
                    plan.ipv4.0.into()
                } else {
                    plan.ipv6.0.into()
                })),
                missing == 0
            );
        }
    }

    #[test]
    fn partial_or_displaced_defaults_never_count_as_ready() {
        let plan = plan();
        let source = |ip: IpAddr, _| {
            Some(if ip.is_ipv4() {
                plan.ipv4.0.into()
            } else {
                plan.ipv6.0.into()
            })
        };
        let mut routes = Defaults::default();
        routes.route(Ipv4Addr::UNSPECIFIED.into(), 0);
        routes.route(Ipv6Addr::UNSPECIFIED.into(), 1);
        routes.route(Ipv6Addr::UNSPECIFIED.into(), 1);
        assert!(!routes.selected(&plan, &dns(), source));
        routes.route(Ipv6Addr::from_bits(1 << 127).into(), 1);
        assert!(routes.selected(&plan, &dns(), source));
        assert!(!routes.selected(&plan, &dns(), |ip, _| ip
            .is_ipv6()
            .then(|| plan.ipv6.0.into())));
        assert!(!routes.selected(&plan, &dns(), |ip, _| ip
            .is_ipv4()
            .then(|| plan.ipv4.0.into())));
    }

    #[test]
    fn competing_segments_hosts_and_dns_are_checked_independently() {
        let plan = plan();
        let mut routes = Defaults::default();
        routes.route(Ipv4Addr::UNSPECIFIED.into(), 0);
        routes.route(Ipv6Addr::UNSPECIFIED.into(), 0);
        let source = |ip: IpAddr, _| {
            Some(if ip.is_ipv4() {
                plan.ipv4.0.into()
            } else {
                plan.ipv6.0.into()
            })
        };
        let resolvers = dns();
        assert!(!routes.selected(&plan, &BTreeSet::new(), source));
        for (network, bits, sample) in [
            (IpAddr::from([1, 0, 0, 0]), 8, IpAddr::from([1, 0, 0, 1])),
            ([192, 0, 2, 96].into(), 27, [192, 0, 2, 97].into()),
            ([203, 0, 113, 5].into(), 32, [203, 0, 113, 5].into()),
            (
                [0x2401, 2, 3, 4, 0, 0, 0, 0].into(),
                64,
                [0x2401, 2, 3, 4, 0, 0, 0, 1].into(),
            ),
        ] {
            assert!(routes.record(network, bits, false, false).is_some());
            assert!(!routes.selected(&plan, &resolvers, |ip, port| {
                if ip == sample {
                    Some([192, 0, 2, 44].into())
                } else {
                    source(ip, port)
                }
            }));
        }
        for server in &resolvers {
            assert!(!routes.selected(&plan, &resolvers, |ip, port| {
                if ip == *server && port == 53 {
                    None
                } else {
                    source(ip, port)
                }
            }));
        }
        assert!(routes.selected(&plan, &resolvers, source));
    }
}
