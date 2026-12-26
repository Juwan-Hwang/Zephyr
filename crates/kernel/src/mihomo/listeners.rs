//! All sockets the ordinary rollback must reacquire, including those which
//! are unused by both the next target and the process being displaced.
use crate::{
    control::{ProxyEndpoint, ProxyScheme},
    NativeTransport,
};
use serde_yaml::Value;
use std::{
    collections::BTreeSet,
    net::{Ipv4Addr, SocketAddr},
};

type Sockets = BTreeSet<(SocketAddr, NativeTransport)>;

fn port(value: &Value) -> Option<u16> {
    if let Some(number) = value.as_u64() {
        return u16::try_from(number).ok();
    }
    value.as_str()?.parse().ok()
}

fn add(sockets: &mut Sockets, address: SocketAddr, udp: bool) -> Option<()> {
    if address.port() == 0
        || !address.ip().is_loopback()
        || !sockets.insert((address, NativeTransport::Tcp))
        || (udp && !sockets.insert((address, NativeTransport::Udp)))
    {
        return None;
    }
    Some(())
}

/// An unknown inbound cannot be silently left out of a rollback check.
/// Accept only loopback listeners whose transport and address are explicit.
#[must_use]
pub fn rollback_listeners(
    delivered: &str,
    controller: u16,
    secret: &str,
    proxy: ProxyEndpoint,
) -> Option<Sockets> {
    let mut document: Value = serde_yaml::from_str(delivered).ok()?;
    document.apply_merge().ok()?;
    let root = document.as_mapping()?;
    let local = |port| SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let api = root
        .get("external-controller")?
        .as_str()?
        .parse::<SocketAddr>()
        .ok()?;
    if api != local(controller)
        || secret.is_empty()
        || root.get("secret")?.as_str()? != secret
        || root
            .get("allow-lan")
            .is_some_and(|v| v.as_bool() != Some(false))
        || [
            "external-controller-tls",
            "external-controller-pipe",
            "external-controller-unix",
            "tunnels",
            "ss-config",
            "vmess-config",
        ]
        .iter()
        .any(|key| root.contains_key(*key))
        || ["tun", "tuic-server"].iter().any(|key| {
            root.get(*key).is_some_and(|v| {
                v.get("enable")
                    .is_none_or(|flag| flag.as_bool() != Some(false))
            })
        })
    {
        return None;
    }
    let mut sockets = Sockets::new();
    add(&mut sockets, api, false)?;
    let mut found = false;
    for key in [
        "mixed-port",
        "port",
        "socks-port",
        "redir-port",
        "tproxy-port",
    ] {
        let Some(value) = root.get(key) else { continue };
        let number = port(value)?;
        if number == 0 {
            continue;
        }
        if matches!(key, "redir-port" | "tproxy-port") {
            return None;
        }
        add(&mut sockets, local(number), key != "port")?;
        found |= number == proxy.port
            && (key == "mixed-port"
                || matches!(
                    (key, proxy.scheme),
                    ("port", ProxyScheme::Http) | ("socks-port", ProxyScheme::Socks5h)
                ));
    }
    if !found {
        return None;
    }
    secondary(root, &mut sockets)?;
    Some(sockets)
}

fn secondary(root: &serde_yaml::Mapping, sockets: &mut Sockets) -> Option<()> {
    if let Some(section) = root.get("dns") {
        let dns = section.as_mapping()?;
        if let Some(listen) = dns.get("listen") {
            if dns.get("enable")?.as_bool()? {
                add(sockets, listen.as_str()?.parse().ok()?, true)?;
            }
        }
    }
    if let Some(listeners) = root.get("listeners") {
        for listener in listeners.as_sequence()? {
            let address = listener.get("listen")?.as_str()?.parse().ok()?;
            let bind = SocketAddr::new(address, port(listener.get("port")?)?);
            let udp = match listener.get("type")?.as_str()? {
                "mixed" | "socks" => listener.get("udp")?.as_bool()?,
                "http" => false,
                _ => return None,
            };
            add(sockets, bind, udp)?;
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const BASE: &str = "secret: test\nexternal-controller: 127.0.0.1:9090\nmixed-port: 7890\n";
    #[test]
    fn rollback_counts_dns_udp_and_secondary_loopback_ports() -> Result<(), &'static str> {
        let config = format!("{BASE}dns: {{enable: true, listen: '127.0.0.1:1053'}}\nlisteners: [{{type: mixed, listen: '127.0.0.1', port: 1234, udp: false}}]\n");
        let proxy = ProxyEndpoint::http(7890);
        let sockets =
            rollback_listeners(&config, 9090, "test", proxy).ok_or("missing listeners")?;
        assert_eq!(sockets.len(), 6);
        for number in [1053, 7890] {
            assert!(sockets.contains(&(
                SocketAddr::from((Ipv4Addr::LOCALHOST, number)),
                NativeTransport::Udp
            )));
        }
        assert!(rollback_listeners(&config, 9090, "other", proxy).is_none());
        assert!(rollback_listeners(&config, 9080, "test", proxy).is_none());
        assert!(rollback_listeners(&config, 9090, "test", ProxyEndpoint::http(9090)).is_none());
        for extra in [
            "allow-lan: true",
            "redir-port: 9000",
            "port: 7890",
            "tun: {enable: true}",
            "dns: {enable: true, listen: '0.0.0.0:1053'}",
            "listeners: [{type: mixed, listen: '0.0.0.0', port: 1234, udp: false}]",
        ] {
            assert!(rollback_listeners(&format!("{BASE}{extra}"), 9090, "test", proxy).is_none());
        }

        Ok(())
    }
}
