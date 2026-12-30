use crate::{mihomo::RollbackPorts, Platform};
use serde_json::Value;
use serde_yaml::Value as Yaml;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub(crate) fn captures_dns(tun: &Yaml) -> bool {
    let Some(entries) = tun.get("dns-hijack").and_then(Yaml::as_sequence) else {
        return false;
    };
    let mut udp = false;
    let mut tcp = false;
    for entry in entries {
        match entry.as_str() {
            Some("any:53" | "udp://any:53") => udp = true,
            Some("tcp://any:53") => tcp = true,
            _ => return false,
        }
    }
    udp && tcp
}

/// Rebuild the device-only input after profile and host preferences have
/// been applied, before any runtime diagnostics are injected. Like a live
/// switch this still requires consent, translation and a final inbound audit.
#[must_use]
pub fn device_only_source(ordinary: &str) -> Option<String> {
    project_device(&RollbackPorts::prepare(ordinary.as_bytes())?, None)
}

pub(crate) fn project_device(ports: &RollbackPorts, diagnostic: Option<usize>) -> Option<String> {
    let mut doc: Yaml = serde_yaml::from_slice(ports.closed()).ok()?;
    let root = doc.as_mapping_mut()?;
    if root.contains_key("<<")
        || root
            .get("allow-lan")
            .is_some_and(|v| v.as_bool() != Some(false))
    {
        return None;
    }
    if let Some(index) = diagnostic {
        let groups = root.get_mut("proxy-groups")?.as_sequence_mut()?;
        if groups.get(index)?.get("name")?.as_str()? != crate::mihomo::speed::GROUP {
            return None;
        }
        groups.remove(index);
    }
    let tun = root.get_mut("tun")?.as_mapping_mut()?;
    if tun.get("enable")?.as_bool()? || !tun.get("strict-route")?.as_bool()? {
        return None;
    }
    tun.insert(Yaml::from("enable"), Yaml::Bool(true));
    let text = serde_yaml::to_string(&doc).ok()?;
    (serde_yaml::from_str::<Yaml>(&text).ok()? == doc).then_some(text)
}

/// Expected device and controller for a self-contained managed launch. This
/// is neither permission to elevate nor evidence of installed system routes.
#[derive(Clone, PartialEq, Eq)]
pub struct TunPlan {
    pub controller: SocketAddr,
    pub interface: Option<String>,
    pub ipv4: (Ipv4Addr, u8),
    pub ipv6: (Ipv6Addr, u8),
    pub strict_route: bool,
}

fn bundled_interface(tun: &Yaml, platform: Platform) -> Option<Option<String>> {
    let name = tun.get("device").map_or(Some(""), Yaml::as_str)?;
    if name.trim() != name || name.chars().any(char::is_control) {
        return None;
    }
    match platform {
        Platform::MacOs if name.is_empty() => Some(None),
        Platform::MacOs => {
            let unit = name.strip_prefix("utun")?.parse::<u32>().ok()?;
            (name == format!("utun{unit}")).then(|| Some(name.to_owned()))
        }
        Platform::Linux | Platform::Windows => {
            Some(Some(if name.is_empty() { "Meta" } else { name }.to_owned()))
        }
    }
}

// Mihomo v1.19.35 parseTun takes the address, not the prefix length,
// from DNS fake-ip-range even without a running fake-IP allocator.
fn bundled_v4(doc: &Yaml) -> Option<(Ipv4Addr, u8)> {
    let ip = match doc.get("dns").and_then(|dns| dns.get("fake-ip-range")) {
        None => Ipv4Addr::new(198, 18, 0, 1),
        Some(range) => {
            let (host, bits) = range.as_str()?.split_once('/')?;
            if bits.parse::<u8>().ok()? > 32 {
                return None;
            }
            host.parse().ok()?
        }
    };
    let local = ip.is_private() || matches!(ip.octets(), [198, 18 | 19, _, _]);
    (local && ip.to_bits() % 4 == 1).then_some((ip, 30))
}

fn bundled_v6(tun: &Yaml) -> Option<(Ipv6Addr, u8)> {
    let address = match tun.get("inet6-address") {
        None => "fdfe:dcba:9876::1/126",
        Some(list) => {
            let [only] = list.as_sequence()?.as_slice() else {
                return None;
            };
            only.as_str()?
        }
    };
    let (host, bits) = address.split_once('/')?;
    let ip = host.parse::<Ipv6Addr>().ok()?;
    let prefix = bits.parse::<u8>().ok()?;
    (ip.is_unique_local() && (1..=126).contains(&prefix)).then_some((ip, prefix))
}

