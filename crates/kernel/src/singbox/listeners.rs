//! Check the source sockets, credentials and policy bindings before accepting
//! any of the rules that follow DNS interception. Never expose credentials in
//! the returned facts or errors.
use super::{fallback::mode_section, rules::BoundRules};
use crate::{control::ProxyEndpoint, ImpactCode};
use serde_json::{json, Value as Json};
use serde_yaml::Value as Yaml;
use std::{
    collections::BTreeSet,
    net::{IpAddr, SocketAddr},
};

const LOST: ImpactCode = ImpactCode::ProtectionLost;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Mixed,
    Http,
    Socks,
    Redirect,
    TProxy,
    Dns,
}

impl Protocol {
    const fn name(self) -> &'static str {
        match self {
            Self::Mixed => "mixed",
            Self::Http => "http",
            Self::Socks => "socks",
            Self::Redirect => "redirect",
            Self::TProxy => "tproxy",
            Self::Dns => "direct",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Listener {
    pub protocol: Protocol,
    pub address: SocketAddr,
}

fn users(source: &Yaml, local: Option<&Yaml>) -> Result<Vec<Json>, ImpactCode> {
    let mut users = Vec::new();
    if let Some(list) = local {
        for user in list.as_sequence().ok_or(LOST)? {
            let name = user
                .get("username")
                .and_then(Yaml::as_str)
                .filter(|s| !s.is_empty())
                .ok_or(LOST)?;
            let password = user.get("password").and_then(Yaml::as_str).ok_or(LOST)?;
            users.push(json!({"username":name,"password":password}));
        }
    } else if let Some(list) = source.get("authentication") {
        for item in list.as_sequence().ok_or(LOST)? {
            let (name, password) = item
                .as_str()
                .and_then(|v| v.split_once(':'))
                .filter(|(s, _)| !s.is_empty())
                .ok_or(LOST)?;
            users.push(json!({"username":name,"password":password}));
        }
    }
    Ok(users)
}

fn port(value: &Yaml) -> Result<u16, ImpactCode> {
    value
        .as_u64()
        .and_then(|n| u16::try_from(n).ok())
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|n| *n != 0)
        .ok_or(LOST)
}

fn socket(
    protocol: Protocol,
    tag: &str,
    listen: &str,
    number: u16,
    auth: &[Json],
) -> Result<(Json, Listener), ImpactCode> {
    let mut item =
        json!({"type":protocol.name(), "tag":tag, "listen":listen, "listen_port":number});
    if matches!(protocol, Protocol::Mixed | Protocol::Http | Protocol::Socks) && !auth.is_empty() {
        item.as_object_mut()
            .ok_or(LOST)?
            .insert("users".to_owned(), Json::Array(auth.to_vec()));
    }
    let address = SocketAddr::new(listen.parse::<IpAddr>().map_err(|_error| LOST)?, number);
    Ok((item, Listener { protocol, address }))
}

fn binding(tags: &[Json], target: &str) -> Json {
    match target {
        "REJECT" => json!({"inbound":tags,"action":"reject"}),
        "REJECT-DROP" => json!({"inbound":tags,"action":"reject","method":"drop"}),
        _ => json!({"inbound":tags,"outbound":target}),
    }
}

// A single target rule can cover consecutive listener bindings. Consume
// their source coordinates in order and compare the complete action once.
fn verify_bindings(rules: &[Json], expected: &[(&str, &str)]) -> Result<(), ImpactCode> {
    let mut remaining = expected.iter();
    for rule in rules {
        let tags = rule
            .get("inbound")
            .and_then(Json::as_array)
            .filter(|list| !list.is_empty())
            .ok_or(LOST)?;
        let &(_, target) = remaining.as_slice().first().ok_or(LOST)?;
        for tag in tags {
            let &(name, destination) = remaining.next().ok_or(LOST)?;
            if destination != target || tag.as_str() != Some(name) {
                return Err(LOST);
            }
        }
        if *rule != binding(tags, target) {
            return Err(LOST);
        }
    }
    if remaining.next().is_some() {
        return Err(LOST);
    }
    Ok(())
}

// All managed listeners currently bind TCP, including the UDP-capable
// mixed, DNS and transparent inbounds. A wildcard IPv6 bind may also claim
// the corresponding IPv4 port, depending on platform socket defaults.
fn overlaps(left: SocketAddr, right: SocketAddr) -> bool {
    if left.port() != right.port() {
        return false;
    }
    let a = left.ip().to_canonical();
    let b = right.ip().to_canonical();
    a == b
        || (a.is_unspecified() && (a.is_ipv6() || b.is_ipv4()))
        || (b.is_unspecified() && (b.is_ipv6() || a.is_ipv4()))
}

pub(super) struct AuditedListeners {
    pub sockets: Vec<Listener>,
    pub controller_port: u16,
    pub endpoint: Option<ProxyEndpoint>,
    pub tun: bool,
}

impl BoundRules {
    /// Include the exact prefix before the mode rules. Extra
    /// inbounds, discarded access controls and unclaimed overrides all block.
    pub fn audit_listeners(&self) -> Result<Vec<Listener>, ImpactCode> {
        Ok(self.checked_listeners()?.sockets)
    }

