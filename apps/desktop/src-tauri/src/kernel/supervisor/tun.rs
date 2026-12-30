//! A controller can confirm a generation, not an OS route. Bind both
//! addresses to one adapter and require actual route selection as well as
//! installed default routes. No probe transmits a packet.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use zephyr_kernel::managed::TunPlan;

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

#[derive(Default)]
struct Defaults {
    v4: u8,
    v6: u8,
}

impl Defaults {
    // sing-tun's Darwin auto-route splits each family into the eight
    // prefixes 128/1, 64/2, ..., 1/8 (excluding the all-zero first byte).
    fn route(&mut self, network: IpAddr, bits: u8) {
        let (covered, value) = match network {
            IpAddr::V4(ip) => (&mut self.v4, u128::from(ip.to_bits()) << 96),
            IpAddr::V6(ip) => (&mut self.v6, ip.to_bits()),
        };
        *covered |= match (bits, value) {
            (0, 0) => u8::MAX,
            (1, 0) => 0x7f,
            (1..=8, high) if high == 1 << (128 - bits) => 1 << (8 - bits),
            _ => 0,
        };
    }

    fn selected(&self, plan: &TunPlan, source: impl Fn(IpAddr) -> Option<IpAddr>) -> bool {
        self.v4 == u8::MAX
            && self.v6 == u8::MAX
            && [Ipv4Addr::new(64, 0, 0, 1), Ipv4Addr::new(192, 0, 2, 1)]
                .into_iter()
                .all(|ip| source(ip.into()) == Some(plan.ipv4.0.into()))
            && [0x2001, 0x3000].into_iter().all(|prefix| {
                source(Ipv6Addr::new(prefix, 0xdb8, 0, 0, 0, 0, 0, 1).into())
                    == Some(plan.ipv6.0.into())
            })
    }
}

#[cfg(any(windows, target_os = "macos"))]
pub(super) fn observe(plan: &TunPlan) -> Option<Device> {
    use std::net::UdpSocket;
    let device = platform::addresses(plan)?.device()?;
    let routes = platform::routes(device)?;
    let selected = routes.selected(plan, |target| {
        let socket = match target {
            IpAddr::V4(_) => UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)),
            IpAddr::V6(_) => UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)),
        }
        .ok()?;
        socket.connect((target, 53)).ok()?;
        Some(socket.local_addr().ok()?.ip())
    });
    (selected && platform::addresses(plan)?.device() == Some(device)).then_some(device)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> TunPlan {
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
                routes.selected(&plan, |ip| Some(if ip.is_ipv4() {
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
        let source = |ip: IpAddr| {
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
        assert!(!routes.selected(&plan, source));
        routes.route(Ipv6Addr::from_bits(1 << 127).into(), 1);
        assert!(routes.selected(&plan, source));
        assert!(!routes.selected(&plan, |ip| ip.is_ipv6().then(|| plan.ipv6.0.into())));
        assert!(!routes.selected(&plan, |ip| ip.is_ipv4().then(|| plan.ipv4.0.into())));
    }
}
