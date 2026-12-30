use crate::mihomo::RollbackPorts;
use serde_json::Value;
use serde_yaml::Value as Yaml;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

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

impl TunPlan {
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
