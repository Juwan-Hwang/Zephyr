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

/// A rollback starts with its authenticated controller alone. Only the
/// pinned primary's three independently patchable ports can be reopened
/// without reloading the document and losing the restored choices.
pub struct RollbackPorts {
    closed: String,
    ports: [u16; 3],
    mode: crate::control::Mode,
}

impl RollbackPorts {
    const KEYS: [&'static str; 3] = ["port", "socks-port", "mixed-port"];

    #[must_use]
    pub fn prepare(delivered: &[u8]) -> Option<Self> {
        Self::for_host(delivered, None)
    }

    /// The pinned build cannot add a secondary listener with a port PATCH.
    /// Only the app's authenticated diagnostic route may stay offline. Keep
    /// the hidden group so verification still covers the entire topology.
    #[must_use]
    pub fn for_host(delivered: &[u8], speed: Option<&super::SpeedTest<'_>>) -> Option<Self> {
        let mut expected = super::rollback_document(delivered)?;
        let mut document: Value = serde_yaml::from_slice(delivered).ok()?;
        if let Some(proof) = speed {
            super::speed::owned(&expected, proof)?;
            super::speed::owned(&document, proof)?;
            for tree in [&mut expected, &mut document] {
                let list = tree.get_mut("listeners")?.as_sequence_mut()?;
                if list.len() != 1 {
                    return None;
                }
                list.clear();
            }
        }
        let root = expected.as_mapping_mut()?;
        let mode = super::configured_mode(root)?;
        if root
            .get("listeners")
            .is_some_and(|v| v.as_sequence().is_none_or(|list| !list.is_empty()))
            || root.get("dns").is_some_and(|dns| {
                dns.get("listen").is_some()
                    && dns.get("enable").and_then(Value::as_bool) != Some(false)
            })
            || ["tunnels", "ss-config", "vmess-config"]
                .iter()
                .any(|key| root.contains_key(*key))
            || ["tun", "tuic-server"].iter().any(|key| {
                root.get(*key)
                    .is_some_and(|v| v.get("enable").and_then(Value::as_bool) != Some(false))
            })
            || ["redir-port", "tproxy-port"]
                .iter()
                .any(|key| root.get(*key).is_some_and(|v| port(v) != Some(0)))
        {
            return None;
        }
        // Preserve every merge source, including conflicting inherited
        // rules. Shadow inherited ports only at the document root.
        let output = document.as_mapping_mut()?;
        let mut ports = [0; 3];
        for (key, recorded) in Self::KEYS.into_iter().zip(&mut ports) {
            if let Some(value) = root.get_mut(key) {
                *recorded = port(value)?;
                *value = Value::from(0);
                output.insert(Value::from(key), Value::from(0));
            }
        }
        let closed = serde_yaml::to_string(&document).ok()?;
        let round_trip: Value = serde_yaml::from_str(&closed).ok()?;
        (round_trip == document && super::rollback_document(closed.as_bytes())? == expected)
            .then_some(Self {
                closed,
                ports,
                mode,
            })
    }

    #[must_use]
    pub const fn initial_mode(&self) -> crate::control::Mode {
        self.mode
    }

    #[must_use]
    pub const fn closed(&self) -> &[u8] {
        self.closed.as_bytes()
    }

    #[must_use]
    pub fn open(&self) -> crate::ClashRequest {
        let body = Self::KEYS
            .into_iter()
            .zip(self.ports)
            .map(|(key, number)| (key.to_owned(), serde_json::Value::from(number)))
            .collect();
        crate::ClashRequest {
            method: crate::HttpMethod::Patch,
            path: "/configs".to_owned(),
            query: Vec::new(),
            body: Some(serde_json::Value::Object(body)),
        }
    }
}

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
    let document = super::rollback_document(delivered.as_bytes())?;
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