impl TunPlan {
    /// Inspect only a pinned, self-contained bundled delivery. The host
    /// must still verify the process, device, routes and DNS independently.
    #[must_use]
    pub fn from_bundled(
        delivered: &[u8],
        platform: Platform,
        speed: Option<&crate::mihomo::SpeedTest<'_>>,
    ) -> Option<(Self, RollbackPorts)> {
        let ports = RollbackPorts::for_private_tun(delivered, speed)?;
        let doc: Yaml = serde_yaml::from_slice(delivered).ok()?;
        let tun = doc.get("tun")?;
        let disabled = |value: &Yaml| value.as_bool() != Some(true);
        if doc.get("ipv6").is_some_and(disabled)
            || doc.get("interface-name").is_some()
            || doc.get("routing-mark").is_some()
            || tun.get("auto-route").is_some_and(disabled)
            || tun.get("auto-detect-interface").is_some_and(disabled)
            || !tun.get("strict-route")?.as_bool()?
            || !captures_dns(tun)
            || tun.as_mapping()?.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    Some(
                        "enable"
                            | "device"
                            | "stack"
                            | "mtu"
                            | "auto-route"
                            | "auto-detect-interface"
                            | "strict-route"
                            | "dns-hijack"
                            | "inet6-address"
                    )
                )
            })
        {
            return None;
        }
        let plan = Self {
            controller: doc.get("external-controller")?.as_str()?.parse().ok()?,
            interface: bundled_interface(tun, platform)?,
            ipv4: bundled_v4(&doc)?,
            ipv6: bundled_v6(tun)?,
            strict_route: true,
        };
        Some((plan, ports))
    }

    /// The listener and route audits already checked the complete inbound
    /// and scoped DNS rules against the source. Require full dual-stack
    /// capture; never approximate a split policy with a default-route probe.
    pub(crate) fn from_output(output: &Value, port: u16) -> Option<Self> {
        let [device] = output.get("inbounds")?.as_array()?.as_slice() else {
            return None;
        };
        if device.get("type")? != "tun"
            || device.get("auto_route")? != true
            || device.get("route_address").is_some()
            || device.get("route_exclude_address").is_some()
            || output.pointer("/route/auto_detect_interface")? != true
            || output.pointer("/route/default_interface").is_some()
            || output.pointer("/route/default_mark").is_some()
        {
            return None;
        }
        let interface = match device.get("interface_name") {
            Some(value) => {
                let name = value.as_str()?;
                if name.is_empty() || name.trim() != name || name.chars().any(char::is_control) {
                    return None;
                }
                Some(name.to_owned())
            }
            None => None,
        };
        let mut ipv4 = None;
        let mut ipv6 = None;
        for address in device.get("address")?.as_array()? {
            let (host, bits) = address.as_str()?.split_once('/')?;
            let prefix = bits.parse::<u8>().ok()?;
            match host.parse::<IpAddr>().ok()? {
                IpAddr::V4(ip)
                    if ipv4.is_none() && ip.is_private() && (1..=30).contains(&prefix) =>
                {
                    ipv4 = Some((ip, prefix));
                }
                IpAddr::V6(ip)
                    if ipv6.is_none() && ip.is_unique_local() && (1..=126).contains(&prefix) =>
                {
                    ipv6 = Some((ip, prefix));
                }
                IpAddr::V4(_) | IpAddr::V6(_) => return None,
            }
        }
        Some(Self {
            controller: SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            interface,
            ipv4: ipv4?,
            ipv6: ipv6?,
            strict_route: device.get("strict_route").is_some_and(|v| v == true),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "external-controller: 127.0.0.1:9090\nsecret: abcdefghijklmnopqrstuvwxyz012345\ntun:\n  enable: true\n  strict-route: true\n  dns-hijack: ['any:53', 'tcp://any:53']\n";

    #[test]
    fn bundled_device_defaults_and_explicit_addresses_follow_the_pinned_build(
    ) -> Result<(), &'static str> {
        let read =
            |text: &str, os| TunPlan::from_bundled(text.as_bytes(), os, None).map(|pair| pair.0);
        let plan = read(BASE, Platform::Windows).ok_or("default")?;
        assert_eq!(plan.controller.to_string(), "127.0.0.1:9090");
        assert_eq!(plan.interface.as_deref(), Some("Meta"));
        assert_eq!(plan.ipv4, (Ipv4Addr::new(198, 18, 0, 1), 30));
        assert_eq!(plan.ipv6.0.to_string(), "fdfe:dcba:9876::1");
        assert_eq!(plan.ipv6.1, 126);
        assert!(read(BASE, Platform::MacOs)
            .ok_or("dynamic")?
            .interface
            .is_none());
        let custom = format!("{BASE}  device: utun7\n  inet6-address: ['fd00::1/64']\ndns: {{fake-ip-range: 10.1.0.1/16}}\n");
        let explicit = read(&custom, Platform::MacOs).ok_or("explicit")?;
        assert_eq!(explicit.interface.as_deref(), Some("utun7"));
        assert_eq!(explicit.ipv4, (Ipv4Addr::new(10, 1, 0, 1), 30));
        assert_eq!(explicit.ipv6.0.to_string(), "fd00::1");
        assert_eq!(explicit.ipv6.1, 64);
        assert!(read(&custom.replace("utun7", "Meta"), Platform::MacOs).is_none());
        Ok(())
    }

    #[test]
    fn bundled_device_rejects_partial_capture_and_unowned_inputs() {
        let rejected =
            |text: &str| TunPlan::from_bundled(text.as_bytes(), Platform::Windows, None).is_none();
        for extra in [
            "  auto-route: false",
            "  auto-detect-interface: false",
            "  route-exclude-address: ['10.0.0.0/8']",
            "  route-address: ['0.0.0.0/0']",
            "  inet4-address: ['10.0.0.1/30']",
            "  inet6-address: []",
            "  inet6-address: ['fd00::1/64','fd10::1/64']",
            "  inet6-address: ['::1/128']",
            "  unknown: true",
            "ipv6: false",
            "interface-name: en0",
            "routing-mark: 1",
            "dns: {enable: true, enhanced-mode: fake-ip}",
            "dns: {fake-ip-range: 8.8.8.1/16}",
            "listeners: [{type: mixed, listen: '127.0.0.1', port: 1234}]",
            "rule-providers: {file: {path: a.yaml}}",
        ] {
            assert!(rejected(&format!("{BASE}{extra}")), "{extra}");
        }
        for field in ["'any:53', ", ", 'tcp://any:53'", "  strict-route: true\n"] {
            assert!(rejected(&BASE.replace(field, "")));
        }
    }
}