    pub(super) fn checked_listeners(&self) -> Result<AuditedListeners, ImpactCode> {
        let source = &self.managed.0.source;
        let public = self.managed.0.public_tags();
        let output = &self.managed.0.output;
        let datagrams = super::routes::Networks::collect(output);
        let modes = mode_section(output)?;
        let end = modes.start;
        let prefix = output
            .pointer("/route/rules")
            .and_then(Json::as_array)
            .and_then(|rules| rules.get(..end))
            .ok_or(LOST)?;
        let expected = super::guards::prefix(source)?;
        let bindings = prefix.strip_prefix(expected.as_slice()).ok_or(LOST)?;
        let mut overrides = Vec::new();
        let empty = Vec::new();
        let all = output
            .get("inbounds")
            .map_or(Ok(&empty), |v| v.as_array().ok_or(LOST))?;
        let tun = super::guards::verify_tun(source, output, all)?;
        let mut inbounds = all
            .iter()
            .filter(|node| node.get("type").and_then(Json::as_str) != Some("tun"));
        let mut result = Vec::new();
        let mut tags = BTreeSet::new();
        if tun {
            tags.insert("tun-in".to_owned());
        }
        let mut addresses = BTreeSet::new();
        let controller = output
            .pointer("/experimental/clash_api/external_controller")
            .and_then(Json::as_str)
            .and_then(|s| s.parse::<SocketAddr>().ok())
            .ok_or(LOST)?;
        if controller.ip() != std::net::Ipv4Addr::LOCALHOST
            || controller.port() == 0
            || source.get("external-controller").and_then(Yaml::as_str)
                != Some(controller.to_string().as_str())
        {
            return Err(LOST);
        }
        addresses.insert(controller);
        let mut check = |protocol, tag: &str, listen: &str, number, auth: &[Json]| {
            let (node, fact) = socket(protocol, tag, listen, number, auth)?;
            if inbounds.next() != Some(&node)
                || !tags.insert(tag.to_owned())
                || addresses
                    .iter()
                    .any(|address| overlaps(*address, fact.address))
            {
                return Err(LOST);
            }
            addresses.insert(fact.address);
            result.push(fact);
            Ok(fact.address)
        };
        let allow_lan = source
            .get("allow-lan")
            .map_or(Ok(false), |v| v.as_bool().ok_or(LOST))?;
        if [
            "skip-auth-prefixes",
            "lan-allowed-ips",
            "lan-disallowed-ips",
            "tunnels",
        ]
        .iter()
        .any(|k| {
            source
                .get(*k)
                .is_some_and(|v| !v.as_sequence().is_some_and(Vec::is_empty))
        }) {
            return Err(LOST);
        }
        let listen = if allow_lan {
            match source
                .get("bind-address")
                .map(|v| v.as_str().ok_or(LOST))
                .transpose()?
            {
                Some("*") | None => "::",
                Some(s) => s,
            }
        } else {
            "127.0.0.1"
        };
        let auth = users(source, None)?;
        // Only the global proxy settings can supply the desktop endpoint.
        // A custom listener can reuse a conventional tag and force another
        // route. The desktop connects to IPv4 localhost without credentials.
        let mut endpoint = None;
        for (key, protocol, tag) in [
            ("mixed-port", Protocol::Mixed, "mixed-in"),
            ("port", Protocol::Http, "http-in"),
            ("socks-port", Protocol::Socks, "socks-in"),
            ("redir-port", Protocol::Redirect, "redir-in"),
            ("tproxy-port", Protocol::TProxy, "tproxy-in"),
        ] {
            if let Some(value) = source.get(key).filter(|v| v.as_u64() != Some(0)) {
                let address = check(protocol, tag, listen, port(value)?, &auth)?;
                let ip = address.ip().to_canonical();
                if endpoint.is_none()
                    && auth.is_empty()
                    && (ip.is_unspecified() || ip == std::net::Ipv4Addr::LOCALHOST)
                {
                    // A wildcard (especially ::) still needs a real handshake.
                    endpoint = match protocol {
                        Protocol::Mixed | Protocol::Http => {
                            Some(ProxyEndpoint::http(address.port()))
                        }
                        Protocol::Socks => Some(ProxyEndpoint::socks5h(address.port())),
                        Protocol::Redirect | Protocol::TProxy | Protocol::Dns => None,
                    };
                }
            }
        }
        if let Some(items) = source.get("listeners") {
            for item in items.as_sequence().ok_or(LOST)? {
                let kind = match item.get("type").and_then(Yaml::as_str) {
                    Some("mixed") => Protocol::Mixed,
                    Some("http") => Protocol::Http,
                    Some("socks") => Protocol::Socks,
                    _ => return Err(LOST),
                };
                if item.as_mapping().ok_or(LOST)?.keys().any(|k| {
                    !matches!(
                        k.as_str(),
                        Some("name" | "type" | "listen" | "port" | "users" | "proxy" | "udp")
                    )
                }) || item.get("udp").is_some_and(|v| v.as_bool().is_none())
                {
                    return Err(LOST);
                }
                let tag = item
                    .get("name")
                    .and_then(Yaml::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or(LOST)?;
                let host = item
                    .get("listen")
                    .map_or(Ok("0.0.0.0"), |v| v.as_str().ok_or(LOST))?;
                let number = port(item.get("port").ok_or(LOST)?)?;
                check(kind, tag, host, number, &users(source, item.get("users"))?)?;
                if let Some(target) = item.get("proxy") {
                    let destination = target.as_str().ok_or(LOST)?;
                    if !matches!(destination, "REJECT" | "REJECT-DROP")
                        && !public.contains(destination)
                    {
                        return Err(LOST);
                    }
                    // A listener sends all of its TCP to the override, which
                    // a datagram-only outbound cannot carry.
                    if datagrams.datagram_only(destination) {
                        return Err(LOST);
                    }
                    overrides.push((tag, destination));
                }
            }
        }
        if let Some(address) = super::dns::listener(source)? {
            check(
                Protocol::Dns,
                "dns-in",
                &address.ip().to_string(),
                address.port(),
                &[],
            )?;
        }
        if inbounds.next().is_some() {
            return Err(LOST);
        }
        verify_bindings(bindings, &overrides)?;
        Ok(AuditedListeners {
            sockets: result,
            controller_port: controller.port(),
            endpoint,
            tun,
        })
    }
}