    #[test]
    fn only_the_exact_host_diagnostic_listener_can_stay_offline() -> Result<(), &'static str> {
        let proof = crate::mihomo::SpeedTest {
            owner: "injected",
            username: "host",
            password: "private",
            port: 11081,
        };
        let source = format!("{BASE}proxy-groups: [{{name: ZEPHYR-SPEED-TEST, type: select, include-all: true, exclude-type: 'Direct|Compatible|Pass', proxies: [REJECT], hidden: true, x-zephyr-owner: injected}}]\nlisteners: [{{name: zephyr-speed-test, type: mixed, listen: 127.0.0.1, port: 11081, proxy: ZEPHYR-SPEED-TEST, udp: false, users: [{{username: host, password: private}}]}}]\n");
        assert!(RollbackPorts::prepare(source.as_bytes()).is_none());
        assert!(proof.isolated(&source));
        assert!(!proof.isolated(&source.replace("private", "changed")));
        assert!(!proof.isolated(&format!(
            r#"{source}sub-rules: {{extra: ["MATCH,\x5aEPHYR-SPEED-TEST"]}}"#
        )));
        let plan = RollbackPorts::for_host(source.as_bytes(), Some(&proof)).ok_or("plan")?;
        let closed: Value = serde_yaml::from_slice(plan.closed()).map_err(|_yaml| "closed")?;
        assert!(closed
            .get("listeners")
            .and_then(Value::as_sequence)
            .is_some_and(Vec::is_empty));
        assert!(closed.get("proxy-groups").is_some());
        for (before, after) in [
            ("private", "another"),
            ("injected", "other"),
            ("11081", "11082"),
            ("udp: false", "udp: true"),
            ("listeners: [", "listeners: [{type: http}, "),
            ("[REJECT]", "[DIRECT]"),
            ("username: host", "username: other"),
        ] {
            let edited = source.replace(before, after);
            assert!(RollbackPorts::for_host(edited.as_bytes(), Some(&proof)).is_none());
        }
        Ok(())
    }

    #[test]
    fn nested_sources_retain_the_first_route_and_inherited_port() -> Result<(), &'static str> {
        for (first, second) in [("A", "DIRECT"), ("DIRECT", "A")] {
            let text = format!("<<: [{{<<: {{rules: ['MATCH,{first}'], mixed-port: 8080}}}}, {{rules: ['MATCH,{second}'], mixed-port: 8081}}]");
            let plan = RollbackPorts::prepare(text.as_bytes()).ok_or("plan")?;
            let closed: Value = serde_yaml::from_slice(plan.closed()).map_err(|_yaml| "closed")?;
            let original: Value = serde_yaml::from_str(&text).map_err(|_yaml| "original")?;
            assert_eq!(closed.get("<<"), original.get("<<"));
            assert_eq!(closed.get("mixed-port").and_then(Value::as_u64), Some(0));
            let resolved = super::super::rollback_document(plan.closed()).ok_or("resolve")?;
            assert_eq!(
                resolved.get("rules"),
                Some(&Value::from(vec![format!("MATCH,{first}")]))
            );
            assert_eq!(
                plan.open().body.and_then(|v| v.get("mixed-port")?.as_u64()),
                Some(8080)
            );
        }
        Ok(())
    }
    #[test]
    fn profile_and_rollback_resolve_the_same_initial_mode() {
        use crate::control::Mode;
        for (text, mode) in [
            ("{}", Some(Mode::Rule)),
            ("mode: Global", Some(Mode::Global)),
            ("<<: {mode: Direct}", Some(Mode::Direct)),
            ("mode: [rule]", None),
            ("mode: unknown", None),
        ] {
            assert_eq!(crate::mihomo::profile_mode(text), mode);
            assert_eq!(
                RollbackPorts::prepare(text.as_bytes()).map(|p| p.initial_mode()),
                mode
            );
        }
    }

    #[test]
    fn restore_does_not_admit_traffic_before_selection_and_mode_proof() -> Result<(), &'static str>
    {
        let config = format!("{BASE}mode: direct\n<<: {{port: 8111, socks-port: 8222}}\nproxy-groups: [{{name: G, type: select, proxies: [DIRECT, REJECT]}}]\nrules: ['MATCH,G']\n");
        let plan = RollbackPorts::prepare(config.as_bytes()).ok_or("closed")?;
        assert_eq!(plan.initial_mode(), crate::control::Mode::Direct);
        let closed: Value = serde_yaml::from_slice(plan.closed()).map_err(|_yaml| "document")?;
        for name in RollbackPorts::KEYS {
            assert_eq!(closed.get(name).and_then(Value::as_u64), Some(0));
        }
        assert_eq!(closed.get("mode").and_then(Value::as_str), Some("direct"));
        assert_eq!(
            plan.open().body,
            Some(serde_json::json!({"port":8111,"socks-port":8222,"mixed-port":7890}))
        );
        for extra in [
            "listeners: [{type: mixed, port: 7899}]",
            "dns: {enable: true, listen: '127.0.0.1:1053'}",
            "tun: {enable: true}",
            "tproxy-port: 7891",
            "port: bad",
            "mode: unknown",
        ] {
            assert!(RollbackPorts::prepare(format!("{BASE}{extra}").as_bytes()).is_none());
        }
        Ok(())
    }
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
